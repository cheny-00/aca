//! Real relays and downstream processes in a private gateway.
use super::*;
use crate::{GwConn, add_config, git};

fn sandbox(name: &str, scopes: &[&str]) -> Sandbox {
    let sb = Sandbox::new(name).expect("tmux required");
    sb.aca(&["plugin", "install", "aca.gateway"]);
    let script = sb.home.join("server.py");
    write(&script, include_str!("../gateway_auth/resources.py"));
    for scope in scopes {
        add_config(
            &sb,
            &format!(
                r#"
[mcps.{scope}]
command = "python3"
args = [{script:?}, "{scope}", "secret-arg"]
env = {{ API_KEY = "secret-env" }}
scope = "{scope}"
global = true
lazy = true
"#
            ),
        );
    }
    sb
}

#[test]
fn skill_sync_validates_and_rebuilds_managed_projections() {
    let sb = Sandbox::new("skill-sync").expect("tmux required");
    let source = sb.home.join("source");
    write(&source.join("SKILL.md"), "first");
    add_config(&sb, &format!("\n[skills.docs]\npath={source:?}\n"));
    let sync = || sb.json(&["skill", "sync", "--json"]);
    assert_eq!(sync()["ok"], true);
    let file = sb.home.join("data/codex-plugins/user-docs/local/skills/docs/SKILL.md");
    assert_eq!(fs::read_to_string(&file).unwrap(), "first");
    write(&source.join("SKILL.md"), "second");
    assert!(sb.aca(&["skill", "sync"]).contains("已同步"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "second");
    assert!(!sb.home.join("data/agy-skills.json").exists());
    let index = sb.home.join("data/agy-skills.json");
    add_config(&sb, &format!("\n[skills.bridge]\npath={source:?}\nagents=['agy']\nglobal=true\n"));
    crate::at_home(&sb, &["setup", "--agy-skills", "on"]);
    let first = fs::read(&index).unwrap();
    write(&source.join("SKILL.md"), "third");
    crate::at_home(&sb, &["skill", "sync", "--json"]);
    assert_ne!(fs::read(&index).unwrap(), first);
    assert!(!sb.home.join("data/codex-plugins/user-bridge").exists());
    add_config(&sb, "\n[skills.invalid]\npath=77\n");
    let out = sb.run(&["skill", "sync", "--json"]);
    assert!(!out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(value["diagnostics"].to_string().contains("skills.invalid"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "third");
}

#[test]
fn gateway_controls_select_individual_scopes_and_keep_the_daemon_alive() {
    let sb = sandbox("multi-instance", &["shared", "session", "project"]);
    let repo = sb.home.join("proj");
    let sub = repo.join("subdir");
    let other = sb.home.join("other");
    git(&repo, &["init", "-q"]);
    fs::create_dir(&sub).unwrap();
    fs::create_dir(&other).unwrap();
    let new = |dir: &std::path::Path| sb.aca(&["new", "fake", dir.to_str().unwrap(), "--hold"]);
    let (a, b) = (new(&repo), new(&other));
    let status = || sb.json(&["mcp", "status", "--json"]);
    assert_eq!(status()["running"], false);
    assert_eq!(status()["servers"].as_array().unwrap().len(), 3);
    sb.aca(&["plugin", "disable", "aca.gateway"]);
    let disabled = status();
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["running"], false);
    assert_eq!(disabled["servers"].as_array().unwrap().len(), 3);
    sb.aca(&["plugin", "enable", "aca.gateway"]);
    let mut ca = GwConn::open(&sb, &a);
    let mut cb = GwConn::open(&sb, &b);
    for c in [&mut ca, &mut cb] {
        assert_eq!(c.tools().len(), 3);
    }
    let before = status();
    let pid = &before["pid"];
    assert_eq!(before["servers"].as_array().unwrap().len(), 5);
    assert!(!before.to_string().contains("secret-") && !before.to_string().contains("instance_token"));
    assert!(sb.aca(&["mcp", "status"]).contains("共享中 · 2 连接"));
    for sub in ["stop", "restart"] {
        assert!(!sb.run(&["mcp", sub]).status.success());
        assert!(!sb.run(&["mcp", sub, "--all", "typo"]).status.success());
    }
    let one = |flag: &str, value: &str| {
        let filtered = sb.json(&["mcp", "status", flag, value, "--json"]);
        assert_eq!(filtered["servers"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["clients"].as_array().unwrap().len(), 1);
        filtered["servers"][0].clone()
    };
    let project = sub.to_str().unwrap();
    let pa = one("--project", project);
    assert_eq!(pa["project_root"], json!(repo.canonicalize().unwrap()));
    let id = pa["instance_id"].as_str().unwrap();
    assert_eq!(id.len(), 64);
    assert_eq!(one("--session", &a)["session"], a);
    for (name, flag, value) in [("project", "--project", project), ("session", "--session", a.as_str())] {
        assert!(!sb.run(&["mcp", "log", name]).status.success());
        let log = sb.aca(&["mcp", "log", name, flag, value]);
        assert!(log.starts_with("---") && !log.contains("secret-"));
        let instance = one(flag, value);
        assert_eq!(log, sb.aca(&["mcp", "log", instance["instance_id"].as_str().unwrap()]));
    }
    assert!(sb.aca(&["mcp", "log", "shared"]).starts_with("---"));
    assert!(sb.aca(&["mcp", "stop", &id[..12]]).contains("1 个"));
    assert_eq!(one("--project", project)["process_state"], "stopped");
    assert_eq!(one("--project", other.to_str().unwrap())["process_state"], "ready");
    assert!(sb.aca(&["mcp", "status"]).contains("已缓存 · 尚未启动"));
    assert_eq!(one("--project", project)["instance_id"], id);
    assert_eq!(ca.call(3, "project__run"), "project");
    assert!(sb.aca(&["mcp", "restart", id]).contains("1 个"));
    assert!(sb.aca(&["mcp", "stop", "--session", &a]).contains("1 个"));
    assert_eq!(one("--session", &b)["process_state"], "ready");
    assert!(sb.aca(&["mcp", "restart", "session", "--session", &b]).contains("1 个"));
    assert!(sb.aca(&["mcp", "stop", "--project", other.to_str().unwrap()]).contains("1 个"));
    assert!(sb.aca(&["mcp", "restart", "--project", project]).contains("1 个"));
    assert!(sb.aca(&["mcp", "stop", "shared"]).contains("1 个"));
    assert!(sb.aca(&["mcp", "restart", "--all"]).contains("5 个"));
    assert!(sb.aca(&["mcp", "stop", "--all"]).contains("5 个"));
    assert_eq!(&status()["pid"], pid);
    assert_eq!(ca.tools().len(), 3);
    assert!(status()["servers"].as_array().unwrap().iter().all(|v| v["process_state"] == "stopped"));
    assert!(sb.aca(&["plugin", "gateway", "status"]).contains("运行中"));
    assert!(sb.aca(&["plugin", "gateway", "log", "project"]).starts_with("---"));
    assert!(sb.aca(&["plugin", "gateway", "restart", "project"]).contains("2 个"));
    ca.close();
    cb.close();
    sb.aca(&["plugin", "gateway", "stop"]);
    assert!(sb.until(|| status()["running"] == false));
}

#[test]
fn gateway_refresh_hints_follow_codex_claude_and_disconnected_relays() {
    let sb = sandbox("mount-refresh", &["shared"]);
    add_config(
        &sb,
        &format!(
            r#"
[tools.cx]
kind="codex"
program_status=false
cmd=["/bin/sh",{:?}]
env={{CODEX_HOME={:?}}}
[mcps.local]
command="true"
via="direct"
[skills.docs]
path={:?}
"#,
            sb.home.join("agent.sh"),
            sb.home.join("cx"),
            sb.home.join("docs")
        ),
    );
    write(&sb.home.join("docs/SKILL.md"), "test");
    let id = sb
        .cmd()
        .env("HOME", &sb.home)
        .env("CODEX_HOME", sb.home.join("cx"))
        .args(["new", "cx", &sb.proj(), "-g", "team"])
        .output()
        .unwrap();
    assert!(id.status.success(), "{}", String::from_utf8_lossy(&id.stderr));
    let id = String::from_utf8(id.stdout).unwrap().trim().to_string();
    let show = || sb.json(&["show", &id, "--mounts", "--json"]);
    let mut codex = GwConn::open_v2(&sb, &id);
    assert_eq!(codex.tools(), ["shared__run"]);
    assert!(sb.until(|| show()["refresh_state"] == "fresh"));
    let mutation = |args: &[&str]| {
        let out = sb.run(args);
        let hint = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && hint.contains("需重启会话") && hint.contains(&format!("aca restart {id}")), "{args:?}: {hint}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("aca restart"));
    };
    mutation(&["mcp", "off", &id, "shared"]);
    assert_eq!(show()["restart_needed"], true);
    assert_eq!(show()["restart_reason"], "tools_changed");
    assert!(sb.aca(&["show", &id, "--mounts"]).contains(&format!("aca restart {id}")));
    mutation(&["mcp", "restart", "--all"]);
    mutation(&["mcp", "stop", "--all"]);
    mutation(&["plugin", "gateway", "restart", "shared"]);
    sb.aca(&["mcp", "on", &id, "shared"]);
    assert_eq!(codex.tools(), ["shared__run"]);
    mutation(&["plugin", "gateway", "off", "shared", "--session", &id]);
    sb.aca(&["plugin", "gateway", "on", "shared", "--session", &id]);
    assert_eq!(codex.tools(), ["shared__run"]);
    for (kind, name) in [("skill", "docs"), ("mcp", "local")] {
        mutation(&[kind, "bind", name, "team"]);
        assert_eq!(show()["restart_reason"], "mounts_changed");
        sb.aca(&[kind, "unbind", name, "team"]);
        assert_eq!(show()["refresh_state"], "fresh");
    }
    mutation(&["plugin", "disable", "aca.gateway"]);
    assert_eq!(show()["restart_reason"], "mounts_changed");
    sb.aca(&["plugin", "enable", "aca.gateway"]);
    assert_eq!(codex.tools(), ["shared__run"]);
    assert!(sb.until(|| show()["refresh_state"] == "fresh"));
    let other = sb.aca(&["new", "fake", &sb.proj()]);
    let mut claude = GwConn::open_v2(&sb, &other);
    assert_eq!(claude.tools(), ["shared__run"]);
    sb.aca(&["mcp", "off", &other, "shared"]);
    assert_eq!(sb.json(&["show", &other, "--mounts", "--json"])["refresh_state"], "waiting_refresh");
    assert!(sb.aca(&["show", &other, "--mounts"]).contains("等待工具刷新"));
    assert!(claude.tools().is_empty());
    codex.close();
    assert!(sb.until(|| show()["restart_reason"] == "relay_disconnected"));
    let status = sb.json(&["mcp", "status", "--session", &id, "--json"]);
    assert_eq!(status["clients"], json!([]));
    assert_eq!(status["affected_sessions"][0]["session"], id);
    assert!(sb.aca(&["mcp", "status"]).contains(&format!("aca restart {id}")));
    claude.close();
    sb.aca(&["plugin", "gateway", "stop"]);
}
