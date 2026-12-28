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
