//! Exercise the relay and the wire protocol against a private gateway.

mod hardening;
mod resources;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use aca_core::runtime::{PendingMount, SessionMountRecord};
use serde_json::{Value, json};

use super::{GwConn, Sandbox, add_config, at_home, write};

fn sandbox() -> Sandbox {
    // Keep the raw socket path below sockaddr_un's limit even on macOS.
    let socket = format!("aca-auth-{}", aca_core::paths::short_id());
    let home = std::path::Path::new("/tmp").join(&socket);
    fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
    fs::create_dir(home.join("proj")).unwrap();
    write(&home.join("agent.sh"), "echo ready\nexec sleep 600\n");
    write(
        &home.join("config/config.toml"),
        &format!("[tools.fake]\nkind='claude'\nprogram_status=false\ncmd=['/bin/sh', '{}/agent.sh']\n", home.display()),
    );
    Sandbox { home, socket }
}

struct Gateway<'a>(&'a Sandbox, Child);

impl<'a> Gateway<'a> {
    fn start(sb: &'a Sandbox) -> Self {
        let child = sb.cmd().args(["plugin", "gateway", "serve"]).stdin(Stdio::null()).spawn().unwrap();
        let server = Self(sb, child);
        assert!(sb.until(|| sb.home.join("state/gateway/gw.pid").exists()));
        server
    }

    fn send(&self, msg: Value) -> BufReader<UnixStream> {
        let mut socket = UnixStream::connect(self.0.home.join("state/gateway/gw.sock")).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        writeln!(socket, "{msg}").unwrap();
        BufReader::new(socket)
    }

    fn v2(&self, id: &str, generation: u64, token: &str, allowed: bool) -> BufReader<UnixStream> {
        let mut stream = self.send(json!({"aca_hello":2, "session":id, "run_gen":generation, "instance_token":token,
            "backend":"tmux", "backend_endpoint":self.0.socket, "router_shift":"", "pid":std::process::id()}));
        let ack = read(&mut stream);
        assert_eq!(ack["aca_hello_ack"], 2);
        assert_eq!(ack["ok"], allowed);
        if !allowed {
            assert!(ack["error"].is_string());
            closed(&mut stream);
        }
        stream
    }

    fn no_legacy(&self, id: &str) {
        closed(&mut self.send(json!({"session":id, "pid":1})));
    }
}

impl Drop for Gateway<'_> {
    fn drop(&mut self) {
        if !self.0.run(&["plugin", "gateway", "stop"]).status.success() {
            let _ = self.1.kill();
        }
        let _ = self.1.wait();
    }
}

fn read(stream: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    stream.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn closed(stream: &mut BufReader<UnixStream>) {
    assert_eq!(stream.read_line(&mut String::new()).unwrap(), 0);
}

fn disconnected(client: GwConn) {
    loop {
        match client.rx.recv_timeout(Duration::from_secs(3)) {
            Ok(msg) => assert_eq!(msg["method"], "notifications/tools/list_changed"),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(_) => panic!("relay stayed connected"),
        }
    }
    client.close();
}

fn sidecar(sb: &Sandbox, id: &str) -> std::path::PathBuf {
    sb.home.join(format!("state/mounts/{id}.json"))
}

fn record(sb: &Sandbox, id: &str) -> SessionMountRecord {
    serde_json::from_slice(&fs::read(sidecar(sb, id)).unwrap()).unwrap()
}

#[test]
fn a_v2_relay_requires_an_ack_before_forwarding_any_mcp_input() {
    let sb = sandbox();
    fs::create_dir_all(sb.home.join("state/gateway")).unwrap();
    let listener = UnixListener::bind(sb.home.join("state/gateway/gw.sock")).unwrap();
    let mut child = sb
        .cmd()
        .args(["plugin", "gateway", "connect"])
        .env("ACA_SESSION_ID", "abc")
        .env("ACA_RUN_GEN", "3")
        .env("ACA_INSTANCE_TOKEN", "canary")
        .env("ACA_BACKEND", "tmux")
        .env("ACA_ROUTER_SHIFT", "shift")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{}", json!({"method":"tools/list","id":1})).unwrap();
    let (socket, _) = listener.accept().unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    let mut stream = BufReader::new(socket);
    let hello = read(&mut stream);
    assert_eq!(hello["aca_hello"], 2);
    assert_eq!(hello["session"], "abc");
    assert_eq!(hello["run_gen"], 3);
    assert!(hello["instance_token"] == "canary");
    assert_eq!(hello["backend"], "tmux");
    assert_eq!(hello["backend_endpoint"], sb.socket);
    assert_eq!(hello["router_shift"], "shift");
    // An old gateway consumes the first line and waits for MCP without acknowledging it.
    closed(&mut stream);
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success() && out.stdout.is_empty());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("v2") && !err.contains("canary"));
}

#[test]
fn relay_drains_the_last_reply_and_exits_even_if_the_gateway_keeps_the_socket_open() {
    let sb = sandbox();
    fs::create_dir_all(sb.home.join("state/gateway")).unwrap();
    let listener = UnixListener::bind(sb.home.join("state/gateway/gw.sock")).unwrap();
    let mut child = sb
        .cmd()
        .args(["plugin", "gateway", "connect"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{}", json!({"id":1,"method":"tools/list"})).unwrap();
    let (socket, _) = listener.accept().unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    let mut stream = BufReader::new(socket);
    assert_eq!(read(&mut stream)["aca_hello"], 2);
    writeln!(stream.get_mut(), "{}", json!({"aca_hello_ack":2,"ok":true})).unwrap();
    assert_eq!(read(&mut stream)["method"], "tools/list");
    let reply = json!({"id":1,"result":{"tools":[]}});
    writeln!(stream.get_mut(), "{reply}").unwrap();
    assert_eq!(read(&mut stream), json!({"aca_listed_ack":2,"id":1}));
    closed(&mut stream);
    assert!(sb.until(|| child.try_wait().unwrap().is_some()));
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&output.stdout).unwrap(), reply);
}

#[test]
fn admission_is_exact_and_pending_does_not_replace_committed_until_confirmed() {
    let sb = sandbox();
    sb.aca(&["plugin", "install", "aca.gateway"]);
    let id = sb.aca(&["new", "fake", &sb.proj(), "--hold", "-t", "unique-title"]);
    let gw = Gateway::start(&sb);
    let mut legacy = gw.send(json!({"session":id, "pid":1}));
    writeln!(legacy.get_mut(), "{}", json!({"id":7, "method":"ping"})).unwrap();
    assert_eq!(read(&mut legacy)["id"], 7);
    closed(&mut gw.send(json!({"session":id,"run_gen":1,"instance_token":"not-v1"})));
    let mut wrong_version = gw.send(json!({"aca_hello":3,"session":id}));
    assert_eq!(read(&mut wrong_version)["ok"], false);
    closed(&mut wrong_version);
    for bad in ["missing", "unique-title", &id[..4]] {
        gw.no_legacy(bad);
        gw.v2(bad, 1, "unknown", false);
    }
    let path = sidecar(&sb, &id);
    let held = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    gw.no_legacy(&id);
    fs::write(&path, "{").unwrap();
    gw.no_legacy(&id);
    fs::write(&path, &held).unwrap();
    sb.aca(&["start", &id]);
    closed(&mut legacy);
    let mut r = record(&sb, &id);
    let c = r.committed.clone().unwrap();
    let next = c.run_gen + 1;
    gw.no_legacy(&id);
    gw.v2(&id, 0, &c.instance_token, false);
    gw.v2(&id, c.run_gen, "", false);
    gw.v2(&id, c.run_gen, "wrong", false);
    gw.v2(&id, next, &c.instance_token, false);
    r.pending = Some(PendingMount {
        attempt_id: "attempt".into(),
        run_gen: next,
        instance_token: "pending".into(),
        receipt: c.receipt.clone(),
        backend_kind: "tmux".into(),
        ..Default::default()
    });
    let save = |r: &SessionMountRecord| fs::write(&path, serde_json::to_vec(r).unwrap()).unwrap();
    save(&r);
    let mut old = gw.v2(&id, c.run_gen, &c.instance_token, true);
    let mut pending = GwConn::open_v2(&sb, &id);
    assert!(pending.ask(8, "tools/list", json!({}))["result"]["tools"].is_array());
    pending.close();
    r.pending.as_mut().unwrap().attempt_id.clear();
    save(&r);
    gw.v2(&id, next, "pending", false);
    let p = r.pending.as_mut().unwrap();
    p.attempt_id = "active".into();
    p.run_gen = c.run_gen;
    save(&r);
    gw.v2(&id, c.run_gen, "pending", false);
    r.pending.as_mut().unwrap().run_gen = next;
    save(&r);
    let mut pending = gw.v2(&id, next, "pending", true);
    let mut revoke = gw.send(json!({"aca":"ctl","cmd":"revoke","session":id,"run_gen":next,"instance_token":"pending"}));
    assert_eq!(read(&mut revoke)["ok"], true);
    closed(&mut pending);
    writeln!(old.get_mut(), "{}", json!({"id":9,"method":"ping"})).unwrap();
    assert_eq!(read(&mut old)["id"], 9);
    // Even restoring an unstarted record cannot undo the durable v1 ban.
    fs::write(&path, &held).unwrap();
    gw.no_legacy(&id);
    writeln!(old.get_mut(), "{}", json!({"id":2,"method":"tools/call","params":{"name":"missing"}})).unwrap();
    assert!(read(&mut old)["error"]["message"].is_string());
    closed(&mut old);
    fs::remove_file(&path).unwrap();
    gw.no_legacy(&id);
    gw.v2(&id, c.run_gen, &c.instance_token, false);
    fs::write(&path, "{").unwrap();
    gw.no_legacy(&id);
    gw.v2(&id, c.run_gen, &c.instance_token, false);
}

fn server(sb: &Sandbox, name: &str, settings: &str) {
    let script = sb.home.join("down.py");
    write(
        &script,
        r#"import json, os, sys
from pathlib import Path
home = Path(os.environ['ACA_HOME'])
for line in sys.stdin:
    msg = json.loads(line)
    method = msg['method']
    if method == 'notifications/initialized':
        continue
    if method == 'notifications/cancelled':
        (home / ('cancelled-' + str(msg['params']['requestId']))).touch()
        continue
    result = {}
    if method == 'tools/list':
        result = {'tools': [{'name':'ping'}, {'name':'wait'}]}
    if method == 'tools/call':
        if msg['params']['name'] == 'wait':
            session = msg['params']['_meta']['dev.aca/session']
            (home / ('waiting-' + session)).write_text(str(msg['id']))
            continue
        result = {'content': [{'type':'text', 'text':'pong'}]}
    print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':result}), flush=True)
"#,
    );
    add_config(sb, &format!("\n[mcps.{name}]\ncommand='python3'\nargs=[{script:?}]\nvia='gateway'\n{settings}\n"));
}

#[test]
fn revoke_cancels_only_the_matching_call_and_survives_gateway_restart() {
    let sb = sandbox();
    sb.aca(&["plugin", "install", "aca.gateway"]);
    server(&sb, "shared", "global=true");
    server(&sb, "local", "global=true\nscope='session'");
    let a = sb.aca(&["new", "fake", &sb.proj()]);
    let b = sb.aca(&["new", "fake", &sb.proj()]);
    let gw = Gateway::start(&sb);
    let mut first = GwConn::open_v2(&sb, &a);
    let peer = GwConn::open_v2(&sb, &a);
    let mut other = GwConn::open_v2(&sb, &b);
    for c in [&mut first, &mut other] {
        assert!(c.tools().contains(&"shared__wait".into()));
        c.say(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"shared__wait"}}));
    }
    let waiting = |id: &str| sb.home.join(format!("waiting-{id}"));
    assert!(sb.until(|| [&a, &b].iter().all(|s| fs::read_to_string(waiting(s)).is_ok_and(|t| !t.is_empty()))));
    let cancelled = |id: &str| sb.home.join(format!("cancelled-{}", fs::read_to_string(waiting(id)).unwrap()));
    let run = record(&sb, &a).committed.unwrap();
    let mut ctl = gw.send(json!({"aca":"ctl","cmd":"revoke","session":a,"run_gen":run.run_gen,"instance_token":run.instance_token}));
    assert_eq!(read(&mut ctl)["ok"], true);
    assert!(sb.until(|| cancelled(&a).exists()));
    assert!(!cancelled(&b).exists());
    disconnected(first);
    disconnected(peer);
    assert_eq!(other.call(5, "local__ping"), "pong");
    assert!(sb.until(|| {
        let status = read(&mut gw.send(json!({"aca":"ctl","cmd":"status"})));
        !status["servers"].as_array().unwrap().iter().any(|server| server["session"] == a)
    }));
    gw.v2(&a, run.run_gen, &run.instance_token, false);
    other.close();
    drop(gw);
    let gw = Gateway::start(&sb);
    gw.v2(&a, run.run_gen, &run.instance_token, false);
    let records = fs::read_to_string(sb.home.join("state/gateway/revoked.json")).unwrap();
    assert!(!records.contains(&run.instance_token));
}

#[test]
fn archive_keeps_switches_and_release_rejects_both_generations_after_adoption() {
    let sb = sandbox();
    sb.aca(&["plugin", "install", "aca.gateway"]);
    server(&sb, "shared", "global=true");
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let old = record(&sb, &id).committed.unwrap();
    let off = sb.home.join(format!("state/gateway/off/{id}.json"));
    write(&off, r#"["tools"]"#);
    let gw = Gateway::start(&sb);
    let before = GwConn::open_v2(&sb, &id);
    sb.aca(&["archive", &id]);
    disconnected(before);
    assert_eq!(fs::read_to_string(&off).unwrap(), r#"["tools"]"#);
    gw.no_legacy(&id);
    gw.v2(&id, old.run_gen, &old.instance_token, false);
    sb.aca(&["unarchive", &id]);
    gw.v2(&id, old.run_gen, &old.instance_token, false);
    // macOS hides /bin/sleep's environment, so adopt needs a non-system process to recover ACA_SESSION_ID.
    let src = sb.home.join("claude.rs");
    write(&src, "fn main() { println!(\"ready\"); std::thread::sleep(std::time::Duration::from_secs(600)); }\n");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let built = Command::new(rustc).args(["-Ccodegen-units=1", "-o"]).arg(sb.home.join("claude")).arg(src).status().unwrap();
    assert!(built.success());
    write(&sb.home.join("agent.sh"), "exec \"$ACA_HOME/claude\" \"$@\"\n");
    sb.aca(&["start", &id]);
    let pane = sb.json(&["show", &id, "--json"])["pane"].as_str().unwrap().to_string();
    assert!(sb.wait_screen(&pane, "ready").contains("ready"));
    let mut live = GwConn::open_v2(&sb, &id);
    sb.aca(&["unarchive", &id]);
    assert!(live.ask(4, "tools/list", json!({}))["result"]["tools"].is_array());
    let mut r = record(&sb, &id);
    let c = r.committed.clone().unwrap();
    r.pending = Some(PendingMount {
        attempt_id: "next".into(),
        run_gen: c.run_gen + 1,
        instance_token: "other".into(),
        receipt: c.receipt.clone(),
        ..Default::default()
    });
    fs::write(sidecar(&sb, &id), serde_json::to_vec(&r).unwrap()).unwrap();
    let pending = GwConn::open_v2(&sb, &id);
    live.say(json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"shared__wait"}}));
    let waiting = sb.home.join(format!("waiting-{id}"));
    assert!(sb.until(|| fs::read_to_string(&waiting).is_ok_and(|t| !t.is_empty())));
    let cancelled = sb.home.join(format!("cancelled-{}", fs::read_to_string(waiting).unwrap()));
    sb.aca(&["release", &id]);
    assert!(sb.until(|| cancelled.exists()));
    disconnected(live);
    disconnected(pending);
    assert!(!off.exists() && !sidecar(&sb, &id).exists());
    let said = at_home(&sb, &["adopt", &pane, "--as", "fake"]);
    assert!(said.contains(&id), "{said}");
    assert_eq!(sb.json(&["show", &id, "--json"])["id"], id.as_str(), "{said}");
    gw.no_legacy(&id);
    gw.v2(&id, c.run_gen, &c.instance_token, false);
    gw.v2(&id, c.run_gen + 1, "other", false);
    // A stale sidecar restored after release cannot resurrect either credential.
    fs::write(sidecar(&sb, &id), serde_json::to_vec(&r).unwrap()).unwrap();
    gw.v2(&id, c.run_gen, &c.instance_token, false);
    gw.v2(&id, c.run_gen + 1, "other", false);
}

fn changed(client: &GwConn) {
    let msg = client.rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(msg["method"], "notifications/tools/list_changed");
}

#[test]
fn move_and_rex_transfer_failure_broadcast_after_commit_and_cached_calls_lose_access() {
    let sb = sandbox();
    sb.aca(&["plugin", "install", "aca.gateway"]);
    server(&sb, "team", "");
    let plugin = sb.home.join("tools");
    write(
        &plugin.join("aca-plugin.toml"),
        r#"id="t.access"
name="Access"
version="1"
[[commands]]
id="ping"
title="Ping"
command=["echo","okay"]
expose=["agent"]
[[commands]]
id="other"
title="Other"
command=["echo","second"]
expose=["agent"]
"#,
    );
    sb.aca(&["plugin", "link", plugin.to_str().unwrap()]);
    let id = sb.aca(&["new", "fake", &sb.proj(), "-g", "project", "--hold"]);
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    assert_eq!(db.execute(r#"update groups set mounts='{"mcps":["team"]}' where path='project'"#, []).unwrap(), 1);
    let gw = Gateway::start(&sb);
    let mut unbound = GwConn::open(&sb, "");
    assert!(!unbound.tools().iter().any(|n| n.starts_with("team__") || n.starts_with("aca-router__")));
    unbound.close();
    let mut client = GwConn::open(&sb, &id);
    assert!(client.tools().contains(&"team__ping".into()));
    assert_eq!(client.call(3, "team__ping"), "pong");
    assert_eq!(client.call(4, "t-access__ping"), "okay");
    sb.aca(&["move", &id, "elsewhere"]);
    changed(&client);
    let denied = |c: &mut GwConn, name: &str| {
        let reply = c.ask(5, "tools/call", json!({"name":name,"arguments":{}}));
        assert!(reply["error"]["message"].is_string(), "{reply}");
    };
    denied(&mut client, "team__ping");

    // Fail the actual window move after the database has committed.
    let rex = sb.home.join("rex");
    write(
        &rex,
        r#"#!/bin/sh
case "$*" in
  *"window move"*) echo "transfer failed" >&2; exit 1 ;;
  *'"label":"project"'*) echo '"to"' ;;
  *) echo '{"sessions":[{"session_id":"from","windows":[{"window_id":"win","blocks":[{"block_id":"block"}]}]}]}' ;;
esac
"#,
    );
    fs::set_permissions(&rex, fs::Permissions::from_mode(0o700)).unwrap();
    write(&sb.home.join(format!("state/run/{id}.json")), r#"{"backend":{"kind":"rex","pane":"block"}}"#);
    let moved = sb.cmd().env("ACA_BACKEND", "rex").env("REX_BIN_DIR", &sb.home).args(["move", &id, "project"]).output().unwrap();
    assert!(!moved.status.success() && String::from_utf8_lossy(&moved.stderr).contains("transfer failed"));
    changed(&client);
    assert_eq!(client.call(6, "team__ping"), "pong");
    sb.aca(&["plugin", "gateway", "off", "tools", "--session", &id]);
    denied(&mut client, "t-access__ping");
    sb.aca(&["plugin", "gateway", "on", "tools", "--session", &id]);
    let decl = sb.home.join("config/plugins.toml");
    let text = fs::read_to_string(&decl).unwrap().replace("[plugins.\"t.access\"]", "[plugins.\"t.access\"]\ntools=['other']");
    write(&decl, &text);
    denied(&mut client, "t-access__ping");
    assert_eq!(client.call(7, "t-access__other"), "second");
    let cfg = sb.home.join("config/config.toml");
    let text = fs::read_to_string(&cfg).unwrap().replace("via='gateway'", "via='gateway'\nagents=['fake:work']");
    write(&cfg, &text);
    denied(&mut client, "team__ping");
    assert_eq!(db.execute("update sessions set account='work' where id=?1", [&id]).unwrap(), 1);
    assert_eq!(client.call(8, "team__ping"), "pong");
    sb.aca(&["group", "router", "project", &id]);
    denied(&mut client, "team__ping");
    denied(&mut client, "t-access__other");
    sb.aca(&["release", &id]);
    disconnected(client);
    gw.no_legacy(&id);
    let banned: bool = db.query_row("select exists(select 1 from v1_forbidden where session_id=?1)", [&id], |row| row.get(0)).unwrap();
    assert!(banned);
}
