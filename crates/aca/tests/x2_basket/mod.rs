//! End-to-end tests for X2 interactive TUI context staging basket.
//!
//! Uses only synthetic fixtures inside isolated `Sandbox` + detached tmux PTYs
//! (`v03_outer_pane`). Never touches real user sessions, windows, or records.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use super::{Sandbox, add_config, git, v03_outer_pane, write};

const BASKET_AGENT_PY: &str = r#"import json, os, select, sys, tty

home = os.environ["ACA_HOME"]
sid = os.environ.get("ACA_SESSION_ID", "unknown")
rec = {
    "session_id": sid,
    "config_dir": os.environ.get("CLAUDE_CONFIG_DIR", ""),
    "argv": sys.argv[1:],
}
with open(os.path.join(home, "launches.jsonl"), "a", encoding="utf-8") as f:
    f.write(json.dumps(rec) + "\n")
    f.flush()

os.makedirs(os.path.join(home, "inputs"), exist_ok=True)
inp_path = os.path.join(home, "inputs", f"{sid}.bin")

print("fake agent up", flush=True)

fd = sys.stdin.fileno()
if os.isatty(fd):
    tty.setcbreak(fd)

while True:
    r, _, _ = select.select([fd], [], [], 1.0)
    if r:
        data = os.read(fd, 4096)
        if not data:
            break
        with open(inp_path, "ab") as f:
            f.write(data)
            f.flush()
"#;

fn claude_project_key(dir: &Path) -> String {
    dir.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

fn claude_turns_jsonl(cwd: &Path, conv: &str, turns: &[(&str, &str)]) -> String {
    let cwd_s = cwd.to_string_lossy();
    let mut out = String::new();
    for (i, (u, a)) in turns.iter().enumerate() {
        let sec = 10 + i * 5;
        out += &json!({
            "type": "user",
            "sessionId": conv,
            "cwd": cwd_s,
            "isSidechain": false,
            "timestamp": format!("2026-12-15T01:00:{sec:02}Z"),
            "message": { "role": "user", "content": u }
        })
        .to_string();
        out.push('\n');
        out += &json!({
            "type": "assistant",
            "sessionId": conv,
            "cwd": cwd_s,
            "isSidechain": false,
            "timestamp": format!("2026-12-15T01:00:{:02}Z", sec + 2),
            "message": { "role": "assistant", "content": [{ "type": "text", "text": a }] }
        })
        .to_string();
        out.push('\n');
    }
    out
}

fn init_repo(dir: &Path, file: &str, initial: &str, modified: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let canon = dir.canonicalize().unwrap();
    git(&canon, &["init", "-q"]);
    write(&canon.join(file), initial);
    git(&canon, &["add", file]);
    git(&canon, &["commit", "-q", "-m", "init"]);
    write(&canon.join(file), modified);
    canon
}

fn list_ctx_files(sb: &Sandbox) -> Vec<PathBuf> {
    let dir = sb.home.join("state/context");
    if !dir.exists() {
        return Vec::new();
    }
    let mut out: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
    out.sort();
    out
}

fn launch_records(sb: &Sandbox) -> Vec<Value> {
    let p = sb.home.join("launches.jsonl");
    let Ok(raw) = std::fs::read_to_string(&p) else { return Vec::new() };
    raw.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn input_bytes(sb: &Sandbox, id: &str) -> Vec<u8> {
    std::fs::read(sb.home.join("inputs").join(format!("{id}.bin"))).unwrap_or_default()
}

fn total_input_bytes(sb: &Sandbox) -> usize {
    let dir = sb.home.join("inputs");
    let Ok(rd) = std::fs::read_dir(&dir) else { return 0 };
    rd.flatten().filter_map(|e| e.metadata().ok().map(|m| m.len() as usize)).sum()
}

fn extract_bundle_path(text: &str) -> PathBuf {
    let raw = text
        .rsplit_once("read: ")
        .or_else(|| text.rsplit_once("请先读取: "))
        .map(|(_, p)| p.trim())
        .unwrap_or_else(|| panic!("handoff note missing bundle path: {text:?}"));
    PathBuf::from(raw)
}

fn assert_private_bundle_path(sb: &Sandbox, bundle: &Path) {
    let expected_dir = std::fs::canonicalize(sb.home.join("state/context")).expect("state/context must exist");
    let parent = bundle.parent().expect("bundle path must have parent");
    let actual_dir = std::fs::canonicalize(parent).expect("bundle parent must exist");
    assert_eq!(actual_dir, expected_dir, "unexpected bundle dir: {} vs {}", bundle.display(), expected_dir.display());
    assert_eq!(std::fs::metadata(bundle).unwrap().permissions().mode() & 0o777, 0o600);
}

fn outer_pane_scoped(sb: &Sandbox, outer: &Sandbox, session_id: &str, args: &[&str]) -> String {
    let home = format!("HOME={}", sb.home.display());
    let root = format!("ACA_HOME={}", sb.home.display());
    let socket = format!("ACA_TMUX_SOCKET={}", sb.socket);
    let path = format!("PATH={}", sb.path());
    let sid = format!("ACA_SESSION_ID={session_id}");
    let mut cmd = vec![
        "-f",
        "/dev/null",
        "new-session",
        "-d",
        "-x",
        "140",
        "-y",
        "40",
        "-P",
        "-F",
        "#{pane_id}",
        "/usr/bin/env",
        "-i",
        &home,
        &root,
        &socket,
        &path,
        &sid,
        "TERM=xterm-256color",
        "LANG=en_US.UTF-8",
        "SHELL=/bin/sh",
        "ACA_LANG=en",
        env!("CARGO_BIN_EXE_aca"),
    ];
    cmd.extend_from_slice(args);
    let term = outer.tmux(&cmd);
    assert!(term.starts_with('%'), "no PTY: {term}");
    term
}

fn send_key(outer: &Sandbox, desk: &str, key: &str) {
    outer.tmux(&["send-keys", "-t", desk, key]);
    std::thread::sleep(Duration::from_millis(60));
}

struct Fixture {
    sb: Sandbox,
    outer: Sandbox,
    desk: String,
    target: String,
    src_a: String,
    src_b: String,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let sb = Sandbox::new(name).expect("tmux required");
        let outer = Sandbox::new(&format!("{name}-pty")).expect("tmux required");

        let repo_a = init_repo(&sb.home.join("repo-a"), "alpha.txt", "a0\n", "a0\nALPHA_DIFF_CHANGE\n");
        let repo_b = init_repo(&sb.home.join("repo-b"), "beta.txt", "b0\n", "b0\nBETA_DIFF_CHANGE\n");
        let acct_work = sb.home.join("acct-work");
        std::fs::create_dir_all(&acct_work).unwrap();
        let acct_work = acct_work.canonicalize().unwrap();

        let py = sb.home.join("basket-agent.py");
        let sh = sb.home.join("basket-agent.sh");
        write(&py, BASKET_AGENT_PY);
        write(&sh, &format!("#!/bin/sh\nexec python3 '{}' \"$@\"\n", py.display()));
        std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();

        add_config(
            &sb,
            &format!(
                "\n[tools.btool]\nkind = \"claude\"\ncmd = [\"/bin/sh\", {:?}]\n\
                 [accounts.claude]\nwork = {:?}\n",
                sh, acct_work
            ),
        );

        sb.aca(&["group", "create", "pub"]);

        let target = sb.aca(&["new", "btool:work", repo_a.to_str().unwrap(), "-g", "pub", "-t", "x2-target"]);
        let src_a = sb.aca(&["new", "btool:work", repo_a.to_str().unwrap(), "-g", "pub", "-t", "src-alpha"]);
        let src_b = sb.aca(&["new", "btool:work", repo_b.to_str().unwrap(), "-g", "pub", "-t", "src-beta"]);

        for id in [&target, &src_a, &src_b] {
            let pane = sb.pane(id);
            assert!(sb.wait_screen(&pane, "fake agent up").contains("fake agent up"), "agent {id} failed to start");
        }

        // Write verified synthetic Claude transcripts for src_a and src_b.
        let conv_a = "conv-x2-alpha";
        let log_a = acct_work.join("projects").join(claude_project_key(&repo_a)).join(format!("{conv_a}.jsonl"));
        write(
            &log_a,
            &claude_turns_jsonl(
                &repo_a,
                conv_a,
                &[
                    ("ALPHA_T1_MARK_USER", "ALPHA_T1_MARK_REPLY"),
                    ("ALPHA_T2_UNSELECTED", "ALPHA_T2_UNSELECTED_REPLY"),
                ],
            ),
        );
        let pane_a = sb.pane(&src_a);
        sb.hook(
            &src_a,
            &pane_a,
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": conv_a,
                "transcript_path": log_a.to_string_lossy()
            })
            .to_string(),
        );

        let conv_b = "conv-x2-beta";
        let log_b = acct_work.join("projects").join(claude_project_key(&repo_b)).join(format!("{conv_b}.jsonl"));
        write(
            &log_b,
            &claude_turns_jsonl(
                &repo_b,
                conv_b,
                &[
                    ("BETA_T1_UNSELECTED", "BETA_T1_UNSELECTED_REPLY"),
                    ("BETA_T2_MARK_USER", "BETA_T2_MARK_REPLY"),
                ],
            ),
        );
        let pane_b = sb.pane(&src_b);
        sb.hook(
            &src_b,
            &pane_b,
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": conv_b,
                "transcript_path": log_b.to_string_lossy()
            })
            .to_string(),
        );

        let desk = v03_outer_pane(&sb, &outer, Some(("140", "40")), Some("en"), &["ui"]);
        let screen = || outer.tmux(&["capture-pane", "-p", "-t", &desk]);
        assert!(sb.until(|| screen().contains("x2-target") && screen().contains("src-beta")), "{}", screen());
        // Wait past startup quiet period (800 ms) so keys are not ignored.
        std::thread::sleep(Duration::from_secs(1));

        Self { sb, outer, desk, target, src_a, src_b }
    }

    fn screen(&self) -> String {
        self.outer.tmux(&["capture-pane", "-p", "-t", &self.desk])
    }

    fn key(&self, k: &str) {
        send_key(&self.outer, &self.desk, k);
    }

    /// Selects src-beta turn 2 first, then src-alpha turn 1 (reverse of source list order).
    fn pick_reverse_two_items(&self) {
        // Sources order: 0 = x2-target, 1 = src-alpha, 2 = src-beta.
        self.key("j");
        self.key("j");
        assert!(self.sb.until(|| self.screen().contains("BETA_T2_MARK_USER")), "{}", self.screen());
        // Target must stay pinned to x2-target after switching sources.
        let s = self.screen();
        assert!(
            s.lines().any(|l| l.contains("Target:") && l.contains(&self.target) && l.contains("x2-target")),
            "pinned target changed on source switch:\n{s}"
        );
        // Enter Turns pane, move to turn #2, stage with Space.
        self.key("l");
        self.key("j");
        self.key("Space");
        assert!(self.sb.until(|| self.screen().contains("Selected 1")), "{}", self.screen());
        // Back to Sources pane, move up to src-alpha, enter Turns pane, stage turn #1.
        self.key("h");
        self.key("k");
        assert!(self.sb.until(|| self.screen().contains("ALPHA_T1_MARK_USER")), "{}", self.screen());
        self.key("l");
        self.key("Space");
        assert!(self.sb.until(|| self.screen().contains("Selected 2")), "{}", self.screen());
        // Target must still be pinned to x2-target.
        let s2 = self.screen();
        assert!(
            s2.lines().any(|l| l.contains("Target:") && l.contains(&self.target) && l.contains("x2-target")),
            "pinned target drifted after staging:\n{s2}"
        );
    }
}

/// Verifies reverse-order selection of two distinctly marked items via real TUI keystrokes,
/// byte-for-byte delivery order, pinned target invariance, Enter paste without auto-Enter,
/// and N creating exactly one new session with explicit tool/account/group/materials.
pub(super) fn run_basket_order() {
    let f = Fixture::new("x2-order");
    let launches_initial = launch_records(&f.sb).len();

    // 1. Open Context Basket (`@`), pick reverse order (src-beta #2 then src-alpha #1), confirm Enter paste.
    f.key("@");
    assert!(f.sb.until(|| f.screen().contains("Context Basket")), "{}", f.screen());
    f.pick_reverse_two_items();

    // Enter opens explicit preview confirmation without writing yet.
    f.key("Enter");
    assert!(f.sb.until(|| f.screen().contains("Confirm Context Paste")), "{}", f.screen());
    assert!(list_ctx_files(&f.sb).is_empty(), "preview confirmation must not write files");
    assert_eq!(total_input_bytes(&f.sb), 0, "preview confirmation must not paste input");

    // Confirm with Enter -> writes 0600 bundle and pastes handoff note into x2-target without Enter.
    f.key("Enter");
    assert!(
        f.sb.until(|| {
            let b = input_bytes(&f.sb, &f.target);
            !b.is_empty() && String::from_utf8_lossy(&b).contains(".md")
        }),
        "target did not receive pasted handoff note; screen:\n{}",
        f.screen()
    );
    // Allow brief settle to prove no trailing Enter is sent later.
    std::thread::sleep(Duration::from_millis(200));

    let pasted = input_bytes(&f.sb, &f.target);
    assert!(!pasted.contains(&b'\r') && !pasted.contains(&b'\n'), "Enter paste must NOT auto-send CR/LF: {pasted:?}");
    let pasted_str = String::from_utf8(pasted.clone()).expect("pasted note must be valid UTF-8");
    assert!(pasted_str.contains(&f.target), "handoff note should name pinned target {}: {pasted_str}", f.target);
    assert!(input_bytes(&f.sb, &f.src_a).is_empty(), "src_a must receive zero input");
    assert!(input_bytes(&f.sb, &f.src_b).is_empty(), "src_b must receive zero input");
    assert_eq!(launch_records(&f.sb).len(), launches_initial, "Enter paste must not launch any new session");

    let bundle_paste = extract_bundle_path(&pasted_str);
    assert_private_bundle_path(&f.sb, &bundle_paste);
    let body_paste = std::fs::read_to_string(&bundle_paste).unwrap();
    let pos_b = body_paste.find("BETA_T2_MARK_USER").expect("missing beta turn 2");
    let pos_b_rep = body_paste.find("BETA_T2_MARK_REPLY").expect("missing beta turn 2 reply");
    let pos_a = body_paste.find("ALPHA_T1_MARK_USER").expect("missing alpha turn 1");
    let pos_a_rep = body_paste.find("ALPHA_T1_MARK_REPLY").expect("missing alpha turn 1 reply");
    assert!(pos_b < pos_b_rep && pos_b_rep < pos_a && pos_a < pos_a_rep, "wrong byte order:\n{body_paste}");
    assert!(!body_paste.contains("BETA_T1_UNSELECTED") && !body_paste.contains("ALPHA_T2_UNSELECTED"), "unselected turns leaked:\n{body_paste}");
    assert!(body_paste.contains(&f.target), "bundle header missing pinned target:\n{body_paste}");

    // 2. Open Context Basket (`@`) again, pick reverse order, press `N` -> explicit confirm -> create ONCE.
    assert!(f.sb.until(|| !f.screen().contains("Confirm Context Paste")), "{}", f.screen());
    f.key("@");
    assert!(f.sb.until(|| f.screen().contains("Context Basket")), "{}", f.screen());
    f.pick_reverse_two_items();

    f.key("N");
    assert!(f.sb.until(|| f.screen().contains("Confirm New Session Context")), "{}", f.screen());
    let s_new = f.screen();
    assert!(
        s_new.contains("Tool: btool") && s_new.contains("Account: work") && s_new.contains("Group: pub"),
        "ConfirmNew missing explicit tool/account/group:\n{s_new}"
    );
    assert_eq!(launch_records(&f.sb).len(), launches_initial, "N preview must not launch before confirm");

    let target_bytes_before_n = input_bytes(&f.sb, &f.target).len();
    f.key("Enter");
    assert!(
        f.sb.until(|| launch_records(&f.sb).len() > launches_initial),
        "N did not launch new session; screen:\n{}",
        f.screen()
    );
    // Wait briefly and assert exactly one launch occurred (no duplicate launches).
    std::thread::sleep(Duration::from_millis(350));
    let launches = launch_records(&f.sb);
    assert_eq!(launches.len(), launches_initial + 1, "N must launch exactly once: {launches:?}");
    assert_eq!(input_bytes(&f.sb, &f.target).len(), target_bytes_before_n, "N must not paste into existing target");

    let created = launches.last().unwrap();
    let new_id = created["session_id"].as_str().unwrap();
    assert!(new_id != f.target && new_id != f.src_a && new_id != f.src_b, "new session id collided: {new_id}");
    let shown = f.sb.json(&["show", new_id, "--json"]);
    assert_eq!(shown["tool"].as_str(), Some("btool"));
    assert_eq!(shown["account"].as_str(), Some("work"));
    assert_eq!(shown["group"].as_str(), Some("pub"));

    let argv: Vec<&str> = created["argv"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    let opening = argv.last().copied().expect("new session missing opening handoff note");
    let bundle_new = extract_bundle_path(opening);
    assert_ne!(bundle_new, bundle_paste, "N must write a distinct bundle for the new session");
    assert_private_bundle_path(&f.sb, &bundle_new);
    let body_new = std::fs::read_to_string(&bundle_new).unwrap();
    let nb = body_new.find("BETA_T2_MARK_USER").expect("new bundle missing beta turn 2");
    let na = body_new.find("ALPHA_T1_MARK_USER").expect("new bundle missing alpha turn 1");
    assert!(nb < na, "wrong byte order in new-session bundle:\n{body_new}");
    assert!(!body_new.contains("BETA_T1_UNSELECTED") && !body_new.contains("ALPHA_T2_UNSELECTED"), "unselected turns leaked:\n{body_new}");
}

/// Verifies cancelling before confirmation (both Enter and N paths) produces zero file writes,
/// zero new session launches, and zero input bytes to any session.
pub(super) fn run_cancel_no_write() {
    let f = Fixture::new("x2-cancel");
    let files_before = list_ctx_files(&f.sb);
    let launches_before = launch_records(&f.sb).len();
    let inputs_before = total_input_bytes(&f.sb);

    // Open Context Basket, select turn + diff.
    f.key("@");
    assert!(f.sb.until(|| f.screen().contains("Context Basket")), "{}", f.screen());
    f.key("j"); // move to src-alpha
    assert!(f.sb.until(|| f.screen().contains("ALPHA_T1_MARK_USER")), "{}", f.screen());
    f.key("d"); // toggle diff of src-alpha
    assert!(f.sb.until(|| f.screen().contains("Selected 1")), "{}", f.screen());
    f.key("l"); // Turns pane
    f.key("Space"); // stage turn #1
    assert!(f.sb.until(|| f.screen().contains("Selected 2")), "{}", f.screen());

    // Enter Paste preview -> cancel with Esc.
    f.key("Enter");
    assert!(f.sb.until(|| f.screen().contains("Confirm Context Paste")), "{}", f.screen());
    f.key("Escape");
    assert!(f.sb.until(|| f.screen().contains("Context Basket") && !f.screen().contains("Confirm Context Paste")), "{}", f.screen());

    // Enter New Session preview -> cancel with Esc.
    f.key("N");
    assert!(f.sb.until(|| f.screen().contains("Confirm New Session Context")), "{}", f.screen());
    f.key("Escape");
    assert!(f.sb.until(|| f.screen().contains("Context Basket") && !f.screen().contains("Confirm New Session Context")), "{}", f.screen());

    // Close basket completely with Esc.
    f.key("Escape");
    assert!(f.sb.until(|| !f.screen().contains("Context Basket")), "{}", f.screen());
    std::thread::sleep(Duration::from_millis(300));

    assert_eq!(list_ctx_files(&f.sb), files_before, "cancel must write 0 files");
    assert_eq!(launch_records(&f.sb).len(), launches_before, "cancel must launch 0 sessions");
    assert_eq!(total_input_bytes(&f.sb), inputs_before, "cancel must deliver 0 input bytes");
}

/// Verifies external group revocation while a scoped TUI (`ACA_SESSION_ID=<receiver>`) holds an
/// open confirmation preview: normal periodic refresh clears all sensitive source info (title,
/// id, diff/turn snippets, group) from the popup and blocks any delivery.
pub(super) fn run_revocation_clears_and_blocks() {
    let sb = Sandbox::new("x2-revoke").expect("tmux required");
    let outer = Sandbox::new("x2-revoke-pty").expect("tmux required");

    let repo_recv = init_repo(&sb.home.join("repo-recv"), "recv.txt", "r0\n", "r0\n");
    let repo_secret = init_repo(&sb.home.join("repo-secret"), "secret.txt", "s0\n", "s0\nSECRET_DIFF_SENTINEL\n");
    let acct_work = sb.home.join("acct-work");
    std::fs::create_dir_all(&acct_work).unwrap();
    let acct_work = acct_work.canonicalize().unwrap();

    let py = sb.home.join("basket-agent.py");
    let sh = sb.home.join("basket-agent.sh");
    write(&py, BASKET_AGENT_PY);
    write(&sh, &format!("#!/bin/sh\nexec python3 '{}' \"$@\"\n", py.display()));
    std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();

    add_config(
        &sb,
        &format!(
            "\n[tools.btool]\nkind = \"claude\"\ncmd = [\"/bin/sh\", {:?}]\n\
             [accounts.claude]\nwork = {:?}\n",
            sh, acct_work
        ),
    );

    sb.aca(&["group", "create", "pub"]);
    sb.aca(&["group", "create", "shr-secret"]);
    sb.aca(&["group", "visibility", "shr-secret", "share"]);

    let recv = sb.aca(&["new", "btool:work", repo_recv.to_str().unwrap(), "-g", "pub", "-t", "x2-recv"]);
    let secret = sb.aca(&["new", "btool:work", repo_secret.to_str().unwrap(), "-g", "shr-secret", "-t", "SECRET_REVOKED_TITLE"]);

    for id in [&recv, &secret] {
        let pane = sb.pane(id);
        assert!(sb.wait_screen(&pane, "fake agent up").contains("fake agent up"), "agent {id} failed to start");
    }

    let conv_s = "conv-x2-secret";
    let log_s = acct_work.join("projects").join(claude_project_key(&repo_secret)).join(format!("{conv_s}.jsonl"));
    write(
        &log_s,
        &claude_turns_jsonl(&repo_secret, conv_s, &[("SECRET_TURN_SNIPPET", "SECRET_TURN_REPLY")]),
    );
    let pane_s = sb.pane(&secret);
    sb.hook(
        &secret,
        &pane_s,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": conv_s,
            "transcript_path": log_s.to_string_lossy()
        })
        .to_string(),
    );

    let desk = outer_pane_scoped(&sb, &outer, &recv, &["ui"]);
    let screen = || outer.tmux(&["capture-pane", "-p", "-t", &desk]);
    assert!(sb.until(|| screen().contains("x2-recv") && screen().contains("SECRET_REVOKED_TITLE")), "{}", screen());
    std::thread::sleep(Duration::from_secs(1));

    let files_before = list_ctx_files(&sb);
    let launches_before = launch_records(&sb).len();
    let inputs_before = total_input_bytes(&sb);

    // Open Context Basket (`@`), select shared source's diff, enter Confirm Context Paste.
    send_key(&outer, &desk, "@");
    assert!(
        sb.until(|| {
            let s = screen();
            s.contains("Context Basket") && s.lines().any(|l| l.contains("Target:") && l.contains(&recv))
        }),
        "{}",
        screen()
    );
    if !screen().contains("SECRET_TURN_SNIPPET") {
        send_key(&outer, &desk, "j");
    }
    assert!(sb.until(|| screen().contains("SECRET_TURN_SNIPPET") && screen().contains("SECRET_REVOKED_TITLE")), "{}", screen());
    send_key(&outer, &desk, "d");
    assert!(sb.until(|| screen().contains("Selected 1")), "{}", screen());
    send_key(&outer, &desk, "Enter");
    assert!(
        sb.until(|| {
            let s = screen();
            s.contains("Confirm Context Paste") && s.contains("SECRET_DIFF_SENTINEL") && s.contains(&secret)
        }),
        "{}",
        screen()
    );

    // Externally revoke `shr-secret` to private while the confirm modal stays open.
    sb.aca(&["group", "visibility", "shr-secret", "private"]);

    // Wait for normal periodic refresh to drop confirm modal and purge all sensitive data.
    assert!(
        sb.until(|| {
            let s = screen();
            !s.contains("Confirm Context Paste")
                && !s.contains("SECRET_REVOKED_TITLE")
                && !s.contains(&secret)
                && !s.contains("SECRET_DIFF_SENTINEL")
                && !s.contains("SECRET_TURN_SNIPPET")
                && !s.contains("shr-secret")
        }),
        "revoked source/group data lingered on screen:\n{}",
        screen()
    );

    // Attempt undo + Enter delivery after revocation: must produce zero writes, launches, or input.
    send_key(&outer, &desk, "u");
    send_key(&outer, &desk, "Enter");
    std::thread::sleep(Duration::from_millis(300));

    let after = screen();
    assert!(
        !after.contains("SECRET_REVOKED_TITLE")
            && !after.contains(&secret)
            && !after.contains("SECRET_DIFF_SENTINEL")
            && !after.contains("SECRET_TURN_SNIPPET")
            && !after.contains("shr-secret"),
        "revoked data reappeared after keys:\n{after}"
    );
    assert_eq!(list_ctx_files(&sb), files_before, "revocation must write 0 files");
    assert_eq!(launch_records(&sb).len(), launches_before, "revocation must launch 0 sessions");
    assert_eq!(total_input_bytes(&sb), inputs_before, "revocation must deliver 0 input bytes");
}
