//! Run the actual wrapper from a Codex cache entry with one isolated tmux session.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use aca_core::runtime::{PendingMount, SessionMountRecord};
use serde_json::{Value, json};

use super::{Sandbox, write};

const CANARY: &str = "demo-env-canary";

fn clean(path: &Path) {
    assert!(!path.to_string_lossy().contains(CANARY));
    if path.is_symlink() {
        return;
    }
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            clean(&entry.unwrap().path());
        }
    } else if path.is_file() {
        assert!(!String::from_utf8_lossy(&fs::read(path).unwrap()).contains(CANARY), "credential in {}", path.display());
    }
}

fn refused(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(!out.status.success() && out.stdout.is_empty() && !out.stderr.is_empty());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(!err.contains(CANARY) && !err.contains("Traceback") && !err.contains("panicked"));
    err
}

#[test]
fn direct_mcp_authenticates_each_exec_and_keeps_credentials_off_disk_and_argv() {
    let sb = Sandbox::new("direct-mcp").expect("tmux required for the direct MCP test");
    let home = &sb.home;
    let cfg = home.join("config/config.toml");
    let script = home.join("demo.py");
    write(
        &script,
        r#"import json, os, sys
e = os.environ
assert e["TOKEN"] == "demo-env-" + "canary" and "INHERITED" not in e
assert e["EXPANDED"] == os.path.expanduser("~/demo")
assert e["ACA_TOOL"] == "cx" and e["ACA_BACKEND"] == "tmux"
assert os.path.isabs(e["ACA_BIN"]) and os.path.samefile(os.getcwd(), e["ACA_HOME"] + "/proj")
with open(e["ACA_HOME"] + "/state/mounts/" + e["ACA_SESSION_ID"] + ".json") as f:
    record = json.load(f)
assert any(c and c["instance_token"] == e["ACA_INSTANCE_TOKEN"] and str(c["run_gen"]) == e["ACA_RUN_GEN"] for c in (record["committed"], record["pending"]))
for line in sys.stdin:
    r = json.loads(line)
    if r["method"] == "initialize":
        result = {"protocolVersion": "2025-03-26", "serverInfo": {"name":"demo","version":"1"}, "capabilities":{"tools":{}}}
    elif r["method"] == "notifications/initialized":
        continue
    elif r["method"] == "tools/list":
        result = {"tools":[{"name":"ping","inputSchema":{"type":"object"}}]}
    else:
        assert r["method"] == "tools/call" and r["params"]["name"] == "ping"
        result = {"content":[{"type":"text","text":"pong"}]}
    print(json.dumps({"jsonrpc":"2.0", "id":r["id"], "result":result}), flush=True)
"#,
    );
    write(&home.join("agent.sh"), "printf '%s\\n' \"$@\" > \"$ACA_HOME/argv\"\nexec sleep 600\n");
    let config = format!(
        r#"
[tools.cx]
kind = "codex"
cmd = ["/bin/sh", "{0}/agent.sh"]
[accounts.codex]
work = "{0}/codex"
other = "{0}/other"
[mcps.demo]
command = "python3"
args = ["{0}/demo.py"]
via = "direct"
agents = ["cx:work"]
[mcps.demo.env]
TOKEN = "{CANARY}"
EXPANDED = "~/demo"
ACA_HOME = "spoof"
ACA_SESSION_ID = "spoof"
ACA_INSTANCE_TOKEN = "spoof"
ACA_RUN_GEN = "0"
ACA_BIN = "spoof"
ACA_BACKEND = "spoof"
ACA_TOOL = "spoof"
[mcps.global]
command = "true"
global = true
"#,
        home.display()
    );
    write(&cfg, &config);
    sb.aca(&["group", "create", "team"]);
    let db = rusqlite::Connection::open(home.join("data/aca.db")).unwrap();
    let bind = |mounts: &str| assert_eq!(db.execute("UPDATE groups SET mounts = ?1 WHERE path = 'team'", [mounts]).unwrap(), 1);
    let bound = r#"{"mcps":["demo"]}"#;
    bind(bound);
    let id = sb.aca(&["new", "cx:work", &sb.proj(), "-g", "team"]);
    let argv = home.join("argv");
    assert!(sb.until(|| fs::read_to_string(&argv).is_ok_and(|s| s.contains("plugins.mcp-global@aca.enabled=true"))));
    let args = fs::read_to_string(&argv).unwrap();
    assert!(args.contains("plugins.mcp-demo@aca.enabled=true") && args.contains("plugins.mcp-global@aca.enabled=true"));
    let cache = home.join("data/codex-plugins");
    let mcp: Value = serde_json::from_slice(&fs::read(cache.join("mcp-demo/local/.mcp.json")).unwrap()).unwrap();
    let server = &mcp["mcpServers"]["demo"];
    let digest = server["args"][4].as_str().unwrap();
    assert_eq!(digest.len(), 64);
    assert_eq!(server["command"], env!("CARGO_BIN_EXE_aca"));
    assert_eq!(server["args"], json!(["mcp", "exec", "demo", "--digest", digest]));
    let sidecar = home.join(format!("state/mounts/{id}.json"));
    let original = fs::read(&sidecar).unwrap();
    let mut record: SessionMountRecord = serde_json::from_slice(&original).unwrap();
    let c = record.committed.as_ref().unwrap();
    assert!(c.receipt.direct_mcps.contains(&"demo".to_string()));
    let identity = || {
        let mut cmd = sb.cmd();
        cmd.env("ACA_SESSION_ID", &id)
            .env("ACA_RUN_GEN", c.run_gen.to_string())
            .env("ACA_INSTANCE_TOKEN", &c.instance_token)
            .env("INHERITED", "private")
            .env("ACA_BACKEND", "spoof");
        cmd
    };
    let exec = || {
        let mut cmd = identity();
        cmd.args(["mcp", "exec", "demo", "--digest", digest]);
        cmd
    };
    let mut child = exec().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    for (n, method) in [(1, "initialize"), (2, "tools/list"), (3, "tools/call")] {
        let params = match n {
            1 => json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}),
            2 => json!({}),
            _ => json!({"name":"ping","arguments":{}}),
        };
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":n,"method":method,"params":params})).unwrap();
        let mut line = String::new();
        assert!(output.read_line(&mut line).unwrap() > 0);
        assert!(!line.contains(CANARY));
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], n);
        let result = &reply["result"];
        match n {
            1 => {
                assert_eq!(result["serverInfo"]["name"], "demo");
                let ps = Command::new("ps").args(["-ww", "-p", &child.id().to_string(), "-o", "command="]).output().unwrap();
                let command = String::from_utf8(ps.stdout).unwrap();
                assert!(ps.status.success() && command.contains("demo.py") && !command.contains(CANARY));
                writeln!(input, "{}", json!({"jsonrpc":"2.0","method":"notifications/initialized"})).unwrap();
            }
            2 => assert_eq!(result["tools"][0]["name"], "ping"),
            _ => assert_eq!(result["content"][0]["text"], "pong"),
        }
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty() && output.fill_buf().unwrap().is_empty());

    for key in ["ACA_SESSION_ID", "ACA_RUN_GEN", "ACA_INSTANCE_TOKEN"] {
        refused(exec().env_remove(key));
        refused(exec().env(key, ""));
        refused(exec().env(key, "invalid"));
    }
    refused(exec().env("ACA_SESSION_ID", &id[..4]));
    refused(exec().env("ACA_RUN_GEN", "99"));
    refused(identity().args(["mcp", "exec", "demo"]));
    refused(identity().args(["mcp", "exec", "demo", "--digest", ""]));
    refused(identity().args(["mcp", "exec", "demo", "--digest", "old"]));

    record.pending = Some(PendingMount {
        attempt_id: aca_core::runtime::new_attempt_id(),
        run_gen: c.run_gen + 1,
        instance_token: "pending".into(),
        backend_kind: "tmux".into(),
        receipt: c.receipt.clone(),
        prepared_at: aca_core::paths::now(),
        ..Default::default()
    });
    fs::write(&sidecar, serde_json::to_vec(&record).unwrap()).unwrap();
    let pending = || {
        let mut cmd = exec();
        cmd.env("ACA_RUN_GEN", (c.run_gen + 1).to_string()).env("ACA_INSTANCE_TOKEN", "pending");
        cmd
    };
    assert!(pending().output().unwrap().status.success());
    assert!(exec().output().unwrap().status.success());
    fs::remove_file(&sidecar).unwrap();
    refused(&mut exec());
    write(&sidecar, "{");
    refused(&mut exec());
    fs::write(&sidecar, original).unwrap();
    refused(&mut pending());

    bind("{}");
    refused(&mut exec());
    bind("{");
    refused(&mut exec());
    bind(bound);
    sb.aca(&["move", &id, "team/sub"]);
    refused(&mut exec());
    sb.aca(&["move", &id, "team"]);
    sb.aca(&["group", "router", "team", &id]);
    refused(&mut exec());
    sb.aca(&["group", "router", "team", ""]);
    for (column, value, restore) in
        [("dir", "/nonexistent-aca-mcp", &sb.proj()[..]), ("account", "other", "work"), ("archived_at", "1", "0")]
    {
        let update =
            |value: &str| assert_eq!(db.execute(&format!("UPDATE sessions SET {column} = ?1 WHERE id = ?2"), [value, &id]).unwrap(), 1);
        update(value);
        refused(&mut exec());
        update(restore);
    }
    for text in [
        config.replace(CANARY, "changed"),
        config.replace("via = \"direct\"", "via = \"gateway\""),
        config.replace("cx:work", "cx:other"),
        format!("{config}\ninvalid = ["),
    ] {
        write(&cfg, &text);
        assert!(refused(&mut exec()).contains(&format!("aca restart {id}")));
    }
    write(&cfg, &config);
    assert!(exec().output().unwrap().status.success());
    sb.aca(&["stop", &id]);
    refused(&mut exec());
    clean(&argv);
    clean(&cache);
    clean(&home.join("state"));
    assert!(!home.join("proj/.mcp.json").exists());
}

#[test]
fn conflicting_mounts_and_a_corrupt_group_leave_unrelated_global_servers_intact() {
    let sb = Sandbox::new("mount-conflicts").expect("tmux required for the mount test");
    let home = &sb.home;
    let cfg = home.join("config/config.toml");
    let mut text = fs::read_to_string(&cfg).unwrap();
    for id in ["foo.bar", "foo-bar", "tools", "aca", "mcp.x", "user-y", "plug-in", "keep"] {
        text += &format!("[mcps.'{id}']\ncommand='true'\nvia='direct'\nglobal=true\n");
    }
    text += "[mcps.group]\ncommand='true'\n[skills.book]\npath='book'\nglobal=true\n";
    write(&cfg, &text);
    for (id, extra) in [("plug.in", "[agent.mcp]\ncommand=['true']"), ("user.book", "")] {
        let dir = home.join(id);
        write(&dir.join("aca-plugin.toml"), &format!("id='{id}'\nname='Example'\nversion='1'\n{extra}\n"));
        sb.aca(&["plugin", "link", dir.to_str().unwrap()]);
    }
    sb.aca(&["group", "create", "broken"]);
    let db = rusqlite::Connection::open(home.join("data/aca.db")).unwrap();
    assert_eq!(db.execute("UPDATE groups SET mounts = '{' WHERE path = 'broken'", []).unwrap(), 1);
    let id = sb.aca(&["new", "fake", &sb.proj(), "-g", "broken"]);
    let record: SessionMountRecord = serde_json::from_slice(&fs::read(home.join(format!("state/mounts/{id}.json"))).unwrap()).unwrap();
    assert_eq!(record.committed.unwrap().receipt.direct_mcps, ["keep"]);
    let log = fs::read_to_string(home.join("state/plugin-logs/mount.log")).unwrap();
    for (a, b) in [("foo.bar", "foo-bar"), ("plug.in", "plug-in"), ("[skills.book]", "user.book"), ("broken", "mounts")] {
        assert!(log.lines().any(|l| l.contains(a) && l.contains(b)), "{a} {b}");
    }
    for id in ["aca", "tools", "mcp.x", "user-y"] {
        assert!(log.contains(&format!("[mcps.{id}]")));
    }
}
