//! Exercise the cache and idle timers through the same socket as a real relay.
use super::*;
use std::path::PathBuf;
use std::time::Instant;

fn setup(names: &[&str]) -> Sandbox {
    let sb = sandbox();
    sb.aca(&["plugin", "install", "aca.gateway"]);
    write(&sb.home.join("resource.py"), include_str!("resources.py"));
    for name in names {
        let scope = match *name {
            "session" | "project" => name,
            _ => "shared",
        };
        let idle = if *name == "short" { 1 } else { 0 };
        add_config(
            &sb,
            &format!(
                r#"
[mcps.{name}]
global=true
scope="{scope}"
command="python3"
args=[{:?},"{name}"]
lazy=true
idle_minutes={idle}
env={{TOKEN="cache-env-canary",ACA_GATEWAY_IDLE_UNIT_MS="forbidden"}}
"#,
                sb.home.join("resource.py")
            ),
        );
    }
    sb
}

fn timed(sb: &Sandbox, minutes: usize, unit: u64) -> Gateway<'_> {
    let decl = sb.home.join("config/plugins.toml");
    let header = "[plugins.\"aca.gateway\"]";
    let text = fs::read_to_string(&decl).unwrap();
    assert!(text.contains(header));
    write(&decl, &text.replace(header, &format!("{header}\nsettings = {{ idle_minutes = {minutes} }}")));
    let child = sb
        .cmd()
        .args(["plugin", "gateway", "serve"])
        .env("ACA_GATEWAY_IDLE_UNIT_MS", unit.to_string())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let server = Gateway(sb, child);
    assert!(sb.until(|| sb.home.join("state/gateway/gw.pid").exists()));
    server
}

fn count(sb: &Sandbox, key: &str) -> usize {
    fs::read_to_string(sb.home.join(key)).unwrap_or_default().lines().count()
}

fn cache(sb: &Sandbox) -> Vec<PathBuf> {
    fs::read_dir(sb.home.join("state/gateway/schemas")).into_iter().flatten().map(|e| e.unwrap().path()).collect()
}

fn status(gw: &Gateway) -> Value {
    read(&mut gw.send(json!({"aca":"ctl","cmd":"status"})))
}

fn instance(gw: &Gateway, name: &str) -> Value {
    status(gw)["servers"].as_array().unwrap().iter().find(|s| s["name"] == name).cloned().unwrap()
}

fn restart(gw: &Gateway, name: &str) {
    assert_eq!(read(&mut gw.send(json!({"aca":"ctl","cmd":"restart","server":name})))["restarted"], 1);
}

fn rejected(client: &mut GwConn, name: &str, session: &str) {
    client.say(json!({"id":40,"method":"tools/call","params":{"name":name}}));
    changed(client);
    loop {
        let msg = client.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        if msg["id"] == 40 {
            assert!(msg["error"]["message"].as_str().unwrap().contains(&format!("aca restart {session}")), "{msg}");
            break;
        }
        assert_eq!(msg["method"], "notifications/tools/list_changed");
    }
}

#[test]
fn hot_list_survives_gateway_restart_unknown_names_start_nothing_and_calls_start_one() {
    let sb = setup(&["alpha", "pages"]);
    for pass in 0..2 {
        let gw = Gateway::start(&sb);
        let mut c = GwConn::open(&sb, "");
        assert_eq!(c.ask(7, "tools/call", json!({"name":"alpha__unknown"}))["result"]["isError"], true);
        assert_eq!(count(&sb, "alpha-starts") + count(&sb, "pages-starts"), pass * 2);
        assert_eq!(c.tools(), ["alpha__run", "pages__run", "pages__more"]);
        assert_eq!(count(&sb, "pages-pages"), 2);
        assert_eq!(count(&sb, "alpha-starts"), 1);
        assert_eq!(cache(&sb).len(), 2);
        for path in cache(&sb) {
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("cache-env-canary") && !text.contains(sb.home.to_str().unwrap()));
            let data: Value = serde_json::from_str(&text).unwrap();
            assert!(path.file_name().unwrap().to_str().unwrap().contains(data["key_hash"].as_str().unwrap()));
        }
        if pass == 1 {
            let entry = instance(&gw, "pages");
            assert_eq!(entry["process_state"], "stopped");
            assert_eq!(entry["schema_state"], "valid");
            assert_eq!(entry["attached_conns"], 1);
            assert_eq!(c.call(3, "alpha__run"), "alpha");
            assert_eq!(count(&sb, "alpha-starts"), 2);
            assert_eq!(count(&sb, "pages-starts"), 1);
        }
        c.close();
    }
}

#[test]
fn canonical_session_directory_is_part_of_the_key_and_last_disconnect_reaps() {
    let sb = setup(&["session"]);
    let a = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    let gw = Gateway::start(&sb);
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    let other = sb.home.join("other");
    fs::create_dir(&other).unwrap();
    let alias = sb.home.join("alias");
    std::os::unix::fs::symlink(sb.proj(), &alias).unwrap();
    for (path, starts) in [(sb.home.join("proj"), 1), (alias, 1), (other, 2)] {
        assert_eq!(db.execute("UPDATE sessions SET dir=?1 WHERE id=?2", [path.to_str().unwrap(), &a]).unwrap(), 1);
        let mut c = GwConn::open(&sb, &a);
        assert_eq!(c.tools(), ["session__run"]);
        assert_eq!(count(&sb, "session-starts"), starts);
        assert_eq!(cache(&sb).len(), starts);
        c.close();
        assert!(sb.until(|| instance(&gw, "session")["session"] == ""));
    }
}

#[test]
fn corrupt_expired_and_mismatched_caches_rediscover() {
    let sb = setup(&["demo"]);
    let gw = Gateway::start(&sb);
    let mut c = GwConn::open(&sb, "");
    assert_eq!(c.tools(), ["demo__run"]);
    for (i, key) in ["truncated", "ttl_secs", "key_hash", "schema_digest", "cache_format_version", "cached_at"].iter().enumerate() {
        restart(&gw, "demo");
        let path = cache(&sb).pop().unwrap();
        let mut data: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        data[key] = match *key {
            "key_hash" | "schema_digest" => json!("bad"),
            "cached_at" => json!(u64::MAX),
            _ => json!(0),
        };
        let text = data.to_string();
        write(&path, if *key == "truncated" { "{" } else { &text });
        assert_eq!(c.tools(), ["demo__run"]);
        assert_eq!(count(&sb, "demo-starts"), i + 2);
    }
    c.close();
}

#[test]
fn invalid_or_partial_pagination_never_populates_cache() {
    let names = ["cycle", "endless", "oversize", "missing", "invalid", "error"];
    let sb = setup(&names);
    let gw = Gateway::start(&sb);
    let mut c = GwConn::open(&sb, "");
    assert!(c.tools().is_empty());
    assert_eq!(count(&sb, "cycle-pages"), 3);
    assert_eq!(count(&sb, "endless-pages"), 64);
    assert!(cache(&sb).is_empty());
    for name in names {
        let s = instance(&gw, name);
        assert_eq!(s["process_state"], "failed");
        assert_eq!(s["schema_state"], "missing");
    }
    c.close();
}

#[test]
fn conflicting_exposed_names_are_omitted_and_diagnosed() {
    let sb = setup(&["clash", "clash__sub"]);
    let _gw = Gateway::start(&sb);
    let mut c = GwConn::open(&sb, "");
    assert_eq!(c.tools(), ["clash__run"]);
    assert!(c.ask(3, "tools/call", json!({"name":"clash__sub__run"}))["error"].is_object());
    let note = fs::read_to_string(sb.home.join("state/plugin-logs/mount.log")).unwrap();
    assert!(note.contains("[mcps.clash]") && note.contains("[mcps.clash__sub]") && note.contains("clash__sub__run"));
    assert_eq!(count(&sb, "clash-calls") + count(&sb, "clash__sub-calls"), 0);
    c.close();
}

#[test]
fn negotiated_protocol_drift_replaces_the_key_and_rejects_the_cached_call() {
    let sb = setup(&["alpha"]);
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let gw = Gateway::start(&sb);
    let mut c = GwConn::open_v2(&sb, &id);
    assert_eq!(c.tools(), ["alpha__run"]);
    let old = cache(&sb).pop().unwrap();
    restart(&gw, "alpha");
    write(&sb.home.join("protocol"), "2025-11-25");
    assert_eq!(c.tools(), ["alpha__run"]);
    assert_eq!(count(&sb, "alpha-starts"), 1);
    rejected(&mut c, "alpha__run", &id);
    assert!(!old.exists());
    assert_eq!(count(&sb, "alpha-calls"), 0);
    assert_eq!(cache(&sb).len(), 1);
    let data: Value = serde_json::from_slice(&fs::read(&cache(&sb)[0]).unwrap()).unwrap();
    assert_eq!(data["protocol_version"], "2025-11-25");
    assert_eq!(c.tools(), ["alpha__run"]);
    assert_eq!(c.call(6, "alpha__run"), "alpha");
    c.close();
}

#[test]
fn ready_schema_changes_and_same_name_replacements_reject_a_peers_old_route() {
    let sb = setup(&["alpha"]);
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let gw = Gateway::start(&sb);
    let mut a = GwConn::open_v2(&sb, &id);
    let mut b = GwConn::open_v2(&sb, &id);
    assert_eq!(a.tools(), ["alpha__run"]);
    assert_eq!(b.tools(), ["alpha__run"]);
    assert_eq!(instance(&gw, "alpha")["attached_conns"], 2);
    restart(&gw, "alpha");
    write(&sb.home.join("schema"), "second");
    rejected(&mut a, "alpha__run", &id);
    assert_eq!(instance(&gw, "alpha")["process_state"], "ready");
    rejected(&mut b, "alpha__run", &id);
    rejected(&mut b, "alpha__run", &id);
    assert_eq!(count(&sb, "alpha-calls"), 0);
    assert!(
        status(&gw)["clients"].as_array().unwrap().iter().any(|c| c["stale_call_seen"] == true && c["refresh_state"] == "restart_required")
    );
    for c in [&mut a, &mut b] {
        assert_eq!(c.ask(7, "tools/list", json!({}))["result"]["tools"][0]["description"], "second");
    }
    write(&sb.home.join("schema"), "live");
    write(&sb.home.join("refresh"), "");
    assert_eq!(a.call(8, "alpha__run"), "alpha");
    changed(&a);
    assert!(sb.until(|| count(&sb, "alpha-pages") == 3));
    rejected(&mut b, "alpha__run", &id);
    assert_eq!(count(&sb, "alpha-calls"), 1);
    assert_eq!(b.ask(9, "tools/list", json!({}))["result"]["tools"][0]["description"], "live");
    let cfg = sb.home.join("config/config.toml");
    write(&cfg, &fs::read_to_string(&cfg).unwrap().replace("\"alpha\"", "\"replacement\""));
    assert_eq!(a.tools(), ["alpha__run"]);
    assert_eq!(count(&sb, "replacement-starts"), 1);
    rejected(&mut b, "alpha__run", &id);
    assert_eq!(count(&sb, "replacement-calls"), 0);
    a.close();
    b.close();
}

#[test]
fn ack_is_required_for_delivery_and_codex_needs_restart_after_a_change() {
    let sb = setup(&["alpha"]);
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let run = record(&sb, &id).committed.unwrap();
    let gw = Gateway::start(&sb);
    let mut raw = gw.v2(&id, run.run_gen, &run.instance_token, true);
    let state = || status(&gw)["clients"][0].clone();
    let list = |raw: &mut BufReader<UnixStream>, n| {
        writeln!(raw.get_mut(), "{}", json!({"method":"tools/list","id":n})).unwrap();
        let reply = read(raw);
        assert_eq!(reply["id"], n);
        assert_eq!(reply.as_object().unwrap().len(), 3);
        reply["result"]["tools"].clone()
    };
    let ack = |raw: &mut BufReader<UnixStream>, n| {
        writeln!(raw.get_mut(), "{}", json!({"aca_listed_ack":2, "id":n})).unwrap();
        writeln!(raw.get_mut(), "{}", json!({"method":"ping","id":99})).unwrap();
        assert_eq!(read(raw)["id"], 99);
    };
    assert_eq!(list(&mut raw, 1)[0]["name"], "alpha__run");
    ack(&mut raw, 9);
    let v = state();
    assert_eq!(v["refresh_state"], "waiting_refresh");
    assert_eq!(v["delivered_digest"], "");
    assert_eq!(v["agent_kind"], "claude");
    assert_eq!(v["supports_refresh"], true);
    assert_eq!(v["sent_digest"], v["current_digest"]);
    ack(&mut raw, 1);
    assert_eq!(state()["refresh_state"], "fresh");
    sb.aca(&["plugin", "gateway", "off", "alpha", "--session", &id]);
    assert_eq!(read(&mut raw)["method"], "notifications/tools/list_changed");
    assert_eq!(state()["refresh_state"], "waiting_refresh");
    assert_eq!(list(&mut raw, 2), json!([]));
    assert_eq!(state()["refresh_state"], "waiting_refresh");
    ack(&mut raw, 1);
    assert_eq!(state()["refresh_state"], "waiting_refresh");
    ack(&mut raw, 2);
    assert_eq!(state()["refresh_state"], "fresh");
    drop(raw);
    assert!(sb.until(|| status(&gw)["clients"] == json!([])));
    let cfg = sb.home.join("config/config.toml");
    write(&cfg, &fs::read_to_string(&cfg).unwrap().replace("kind='claude'", "kind='codex'"));
    sb.aca(&["plugin", "gateway", "on", "alpha", "--session", &id]);
    let mut codex = GwConn::open_v2(&sb, &id);
    assert_eq!(codex.tools(), ["alpha__run"]);
    assert!(sb.until(|| state()["refresh_state"] == "fresh"));
    assert_eq!(state()["agent_kind"], "codex");
    assert_eq!(state()["supports_refresh"], false);
    sb.aca(&["plugin", "gateway", "off", "alpha", "--session", &id]);
    assert_eq!(state()["refresh_state"], "restart_required");
    rejected(&mut codex, "alpha__run", &id);
    codex.close();
}

fn gone(sb: &Sandbox, server: &str) -> bool {
    let pid = fs::read_to_string(sb.home.join(format!("{server}-starts"))).unwrap();
    !Command::new("kill").args(["-0", pid.lines().last().unwrap()]).stderr(Stdio::null()).status().unwrap().success()
}

#[test]
fn listing_and_ping_do_not_renew_idle_and_a_lease_protects_the_child() {
    let sb = setup(&["short", "always"]);
    let gw = timed(&sb, 10, 400);
    let mut c = GwConn::open(&sb, "");
    assert!(c.tools().contains(&"short__run".into()));
    write(&sb.home.join("hold"), "");
    c.say(json!({"id":5,"method":"tools/call","params":{"name":"short__run"}}));
    assert!(sb.until(|| count(&sb, "short-calls") == 1));
    std::thread::sleep(Duration::from_millis(650));
    assert_eq!(instance(&gw, "short")["in_flight_leases"], 1);
    assert!(!gone(&sb, "short"));
    fs::remove_file(sb.home.join("hold")).unwrap();
    assert_eq!(c.rx.recv_timeout(Duration::from_secs(3)).unwrap()["id"], 5);
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(850) {
        assert!(c.tools().contains(&"short__run".into()));
        assert_eq!(c.ask(3, "ping", json!({}))["result"], json!({}));
        std::thread::sleep(Duration::from_millis(50));
    }
    let short = instance(&gw, "short");
    assert_eq!(short["in_flight_leases"], 0);
    assert_eq!(short["attached_conns"], 1);
    assert_eq!(short["process_state"], "stopped");
    assert_eq!(short["schema_state"], "valid");
    assert!(gone(&sb, "short") && !gone(&sb, "always"));
    assert_eq!(count(&sb, "short-starts"), 1);
    assert_eq!(c.call(6, "short__run"), "short");
    c.close();
}

#[test]
fn unreferenced_shared_and_project_keep_warm_even_with_active_idle_disabled() {
    let sb = setup(&["shared", "project", "session"]);
    let id = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    let gw = timed(&sb, 10, 450);
    let mut c = GwConn::open(&sb, &id);
    assert_eq!(c.tools().len(), 3);
    assert_eq!(instance(&gw, "project")["project_root"], sb.home.join("proj").canonicalize().unwrap().to_str().unwrap());
    c.close();
    assert!(sb.until(|| gone(&sb, "session")));
    for name in ["shared", "project"] {
        let entry = instance(&gw, name);
        assert_eq!(entry["attached_conns"], 0);
        assert_eq!(entry["process_state"], "ready");
        assert!(!gone(&sb, name));
    }
    assert!(sb.until(|| gone(&sb, "shared") && gone(&sb, "project")));
    assert!(status(&gw)["pid"].is_number());
}

#[test]
fn natural_global_idle_expires_before_warm_keep_but_never_during_a_long_call() {
    let sb = setup(&["shared"]);
    let mut gw = timed(&sb, 1, 800);
    let mut c = GwConn::open(&sb, "");
    assert_eq!(c.tools(), ["shared__run"]);
    write(&sb.home.join("hold"), "");
    c.say(json!({"id":7,"method":"tools/call","params":{"name":"shared__run"}}));
    assert!(sb.until(|| count(&sb, "shared-calls") == 1));
    std::thread::sleep(Duration::from_millis(1150));
    assert_eq!(instance(&gw, "shared")["in_flight_leases"], 1);
    assert!(!gone(&sb, "shared"));
    fs::remove_file(sb.home.join("hold")).unwrap();
    assert_eq!(c.rx.recv_timeout(Duration::from_secs(3)).unwrap()["id"], 7);
    let start = Instant::now();
    c.close();
    assert_eq!(instance(&gw, "shared")["attached_conns"], 0);
    assert!(!gone(&sb, "shared"));
    assert!(sb.until(|| !sb.home.join("state/gateway/gw.pid").exists()));
    assert!(start.elapsed() >= Duration::from_millis(750) && start.elapsed() < Duration::from_millis(1600));
    assert!(gw.1.wait().unwrap().success());
    assert!(gone(&sb, "shared") && !sb.home.join("state/gateway/gw.sock").exists());
}

#[test]
fn blocked_stdout_keeps_the_relay_from_acknowledging_an_unflushed_list() {
    let sb = sandbox();
    fs::create_dir_all(sb.home.join("state/gateway")).unwrap();
    let listener = UnixListener::bind(sb.home.join("state/gateway/gw.sock")).unwrap();
    let mut child = sb.cmd().args(["plugin", "gateway", "connect"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let (socket, _) = listener.accept().unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut gateway = BufReader::new(socket);
    assert_eq!(read(&mut gateway)["aca_hello"], 2);
    writeln!(gateway.get_mut(), "{}", json!({"aca_hello_ack":2,"ok":true})).unwrap();
    writeln!(child.stdin.as_mut().unwrap(), "{}", json!({"id":"list","method":"tools/list"})).unwrap();
    assert_eq!(read(&mut gateway)["id"], "list");
    let large = json!({"jsonrpc":"2.0","id":"list","result":{"tools":[{"name":"a","description":"x".repeat(1024*1024)}]}});
    let line = format!("{large}\n");
    gateway.get_mut().write_all(line.as_bytes()).unwrap();
    gateway.get_ref().set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let err = gateway.read_line(&mut String::new()).unwrap_err();
    assert!(matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut));
    let mut received = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut received).unwrap();
    assert_eq!(received, line);
    gateway.get_ref().set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    assert_eq!(read(&mut gateway), json!({"aca_listed_ack":2,"id":"list"}));
    drop(gateway);
    assert!(child.wait().unwrap().success());
}

#[test]
fn linked_mcp_cache_tracks_real_manifest_command_settings_and_version() {
    let sb = setup(&[]);
    let plugin = sb.home.join("provider");
    let manifest = plugin.join("aca-plugin.toml");
    let source = format!(
        r#"id="t.provider"
name="Provider"
version="1"
[agent.mcp]
lazy=true
idle_minutes=0
command=["python3", {:?}, "first"]
"#,
        sb.home.join("resource.py")
    );
    write(&manifest, &source);
    sb.aca(&["plugin", "link", plugin.to_str().unwrap()]);
    let gw = Gateway::start(&sb);
    let mut c = GwConn::open(&sb, "");
    assert_eq!(c.tools(), ["t-provider__run"]);
    restart(&gw, "t-provider");
    assert_eq!(c.tools(), ["t-provider__run"]);
    assert_eq!(count(&sb, "first-starts"), 1);
    let version = source.replace("version=\"1\"", "version=\"2\"");
    write(&manifest, &version);
    assert_eq!(c.tools(), ["t-provider__run"]);
    assert_eq!(count(&sb, "first-starts"), 2);
    let decl = sb.home.join("config/plugins.toml");
    let text = fs::read_to_string(&decl).unwrap();
    write(&decl, &format!("{text}\n[plugins.\"t.provider\".settings]\nkey='settings-canary'\n"));
    assert_eq!(c.tools(), ["t-provider__run"]);
    assert_eq!(count(&sb, "first-starts"), 3);
    assert!(cache(&sb).iter().all(|p| !fs::read_to_string(p).unwrap().contains("settings-canary")));
    write(&manifest, &version.replace("\"first\"", "\"second\""));
    assert_eq!(c.tools(), ["t-provider__run"]);
    assert_eq!(c.call(9, "t-provider__run"), "second");
    c.close();
}
