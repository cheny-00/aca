//! End-to-end tests for X1 local context handoff (`aca context`).
//!
//! Uses only synthetic fixtures inside `Sandbox` (`ACA_HOME`, synthetic accounts,
//! synthetic git repositories, synthetic transcripts). Never reads real user
//! sessions, account directories, or records.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use super::{Sandbox, add_config, git, write};

/// Matches Claude's project folder naming: non-ASCII-alphanumeric chars become `-`.
fn claude_project_key(dir: &Path) -> String {
    dir.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Builds a synthetic Claude JSONL transcript with explicit `(user, assistant)` turns.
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

fn call_as(sb: &Sandbox, caller: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = sb.cmd();
    cmd.args(args);
    if let Some(id) = caller {
        cmd.env("ACA_SESSION_ID", id);
    }
    cmd.output().unwrap()
}

fn ok_as(sb: &Sandbox, caller: Option<&str>, args: &[&str]) -> String {
    let out = call_as(sb, caller, args);
    assert!(
        out.status.success(),
        "caller={caller:?} args={args:?} failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn json_as(sb: &Sandbox, caller: Option<&str>, args: &[&str]) -> Value {
    let raw = ok_as(sb, caller, args);
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid json for {args:?}: {e}\n{raw}"))
}

fn list_dir_names(dir: &Path) -> Vec<String> {
    if !dir.exists() {
        return Vec::new();
    }
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Verifies selected turns, rehomed & same-name copies, restricted dirs & symlink escapes,
/// local and cage sandboxes, disabled external diff/textconv, 0600 atomic write, ordering,
/// UTF-8 budget truncation, 30-day cleanup of own expired files only, and bilingual help.
pub(super) fn run_target_copy() {
    let sb = Sandbox::new("x1-copy").expect("tmux required");

    // Synthetic git repositories.
    let repo_a = init_repo(&sb.home.join("repo-a"), "app.txt", "base\n", "base\nchanged-in-repo-a\n");
    let repo_b = init_repo(&sb.home.join("repo-b"), "lib.txt", "init\n", "init\nchanged-in-repo-b\n");
    let cage_repo = init_repo(&sb.home.join("cage-repo"), "c.txt", "cage-base\n", "cage-base\ncage-mod\n");
    let secret_dir = init_repo(&sb.home.join("secret-dir"), "secret.txt", "s0\n", "s0\nTOP_SECRET_REPO_CONTENT\n");

    // Configure malicious external diff driver and textconv on repo_a (must NEVER execute).
    let ext_canary = sb.home.join("ext-diff-ran");
    let textconv_canary = sb.home.join("textconv-ran");
    let ext_script = sb.home.join("ext-diff.sh");
    let textconv_script = sb.home.join("textconv.sh");
    write(&ext_script, &format!("#!/bin/sh\ntouch '{}'\n", ext_canary.display()));
    write(&textconv_script, &format!("#!/bin/sh\ntouch '{}'\ncat \"$1\"\n", textconv_canary.display()));
    std::fs::set_permissions(&ext_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&textconv_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    write(&repo_a.join(".gitattributes"), "*.txt diff=bad\n");
    write(&repo_a.join("tracked.md"), "tracked-v0\n");
    git(&repo_a, &["add", ".gitattributes", "tracked.md"]);
    git(&repo_a, &["commit", "-q", "-m", "attrs"]);
    write(&repo_a.join("app.txt"), "base\nchanged-in-repo-a\n");
    write(&repo_a.join("tracked.md"), "tracked-v0\nstaged-tracked-change\n");
    git(&repo_a, &["add", "tracked.md"]);
    // Ordinary regular untracked files must NEVER be collected into preview or written bundles.
    write(&repo_a.join(".env"), "UNTRACKED_DOTENV_SECRET=super-secret-token\n");
    write(&repo_a.join("scratch-copy"), "UNTRACKED_SCRATCH_COPY_BODY\n");
    git(&repo_a, &["config", "diff.external", ext_script.to_str().unwrap()]);
    git(&repo_a, &["config", "diff.bad.command", ext_script.to_str().unwrap()]);
    git(&repo_a, &["config", "diff.bad.textconv", textconv_script.to_str().unwrap()]);

    // Configure hostile diff.external on cage_repo as well (must route via sandbox::git, never host git).
    let cage_canary = sb.home.join("cage-ext-ran");
    let cage_script = sb.home.join("cage-ext.sh");
    write(&cage_script, &format!("#!/bin/sh\ntouch '{}'\n", cage_canary.display()));
    std::fs::set_permissions(&cage_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&cage_repo, &["config", "diff.external", cage_script.to_str().unwrap()]);
    git(&cage_repo, &["config", "core.fsmonitor", cage_script.to_str().unwrap()]);

    // Synthetic account and sandbox directories.
    let acct_old = sb.home.join("acct-old");
    let acct_new = sb.home.join("acct-new");
    let local_box_ws = sb.home.join("local-box-ws");
    let cage_ws = sb.home.join("cage-ws");
    for d in [&acct_old, &acct_new, &local_box_ws, &cage_ws] {
        std::fs::create_dir_all(d).unwrap();
    }
    let acct_old = acct_old.canonicalize().unwrap();
    let acct_new = acct_new.canonicalize().unwrap();
    let local_box_ws = local_box_ws.canonicalize().unwrap();
    let cage_ws = cage_ws.canonicalize().unwrap();

    add_config(
        &sb,
        &format!(
            "\n[sandbox.localbox]\nworkspace = {:?}\ndirs = [{:?}]\n\
             [sandbox.cagebox]\nssh = \"x1-fake-cage\"\ndirs = [{:?}]\nworkspace = {:?}\n\
             [accounts.claude]\nold = {:?}\nnew = {:?}\nloc = {{ sandbox = \"localbox\" }}\ncaged = {{ sandbox = \"cagebox\" }}\n",
            local_box_ws, repo_b, cage_repo, cage_ws, acct_old, acct_new
        ),
    );

    sb.aca(&["group", "create", "pub"]);
    sb.aca(&["group", "create", "secret", secret_dir.to_str().unwrap()]);
    sb.aca(&["group", "visibility", "secret", "private"]);

    let target = sb.aca(&["new", "fake:new", repo_a.to_str().unwrap(), "-g", "pub", "-t", "x1-target", "--hold"]);

    // 1. Rehomed source: started on `old`, switched to `new` via real `aca restart --as new`.
    let src_rehomed = sb.aca(&["new", "fake:old", repo_a.to_str().unwrap(), "-g", "pub", "-t", "src-rehomed"]);
    let pane_rehomed = sb.pane(&src_rehomed);
    assert!(sb.wait_screen(&pane_rehomed, "fake agent up").contains("fake agent up"));
    let conv_old = "conv-rehome-1";
    let key_a = claude_project_key(&repo_a);
    let old_log = acct_old.join("projects").join(&key_a).join(format!("{conv_old}.jsonl"));
    let turn2_body = format!("TURN_2_BETA_中文段落_{}", "汉字内容".repeat(40));
    write(
        &old_log,
        &claude_turns_jsonl(
            &repo_a,
            conv_old,
            &[
                ("TURN_1_ALPHA", "REPLY_1_ALPHA"),
                (turn2_body.as_str(), "REPLY_2_BETA_中文回复"),
                ("TURN_3_GAMMA", "REPLY_3_GAMMA"),
            ],
        ),
    );
    sb.hook(
        &src_rehomed,
        &pane_rehomed,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": conv_old,
            "transcript_path": old_log.to_string_lossy()
        })
        .to_string(),
    );
    sb.aca(&["restart", &src_rehomed, "--as", "new"]);
    // Mutate the old account's retained copy to prove X1 reads ONLY the current account's copy.
    write(&old_log, &claude_turns_jsonl(&repo_a, conv_old, &[("STALE_OLD_ACCOUNT_MARKER", "OLD_REPLY")]));
    // Plant a same-name copy in an unrelated project folder under `acct_new`.
    let unrelated_dir = sb.home.join("unrelated-proj");
    std::fs::create_dir_all(&unrelated_dir).unwrap();
    write(
        &acct_new.join("projects/-unrelated-proj").join(format!("{conv_old}.jsonl")),
        &claude_turns_jsonl(&unrelated_dir, conv_old, &[("WRONG_SAME_NAME_COPY", "WRONG_REPLY")]),
    );

    // 2. Same-name copy disambiguation without runtime transcript_path, plus ambiguous rejection.
    let src_same = sb.aca(&["new", "fake:new", repo_b.to_str().unwrap(), "-g", "pub", "-t", "src-same", "--hold"]);
    let conv_same = sb.json(&["show", &src_same, "--json"])["conv"].as_str().unwrap().to_string();
    let key_b = claude_project_key(&repo_b);
    write(
        &acct_new.join("projects").join(&key_b).join(format!("{conv_same}.jsonl")),
        &claude_turns_jsonl(&repo_b, &conv_same, &[("RIGHT_SAME_NAME_TURN_1", "RIGHT_SAME_NAME_REPLY_1")]),
    );
    write(
        &acct_new.join("projects/-other-duplicate").join(format!("{conv_same}.jsonl")),
        &claude_turns_jsonl(&unrelated_dir, &conv_same, &[("WRONG_DUPLICATE_TURN_1", "WRONG_DUPLICATE_REPLY_1")]),
    );

    let src_ambig = sb.aca(&["new", "fake:new", repo_b.to_str().unwrap(), "-g", "pub", "-t", "src-ambig", "--hold"]);
    let conv_ambig = sb.json(&["show", &src_ambig, "--json"])["conv"].as_str().unwrap().to_string();
    write(
        &acct_new.join("projects/-unknown-one").join(format!("{conv_ambig}.jsonl")),
        &claude_turns_jsonl(&unrelated_dir, &conv_ambig, &[("AMBIG_1", "R1")]),
    );
    write(
        &acct_new.join("projects/-unknown-two").join(format!("{conv_ambig}.jsonl")),
        &claude_turns_jsonl(&unrelated_dir, &conv_ambig, &[("AMBIG_2", "R2")]),
    );
    assert!(
        !call_as(&sb, None, &["context", "--to", &target, "--turns", &format!("{src_ambig}:1..1")]).status.success(),
        "ambiguous same-name records with unknown attribution must be rejected"
    );

    // 3. Local (non-cage) sandbox source: config home is `<local_box_ws>/claude`.
    let src_local_box = sb.aca(&["new", "fake:loc", repo_b.to_str().unwrap(), "-g", "pub", "-t", "src-localbox", "--hold"]);
    let conv_loc = sb.json(&["show", &src_local_box, "--json"])["conv"].as_str().unwrap().to_string();
    write(
        &local_box_ws.join("claude/projects").join(&key_b).join(format!("{conv_loc}.jsonl")),
        &claude_turns_jsonl(
            &repo_b,
            &conv_loc,
            &[("LOCALBOX_TURN_1", "LOCALBOX_REPLY_1"), ("LOCALBOX_TURN_2", "LOCALBOX_REPLY_2")],
        ),
    );

    // 4. Cage sandbox rejection (as source and as target) + sandbox::git routing for cage-mounted dir.
    let src_caged = sb.aca(&["new", "fake:caged", cage_repo.to_str().unwrap(), "-g", "pub", "-t", "src-caged", "--hold"]);
    let conv_caged = sb.json(&["show", &src_caged, "--json"])["conv"].as_str().unwrap().to_string();
    write(
        &cage_ws.join("claude/projects").join(claude_project_key(&cage_repo)).join(format!("{conv_caged}.jsonl")),
        &claude_turns_jsonl(&cage_repo, &conv_caged, &[("CAGED_TURN_1", "CAGED_REPLY_1")]),
    );
    assert!(
        !call_as(&sb, None, &["context", "--to", &target, "--turns", &format!("{src_caged}:1..1")]).status.success(),
        "cage sandbox source turns must be rejected"
    );
    assert!(
        !call_as(&sb, None, &["context", "--to", &target, "--diff", &src_caged]).status.success(),
        "cage sandbox source diff must be rejected"
    );
    assert!(
        !call_as(&sb, None, &["context", "--to", &src_caged, "--turns", &format!("{src_same}:1..1")]).status.success(),
        "cage sandbox target must be rejected"
    );

    // A normal host session working in a directory mounted into a cage must route git through sandbox::git (ssh).
    let src_in_cage_dir = sb.aca(&["new", "fake:new", cage_repo.to_str().unwrap(), "-g", "pub", "-t", "host-in-cage-dir", "--hold"]);
    let fake_ssh_bin = sb.home.join("fake-ssh-bin");
    let ssh_log = sb.home.join("ssh-invoked.txt");
    write(&fake_ssh_bin.join("ssh"), &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 255\n", ssh_log.display()));
    std::fs::set_permissions(fake_ssh_bin.join("ssh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let cage_diff_out = sb
        .cmd()
        .env("PATH", format!("{}:{}", fake_ssh_bin.display(), sb.path()))
        .args(["context", "--to", &target, "--diff", &src_in_cage_dir])
        .output()
        .unwrap();
    assert!(!cage_diff_out.status.success(), "cage-mounted dir diff must fail when cage ssh is unreachable");
    let ssh_args = std::fs::read_to_string(&ssh_log).expect("sandbox::git should have invoked ssh for cage-mounted repo");
    assert!(ssh_args.contains("x1-fake-cage") && ssh_args.contains("git"), "unexpected ssh args: {ssh_args}");
    assert!(!cage_canary.exists(), "host git must never run diff.external/fsmonitor in a cage-mounted directory");

    // 5. Symlink escape on transcript, untracked symlink in repo_a, restricted private-group directory via symlink, excluded ~/.ssh dir, and arbitrary paths.
    let outside_secret = sb.home.join("outside-secret.jsonl");
    write(&outside_secret, &claude_turns_jsonl(&repo_a, "escaped", &[("SYMLINK_ESCAPE_SECRET", "NO")]));
    std::os::unix::fs::symlink(&outside_secret, repo_a.join("leak-link.txt")).unwrap();
    let src_sym = sb.aca(&["new", "fake:new", repo_a.to_str().unwrap(), "-g", "pub", "-t", "src-sym", "--hold"]);
    let conv_sym = sb.json(&["show", &src_sym, "--json"])["conv"].as_str().unwrap().to_string();
    let sym_log = acct_new.join("projects").join(&key_a).join(format!("{conv_sym}.jsonl"));
    std::fs::create_dir_all(sym_log.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&outside_secret, &sym_log).unwrap();
    let sym_res = call_as(&sb, None, &["context", "--to", &target, "--turns", &format!("{src_sym}:1..1")]);
    assert!(!sym_res.status.success(), "symlink escaping account transcript root must be rejected");
    let sym_text = format!("{}{}", String::from_utf8_lossy(&sym_res.stdout), String::from_utf8_lossy(&sym_res.stderr));
    assert!(!sym_text.contains("SYMLINK_ESCAPE_SECRET"), "symlink escape leaked content: {sym_text}");

    // Symlink in `pub` pointing to private group `secret`'s restricted directory.
    let link_to_secret = sb.home.join("link-to-secret");
    std::os::unix::fs::symlink(&secret_dir, &link_to_secret).unwrap();
    let src_restricted = sb.aca(&["new", "fake:new", link_to_secret.to_str().unwrap(), "-g", "pub", "-t", "src-restricted", "--hold"]);
    let rest_res = call_as(&sb, None, &["context", "--to", &target, "--diff", &src_restricted]);
    assert!(!rest_res.status.success(), "symlink into private group's restricted dir must be rejected for pub target");
    let rest_text = format!("{}{}", String::from_utf8_lossy(&rest_res.stdout), String::from_utf8_lossy(&rest_res.stderr));
    assert!(!rest_text.contains("TOP_SECRET_REPO_CONTENT"), "restricted dir leaked content: {rest_text}");

    // Excluded sensitive directory (`$HOME/.ssh` inside synthetic Sandbox user-home).
    let fake_ssh_dir = init_repo(&sb.home.join("user-home/.ssh"), "id_fake", "k1\n", "k1\nPRIVATE_KEY_LINE\n");
    let src_ssh_dir = sb.aca(&["new", "fake:new", fake_ssh_dir.to_str().unwrap(), "-g", "pub", "-t", "src-ssh", "--hold"]);
    let ssh_dir_res = call_as(&sb, None, &["context", "--to", &target, "--diff", &src_ssh_dir]);
    assert!(!ssh_dir_res.status.success(), "excluded ~/.ssh directory must be rejected");
    assert!(!String::from_utf8_lossy(&ssh_dir_res.stdout).contains("PRIVATE_KEY_LINE"));

    // Arbitrary file/path selectors must be rejected.
    assert!(!call_as(&sb, None, &["context", "--to", &target, "--turns", "/etc/passwd:1..1"]).status.success());
    assert!(!call_as(&sb, None, &["context", "--to", &target, "--diff", repo_a.to_str().unwrap()]).status.success());

    // 6. Preview first (default: writes nothing) with exact interleaved order across sources.
    let ctx_dir = sb.home.join("state/context");
    let preview = json_as(
        &sb,
        None,
        &[
            "context",
            "--to",
            &target,
            "--turns",
            &format!("{src_rehomed}:2..2"),
            "--diff",
            &src_rehomed,
            "--turns",
            &format!("{src_same}:1..1"),
            "--turns",
            &format!("{src_local_box}:1..1"),
            "--diff",
            &src_local_box,
            "--budget",
            "8192",
            "--json",
        ],
    );
    assert_eq!(preview["mode"], "preview");
    assert_eq!(preview["written"], false);
    assert!(preview["path"].is_null());
    assert!(!preview["token"].as_str().unwrap_or("").is_empty());
    assert!(list_dir_names(&ctx_dir).is_empty(), "preview must not create any file");
    assert!(!ext_canary.exists(), "git external diff driver must be disabled");
    assert!(!textconv_canary.exists(), "git textconv must be disabled");

    let items = preview["items"].as_array().unwrap();
    assert_eq!(items.len(), 5, "{preview}");
    assert_eq!((items[0]["order"].as_u64(), items[0]["kind"].as_str(), items[0]["source_id"].as_str()), (Some(1), Some("turns"), Some(src_rehomed.as_str())));
    assert_eq!((items[0]["turns"]["start"].as_u64(), items[0]["turns"]["end"].as_u64(), items[0]["turns"]["total"].as_u64()), (Some(2), Some(2), Some(3)));
    assert_eq!((items[1]["order"].as_u64(), items[1]["kind"].as_str(), items[1]["source_id"].as_str()), (Some(2), Some("diff"), Some(src_rehomed.as_str())));
    assert_eq!((items[2]["order"].as_u64(), items[2]["kind"].as_str(), items[2]["source_id"].as_str()), (Some(3), Some("turns"), Some(src_same.as_str())));
    assert_eq!((items[3]["order"].as_u64(), items[3]["kind"].as_str(), items[3]["source_id"].as_str()), (Some(4), Some("turns"), Some(src_local_box.as_str())));
    assert_eq!((items[4]["order"].as_u64(), items[4]["kind"].as_str(), items[4]["source_id"].as_str()), (Some(5), Some("diff"), Some(src_local_box.as_str())));

    let content = preview["content"].as_str().unwrap();
    assert_eq!(preview["bytes"].as_u64().unwrap() as usize, content.len());
    assert!(content.len() <= 8192);
    // Exact turn 2 only; tracked unstaged & staged diff included; no turn 1/3, stale/wrong copies, or untracked files.
    assert!(content.contains("TURN_2_BETA_中文段落") && content.contains("REPLY_2_BETA_中文回复"), "{content}");
    assert!(content.contains("tracked.md") && content.contains("staged-tracked-change"), "staged tracked diff missing:\n{content}");
    let forbidden_untracked = [
        ".env",
        "UNTRACKED_DOTENV_SECRET",
        "super-secret-token",
        "scratch-copy",
        "UNTRACKED_SCRATCH_COPY_BODY",
    ];
    for forbidden in [
        "TURN_1_ALPHA",
        "TURN_3_GAMMA",
        "STALE_OLD_ACCOUNT_MARKER",
        "WRONG_SAME_NAME_COPY",
        "WRONG_DUPLICATE_TURN_1",
        "LOCALBOX_TURN_2",
        "SYMLINK_ESCAPE_SECRET",
    ]
    .into_iter()
    .chain(forbidden_untracked)
    {
        assert!(!content.contains(forbidden), "content unexpectedly included {forbidden}:\n{content}");
    }
    // Verify exact order of sections in rendered content.
    let p0 = content.find("TURN_2_BETA_中文段落").unwrap();
    let p1 = content.find("changed-in-repo-a").unwrap();
    let p2 = content.find("RIGHT_SAME_NAME_TURN_1").unwrap();
    let p3 = content.find("LOCALBOX_TURN_1").unwrap();
    let p4 = content.find("changed-in-repo-b").unwrap();
    assert!(p0 < p1 && p1 < p2 && p2 < p3 && p3 < p4, "sections out of requested order:\n{content}");

    // 7. Strict total byte budget and UTF-8 safe truncation marker.
    let tight = json_as(
        &sb,
        None,
        &["context", "--to", &target, "--turns", &format!("{src_rehomed}:2..2"), "--budget", "280", "--json"],
    );
    let tight_content = tight["content"].as_str().unwrap();
    assert_eq!(tight["truncated"], true, "{tight}");
    assert!(tight_content.len() <= 280, "budget exceeded: {} bytes\n{tight_content}", tight_content.len());
    assert_eq!(tight["bytes"].as_u64().unwrap() as usize, tight_content.len());
    assert!(tight_content.contains("截断") || tight_content.contains("truncated"), "missing truncation marker:\n{tight_content}");

    // 8. Seed expired own bundle (>30d) + unrelated old file (>30d), then commit with `--write`.
    std::fs::create_dir_all(&ctx_dir).unwrap();
    let expired_own = ctx_dir.join("aca-ctx-1000000000-0123456789abcdef.md");
    let unrelated_old = ctx_dir.join("unrelated-keep.md");
    write(&expired_own, "old bundle");
    write(&unrelated_old, "keep me");
    let old_time = SystemTime::now() - Duration::from_secs(35 * 86_400);
    std::fs::OpenOptions::new().write(true).open(&expired_own).unwrap().set_modified(old_time).unwrap();
    std::fs::OpenOptions::new().write(true).open(&unrelated_old).unwrap().set_modified(old_time).unwrap();

    let written = json_as(
        &sb,
        None,
        &[
            "context",
            "--to",
            &target,
            "--turns",
            &format!("{src_rehomed}:2..2"),
            "--diff",
            &src_rehomed,
            "--turns",
            &format!("{src_same}:1..1"),
            "--turns",
            &format!("{src_local_box}:1..1"),
            "--diff",
            &src_local_box,
            "--budget",
            "8192",
            "--write",
            "--json",
        ],
    );
    assert_eq!(written["mode"], "write");
    assert_eq!(written["written"], true);
    let bundle_path = PathBuf::from(written["path"].as_str().unwrap());
    assert_eq!(bundle_path.parent().unwrap().canonicalize().unwrap(), ctx_dir.canonicalize().unwrap());
    let file_name = bundle_path.file_name().unwrap().to_str().unwrap();
    assert!(file_name.starts_with("aca-ctx-") && file_name.ends_with(".md"), "{file_name}");
    let mode = std::fs::metadata(&bundle_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "bundle file must be 0600, got {mode:o}");
    let on_disk = std::fs::read_to_string(&bundle_path).unwrap();
    assert_eq!(on_disk, written["content"].as_str().unwrap());
    assert!(on_disk.contains("tracked.md") && on_disk.contains("staged-tracked-change"), "written file missing staged tracked diff:\n{on_disk}");
    for forbidden in forbidden_untracked {
        assert!(!on_disk.contains(forbidden), "written target file unexpectedly included untracked {forbidden}:\n{on_disk}");
    }
    assert!(written["handoff_note"].as_str().unwrap().contains(bundle_path.to_str().unwrap()));
    assert!(!expired_own.exists(), "expired own bundle (>30d) must be pruned");
    assert!(unrelated_old.exists(), "unrelated old file in state/context must NOT be deleted");
    assert!(
        list_dir_names(&ctx_dir).iter().all(|n| !n.ends_with(".tmp")),
        "no temp files may remain after write: {:?}",
        list_dir_names(&ctx_dir)
    );

    // 9. Bilingual help works in both zh and en and states tracked-only diff scope.
    let help_zh = sb.aca(&["help", "context"]);
    assert!(
        help_zh.contains("--to")
            && help_zh.contains("--turns")
            && help_zh.contains("--diff")
            && help_zh.contains("--write")
            && help_zh.contains("已跟踪")
            && help_zh.contains("未跟踪"),
        "{help_zh}"
    );
    let help_en_out = sb.cmd().env("ACA_LANG", "en").args(["help", "context"]).output().unwrap();
    assert!(help_en_out.status.success());
    let help_en = String::from_utf8_lossy(&help_en_out.stdout);
    assert!(
        help_en.contains("--to")
            && help_en.contains("--turns")
            && help_en.contains("--diff")
            && help_en.contains("--write")
            && help_en.contains("tracked")
            && help_en.contains("untracked"),
        "{help_en}"
    );
}

/// Verifies post-preview revocation, outsider non-visibility with zero leaks,
/// write failure leaving zero temporary/bundle files, and zero message/pane delivery.
pub(super) fn run_failed_write() {
    let sb = Sandbox::new("x1-fail").expect("tmux required");

    let shared_repo = init_repo(&sb.home.join("shared-repo"), "s.txt", "a\n", "a\nshared-change\n");
    let secret_repo = init_repo(&sb.home.join("secret-repo"), "sec.txt", "x\n", "x\nSECRET_DIFF_LINE\n");
    let acct = sb.home.join("acct");
    std::fs::create_dir_all(&acct).unwrap();
    let acct = acct.canonicalize().unwrap();
    add_config(&sb, &format!("\n[accounts.claude]\na = {:?}\n", acct));

    sb.aca(&["group", "create", "pub"]);
    sb.aca(&["group", "create", "team"]);
    sb.aca(&["group", "create", "secret", secret_repo.to_str().unwrap()]);
    sb.aca(&["group", "visibility", "secret", "private"]);

    let pub_caller = sb.aca(&["new", "fake:a", shared_repo.to_str().unwrap(), "-g", "pub", "-t", "PubCaller", "--hold"]);
    let pub_target = sb.aca(&["new", "fake:a", shared_repo.to_str().unwrap(), "-g", "pub", "-t", "PubTarget", "--hold"]);
    let team_src = sb.aca(&["new", "fake:a", shared_repo.to_str().unwrap(), "-g", "team", "-t", "TeamSecretName", "--hold"]);
    let sec_src = sb.aca(&["new", "fake:a", secret_repo.to_str().unwrap(), "-g", "secret", "-t", "HiddenSecretTitle", "--hold"]);
    let sec_target = sb.aca(&["new", "fake:a", secret_repo.to_str().unwrap(), "-g", "secret", "-t", "HiddenTargetTitle", "--hold"]);

    let conv_team = sb.json(&["show", &team_src, "--json"])["conv"].as_str().unwrap().to_string();
    let conv_sec = sb.json(&["show", &sec_src, "--json"])["conv"].as_str().unwrap().to_string();
    let key_shared = claude_project_key(&shared_repo);
    let key_secret = claude_project_key(&secret_repo);
    write(
        &acct.join("projects").join(&key_shared).join(format!("{conv_team}.jsonl")),
        &claude_turns_jsonl(&shared_repo, &conv_team, &[("TEAM_BODY_ONE", "TEAM_REPLY_ONE"), ("TEAM_BODY_TWO", "TEAM_REPLY_TWO")]),
    );
    write(
        &acct.join("projects").join(&key_secret).join(format!("{conv_sec}.jsonl")),
        &claude_turns_jsonl(&secret_repo, &conv_sec, &[("HIDDEN_SECRET_BODY", "HIDDEN_SECRET_REPLY")]),
    );

    let ctx_dir = sb.home.join("state/context");
    let assert_no_secret_leak = |label: &str, out: &Output| {
        let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        for needle in ["HiddenSecretTitle", "HiddenTargetTitle", "HIDDEN_SECRET_BODY", "SECRET_DIFF_LINE", "secret-repo"] {
            assert!(!combined.contains(needle), "{label} leaked {needle:?}:\n{combined}");
        }
    };

    // 1. Outsider (`pub_caller`) cannot see private source or private target, with zero leaks and missing-like failure.
    let miss_src = call_as(&sb, Some(&pub_caller), &["context", "--to", &pub_target, "--turns", "zzzzzzzz:1..1", "--write"]);
    assert!(!miss_src.status.success());
    let hidden_src = call_as(&sb, Some(&pub_caller), &["context", "--to", &pub_target, "--turns", &format!("{sec_src}:1..1"), "--write"]);
    assert!(!hidden_src.status.success(), "outsider must not read private source");
    assert_no_secret_leak("outsider hidden src", &hidden_src);
    assert_eq!(
        String::from_utf8_lossy(&hidden_src.stderr).replace(&sec_src, "<id>"),
        String::from_utf8_lossy(&miss_src.stderr).replace("zzzzzzzz", "<id>"),
        "hidden source error must match missing source error"
    );

    let hidden_tgt = call_as(&sb, Some(&pub_caller), &["context", "--to", &sec_target, "--turns", &format!("{team_src}:1..1"), "--write"]);
    assert!(!hidden_tgt.status.success(), "outsider must not target private session");
    assert_no_secret_leak("outsider hidden target", &hidden_tgt);

    // Owner sees both, but target (`pub_target` in `pub`) cannot read `sec_src` (in private `secret`): MUST reject.
    let owner_cross = call_as(&sb, None, &["context", "--to", &pub_target, "--turns", &format!("{sec_src}:1..1"), "--write"]);
    assert!(!owner_cross.status.success(), "owner must not hand off private source to pub target");
    assert_no_secret_leak("owner cross-boundary", &owner_cross);
    assert!(list_dir_names(&ctx_dir).is_empty());

    // 2. Post-preview revocation: preview succeeds while `team` is share, then `team` becomes private before `--write`.
    let pv = json_as(
        &sb,
        Some(&pub_caller),
        &["context", "--to", &pub_target, "--turns", &format!("{team_src}:1..1"), "--budget", "4096", "--json"],
    );
    assert_eq!(pv["written"], false);
    assert!(pv["content"].as_str().unwrap().contains("TEAM_BODY_ONE"));
    let pv_token = pv["token"].as_str().unwrap().to_string();
    assert!(list_dir_names(&ctx_dir).is_empty());

    // Revoke access by making `team` private.
    sb.aca(&["group", "visibility", "team", "private"]);

    let team_turn = format!("{team_src}:1..1");
    let no_extra: &[&str] = &[];
    let with_token: &[&str] = &["--token", pv_token.as_str()];
    for extra in [no_extra, with_token] {
        let mut args = vec!["context", "--to", pub_target.as_str(), "--turns", team_turn.as_str(), "--budget", "4096", "--write"];
        args.extend_from_slice(extra);
        let denied = call_as(&sb, Some(&pub_caller), &args);
        assert!(!denied.status.success(), "post-preview write must fail after revocation ({extra:?})");
        let combined = format!("{}{}", String::from_utf8_lossy(&denied.stdout), String::from_utf8_lossy(&denied.stderr));
        assert!(
            !combined.contains("TeamSecretName") && !combined.contains("TEAM_BODY_ONE"),
            "revoked write leaked hidden source info:\n{combined}"
        );
    }
    // Even owner cannot write `team_src` -> `pub_target` now because `pub_target` can no longer read `team_src`.
    let owner_after_revoke = call_as(
        &sb,
        None,
        &["context", "--to", &pub_target, "--turns", &format!("{team_src}:1..1"), "--budget", "4096", "--write"],
    );
    assert!(!owner_after_revoke.status.success(), "owner write must fail once target lost read permission");
    assert!(list_dir_names(&ctx_dir).is_empty());

    // Post-preview identity/group drift check with `--token`: re-share `team`, preview, move `team_src` to `pub`, then `--write --token` fails.
    sb.aca(&["group", "visibility", "team", "share"]);
    let pv2 = json_as(
        &sb,
        None,
        &["context", "--to", &pub_target, "--turns", &format!("{team_src}:1..1"), "--budget", "4096", "--json"],
    );
    let pv2_token = pv2["token"].as_str().unwrap().to_string();
    sb.aca(&["move", &team_src, "pub"]);
    let drifted = call_as(
        &sb,
        None,
        &["context", "--to", &pub_target, "--turns", &format!("{team_src}:1..1"), "--budget", "4096", "--write", "--token", &pv2_token],
    );
    assert!(!drifted.status.success(), "write with stale preview token after source group change must fail");
    assert!(list_dir_names(&ctx_dir).is_empty());

    // 3. Write failures leave zero temp files and zero bundle files.
    // 3a: Read-only state/context directory.
    std::fs::create_dir_all(&ctx_dir).unwrap();
    std::fs::set_permissions(&ctx_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let ro_fail = call_as(
        &sb,
        Some(&pub_caller),
        &["context", "--to", &pub_target, "--turns", &format!("{team_src}:1..1"), "--write"],
    );
    std::fs::set_permissions(&ctx_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!ro_fail.status.success(), "write into read-only context dir must fail");
    assert!(list_dir_names(&ctx_dir).is_empty(), "read-only write failure left residual files: {:?}", list_dir_names(&ctx_dir));
    std::fs::remove_dir(&ctx_dir).unwrap();

    // 3b: Blocker regular file at state/context.
    write(&ctx_dir, "blocker");
    let blocker_fail = call_as(
        &sb,
        Some(&pub_caller),
        &["context", "--to", &pub_target, "--turns", &format!("{team_src}:1..1"), "--write"],
    );
    assert!(!blocker_fail.status.success(), "write when state/context is a regular file must fail");
    assert_eq!(std::fs::read_to_string(&ctx_dir).unwrap(), "blocker");
    std::fs::remove_file(&ctx_dir).unwrap();

    // 3c: Symlinked state/context directory pointing outside.
    let outside_dir = sb.home.join("outside-ctx");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::os::unix::fs::symlink(&outside_dir, &ctx_dir).unwrap();
    let sym_dir_fail = call_as(
        &sb,
        Some(&pub_caller),
        &["context", "--to", &pub_target, "--turns", &format!("{team_src}:1..1"), "--write"],
    );
    assert!(!sym_dir_fail.status.success(), "write through symlinked state/context dir must fail");
    assert!(list_dir_names(&outside_dir).is_empty(), "symlinked state/context dir must receive zero files");
    std::fs::remove_file(&ctx_dir).unwrap();

    // 3d: Symlinked parent `state` directory pointing outside.
    let state_dir = sb.home.join("state");
    let state_real = sb.home.join("state-real");
    std::fs::rename(&state_dir, &state_real).unwrap();
    std::os::unix::fs::symlink(&outside_dir, &state_dir).unwrap();
    let sym_state_fail = call_as(
        &sb,
        Some(&pub_caller),
        &["context", "--to", &pub_target, "--turns", &format!("{team_src}:1..1"), "--write"],
    );
    std::fs::remove_file(&state_dir).unwrap();
    std::fs::rename(&state_real, &state_dir).unwrap();
    assert!(!sym_state_fail.status.success(), "write through symlinked state dir must fail");
    assert!(list_dir_names(&outside_dir).is_empty(), "symlinked state dir must receive zero files");

    // 4. Zero delivery across every session (empty inboxes, no live tmux sessions).
    for id in [pub_caller.as_str(), pub_target.as_str(), team_src.as_str(), sec_src.as_str(), sec_target.as_str()] {
        assert_eq!(sb.json(&["inbox", id, "--json"]), json!([]), "session {id} unexpectedly received inbox delivery");
    }
    let live_tmux = sb.tmux(&["list-sessions", "-F", "#{@aca_id}"]);
    assert!(live_tmux.is_empty(), "failed writes must not start or deliver to any tmux session: {live_tmux}");
}
