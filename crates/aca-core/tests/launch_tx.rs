//! Isolate the process-wide backend choice, HOME and Codex cache from the caller.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};

use aca_core::agent::How;
use aca_core::runtime::{self, MountState};
use aca_core::store::{Session, Store};
use aca_core::{adopt, config, gateway, launch, paths, plugin, session};

#[test]
fn launch_transaction() {
    if std::env::var_os("ACA_TX_FIXTURE").is_none() {
        let root = std::env::temp_dir().join(format!("aca-launch-{}", paths::short_id()));
        fs::create_dir(&root).unwrap();
        let tmux = root.join("tmux");
        fs::write(
            &tmux,
            r#"#!/bin/sh
for arg do
    case "$arg" in
        list-panes) if test -f "$ACA_HOME/pane"; then cat "$ACA_HOME/pane"; fi; exit 0 ;;
        new-session|respawn-pane) test ! -f "$ACA_HOME/fail" || exit 1; echo %1; exit 0 ;;
        display-message) echo '123:456'; exit 0 ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&tmux, fs::Permissions::from_mode(0o700)).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "launch_transaction", "--test-threads=1"])
            .env_clear()
            .env("TMPDIR", std::env::temp_dir())
            .env("ACA_TX_FIXTURE", "1")
            .env("ACA_HOME", &root)
            .env("HOME", &root)
            .env("CODEX_HOME", root.join(".codex"))
            .env("ACA_BACKEND", "tmux")
            .env("ACA_TMUX_SOCKET", "launch-fixture")
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .env_remove("ACA_SESSION_ID")
            .status()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(status.success());
        return;
    }
    let home = paths::home().canonicalize().unwrap();
    assert!(home.starts_with(std::env::temp_dir().canonicalize().unwrap()) && home.join("tmux").is_file());
    assert_eq!(home, std::path::PathBuf::from(std::env::var_os("ACA_HOME").unwrap()).canonicalize().unwrap());
    if let Ok(mode) = std::env::var("ACA_TX_LIST") {
        if mode == "direct" {
            assert_eq!(plugin::tools::serve().unwrap(), 0);
        } else {
            let socket = gateway::sock_path();
            let listener = UnixListener::bind(&socket).unwrap();
            let upstream = std::thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                let mut hello = String::new();
                BufReader::new(&conn).read_line(&mut hello).unwrap();
                assert!(hello.contains("hello"));
                writeln!(conn, "{}", serde_json::json!({"id":1,"result":{"tools":[{"name":"aca-router__tickets"}]}})).unwrap();
            });
            assert_eq!(gateway::connect::connect().unwrap(), 0);
            upstream.join().unwrap();
            fs::remove_file(socket).unwrap();
        }
        return;
    }
    let dir = home.display().to_string();
    let store = Store::open().unwrap();
    let cfg = config::parse(&format!(
        r#"
[tools.claude]
cmd = ["/bin/true"]
[tools.codex]
cmd = ["/bin/true"]
[sandbox.remote]
ssh = "remote"
dirs = [{dir:?}]
workspace = "{dir}/ws"
[accounts.claude]
remote = {{ sandbox = "remote" }}
"#
    ));
    let new = session::New { tool: "claude".into(), dir: dir.clone(), group: "team".into(), by_you: true, ..Default::default() };
    let s = session::create(&store, &cfg, session::New { hold: true, ..new.clone() }).unwrap();
    let id = &s.id;
    let sidecar = paths::state_dir().join("mounts").join(format!("{id}.json"));
    assert_eq!(fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(runtime::mount_state(id), MountState::Unstarted);
    assert_eq!(runtime::load(id).run_gen, 0);
    let held: serde_json::Value = serde_json::from_slice(&fs::read(&sidecar).unwrap()).unwrap();
    assert!(held["committed"].get("run_gen").is_none() && held["committed"].get("instance_token").is_none());
    assert!(!paths::state_dir().join("hooks").exists());

    session::start(&store, &cfg, id).unwrap();
    let read = || runtime::load_mount_record(id).unwrap().unwrap();
    let saved = read();
    let c = saved.committed.as_ref().unwrap();
    assert_eq!(
        (c.receipt.state, c.run_gen, c.backend_kind.as_str(), c.backend_endpoint.as_str()),
        (MountState::Committed, 1, "tmux", "123:456")
    );
    assert!(saved.pending.is_none() && c.instance_token.len() == 32);
    let legacy = serde_json::json!({"mounts":"previous", "status":"idle", "conv":s.conv});
    fs::write(paths::run_file(id), legacy.to_string()).unwrap();
    fs::write(home.join("pane"), format!("{id}\t1\t$1\tfixture\t%1\t123\tclaude\t0\t0\t0\t0\t0\t0\t/tmp\t0\t1\tfixture\t\tfixture\n"))
        .unwrap();
    session::start(&store, &cfg, id).unwrap();
    assert_eq!(read(), saved);
    fs::remove_file(home.join("pane")).unwrap();

    fs::write(home.join("fail"), "").unwrap();
    assert!(session::restart(&store, &cfg, id, true).is_err());
    assert_eq!(store.get(id).unwrap().conv, s.conv);
    assert_eq!(runtime::load(id).conv, s.conv);
    assert_eq!(read(), saved);
    fs::remove_file(home.join("fail")).unwrap();
    session::start(&store, &cfg, id).unwrap();
    assert_eq!(read().committed.unwrap().run_gen, 2);

    let off = gateway::dir().join("off");
    fs::create_dir_all(&off).unwrap();
    fs::write(off.join(format!("{id}.json")), r#"["tools"]"#).unwrap();
    let fork = session::fork(&store, &cfg, id, "fork").unwrap();
    assert!(gateway::off_for(&fork.id).is_empty());
    assert_eq!(gateway::off_for(id), ["tools"]);
    let child = runtime::load_mount_record(&fork.id).unwrap().unwrap().committed.unwrap();
    assert_eq!(child.run_gen, 1);
    assert_ne!(child.instance_token, read().committed.unwrap().instance_token);

    let remote = session::create(&store, &cfg, session::New { tool: "claude:remote".into(), ..new }).unwrap();
    assert_eq!(runtime::mount_state(&remote.id), MountState::Sandbox);
    let plan = adopt::Plan {
        s: Session { id: "ad001234".into(), tool: "claude".into(), dir, ..Default::default() },
        previous: None,
        backend: aca_core::backend::Kind::Tmux,
        sid: "$2".into(),
        tmux: "outside".into(),
        pane: "%2".into(),
        pid: 42,
        transcript: String::new(),
        auto_title: String::new(),
        title_given: false,
        deck: None,
        notes: vec![],
    };
    fs::write(home.join("pane"), "\t\t$2\toutside\t%2\t42\tclaude\t0\t0\t0\t0\t0\t0\t/tmp\t0\t1\toutside\t\toutside\n").unwrap();
    let (adopted, _) = adopt::apply(&store, &plan).unwrap();
    fs::remove_file(home.join("pane")).unwrap();
    assert_eq!(runtime::mount_state(&adopted.id), MountState::Adopted);
    gateway::set_session_off(&adopted.id, "tools", true).unwrap();
    session::release(&store, &adopted.id).unwrap();
    assert!(!off.join(format!("{}.json", adopted.id)).exists());
    assert_eq!(runtime::load_mount_record(&adopted.id).unwrap(), None);

    // A crashed parent with no agent has to survive a short grace period before the backend can disprove the launch.
    let before = read();
    runtime::update_mount_record(id, |record| {
        record.pending = Some(runtime::PendingMount {
            attempt_id: runtime::new_attempt_id(),
            run_gen: 3,
            instance_token: runtime::new_instance_token(),
            backend_kind: "tmux".into(),
            backend_endpoint: "launch-fixture".into(),
            receipt: before.committed.as_ref().unwrap().receipt.clone(),
            prepared_at: paths::now(),
            ..Default::default()
        });
        Ok(())
    })
    .unwrap();
    assert!(session::start(&store, &cfg, id).is_err());
    assert!(read().pending.is_some());
    runtime::update_mount_record(id, |record| {
        record.pending.as_mut().unwrap().prepared_at = 0;
        Ok(())
    })
    .unwrap();
    let _ = aca_core::mount::stale();
    assert_eq!(read(), before);

    fs::write(&sidecar, "{").unwrap();
    assert!(runtime::load_mount_record(id).is_err());
    assert_eq!(runtime::mount_state(id), MountState::Unknown);
    session::start(&store, &cfg, id).unwrap();
    assert_eq!(runtime::mount_state(id), MountState::Committed);
    runtime::remove_mount_record(id).unwrap();
    runtime::update(id, |r| r.mounts = "old".into());
    assert_eq!(runtime::mount_state(id), MountState::Unknown);
    runtime::update("legacy", |r| r.mounts = "old".into());
    assert_eq!(runtime::mount_state("legacy"), MountState::Legacy);
    runtime::update("legacy", |r| r.mounts.clear());
    assert_eq!(runtime::mount_state("legacy"), MountState::Unknown);
    assert!(runtime::load_mount_record("../unsafe").is_err());

    gateway::set_session_off(&fork.id, "tools", true).unwrap();
    session::remove(&store, &fork.id).unwrap();
    assert!(!off.join(format!("{}.json", fork.id)).exists());
    assert!(runtime::load_mount_record(&fork.id).unwrap().is_none());

    let plugin_dir = home.join("plugin");
    fs::create_dir(&plugin_dir).unwrap();
    fs::write(plugin_dir.join("aca-plugin.toml"), "id='tx.mcp'\nname='Test'\nversion='1'\n[agent.mcp]\ncommand=['true']\n").unwrap();
    plugin::link(plugin_dir.to_str().unwrap()).unwrap();
    let codex = Session { id: "c0de1122".into(), tool: "codex".into(), ..Default::default() };
    let make = || launch::launch(&cfg, &codex, &How::Fresh, None).unwrap();
    let normal = make();
    assert!(normal.argv.iter().any(|s| s == "plugins.mcp-aca-tx-mcp@aca.enabled=true"));
    let shared = fs::read_to_string(paths::data_dir().join("codex-plugins/mcp-aca-tx-mcp/local/.mcp.json")).unwrap();
    assert!(!shared.contains(&codex.id));
    let link = home.join(".codex/plugins/cache/aca");
    fs::remove_file(&link).unwrap();
    fs::create_dir(&link).unwrap();
    let fallback = make();
    let flag = fallback.argv.iter().find_map(|arg| arg.strip_prefix("mcp_servers.aca-tx-mcp=")).unwrap();
    let server: toml::Table = toml::from_str(&format!("server={flag}")).unwrap();
    for name in ["ACA_BACKEND", "ACA_RUN_GEN", "ACA_INSTANCE_TOKEN"] {
        let value = |l: &aca_core::agent::Launch| l.env.iter().rev().find(|(k, _)| k == name).unwrap().1.clone();
        assert!(shared.contains(name) && !value(&normal).is_empty());
        assert_eq!(server["server"]["env"][name].as_str().unwrap(), value(&fallback));
        if name == "ACA_INSTANCE_TOKEN" {
            assert!(!shared.contains(&value(&normal)) && !normal.argv.iter().any(|arg| arg.contains(&value(&normal))));
        }
    }

    // A valid directory and another plugin's "aca" server cannot replace the project's missing router tools.
    let plugins = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    plugin::link(plugins.join("router").to_str().unwrap()).unwrap();
    let other = home.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(
        other.join("aca-plugin.toml"),
        r#"
id = "tx.other"
role = "router"
name = "Other"
version = "1"
[[commands]]
id = "list"
title = "List"
command = ["true"]
expose = ["agent"]
"#,
    )
    .unwrap();
    plugin::link(other.to_str().unwrap()).unwrap();
    store.claim_router(&s).unwrap();
    let router = || launch::launch(&cfg, &s, &How::Fresh, None);
    let direct = router().unwrap();
    assert!(direct.handoff.is_some());
    let declarations = paths::config_dir().join("plugins.toml");
    fs::write(&declarations, "[plugins.'aca.router']\ntools=['groups']\n").unwrap();
    assert!(router().unwrap_err().contains("aca.router"));
    let scratch = paths::config_dir().join("config.toml");
    let desk = home.join("desk");
    fs::create_dir(&desk).unwrap();
    store.group_set_dir(&s.group, desk.to_str().unwrap()).unwrap();
    fs::write(&scratch, format!("[scratch]\ndir = {desk:?}\n")).unwrap();
    assert_eq!(store.router_role(id).unwrap(), Some(aca_core::store::RouterRole::Desk));
    assert!(router().unwrap().handoff.is_some());
    fs::remove_file(&scratch).unwrap();
    fs::write(&declarations, "[plugins.'aca.router']\nagents=['claude:someone-else']\n").unwrap();
    assert!(router().unwrap_err().contains("aca.router"));
    fs::write(&declarations, "[plugins.'aca.router']\ntools=['tickets']\n").unwrap();
    plugin::link(plugins.join("gateway").to_str().unwrap()).unwrap();
    assert!(router().unwrap_err().contains("aca.router"));
    fs::remove_file(off.join(format!("{id}.json"))).unwrap();
    assert!(router().unwrap().handoff.is_some());
    store.set_history(id, 42).unwrap();
    assert!(store.router_role(id).unwrap().is_none());
    assert!(launch::launch(&cfg, &store.get(id).unwrap(), &How::Fresh, None).unwrap().handoff.is_some());
    assert_eq!(store.get(id).unwrap().history, 42);
    store.set_history(id, 0).unwrap();

    // Exercise both real stdout writers. Only the upstream end of the gateway socket is simulated.
    for mode in ["direct", "gateway"] {
        for (shift, generation, accepted) in [("current", "7", false), ("previous", "8", false), ("current", "8", true)] {
            runtime::try_update(id, |r| {
                r.run_gen = 8;
                r.shift = "current".into();
                r.tools_listed = false;
            })
            .unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "launch_transaction", "--test-threads=1", "--nocapture"])
                .env("ACA_TX_LIST", mode)
                .env("ACA_SESSION_ID", id)
                .env("ACA_ROUTER_SHIFT", shift)
                .env("ACA_RUN_GEN", generation)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            if mode == "direct" {
                child.stdin.take().unwrap().write_all(b"{\"id\":1,\"method\":\"tools/list\"}\n").unwrap();
            }
            let result = child.wait_with_output().unwrap();
            assert!(result.status.success());
            assert!(String::from_utf8(result.stdout).unwrap().contains("aca-router__tickets"));
            assert_eq!(runtime::load(id).tools_listed, accepted, "{mode}, {shift}, {generation}");
        }
    }
}
