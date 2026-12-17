//! Real processes and raw connections exercise the gateway's queue and isolation boundaries.
use super::*;
use crate::git;
use std::path::Path;
use std::time::Instant;

fn setup() -> Sandbox {
    assert!(Command::new("tmux").arg("-V").status().unwrap().success());
    let sb = sandbox();
    sb.aca(&["plugin", "install", "aca.gateway"]);
    write(&sb.home.join("probe.py"), include_str!("probe.py"));
    sb
}

fn probe(sb: &Sandbox, name: &str, scope: &str) {
    let script = sb.home.join("probe.py");
    add_config(
        sb,
        &format!(
            r#"
[mcps.{name}]
command="python3"
args=[{script:?},"argument-canary"]
scope="{scope}"
global=true
[mcps.{name}.env]
LABEL="explicit"
ACA_SESSION_ID="spoof"
ACA_INSTANCE_TOKEN="spoof"
ACA_RUN_GEN="spoof"
ACA_BACKEND="spoof"
ACA_TMUX_SOCKET="spoof"
ACA_HOME="/spoof"
ACA_BIN="/spoof"
ACA_GATEWAY_TOOLS="spoof"
ACA_ROUTER_GROUP="spoof"
ACA_ROUTER_SHIFT="spoof"
ACA_PLUGIN_ROOT="spoof"
ACA_PLUGIN_DIR="spoof"
TERN_PANE="spoof"
TERN_SOCK="spoof"
REX_SESSION="spoof"
"#
        ),
    );
}

fn ctl(gw: &Gateway, cmd: &str, server: &str) -> Value {
    read(&mut gw.send(json!({"aca":"ctl","cmd":cmd,"server":server})))
}

fn call(id: u64, name: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":{}}})
}

fn cancel(id: u64) -> Value {
    json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}})
}

fn receive(c: &GwConn) -> Value {
    loop {
        let v = c.rx.recv_timeout(Duration::from_secs(10)).unwrap();
        if v.get("id").is_some() {
            return v;
        }
        assert_eq!(v["method"], "notifications/tools/list_changed");
    }
}

fn inspect(c: &mut GwConn, name: &str) -> Value {
    serde_json::from_str(&c.call(10, &format!("{name}__info"))).unwrap()
}

#[test]
fn worktrees_pool_project_servers_and_separate_resource_dirs_and_verified_environments() {
    let sb = setup();
    let repo = Path::new(&sb.home).join("proj");
    let sub = repo.join("sub");
    fs::create_dir(&sub).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "base"]);
    let linked = sb.home.join("linked");
    git(&repo, &["worktree", "add", "--detach", linked.to_str().unwrap()]);
    for scope in ["project", "session", "shared"] {
        probe(&sb, scope, scope);
    }
    let plugin = sb.home.join("plugin");
    write(
        &plugin.join("aca-plugin.toml"),
        &format!(
            r#"id="probe"
name="Probe"
version="1"
[agent.mcp]
scope="project"
command=["python3", {:?}]
"#,
            sb.home.join("probe.py")
        ),
    );
    sb.aca(&["plugin", "link", plugin.to_str().unwrap()]);
    let new = |dir: &Path| sb.aca(&["new", "fake", dir.to_str().unwrap()]);
    let (a, b, c) = (new(&repo), new(&sub), new(&linked));
    let child = sb
        .cmd()
        .args(["plugin", "gateway", "serve"])
        .current_dir(&repo)
        .env("TEST_REPO_SECRET", "secret")
        .env("ACA_SESSION_ID", &a)
        .env("ACA_INSTANCE_TOKEN", "spoof")
        .env("ACA_ROUTER_GROUP", "spoof")
        .spawn()
        .unwrap();
    let gw = Gateway(&sb, child);
    assert!(sb.until(|| sb.home.join("state/gateway/gw.pid").exists()));
    let mut first = GwConn::open_v2(&sb, &a);
    let mut second = GwConn::open_v2(&sb, &b);
    let mut other = GwConn::open_v2(&sb, &c);
    for client in [&mut first, &mut second, &mut other] {
        assert!(client.tools().contains(&"project__info".into()));
    }
    let first_info = inspect(&mut first, "project");
    let second_info = inspect(&mut second, "project");
    let other_info = inspect(&mut other, "project");
    assert_eq!(first_info["pid"], second_info["pid"]);
    assert_ne!(first_info["pid"], other_info["pid"]);
    let plugin_info = inspect(&mut second, "probe");
    for (info, root) in [(&first_info, &repo), (&second_info, &repo), (&other_info, &linked), (&plugin_info, &repo)] {
        let root = root.canonicalize().unwrap();
        assert_eq!(info["cwd"], root.to_str().unwrap());
        assert_eq!(info["roots"][0]["uri"], format!("file://{}", root.display()));
        assert_eq!(info["session"], "");
        assert_eq!(info["socket"], "");
    }
    assert_eq!(plugin_info["plugin"], plugin.canonicalize().unwrap().to_str().unwrap());
    assert_eq!(plugin_info["plugin"], plugin_info["root"]);
    let shared = inspect(&mut second, "shared");
    assert_eq!(shared["cwd"], sb.home.join("state/gateway").canonicalize().unwrap().to_str().unwrap());
    assert_eq!(shared["session"], "");
    assert_eq!(shared["roots"], json!([]));
    let local = inspect(&mut second, "session");
    assert_eq!(local["cwd"], sub.canonicalize().unwrap().to_str().unwrap());
    assert_eq!(local["session"], b);
    assert_eq!(local["backend"], "tmux");
    assert_eq!(local["socket"], sb.socket);
    assert_eq!(local["gateway"], "1");
    let run = record(&sb, &b).committed.unwrap();
    assert!(local["token"] == run.instance_token);
    assert_eq!(local["gen"], run.run_gen.to_string());
    for info in [&local, &shared, &second_info] {
        assert_eq!(info["label"], "explicit");
        assert_eq!(info["secret"], "");
        assert!(!info.to_string().contains("spoof"));
        assert_eq!(info["home"], sb.home.to_str().unwrap());
        assert!(info["path"].as_str().unwrap().contains("no-discord"));
        assert_eq!(info["caller"], b);
    }
    let mut none = GwConn::open(&sb, "");
    assert_eq!(none.tools(), ["shared__info", "shared__wait", "shared__freeze", "shared__flood"]);
    none.close();
    let status = ctl(&gw, "status", "");
    assert_eq!(status["servers"].as_array().unwrap().iter().filter(|s| s["name"] == "project").count(), 2);
    for log in fs::read_dir(sb.home.join("state/gateway/logs")).unwrap() {
        let text = fs::read_to_string(log.unwrap().path()).unwrap();
        assert!(!text.contains("canary") && !text.contains(&run.instance_token));
    }
    first.close();
    second.close();
    other.close();
}

#[test]
fn queued_startup_rechecks_access_and_cancellation_before_forwarding() {
    let sb = setup();
    probe(&sb, "team", "project");
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let gw = Gateway::start(&sb);
    let mut client = GwConn::open_v2(&sb, &id);
    assert!(client.tools().contains(&"team__wait".into()));
    let hold = sb.home.join("hold");
    for mode in ["cancel", "off", "group", "identity"] {
        fs::remove_file(sb.home.join("started")).unwrap();
        write(&hold, "");
        assert_eq!(ctl(&gw, "restart", "team")["restarted"], 1);
        client.say(call(20, "team__wait"));
        assert!(sb.until(|| sb.home.join("started").exists()));
        match mode {
            "cancel" => client.say(cancel(20)),
            "off" => write(&sb.home.join(format!("state/gateway/off/{id}.json")), r#"["team"]"#),
            "group" => {
                sb.aca(&["move", &id, "another"]);
            }
            _ => fs::remove_file(sidecar(&sb, &id)).unwrap(),
        }
        assert_eq!(client.ask(21, "ping", json!({}))["result"], json!({}));
        fs::remove_file(&hold).unwrap();
        if mode == "cancel" {
            assert!(inspect(&mut client, "team")["pid"].is_number());
        } else {
            let reply = receive(&client);
            assert_eq!(reply["id"], 20);
            assert_eq!(reply["error"]["code"], -32001);
            if mode == "off" {
                fs::remove_file(sb.home.join(format!("state/gateway/off/{id}.json"))).unwrap();
            }
        }
        assert!(!sb.home.join("called-wait").exists());
    }
    disconnected(client);
}

fn gone(pid: &str) -> bool {
    !Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status().unwrap().success()
}

#[test]
fn full_pipe_times_out_reaps_a_stubborn_process_and_finishes_each_waiter_once() {
    let sb = setup();
    probe(&sb, "stuck", "shared");
    let gw = Gateway::start(&sb);
    let mut client = GwConn::open(&sb, "");
    client.tools();
    client.say(call(3, "stuck__freeze"));
    let frozen = sb.home.join("frozen");
    assert!(sb.until(|| fs::read_to_string(&frozen).is_ok_and(|pid| !pid.is_empty())));
    let pid = fs::read_to_string(frozen).unwrap();
    let mut large = call(4, "stuck__info");
    large["params"]["arguments"] = json!({"body":"a".repeat(512*1024)});
    client.say(large);
    client.say(call(5, "stuck__wait"));
    assert_eq!(client.ask(6, "ping", json!({}))["result"], json!({}));
    let mut ids = vec![];
    for _ in 0..3 {
        let r = receive(&client);
        assert_eq!(r["error"]["code"], -32000);
        ids.push(r["id"].as_u64().unwrap());
    }
    ids.sort();
    assert_eq!(ids, [3, 4, 5]);
    assert!(sb.until(|| gone(&pid)));
    assert!(sb.home.join("term").exists());
    assert_eq!(ctl(&gw, "restart", "stuck")["restarted"], 1);
    client.say(call(7, "stuck__info"));
    assert_eq!(receive(&client)["id"], 7);
    assert!(client.rx.try_recv().is_err());
    client.close();
}

#[test]
fn slow_client_is_disconnected_and_loses_its_session_process_while_a_peer_keeps_working() {
    let sb = setup();
    probe(&sb, "mux", "shared");
    probe(&sb, "local", "session");
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let run = record(&sb, &id).committed.unwrap();
    let gw = Gateway::start(&sb);
    let mut peer = GwConn::open(&sb, "");
    peer.tools();
    let mut slow = gw.v2(&id, run.run_gen, &run.instance_token, true);
    writeln!(slow.get_mut(), "{}", json!({"id":1,"method":"tools/list"})).unwrap();
    assert!(read(&mut slow)["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "local__info"));
    let mut flood = call(2, "mux__flood");
    flood["params"]["_meta"] = json!({"progressToken":"user-token"});
    writeln!(slow.get_mut(), "{flood}").unwrap();
    assert!(sb.until(|| sb.home.join("called-flood").exists()));
    let start = Instant::now();
    assert!(inspect(&mut peer, "mux")["pid"].is_number());
    assert!(sb.until(|| {
        let status = ctl(&gw, "status", "");
        status["clients"].as_array().unwrap().len() == 1 && !status["servers"].as_array().unwrap().iter().any(|s| s["session"] == id)
    }));
    assert!(start.elapsed() < Duration::from_secs(3));
    peer.close();
}

fn plugin_tools(sb: &Sandbox) {
    let plugin = sb.home.join("tools");
    write(
        &plugin.join("aca-plugin.toml"),
        r#"id="test"
name="Test"
version="1"
[[commands]]
id="short"
title="Short"
expose=["agent"]
command=["sh","-c",'echo "$ACA_HOME $ACA_SESSION_ID $ACA_BACKEND $ACA_TMUX_SOCKET"; touch "$ACA_HOME/short-$ACA_SESSION_ID"']
[[commands]]
id="screen"
title="Screen"
expose=["agent"]
input="screen"
command=["cat"]
[[commands]]
id="slow"
title="Slow"
expose=["agent"]
args={n="int"}
command=["sh","slow.sh"]
"#,
    );
    write(
        &plugin.join("slow.sh"),
        r#"trap '' TERM
sleep 60 &
echo "$$ $!" > "$ACA_HOME/active-$ACA_ARG_N"
wait
"#,
    );
    sb.aca(&["plugin", "link", plugin.to_str().unwrap()]);
    write(&sb.home.join("agent.sh"), "echo screen-$ACA_SESSION_ID\nexec sleep 600\n");
}

#[test]
fn plugin_commands_and_screen_capture_follow_each_home_and_each_socket() {
    let a = setup();
    let b = setup();
    plugin_tools(&a);
    plugin_tools(&b);
    let first = a.aca(&["new", "fake", &a.proj()]);
    let second = b.aca(&["new", "fake", &b.proj()]);
    let third = a.cmd().env("ACA_TMUX_SOCKET", &b.socket).args(["new", "fake", &a.proj()]).output().unwrap();
    assert!(third.status.success());
    let third = String::from_utf8(third.stdout).unwrap().trim().to_string();
    let ag = Gateway::start(&a);
    let _bg = Gateway::start(&b);
    let mut ca = GwConn::open_v2(&a, &first);
    let mut cb = GwConn::open_v2(&b, &second);
    let run = record(&a, &third).committed.unwrap();
    let mut cmd = a.cmd();
    cmd.env("ACA_BACKEND", "tmux")
        .env("ACA_TMUX_SOCKET", &b.socket)
        .env("ACA_RUN_GEN", run.run_gen.to_string())
        .env("ACA_INSTANCE_TOKEN", &run.instance_token);
    let mut cc = GwConn::connect(cmd, &third);
    for (client, home, socket, id) in
        [(&mut ca, &a.home, &a.socket, &first), (&mut cb, &b.home, &b.socket, &second), (&mut cc, &a.home, &b.socket, &third)]
    {
        assert_eq!(client.call(4, "test__short"), format!("{} {id} tmux {socket}", home.display()));
        let screen = client.call(5, "test__screen");
        assert!(screen.contains(&format!("screen-{id}")), "{screen:?}");
    }
    assert_eq!(ctl(&ag, "restart", "tools")["restarted"], 1);
    assert_eq!(ctl(&ag, "restart", "all")["restarted"], 1);
    assert_eq!(ca.call(6, "test__short"), format!("{} {first} tmux {}", a.home.display(), a.socket));
    ca.close();
    cb.close();
    cc.close();
}

#[test]
fn a_saturated_session_does_not_block_peers_and_cancellation_reaps_the_group_and_queue() {
    let sb = setup();
    plugin_tools(&sb);
    let a = sb.aca(&["new", "fake", &sb.proj()]);
    let b = sb.aca(&["new", "fake", &sb.proj()]);
    let _gw = Gateway::start(&sb);
    let mut busy = GwConn::open_v2(&sb, &a);
    let mut peer = GwConn::open_v2(&sb, &b);
    busy.tools();
    for i in 10..14 {
        let mut req = call(i, "test__slow");
        req["params"]["arguments"] = json!({"n":i});
        busy.say(req);
    }
    let active = |i| sb.home.join(format!("active-{i}"));
    assert!(sb.until(|| (10..14).all(|i| fs::read_to_string(active(i)).is_ok_and(|s| s.split_whitespace().count() == 2))));
    busy.say(call(30, "test__short"));
    busy.say(call(31, "test__short"));
    let start = Instant::now();
    assert!(peer.call(40, "test__short").contains(&b));
    assert!(start.elapsed() < Duration::from_secs(4));
    let marker = sb.home.join(format!("short-{a}"));
    assert!(!marker.exists());
    busy.say(cancel(30));
    let off = sb.home.join(format!("state/gateway/off/{a}.json"));
    write(&off, r#"["tools"]"#);
    busy.say(cancel(10));
    let reply = receive(&busy);
    assert_eq!(reply["id"], 31);
    assert_eq!(reply["error"]["code"], -32001);
    fs::remove_file(off).unwrap();
    for i in 11..14 {
        busy.say(cancel(i));
    }
    for i in 10..14 {
        let pids = fs::read_to_string(active(i)).unwrap();
        assert!(sb.until(|| pids.split_whitespace().all(gone)));
    }
    assert!(!marker.exists());
    assert!(busy.call(32, "test__short").contains(&a));
    assert!(marker.exists());
    busy.close();
    peer.close();
}

#[test]
fn refresh_serializes_registry_updates_and_rechecks_access_before_execution() {
    let sb = setup();
    for name in ["aca.core", "aca.delegate"] {
        sb.aca(&["plugin", "install", name]);
    }
    let config = sb.home.join("config");
    let registry = config.join("plugins.json");
    let mut entries: Vec<Value> = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    for e in &mut entries {
        if e["id"] == "aca.core" || e["id"] == "aca.delegate" {
            e["tools"] = json!(["obsolete"]);
            write(&Path::new(e["path"].as_str().unwrap()).join("extra"), "");
        }
    }
    fs::write(&registry, serde_json::to_vec(&entries).unwrap()).unwrap();
    let lock = fs::OpenOptions::new().append(true).open(config.join("plugins.json.lock")).unwrap();
    lock.lock().unwrap();
    let mut children = ["aca.core", "aca.delegate"].map(|id| sb.cmd().args(["plugin", "gateway", "refresh", id]).spawn().unwrap());
    let root = sb.home.join("data/first-party");
    assert!(sb.until(|| ["core", "delegate"].iter().all(|id| !root.join(id).join("extra").exists())));
    assert!(children.iter_mut().all(|c| c.try_wait().unwrap().is_none()));
    lock.unlock().unwrap();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    for name in ["aca.core", "aca.delegate"] {
        let entry = crate::registered(&sb, name);
        assert_eq!(entry["id"], name);
        assert_ne!(entry["tools"], json!(["obsolete"]));
    }
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let _gw = Gateway::start(&sb);
    let mut client = GwConn::open_v2(&sb, &id);
    assert!(client.tools().contains(&"aca-core__sessions".into()));
    write(&root.join("core/extra"), "");
    lock.lock().unwrap();
    client.say(call(3, "aca-core__sessions"));
    assert!(sb.until(|| !root.join("core/extra").exists()));
    let decl = config.join("plugins.toml");
    let original = fs::read_to_string(&decl).unwrap();
    let header = r#"[plugins."aca.core"]"#;
    assert!(original.contains(header));
    write(&decl, &original.replace(header, &format!("{header}\ntools=['dispatch']")));
    lock.unlock().unwrap();
    assert_eq!(receive(&client)["error"]["code"], -32001);
    client.close();
}

#[test]
fn cold_starts_share_a_global_cap_and_cancel_before_a_permit_is_available() {
    let sb = setup();
    let mut names = vec![];
    for i in 0..8 {
        names.push(format!("cold{i}"));
        probe(&sb, &names[i], "shared");
    }
    probe(&sb, "ninth", "session");
    let a = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    let b = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    write(&sb.home.join(format!("state/gateway/off/{a}.json")), r#"["ninth"]"#);
    write(&sb.home.join(format!("state/gateway/off/{b}.json")), &json!(names).to_string());
    let hold = sb.home.join("hold");
    let gw = Gateway::start(&sb);
    let mut first = GwConn::open(&sb, &a);
    let mut queued = GwConn::open(&sb, &b);
    let count = || fs::read_dir(&sb.home).unwrap().flatten().filter(|f| f.file_name().to_string_lossy().starts_with("instance-")).count();
    // Establish the route before measuring cold starts. An unlisted call cannot initiate discovery.
    assert!(queued.tools().contains(&"ninth__wait".into()));
    assert_eq!(ctl(&gw, "restart", "ninth")["restarted"], 1);
    assert_eq!(count(), 1);
    let count = || count() - 1;
    write(&hold, "");
    first.say(json!({"id":2,"method":"tools/list"}));
    assert!(sb.until(|| count() == 8));
    queued.say(call(3, "ninth__wait"));
    assert!(sb.until(|| ctl(&gw, "status", "")["servers"].as_array().unwrap().iter().any(|s| s["session"] == b)));
    assert!(sb.until(|| {
        ctl(&gw, "status", "")["servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["session"] == b && s["process_state"] == "starting" && s["in_flight_leases"] == 1)
    }));
    queued.say(cancel(3));
    assert_eq!(queued.ask(4, "ping", json!({}))["result"], json!({}));
    fs::remove_file(hold).unwrap();
    assert_eq!(receive(&first)["result"]["tools"].as_array().unwrap().len(), 32);
    assert_eq!(count(), 8);
    assert!(!sb.home.join("called-wait").exists());
    assert!(queued.tools().contains(&"ninth__info".into()));
    assert_eq!(count(), 9);
    assert!(!sb.home.join("called-wait").exists());
    first.close();
    queued.close();
}
