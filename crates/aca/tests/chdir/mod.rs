//! End-to-end tests for session working-directory migration (`aca chdir` and `aca restart --dir`).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use aca_core::agent::claude_project_key;
use serde_json::{Value, json};

use super::{Sandbox, add_config, write};

fn mk_dir(sb: &Sandbox, name: &str) -> PathBuf {
    let p = sb.home.join(name);
    fs::create_dir_all(&p).unwrap();
    p.canonicalize().unwrap()
}

fn claude_home(sb: &Sandbox) -> PathBuf {
    sb.home.join("user-home/.claude")
}

fn write_claude_log(sb: &Sandbox, dir: &Path, conv: &str, prompt: &str, reply: &str) -> PathBuf {
    let p = claude_home(sb)
        .join("projects")
        .join(claude_project_key(&dir.to_string_lossy()))
        .join(format!("{conv}.jsonl"));
    let body = [
        json!({"type":"user","sessionId":conv,"cwd":dir,"isSidechain":false,"message":{"role":"user","content":prompt}}).to_string(),
        json!({"type":"assistant","sessionId":conv,"cwd":dir,"isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":reply}]}}).to_string(),
    ]
    .join("\n");
    write(&p, &format!("{body}\n"));
    p
}

/// Installs a fake Claude tool that writes its actual `pwd`, `pid`, and `argv` on each start.
fn install_probe_agent(sb: &Sandbox, name: &str, extra_body: &str) -> (PathBuf, PathBuf, PathBuf) {
    let cwd_file = sb.home.join(format!("{name}.cwd"));
    let argv_file = sb.home.join(format!("{name}.argv"));
    let pid_file = sb.home.join(format!("{name}.pid"));
    let script = sb.home.join(format!("{name}.sh"));
    write(
        &script,
        &format!(
            "#!/bin/sh\n\
             pwd > '{cwd}'\n\
             printf '%s\\n' \"$@\" > '{argv}'\n\
             echo $$ > '{pid}'\n\
             {extra_body}\n\
             echo probe-agent-ready\n\
             exec sleep 600\n",
            cwd = cwd_file.display(),
            argv = argv_file.display(),
            pid = pid_file.display(),
        ),
    );
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    add_config(sb, &format!("[tools.{name}]\nkind = \"claude\"\ncmd = [\"{}\"]\n", script.display()));
    (cwd_file, argv_file, pid_file)
}

fn pane_pid(sb: &Sandbox, pane: &str) -> String {
    sb.tmux(&["list-panes", "-a", "-F", "#{pane_id} #{pane_pid}"])
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{pane} ")).map(str::to_owned))
        .unwrap_or_default()
}

#[test]
fn chdir_e2e_gate_failure_keeps_pid_and_state_unchanged() {
    let Some(sb) = Sandbox::new("chdir-gate-pid") else { return };
    let old = mk_dir(&sb, "old");
    let (_, _, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", old.to_str().unwrap(), "-t", "stay"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let pid_before = pane_pid(&sb, &pane);
    let missing = sb.home.join("does-not-exist");

    let out = sb.run(&["chdir", &id, missing.to_str().unwrap()]);
    assert!(!out.status.success());
    assert_eq!(pane_pid(&sb, &pane), pid_before);
    let show = sb.json(&["show", &id, "--json"]);
    assert_eq!(show["dir"].as_str(), Some(old.to_str().unwrap()));
}

#[test]
fn chdir_e2e_running_session_moves_cwd_copies_and_resumes_in_new_dir() {
    let Some(sb) = Sandbox::new("chdir-live") else { return };
    let old = mk_dir(&sb, "old-live");
    let new_d = mk_dir(&sb, "new-live");
    let (cwd_file, argv_file, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", old.to_str().unwrap(), "-t", "live"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let conv = "conv-live-1";
    let old_log = write_claude_log(&sb, &old, conv, "hi from old", "hello old");
    sb.hook(&id, &pane, &json!({"hook_event_name":"SessionStart","session_id":conv,"transcript_path":old_log}).to_string());
    sb.hook(&id, &pane, &json!({"hook_event_name":"Stop","session_id":conv,"transcript_path":old_log,"last_assistant_message":"hello old"}).to_string());

    let _ = fs::remove_file(&cwd_file);
    let _ = fs::remove_file(&argv_file);
    let stdout = sb.aca(&["chdir", &id, new_d.to_str().unwrap()]);
    assert!(stdout.contains(&format!("aca chdir {id}")), "{stdout}");
    assert!(sb.until(|| cwd_file.is_file() && argv_file.is_file()));

    assert_eq!(fs::read_to_string(&cwd_file).unwrap().trim(), new_d.to_str().unwrap());
    let argv = fs::read_to_string(&argv_file).unwrap();
    assert!(argv.contains("--resume") && argv.contains(conv), "{argv}");
    let new_log = claude_home(&sb).join("projects").join(claude_project_key(&new_d.to_string_lossy())).join(format!("{conv}.jsonl"));
    assert!(new_log.is_file() && old_log.is_file());
    assert_eq!(sb.run_state(&id).former_dirs, vec![old.to_string_lossy().into_owned()]);
    let out = sb.aca(&["output", &id, "--turns", "1..1"]);
    assert!(out.contains("hi from old"), "{out}");
}

#[test]
fn chdir_e2e_conv_id_changed_during_stop_copies_new_conv() {
    let Some(sb) = Sandbox::new("chdir-swap") else { return };
    let old = mk_dir(&sb, "old-swap");
    let new_d = mk_dir(&sb, "new-swap");
    let old_conv = "conv-before-stop";
    let new_conv = "conv-during-stop";
    let old_log = write_claude_log(&sb, &old, old_conv, "before", "ok");
    let new_src_log = write_claude_log(&sb, &old, new_conv, "during stop", "ok2");
    let swapped = sb.home.join("swapped.marker");
    let cwd_file = sb.home.join("swap.cwd");
    let argv_file = sb.home.join("swap.argv");
    let script = sb.home.join("swap-agent.sh");
    let hook_payload = json!({"hook_event_name":"Stop","session_id":new_conv,"transcript_path":new_src_log}).to_string();
    write(
        &script,
        &format!(
            "#!/bin/sh\n\
             pwd > '{cwd}'\n\
             printf '%s\\n' \"$@\" > '{argv}'\n\
             on_term() {{\n\
               if [ ! -f '{swapped}' ]; then\n\
                 touch '{swapped}'\n\
                 printf '%s' '{payload}' | \"$ACA_BIN\" hook claude\n\
               fi\n\
               exit 0\n\
             }}\n\
             trap on_term TERM HUP\n\
             echo ready\n\
             sleep 600 &\n\
             wait $!\n",
            cwd = cwd_file.display(),
            argv = argv_file.display(),
            swapped = swapped.display(),
            payload = hook_payload.replace('\'', "'\\''"),
        ),
    );
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    add_config(&sb, &format!("[tools.swapper]\nkind = \"claude\"\nprogram_status = false\ncmd = [\"{}\"]\n", script.display()));

    let id = sb.aca(&["new", "swapper", old.to_str().unwrap(), "-t", "swap"]);
    assert!(sb.until(|| cwd_file.is_file()));
    let pane = sb.pane(&id);
    sb.hook(&id, &pane, &json!({"hook_event_name":"Stop","session_id":old_conv,"transcript_path":old_log}).to_string());

    let _ = fs::remove_file(&argv_file);
    sb.aca(&["chdir", &id, new_d.to_str().unwrap()]);
    assert!(sb.until(|| argv_file.is_file()));
    let argv = fs::read_to_string(&argv_file).unwrap();
    assert!(argv.contains("--resume") && argv.contains(new_conv), "{argv}");
    let copied_new = claude_home(&sb).join("projects").join(claude_project_key(&new_d.to_string_lossy())).join(format!("{new_conv}.jsonl"));
    assert!(copied_new.is_file());
}

#[test]
fn chdir_e2e_copy_failure_with_old_dir_present_restarts_in_old_dir() {
    let Some(sb) = Sandbox::new("chdir-rb-keep") else { return };
    let old = mk_dir(&sb, "old-rb");
    let new_d = mk_dir(&sb, "new-rb");
    let (cwd_file, _, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", old.to_str().unwrap(), "-t", "rb-keep"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let conv = "conv-rb-keep";
    let old_log = write_claude_log(&sb, &old, conv, "hello", "world");
    // Place an unreadable file inside the sidecar `<conv>/` directory so pre-halt gate passes and post-halt copy fails.
    let bad_sidecar = old_log.with_extension("").join("locked.txt");
    write(&bad_sidecar, "secret");
    fs::set_permissions(&bad_sidecar, fs::Permissions::from_mode(0o000)).unwrap();
    sb.hook(&id, &pane, &json!({"hook_event_name":"Stop","session_id":conv,"transcript_path":old_log}).to_string());

    let _ = fs::remove_file(&cwd_file);
    let out = sb.run(&["chdir", &id, new_d.to_str().unwrap()]);
    fs::set_permissions(&bad_sidecar, fs::Permissions::from_mode(0o644)).unwrap();

    assert!(!out.status.success());
    assert!(sb.until(|| cwd_file.is_file()));
    assert_eq!(fs::read_to_string(&cwd_file).unwrap().trim(), old.to_str().unwrap());
    let show = sb.json(&["show", &id, "--json"]);
    assert_eq!(show["dir"].as_str(), Some(old.to_str().unwrap()));
    assert!(!pane_pid(&sb, &pane).is_empty());
}

#[test]
fn chdir_e2e_copy_failure_with_old_dir_deleted_stays_stopped() {
    let Some(sb) = Sandbox::new("chdir-rb-gone") else { return };
    let old = mk_dir(&sb, "old-gone-rb");
    let new_d = mk_dir(&sb, "new-gone-rb");
    let (_, _, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", old.to_str().unwrap(), "-t", "rb-gone"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let conv = "conv-rb-gone";
    let old_log = write_claude_log(&sb, &old, conv, "hello", "world");
    let bad_sidecar = old_log.with_extension("").join("locked.txt");
    write(&bad_sidecar, "secret");
    fs::set_permissions(&bad_sidecar, fs::Permissions::from_mode(0o000)).unwrap();
    sb.hook(&id, &pane, &json!({"hook_event_name":"Stop","session_id":conv,"transcript_path":old_log}).to_string());

    fs::remove_dir_all(&old).unwrap();
    let out = sb.run(&["chdir", &id, new_d.to_str().unwrap()]);
    fs::set_permissions(&bad_sidecar, fs::Permissions::from_mode(0o644)).unwrap();

    assert!(!out.status.success());
    let show = sb.json(&["show", &id, "--json"]);
    assert_eq!(show["dir"].as_str(), Some(old.to_str().unwrap()));
    assert_eq!(sb.run_state(&id).status, "ended");
}

#[test]
fn chdir_e2e_no_restart_rejects_running_and_accepts_stopped() {
    let Some(sb) = Sandbox::new("chdir-norestart") else { return };
    let old = mk_dir(&sb, "old-nr");
    let new_d = mk_dir(&sb, "new-nr");
    let (_, _, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", old.to_str().unwrap(), "-t", "nr"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let pid_before = pane_pid(&sb, &pane);

    let out = sb.run(&["chdir", &id, new_d.to_str().unwrap(), "--no-restart"]);
    assert!(!out.status.success());
    assert_eq!(pane_pid(&sb, &pane), pid_before);

    sb.aca(&["stop", &id]);
    let res = sb.json(&["chdir", &id, new_d.to_str().unwrap(), "--no-restart", "--json"]);
    assert_eq!((res["dir"].as_str(), res["restarted"].as_bool()), (Some(new_d.to_str().unwrap()), Some(false)));
}

#[test]
fn chdir_e2e_fresh_no_restart_then_start_opens_new_conversation() {
    let Some(sb) = Sandbox::new("chdir-fresh-start") else { return };
    let old = mk_dir(&sb, "old-fr");
    let new_d = mk_dir(&sb, "new-fr");
    let (cwd_file, argv_file, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", old.to_str().unwrap(), "-t", "fr"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let old_conv = "conv-old-fresh";
    let old_log = write_claude_log(&sb, &old, old_conv, "old q", "old a");
    sb.hook(&id, &pane, &json!({"hook_event_name":"Stop","session_id":old_conv,"transcript_path":old_log}).to_string());
    sb.aca(&["stop", &id]);

    let res = sb.json(&["chdir", &id, new_d.to_str().unwrap(), "--fresh", "--no-restart", "--json"]);
    assert_eq!((res["copied"].as_u64(), res["restarted"].as_bool()), (Some(0), Some(false)));

    let _ = fs::remove_file(&cwd_file);
    let _ = fs::remove_file(&argv_file);
    sb.aca(&["start", &id]);
    assert!(sb.until(|| cwd_file.is_file() && argv_file.is_file()));
    assert_eq!(fs::read_to_string(&cwd_file).unwrap().trim(), new_d.to_str().unwrap());
    let argv = fs::read_to_string(&argv_file).unwrap();
    assert!(argv.contains("--session-id") && !argv.contains("--resume") && !argv.contains(old_conv), "{argv}");
}

#[test]
fn chdir_e2e_restart_dir_starts_stopped_session_and_rejects_as_combo() {
    let Some(sb) = Sandbox::new("chdir-restart-dir") else { return };
    let old = mk_dir(&sb, "old-rd");
    let new_d = mk_dir(&sb, "new-rd");
    let (cwd_file, _, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", old.to_str().unwrap(), "-t", "rd"]);
    assert!(sb.until(|| pid_file.is_file()));
    sb.aca(&["stop", &id]);

    // --dir and --as are mutually exclusive.
    let bad = sb.run(&["restart", &id, "--dir", new_d.to_str().unwrap(), "--as", "other"]);
    assert!(!bad.status.success());

    // restart --dir always starts a stopped session (and accepts --wait).
    let _ = fs::remove_file(&cwd_file);
    let out = sb.aca(&["restart", &id, "--dir", new_d.to_str().unwrap(), "--wait", "30"]);
    assert!(out.contains(&format!("aca chdir {id}")), "{out}");
    assert!(sb.until(|| cwd_file.is_file()));
    assert_eq!(fs::read_to_string(&cwd_file).unwrap().trim(), new_d.to_str().unwrap());
}

#[test]
fn chdir_e2e_json_stdout_is_pure_json_and_notes_go_to_stderr() {
    let Some(sb) = Sandbox::new("chdir-json") else { return };
    let old = mk_dir(&sb, "old-js");
    let new_d = mk_dir(&sb, "new-js");
    let (_, _, pid_file) = install_probe_agent(&sb, "probe", "");
    // Pass a relative path flag so a notice is emitted on stderr while stdout remains pure JSON.
    let id = sb.aca(&["new", "probe", old.to_str().unwrap(), "-t", "js", "--", "--add-dir", "./extra"]);
    assert!(sb.until(|| pid_file.is_file()));
    sb.aca(&["stop", &id]);

    let out = sb.run(&["chdir", &id, new_d.to_str().unwrap(), "--json"]);
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("stdout was not pure JSON: {e}\n{stdout}"));
    assert_eq!(parsed["id"].as_str(), Some(id.as_str()));
    assert_eq!(parsed["dir"].as_str(), Some(new_d.to_str().unwrap()));
    assert_eq!(parsed["from"].as_str(), Some(old.to_str().unwrap()));
    assert_eq!(parsed["copied"].as_u64(), Some(0));
    assert_eq!(parsed["restarted"].as_bool(), Some(false));
    assert!(stderr.contains("./extra"), "expected note on stderr, got: {stderr}");
}

#[test]
fn chdir_e2e_running_session_with_deleted_old_dir_migrates_to_new_dir() {
    let Some(sb) = Sandbox::new("chdir-live-gone") else { return };
    let old = mk_dir(&sb, "old-live-gone");
    let new_d = mk_dir(&sb, "new-live-gone");
    let (cwd_file, argv_file, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", old.to_str().unwrap(), "-t", "gone-live"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let conv = "conv-live-gone";
    let old_log = write_claude_log(&sb, &old, conv, "before rm", "ok");
    sb.hook(&id, &pane, &json!({"hook_event_name":"Stop","session_id":conv,"transcript_path":old_log}).to_string());

    fs::remove_dir_all(&old).unwrap();
    let _ = fs::remove_file(&cwd_file);
    let _ = fs::remove_file(&argv_file);
    let res = sb.json(&["chdir", &id, new_d.to_str().unwrap(), "--json"]);
    assert_eq!((res["copied"].as_u64(), res["restarted"].as_bool()), (Some(1), Some(true)));
    assert!(sb.until(|| cwd_file.is_file() && argv_file.is_file()));
    assert_eq!(fs::read_to_string(&cwd_file).unwrap().trim(), new_d.to_str().unwrap());
    assert!(fs::read_to_string(&argv_file).unwrap().contains(conv));
}

#[test]
fn chdir_e2e_set_dir_succeeded_then_launch_fails_keeps_new_dir_and_hints_start() {
    let Some(sb) = Sandbox::new("chdir-post-fail") else { return };
    let old = mk_dir(&sb, "old-pf");
    let new_d = mk_dir(&sb, "new-pf");
    let script = sb.home.join("disappearing.sh");
    write(&script, "#!/bin/sh\necho ready\nexec sleep 600\n");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    add_config(&sb, &format!("[tools.vanish]\nkind = \"claude\"\ncmd = [\"{}\"]\n", script.display()));
    let id = sb.aca(&["new", "vanish", old.to_str().unwrap(), "-t", "pf"]);
    sb.aca(&["stop", &id]);
    // Point the tool at a nonexistent command so launch fails after `set_dir` has already committed.
    write(
        &sb.home.join("config/config.toml"),
        "[tools.vanish]\nkind = \"claude\"\ncmd = [\"nonexistent-aca-program-xyz\"]\n",
    );

    let out = sb.run(&["restart", &id, "--dir", new_d.to_str().unwrap()]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&format!("aca start {id}")), "{stderr}");
    let show = sb.json(&["show", &id, "--json"]);
    assert_eq!(show["dir"].as_str(), Some(new_d.to_str().unwrap()));
}

#[test]
fn chdir_e2e_help_lists_chdir_and_restart_dir_in_both_languages() {
    let Some(sb) = Sandbox::new("chdir-help") else { return };
    for lang in ["zh", "en"] {
        let out = sb.cmd().env("ACA_LANG", lang).args(["help", "chdir"]).output().unwrap();
        assert!(out.status.success());
        let txt = String::from_utf8_lossy(&out.stdout);
        assert!(txt.contains("chdir <id>") && txt.contains("--no-restart") && txt.contains("--fresh"), "{lang}: {txt}");

        let out = sb.cmd().env("ACA_LANG", lang).args(["help", "restart"]).output().unwrap();
        assert!(out.status.success());
        let txt = String::from_utf8_lossy(&out.stdout);
        assert!(txt.contains("--dir"), "{lang}: {txt}");
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}\n{}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn chdir_flow_chdir_then_rehome_preserves_new_content() {
    let Some(sb) = Sandbox::new("chdir-flow-rehome") else { return };
    let dir_a = mk_dir(&sb, "dir-a");
    let dir_b = mk_dir(&sb, "dir-b");
    let acct_a = mk_dir(&sb, "acct-a");
    let acct_b = mk_dir(&sb, "acct-b");
    let (cwd_file, argv_file, pid_file) = install_probe_agent(&sb, "probe", "");
    add_config(
        &sb,
        &format!(
            "\n[accounts.claude]\nalpha = {{ home = \"{}\" }}\nbeta = {{ home = \"{}\" }}\n",
            acct_a.display(),
            acct_b.display()
        ),
    );

    let id = sb.aca(&["new", "probe:alpha", dir_a.to_str().unwrap(), "-t", "rehome-flow"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let conv = "conv-rehome-flow";
    let key_a = claude_project_key(&dir_a.to_string_lossy());
    let key_b = claude_project_key(&dir_b.to_string_lossy());
    let log_a = acct_a.join("projects").join(&key_a).join(format!("{conv}.jsonl"));
    let turn1 = [
        json!({"type":"user","sessionId":conv,"cwd":dir_a,"isSidechain":false,"message":{"role":"user","content":"turn-1-in-a"}}).to_string(),
        json!({"type":"assistant","sessionId":conv,"cwd":dir_a,"isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":"reply-1"}]}}).to_string(),
    ]
    .join("\n");
    write(&log_a, &format!("{turn1}\n"));
    sb.hook(&id, &pane, &json!({"hook_event_name":"Stop","session_id":conv,"transcript_path":log_a}).to_string());

    // Step 1: chdir A -> B copies transcript to dir_b under acct_a.
    let _ = fs::remove_file(&cwd_file);
    sb.aca(&["chdir", &id, dir_b.to_str().unwrap()]);
    assert!(sb.until(|| cwd_file.is_file()));
    assert_eq!(fs::read_to_string(&cwd_file).unwrap().trim(), dir_b.to_str().unwrap());

    // Step 2: continue conversation in dir_b (only dir_b's copy gets turn-2).
    let log_b = acct_a.join("projects").join(&key_b).join(format!("{conv}.jsonl"));
    assert!(log_b.is_file());
    let turn2 = [
        json!({"type":"user","sessionId":conv,"cwd":dir_b,"isSidechain":false,"message":{"role":"user","content":"turn-2-in-b-new-content"}}).to_string(),
        json!({"type":"assistant","sessionId":conv,"cwd":dir_b,"isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":"reply-2-in-b"}]}}).to_string(),
    ]
    .join("\n");
    write(&log_b, &format!("{turn1}\n{turn2}\n"));

    // Step 3: rehome (`restart --as`) from alpha to beta must pick dir_b's newer transcript, not stale dir_a.
    let _ = fs::remove_file(&argv_file);
    sb.aca(&["restart", &id, "--as", "beta"]);
    assert!(sb.until(|| argv_file.is_file()));

    let acct_b_log = acct_b.join("projects").join(&key_b).join(format!("{conv}.jsonl"));
    assert!(acct_b_log.is_file(), "rehome must copy into target account under dir_b key");
    let copied_body = fs::read_to_string(&acct_b_log).unwrap();
    assert!(copied_body.contains("turn-2-in-b-new-content"), "stale dir_a copy was used:\n{copied_body}");
    let run = sb.run_state(&id);
    assert_eq!(run.moves.len(), 1);
    assert_eq!(run.former_dirs, vec![dir_a.to_string_lossy().into_owned()]);
}

#[test]
fn chdir_flow_round_trip_a_to_b_to_a_preserves_bak_and_latest_content() {
    let Some(sb) = Sandbox::new("chdir-flow-aba") else { return };
    let dir_a = mk_dir(&sb, "aba-a");
    let dir_b = mk_dir(&sb, "aba-b");
    let (cwd_file, argv_file, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", dir_a.to_str().unwrap(), "-t", "aba"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let conv = "conv-aba";
    let log_a = write_claude_log(&sb, &dir_a, conv, "initial-in-a", "reply-a");
    sb.hook(&id, &pane, &json!({"hook_event_name":"Stop","session_id":conv,"transcript_path":log_a}).to_string());

    // A -> B
    let _ = fs::remove_file(&cwd_file);
    sb.aca(&["chdir", &id, dir_b.to_str().unwrap()]);
    assert!(sb.until(|| cwd_file.is_file()));
    assert_eq!(fs::read_to_string(&cwd_file).unwrap().trim(), dir_b.to_str().unwrap());

    // Diverge both copies so A is NOT a prefix of B.
    let log_b = claude_home(&sb)
        .join("projects")
        .join(claude_project_key(&dir_b.to_string_lossy()))
        .join(format!("{conv}.jsonl"));
    assert!(log_b.is_file());
    let old_a_body = fs::read_to_string(&log_a).unwrap();
    write(
        &log_a,
        &format!(
            "{old_a_body}{}\n",
            json!({"type":"user","sessionId":conv,"cwd":dir_a,"isSidechain":false,"message":{"role":"user","content":"diverged-in-a"}})
        ),
    );
    let old_b_body = fs::read_to_string(&log_b).unwrap();
    write(
        &log_b,
        &format!(
            "{old_b_body}{}\n",
            json!({"type":"user","sessionId":conv,"cwd":dir_b,"isSidechain":false,"message":{"role":"user","content":"latest-in-b"}})
        ),
    );

    // B -> A
    let _ = fs::remove_file(&cwd_file);
    let _ = fs::remove_file(&argv_file);
    sb.aca(&["chdir", &id, dir_a.to_str().unwrap()]);
    assert!(sb.until(|| cwd_file.is_file() && argv_file.is_file()));
    assert_eq!(fs::read_to_string(&cwd_file).unwrap().trim(), dir_a.to_str().unwrap());
    let argv = fs::read_to_string(&argv_file).unwrap();
    assert!(argv.contains("--resume") && argv.contains(conv), "{argv}");

    let final_a = fs::read_to_string(&log_a).unwrap();
    assert!(final_a.contains("latest-in-b"), "{final_a}");
    let bak_files: Vec<PathBuf> = fs::read_dir(log_a.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&format!("{conv}.jsonl.bak-"))))
        .collect();
    assert_eq!(bak_files.len(), 1, "expected one .bak- backup next to diverged transcript: {bak_files:?}");
    assert!(fs::read_to_string(&bak_files[0]).unwrap().contains("diverged-in-a"));
    assert_eq!(
        sb.run_state(&id).former_dirs,
        vec![dir_a.to_string_lossy().into_owned(), dir_b.to_string_lossy().into_owned()]
    );
}

#[test]
fn chdir_flow_git_worktree_remove_then_chdir_back_to_main_and_resume() {
    let Some(sb) = Sandbox::new("chdir-flow-wt") else { return };
    let main_repo = mk_dir(&sb, "repo-main");
    run_git(&main_repo, &["init", "-b", "main"]);
    run_git(&main_repo, &["config", "user.name", "Test"]);
    run_git(&main_repo, &["config", "user.email", "test@example.com"]);
    write(&main_repo.join("README.md"), "hello\n");
    run_git(&main_repo, &["add", "README.md"]);
    run_git(&main_repo, &["commit", "-m", "init"]);

    let wt_dir = sb.home.join("repo-wt");
    run_git(&main_repo, &["worktree", "add", "-b", "feat/wt", wt_dir.to_str().unwrap()]);
    let wt_canon = wt_dir.canonicalize().unwrap();

    let (cwd_file, argv_file, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", wt_canon.to_str().unwrap(), "-t", "wt-rescue"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let conv = "conv-wt-rescue";
    let wt_log = write_claude_log(&sb, &wt_canon, conv, "work done in worktree", "merged to main");
    sb.hook(&id, &pane, &json!({"hook_event_name":"Stop","session_id":conv,"transcript_path":wt_log,"last_assistant_message":"merged to main"}).to_string());
    sb.aca(&["stop", &id]);

    // Remove the real git worktree so the session's registered directory no longer exists.
    run_git(&main_repo, &["worktree", "remove", wt_canon.to_str().unwrap()]);
    assert!(!wt_canon.exists());

    let _ = fs::remove_file(&cwd_file);
    let _ = fs::remove_file(&argv_file);
    sb.aca(&["restart", &id, "--dir", main_repo.to_str().unwrap()]);
    assert!(sb.until(|| cwd_file.is_file() && argv_file.is_file()));
    assert_eq!(fs::read_to_string(&cwd_file).unwrap().trim(), main_repo.to_str().unwrap());
    let argv = fs::read_to_string(&argv_file).unwrap();
    assert!(argv.contains("--resume") && argv.contains(conv), "{argv}");

    let main_log = claude_home(&sb)
        .join("projects")
        .join(claude_project_key(&main_repo.to_string_lossy()))
        .join(format!("{conv}.jsonl"));
    assert!(main_log.is_file());
    let out = sb.aca(&["output", &id, "--turns", "1..1"]);
    assert!(out.contains("work done in worktree"), "{out}");
}

#[test]
fn chdir_flow_mv_project_dir_then_chdir_and_resume() {
    let Some(sb) = Sandbox::new("chdir-flow-mv") else { return };
    let old_proj = mk_dir(&sb, "proj-old-name");
    let new_proj = sb.home.join("proj-new-name");
    let (cwd_file, argv_file, pid_file) = install_probe_agent(&sb, "probe", "");
    let id = sb.aca(&["new", "probe", old_proj.to_str().unwrap(), "-t", "mv-proj"]);
    assert!(sb.until(|| pid_file.is_file()));
    let pane = sb.pane(&id);
    let conv = "conv-mv-proj";
    let old_log = write_claude_log(&sb, &old_proj, conv, "before directory rename", "still here");
    sb.hook(&id, &pane, &json!({"hook_event_name":"Stop","session_id":conv,"transcript_path":old_log,"last_assistant_message":"still here"}).to_string());
    sb.aca(&["stop", &id]);

    // Rename the project directory on disk (equivalent to `mv`).
    fs::rename(&old_proj, &new_proj).unwrap();
    let new_canon = new_proj.canonicalize().unwrap();
    assert!(!old_proj.exists() && new_canon.is_dir());

    let res = sb.json(&["chdir", &id, new_canon.to_str().unwrap(), "--json"]);
    assert_eq!((res["copied"].as_u64(), res["restarted"].as_bool()), (Some(1), Some(false)));

    let _ = fs::remove_file(&cwd_file);
    let _ = fs::remove_file(&argv_file);
    sb.aca(&["start", &id]);
    assert!(sb.until(|| cwd_file.is_file() && argv_file.is_file()));
    assert_eq!(fs::read_to_string(&cwd_file).unwrap().trim(), new_canon.to_str().unwrap());
    let argv = fs::read_to_string(&argv_file).unwrap();
    assert!(argv.contains("--resume") && argv.contains(conv), "{argv}");
    let out = sb.aca(&["output", &id, "--turns", "1..1"]);
    assert!(out.contains("before directory rename"), "{out}");
}
