use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use aca_core::runtime::{self, ArtifactRef, MountReceipt, MountState, PendingMount};
use aca_core::{paths, session};
use serde_json::{Value, json};

use crate::{GwConn, Sandbox, add_config, write};

const DAY: u64 = 86_400;

fn old(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    File::open(dir).unwrap().set_modified(SystemTime::now() - Duration::from_secs(31 * DAY)).unwrap();
}

fn version(base: &Path, digit: &str) -> PathBuf {
    let path = base.join(format!("v-{}", digit.repeat(64)));
    old(&path);
    path
}

#[test]
fn daily_cli_gc_skips_locked_recent_and_protocol_invocations() {
    let sb = Sandbox::new("gc-lock").expect("tmux required");
    let state = sb.home.join("state");
    let stamp = state.join("gc.stamp");
    fs::create_dir_all(&state).unwrap();
    let base = sb.home.join("data/skill-links/demo");
    let garbage = version(&base, "a");
    let lock = File::create(state.join("gc.lock")).unwrap();
    lock.lock().unwrap();
    let mut child = sb.cmd().arg("ls").spawn().unwrap();
    assert!(sb.until(|| child.try_wait().unwrap().is_some()));
    assert!(child.wait().unwrap().success() && !stamp.exists() && garbage.exists());
    drop(lock);
    for args in [&["tmux-status"][..], &["__complete", "--"], &["mcp", "exec"], &["plugin", "mcp", "missing"]] {
        sb.run(args);
        assert!(!stamp.exists() && garbage.exists(), "{args:?}");
    }
    sb.aca(&["skill", "ls"]);
    assert!(!garbage.exists());
    let now = fs::read_to_string(&stamp).unwrap().parse::<u64>().unwrap();
    assert!(paths::now().abs_diff(now) < 60);
    old(&garbage);
    sb.aca(&["ls"]);
    assert!(garbage.exists());
    write(&stamp, &(now - DAY).to_string());
    sb.aca(&["mcp", "ls"]);
    assert!(!garbage.exists());
    old(&garbage);
    write(&stamp, &u64::MAX.to_string());
    sb.aca(&["group", "ls"]);
    assert!(!garbage.exists());
}

#[test]
fn session_switches_survive_archive_but_not_removal_or_release() {
    let sb = Sandbox::new("gc-switches").expect("tmux required");
    for cmd in ["rm", "release"] {
        let id = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
        let file = sb.home.join(format!("state/gateway/off/{id}.json"));
        write(&file, r#"["old","future"]"#);
        for action in ["archive", "unarchive"] {
            sb.aca(&[action, &id]);
            assert_eq!(fs::read_to_string(&file).unwrap(), r#"["old","future"]"#);
        }
        sb.aca(&[cmd, &id]);
        assert!(!file.exists());
    }
}

#[test]
fn gc_keeps_current_and_runtime_artifacts_and_recovers_interrupted_publish() {
    let sb = Sandbox::new("gc-publish").expect("tmux required");
    let data = sb.home.join("data");
    let user = sb.home.join("source");
    write(&user.join("SKILL.md"), "test");
    let outside = version(&user, "1");
    add_config(&sb, &format!("\n[skills.docs]\npath={user:?}\nagents=['fake']\n"));
    sb.aca(&["group", "create", "team"]);
    sb.aca(&["skill", "bind", "docs", "team"]);
    sb.aca(&["skill", "sync"]);
    let dir = data.join("claude-plugins/user-docs");
    let current = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    old(&current);
    let id = sb.aca(&["new", "fake", &sb.proj(), "-g", "team"]);
    let rec = sb.home.join(format!("state/mounts/{id}.json"));
    let mut record: runtime::SessionMountRecord = serde_json::from_slice(&fs::read(&rec).unwrap()).unwrap();
    let running = version(&dir, "b");
    let pending = version(&dir, "c");
    let artifact = |path: &Path| ArtifactRef { path: path.into(), ..Default::default() };
    let committed = record.committed.as_mut().unwrap();
    committed.receipt.artifacts = vec![artifact(&running)];
    let saved = serde_json::to_string(&record).unwrap();
    let legacy = sb.home.join(format!("state/run/{id}.json"));
    write(&legacy, r#"{"status":"running","mounts":"v1"}"#);
    let run: runtime::Run = serde_json::from_slice(&fs::read(&legacy).unwrap()).unwrap();
    assert_eq!((run.run_gen, run.mounts.as_str()), (0, "v1"));
    let agy = version(&data.join("agy-plugins/demo"), "d");
    write(&data.join("agy-skills.json"), &json!({"entries":[{"path":agy.join("skills")}]}).to_string());
    let abandoned = dir.join(".build-crash");
    old(&abandoned);
    let fresh = dir.join(".build-new");
    fs::create_dir(&fresh).unwrap();
    let obsolete = version(&dir, "e");
    let native = sb.home.join(".codex/plugins/cache");
    let untouched = version(&native.join("other"), "f");
    symlink(&native, data.join("skill-links")).unwrap();
    symlink(&user, data.join("claude-plugins/user-link")).unwrap();
    let migration = data.join("codex-plugins/old");
    write(&migration.join("local.migrating.crash/skills/ok/SKILL.md"), "intact");
    let sweep = || {
        write(&sb.home.join("state/gc.stamp"), "0");
        sb.aca(&["ls"]);
    };
    record.pending = Some(PendingMount {
        receipt: MountReceipt { version: 1, state: MountState::Committed, artifacts: vec![artifact(&pending)], ..Default::default() },
        ..Default::default()
    });
    write(&rec, &serde_json::to_string(&record).unwrap());
    sweep();
    assert!(running.exists() && pending.exists());
    for unknown in [None, Some("{"), Some(r#"{"version":1,"committed":null,"pending":null}"#)] {
        match unknown {
            Some(text) => write(&rec, text),
            None => fs::remove_file(&rec).unwrap(),
        }
        sweep();
        assert!(obsolete.exists() && running.exists());
    }
    write(&rec, &saved);
    sweep();
    assert_eq!(fs::read_to_string(&rec).unwrap(), saved);
    assert!(current.join("skills/docs/SKILL.md").is_file());
    assert!(running.exists() && agy.exists());
    assert!(fresh.exists() && outside.exists() && untouched.exists());
    assert!(!pending.exists() && !obsolete.exists() && !abandoned.exists());
    assert_eq!(fs::read_to_string(migration.join("local/skills/ok/SKILL.md")).unwrap(), "intact");
}

#[test]
fn gc_checks_live_schema_keys_without_starting_servers() {
    // keep_in is process-wide. Isolate this test from concurrently running E2Es.
    if std::env::var_os("ACA_GC_CHILD").is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--test-threads=1"])
            .env("ACA_GC_CHILD", "1")
            .env_remove("ACA_TMUX_SOCKET")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let sb = Sandbox::new("gc-schemas").expect("tmux required");
    paths::keep_in(sb.home.clone());
    sb.aca(&["plugin", "install", "aca.gateway"]);
    let script = sb.home.join("server.py");
    write(&script, include_str!("../gateway_auth/resources.py"));
    let config = sb.home.join("config/config.toml");
    let original = fs::read_to_string(&config).unwrap();
    for scope in ["shared", "project", "session"] {
        add_config(
            &sb,
            &format!("\n[mcps.{scope}]\ncommand='python3'\nargs=[{script:?},'{scope}']\nglobal=true\nscope='{scope}'\nlazy=true\n"),
        );
    }
    let id = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    let mut cmd = sb.cmd();
    cmd.env_remove("ACA_TMUX_SOCKET");
    let mut c = GwConn::connect(cmd, &id);
    assert_eq!(c.tools().len(), 3);
    c.close();
    sb.aca(&["plugin", "gateway", "stop"]);
    let dir = sb.home.join("state/gateway/schemas");
    let files: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(files.len(), 3);
    assert_eq!(session::run_gc(Duration::ZERO).unwrap(), (0, 0));
    let mut expired: Value = serde_json::from_slice(&fs::read(&files[0]).unwrap()).unwrap();
    expired["cached_at"] = json!(paths::now() - DAY);
    write(&files[0], &expired.to_string());
    write(&sb.home.join(format!("state/mounts/{id}.json")), "{");
    assert_eq!(session::run_gc(Duration::ZERO).unwrap(), (0, 1));
    assert!(!files[0].exists() && files[1].exists() && files[2].exists());
    write(&config, &original);
    assert_eq!(session::run_gc(Duration::ZERO).unwrap(), (0, 2));
    assert!(!files[1].exists() && !files[2].exists());
    assert_eq!(sb.json(&["mcp", "status", "--json"])["running"], false);
    fs::remove_dir(&dir).unwrap();
    let user = sb.home.join("native");
    let canary = user.join(files[0].file_name().unwrap());
    write(&canary, "untouched");
    symlink(&user, &dir).unwrap();
    assert_eq!(session::run_gc(Duration::ZERO).unwrap(), (0, 0));
    assert!(canary.exists());
}

#[test]
fn legacy_registry_is_repaired_from_the_manifest_after_an_old_writer_saves() {
    let sb = Sandbox::new("gc-v1").expect("tmux required");
    let plugin = sb.home.join("demo");
    write(
        &plugin.join("aca-plugin.toml"),
        "id='demo'\nname='Demo'\nversion='1'\napi=1\n[agent.skills]\nfor=['pi']\n[agent.mcp]\ncommand=['demo']\nlazy=true\nidle_minutes=3\n",
    );
    let registry = sb.home.join("config/plugins.json");
    let old = json!([{"id":"demo","path":plugin,"schema":1,"enabled":true,"mcp":{"future":42},"other":true}]);
    for enabled in [true, false] {
        let mut input = old.clone();
        input[0]["enabled"] = json!(enabled);
        write(&registry, &input.to_string());
        sb.aca(&["plugin", "ls"]);
        let entries: Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
        let e = &entries[0];
        assert_eq!(e["schema"], 2);
        assert_eq!(e["enabled"], enabled);
        assert_eq!(e["skill_exports"]["for"], json!(["pi"]));
        assert_eq!(e["mcp_ext"], json!({"lazy":true,"idle_minutes":3}));
        assert_eq!(e["mcp"]["future"], 42);
        assert_eq!(e["other"], true);
    }
}
