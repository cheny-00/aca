//! Static mount commands under the e2e fixture's isolated ACA_HOME.

use std::fs;

use aca_core::runtime::{ArtifactRef, CommittedMount, MountReceipt, MountState, SessionMountRecord};
use serde_json::json;

use super::{Sandbox, write};

fn session(name: &str) -> (Sandbox, String) {
    let sb = Sandbox::new(name).expect("tmux required for mount CLI tests");
    sb.aca(&["group", "create", "team"]);
    let id = sb.aca(&["new", "fake", &sb.proj(), "-g", "team", "--hold"]);
    (sb, id)
}

#[test]
fn private_group_mounts_and_gateway_status_are_scoped() {
    let (sb, caller) = session("mount-private");
    sb.aca(&["group", "create", "private-team"]);
    let hidden = sb.aca(&["new", "fake", &sb.proj(), "-g", "private-team", "--hold"]);
    sb.aca(&["group", "visibility", "private-team", "private"]);
    write(&sb.home.join("config/config.toml"), "[skills.lint]\npath='~/library/lint'\n[mcps.docs]\ncommand='true'\n");
    sb.aca(&["mcp", "bind", "docs", "private-team"]);
    for args in [
        &["show", &hidden, "--mounts", "--json"][..],
        &["skill", "bind", "lint", "private-team"],
        &["mcp", "unbind", "docs", "private-team"],
        &["mcp", "off", &hidden, "docs"],
        &["mcp", "status", "--json"],
    ] {
        assert!(!sb.as_session(&caller, args, "").status.success(), "{args:?}");
    }
    let visible = sb.as_session(&caller, &["mcp", "ls", "--json"], "");
    assert!(visible.status.success());
    assert!(!String::from_utf8(visible.stdout).unwrap().contains("private-team"));
    assert_eq!(sb.json(&["show", &hidden, "--mounts", "--json"])["group_mounts"]["mcps"], json!(["docs"]));
}

#[test]
fn catalogs_list_only_public_metadata_and_bind_exact_groups() {
    let (sb, id) = session("mount-bind");
    sb.aca(&["group", "create", "team/child"]);
    write(
        &sb.home.join("config/config.toml"),
        r#"
[skills.lint]
path = "~/library/lint"
agents = ["claude:work"]
[skills.everywhere]
path = "~/library/all"
global = true
[mcps.docs]
command = "secret-command"
args = ["secret-arg"]
env = { TOKEN = "secret-value" }
scope = "session"
via = "gateway"
agents = ["fake"]
global = false
[mcps.old]
command = "true"
[mcps.always]
command = "true"
global = true
lazy = true
[mcps.broken]
command = 3
"#,
    );
    write(
        &sb.home.join("config/plugins.json"),
        &json!([{
            "id": "demo.pack", "enabled": true, "schema": aca_core::plugin::SCHEMA,
            "skill_exports": {"for": ["pi"], "items": {"pi": ["check"]}},
            "mcp": {"via": "direct", "scope": "session", "targets": ["codex"], "extra": "secret-field"}
        }])
        .to_string(),
    );
    write(&sb.home.join("config/plugins.toml"), "[plugins.\"aca.gateway\".settings]\nservers = ['old', 'docs']\n");
    for (cmd, name) in [("skill", "lint"), ("mcp", "docs")] {
        for args in [
            vec![cmd, "bind", "missing", "team"],
            vec![cmd, "unbind", "demo.pack", "team"],
            vec![cmd, "bind", name, "missing"],
            vec![cmd, "ls", "--group", "missing"],
            vec![cmd, "bind", name, "team", "typo"],
        ] {
            assert!(!sb.run(&args).status.success(), "{args:?}");
        }
        sb.aca(&[cmd, "bind", name, "team"]);
        sb.aca(&[cmd, "bind", name, "team"]);
        let text = sb.aca(&[cmd, "ls"]);
        assert!(text.contains(name) && text.contains("demo.pack") && text.contains("team") && !text.contains("secret-"));
    }
    let skills = sb.json(&["skill", "ls", "--group", "team", "--json"]);
    assert_eq!(
        skills["skills"][1],
        json!({
            "name": "lint", "path": "~/library/lint", "global": false, "agents": ["claude:work"], "groups": ["team"]
        })
    );
    assert_eq!(skills["plugins"][0]["items"]["pi"], json!(["check"]));
    let child = sb.json(&["skill", "ls", "--group", "team/child", "--json"]);
    assert_eq!(child["skills"].as_array().unwrap().len(), 1);
    assert_eq!(child["skills"][0]["name"], "everywhere");

    let mcps = sb.json(&["mcp", "ls", "--group", "team", "--json"]);
    assert!(!mcps.to_string().contains("secret-"));
    assert_eq!(mcps["mcps"][0]["lazy"], true);
    let docs = &mcps["mcps"][1];
    assert_eq!(docs["name"], "docs");
    assert_eq!(docs["groups"], json!(["team"]));
    assert_eq!(docs["agents"], json!(["fake"]));
    assert_eq!(docs["via"], "gateway");
    assert_eq!(docs["scope"], "session");
    assert_eq!(docs["legacy"], false);
    assert_eq!(mcps["mcps"][2]["legacy"], true);
    assert_eq!(mcps["plugins"][0]["name"], "demo.pack");
    assert_eq!(mcps["plugins"][0]["targets"], json!(["codex"]));
    assert!(mcps["diagnostics"].to_string().contains("mcps.broken"));
    let child = sb.json(&["mcp", "ls", "--group", "team/child", "--json"]);
    assert_eq!(child["mcps"].as_array().unwrap().len(), 2);
    assert_eq!(child["mcps"][1]["name"], "old");

    let show = || sb.json(&["show", &id, "--mounts", "--json"]);
    assert_eq!(show()["group_mounts"], json!({"skills":["lint"], "mcps":["docs"]}));
    sb.aca(&["skill", "unbind", "lint", "team"]);
    assert_eq!(show()["group_mounts"], json!({"skills":[], "mcps":["docs"]}));
    sb.aca(&["mcp", "unbind", "docs", "team"]);
    assert_eq!(show()["group_mounts"], json!({"skills":[], "mcps":[]}));
    assert!(!sb.home.join("proj/.mcp.json").exists());
}

#[test]
fn unbind_cleans_up_removed_catalog_entries_only_in_the_bound_group_and_kind() {
    let (sb, id) = session("mount-orphans");
    sb.aca(&["group", "create", "other"]);
    let config = sb.home.join("config/config.toml");
    let original = fs::read_to_string(&config).unwrap();
    write(&config, &format!("{original}\n[skills.lint]\npath = '~/lint'\n[mcps.docs]\ncommand = 'true'\n"));
    sb.aca(&["skill", "bind", "lint", "team"]);
    sb.aca(&["mcp", "bind", "docs", "team"]);
    write(&config, &original);

    for (cmd, name, wrong_kind) in [("skill", "lint", "mcp"), ("mcp", "docs", "skill")] {
        assert!(!sb.run(&[cmd, "bind", name, "team"]).status.success());
        assert!(!sb.run(&[cmd, "unbind", name, "other"]).status.success());
        assert!(!sb.run(&[wrong_kind, "unbind", name, "team"]).status.success());
        sb.aca(&[cmd, "unbind", name, "team"]);
        assert!(!sb.run(&[cmd, "unbind", name, "team"]).status.success());
    }
    assert_eq!(sb.json(&["show", &id, "--mounts", "--json"])["group_mounts"], json!({"skills":[], "mcps":[]}));
}

#[test]
fn show_mounts_reports_static_receipts_without_launch_identity() {
    let (sb, id) = session("mount-show");
    let show = || sb.json(&["show", &id, "--mounts", "--json"]);
    assert_eq!(show()["state"], "unstarted");
    assert_eq!(show()["restart_needed"], false);
    let file = sb.home.join(format!("state/mounts/{id}.json"));
    for state in [MountState::Adopted, MountState::Sandbox, MountState::Committed] {
        let receipt = MountReceipt {
            version: 1,
            state,
            artifacts: vec![ArtifactRef { source_id: "pack".into(), path: "/cache/pack".into(), ..Default::default() }],
            plugins: vec!["pack".into()],
            direct_mcps: vec!["local".into()],
            has_relay: true,
            notes: vec!["sample-note".into()],
            ..Default::default()
        };
        let record = SessionMountRecord {
            version: 1,
            committed: Some(CommittedMount { instance_token: "private-token".into(), receipt: receipt.clone(), ..Default::default() }),
            pending: None,
        };
        write(&file, &serde_json::to_string(&record).unwrap());
        let view = show();
        assert_eq!(view["state"], json!(state));
        assert_eq!(view["receipt"], json!(receipt));
        assert_eq!(view["group"], "team");
        assert_eq!(view["pending"], false);
        let text = sb.aca(&["show", &id, "--mounts"]);
        assert!(text.contains("local") && text.contains("sample-note") && text.contains("/cache/pack"));
        assert!(!view.to_string().contains("private-token") && !text.contains("private-token"));
    }
    write(&file, "{");
    assert!(!sb.run(&["show", &id, "--mounts"]).status.success());
    assert_eq!(fs::read_to_string(&file).unwrap(), "{");
}

#[test]
fn changed_direct_bindings_require_restart_without_replacing_the_launch_receipt() {
    let sb = Sandbox::new("mount-stale").expect("tmux required for mount CLI tests");
    let config = sb.home.join("config/config.toml");
    let original = fs::read_to_string(&config).unwrap();
    write(&config, &format!("{original}\n[mcps.docs]\ncommand = 'true'\nvia = 'direct'\n"));
    let id = sb.aca(&["new", "fake", &sb.proj(), "-g", "team"]);
    let show = || sb.json(&["show", &id, "--mounts", "--json"]);
    assert!(sb.until(|| show()["state"] == "committed"));
    let before = show();
    assert_eq!(before["restart_needed"], false);
    sb.aca(&["mcp", "bind", "docs", "team"]);
    let changed = show();
    assert_eq!(changed["restart_needed"], true);
    assert_eq!(changed["receipt"], before["receipt"]);
    assert!(sb.aca(&["show", &id, "--mounts"]).contains("需重启会话"));
    sb.aca(&["mcp", "unbind", "docs", "team"]);
    assert_eq!(show()["restart_needed"], false);
}

#[test]
fn concurrent_switches_and_legacy_gateway_commands_share_the_locked_canonical_list() {
    let (sb, id) = session("mount-switch");
    let file = sb.home.join(format!("state/gateway/off/{id}.json"));
    let list = || {
        let mut names: Vec<String> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        names.sort();
        names
    };
    write(&file, r#"["unknown.item"]"#);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| sb.aca(&["mcp", "off", &id, "one.server"]));
        sb.aca(&["mcp", "off", &id, "two"]);
        first.join().unwrap();
    });
    assert_eq!(list(), ["one-server", "two", "unknown.item"]);
    sb.aca(&["plugin", "gateway", "on", "one.server", "--session", &id]);
    assert_eq!(list(), ["two", "unknown.item"]);
    sb.aca(&["plugin", "gateway", "off", "three.server", "--session", &id]);
    sb.aca(&["mcp", "on", &id, "three-server"]);
    sb.aca(&["mcp", "on", &id, "two"]);
    assert_eq!(list(), ["unknown.item"]);
    assert!(sb.aca(&["plugin", "gateway", "status"]).contains("gateway"));
    assert!(!sb.run(&["mcp", "off", "missing", "two"]).status.success());
    assert!(!sb.run(&["mcp", "off", &id, ""]).status.success());
    assert!(!sb.home.join("proj/.mcp.json").exists());
    write(&file, "{");
    assert!(!sb.run(&["mcp", "off", &id, "two"]).status.success());
    assert_eq!(fs::read_to_string(&file).unwrap(), "{");
    let old = sb.run(&["mounts"]);
    assert!(!old.status.success() && String::from_utf8_lossy(&old.stderr).contains("aca.tailnet"));
}
