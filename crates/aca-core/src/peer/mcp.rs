//! Zero-target stdio MCP server adapter (`aca-peer mcp`).
//!
//! Exposes exactly four narrow tools (`peer_submit`, `peer_read`, `peer_ack`, `peer_reply`)
//! delegating to the shared `aca_core::peer` transaction engine with `Port::Mcp`.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

use super::{PeerError, PeerResponse, Port};

const PROTOCOL: &str = "2025-11-25";
const KNOWN: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

pub fn serve() -> i32 {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&msg),
            Err(_) => Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "parse error" } })),
        };
        if let Some(r) = reply
            && writeln!(out, "{r}").and_then(|()| out.flush()).is_err()
        {
            break;
        }
    }
    0
}

pub fn tools_schema() -> Vec<Value> {
    vec![
        json!({
            "name": "peer_submit",
            "description": "Submit a peer artifact pointer (relative path + 64-hex sha256) to the paired session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "artifact_ref": { "type": "string" },
                    "digest": { "type": "string" }
                },
                "required": ["artifact_ref", "digest"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "peer_read",
            "description": "Read a paired peer ticket snapshot by request_id without acknowledging it.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "request_id": { "type": "string" }
                },
                "required": ["request_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "peer_ack",
            "description": "Explicitly acknowledge receipt of a peer ticket matching the given 64-hex sha256 digest.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "request_id": { "type": "string" },
                    "digest": { "type": "string" }
                },
                "required": ["request_id", "digest"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "peer_reply",
            "description": "Reply to an acknowledged peer ticket with a relative artifact pointer and 64-hex sha256 digest.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "request_id": { "type": "string" },
                    "artifact_ref": { "type": "string" },
                    "digest": { "type": "string" }
                },
                "required": ["request_id", "artifact_ref", "digest"],
                "additionalProperties": false
            }
        }),
    ]
}

pub fn handle(msg: &Value) -> Option<Value> {
    handle_with(msg, |name, args| call_tool(name, args, None))
}

#[cfg(test)]
pub(crate) fn handle_with_env(msg: &Value, sid: &str, run_gen: &str, token: &str) -> Option<Value> {
    handle_with(msg, |name, args| call_tool(name, args, Some((sid, run_gen, token))))
}

fn handle_with(msg: &Value, run: impl FnOnce(&str, &Value) -> PeerResponse) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => {
            let want = msg["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL);
            let v = if KNOWN.contains(&want) { want } else { PROTOCOL };
            Ok(json!({
                "protocolVersion": v,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "aca-peer", "version": env!("CARGO_PKG_VERSION") },
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools_schema() })),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            let args = &msg["params"]["arguments"];
            let resp = run(name, args);
            let text = serde_json::to_string(&resp).unwrap_or_default();
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": !resp.ok,
            }))
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err((code, m)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": m } }),
    })
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, PeerError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PeerError::new("INVALID_ARGUMENT", format!("missing string argument '{key}'")))
}

fn check_allowed_keys(args: &Value, allowed: &[&str]) -> Result<(), PeerError> {
    let Some(obj) = args.as_object() else {
        return Err(PeerError::new("INVALID_ARGUMENT", "arguments must be a JSON object"));
    };
    if let Some(bad) = obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(PeerError::new("INVALID_ARGUMENT", format!("unexpected argument '{bad}'")));
    }
    Ok(())
}

fn call_tool(name: &str, args: &Value, env_override: Option<(&str, &str, &str)>) -> PeerResponse {
    match name {
        "peer_submit" => {
            if let Err(e) = check_allowed_keys(args, &["artifact_ref", "digest"]) {
                return PeerResponse::err(e, "");
            }
            let (Ok(a), Ok(d)) = (req_str(args, "artifact_ref"), req_str(args, "digest")) else {
                return PeerResponse::err(PeerError::new("INVALID_ARGUMENT", "peer_submit requires artifact_ref and digest"), "");
            };
            match env_override {
                Some((s, g, t)) => super::submit_with_env(Port::Mcp, Some(s), Some(g), Some(t), a, d),
                None => super::submit(Port::Mcp, a, d),
            }
        }
        "peer_read" => {
            if let Err(e) = check_allowed_keys(args, &["request_id"]) {
                return PeerResponse::err(e, "");
            }
            let Ok(id) = req_str(args, "request_id") else {
                return PeerResponse::err(PeerError::new("INVALID_ARGUMENT", "peer_read requires request_id"), "");
            };
            match env_override {
                Some((s, g, t)) => super::read_with_env(Port::Mcp, Some(s), Some(g), Some(t), id),
                None => super::read(Port::Mcp, id),
            }
        }
        "peer_ack" => {
            if let Err(e) = check_allowed_keys(args, &["request_id", "digest"]) {
                return PeerResponse::err(e, "");
            }
            let (Ok(id), Ok(d)) = (req_str(args, "request_id"), req_str(args, "digest")) else {
                return PeerResponse::err(PeerError::new("INVALID_ARGUMENT", "peer_ack requires request_id and digest"), "");
            };
            match env_override {
                Some((s, g, t)) => super::ack_with_env(Port::Mcp, Some(s), Some(g), Some(t), id, d),
                None => super::ack(Port::Mcp, id, d),
            }
        }
        "peer_reply" => {
            if let Err(e) = check_allowed_keys(args, &["request_id", "artifact_ref", "digest"]) {
                return PeerResponse::err(e, "");
            }
            let (Ok(id), Ok(a), Ok(d)) = (req_str(args, "request_id"), req_str(args, "artifact_ref"), req_str(args, "digest")) else {
                return PeerResponse::err(PeerError::new("INVALID_ARGUMENT", "peer_reply requires request_id, artifact_ref and digest"), "");
            };
            match env_override {
                Some((s, g, t)) => super::reply_with_env(Port::Mcp, Some(s), Some(g), Some(t), id, a, d),
                None => super::reply(Port::Mcp, id, a, d),
            }
        }
        other => PeerResponse::err(PeerError::new("UNKNOWN_COMMAND", format!("unknown tool '{other}'")), ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use sha2::{Digest, Sha256};

    use crate::agent::{How, agy, claude, codex, soft_hook_cmd};
    use crate::config::{LaunchBindings, Tool};
    use crate::mount::{self, Catalog, ResolveCtx};
    use crate::paths;
    use crate::plugin::{self, Entry};
    use crate::runtime;
    use crate::store::{RouterRole, Session, Store};

    fn sha(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn peer_entry() -> Entry {
        Entry { id: "aca.peer".into(), enabled: true, ..Default::default() }
    }

    fn make_exec(path: &std::path::Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn peer_adapter_soft_hook_missing_aca() {
        let dir = std::env::temp_dir().join(format!("aca-soft-hook-{}", paths::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("nope/aca");
        let cmd = soft_hook_cmd(&missing.to_string_lossy(), "hook claude");
        let out = Command::new("/bin/sh").args(["-c", &cmd]).output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        assert!(out.stdout.is_empty() && out.stderr.is_empty());

        let stub = dir.join("stub-aca");
        make_exec(&stub, "#!/bin/sh\nprintf 'stub-err\\n' >&2\nexit 2\n");
        let cmd2 = soft_hook_cmd(&stub.to_string_lossy(), "inbox take");
        let out2 = Command::new("/bin/sh").args(["-c", &cmd2]).output().unwrap();
        assert_eq!(out2.status.code(), Some(2));
        assert_eq!(String::from_utf8_lossy(&out2.stderr), "stub-err\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peer_adapter_excluded_agents() {
        let cat = Catalog { entries: vec![peer_entry()], ..Default::default() };
        for kind in ["pi", "omp", "opencode", "cursor", "shell"] {
            let ctx = ResolveCtx { kind, tool: kind, ..Default::default() };
            let plan = mount::resolve(&cat, &ctx);
            assert!(!plan.peer_enabled, "expected peer_enabled=false for {kind}");
            let r = plan.receipt(&cat, kind, None);
            assert!(!r.plugins.iter().any(|p| p == "aca.peer"));
            assert!(!mount::signature(&cat, &ctx).contains("aca.peer"));
        }
        for kind in ["claude", "codex", "agy"] {
            let router_ctx = ResolveCtx { kind, tool: kind, role: Some(RouterRole::Project), ..Default::default() };
            assert!(!mount::resolve(&cat, &router_ctx).peer_enabled);
        }
    }

    #[test]
    fn peer_adapter_missing_bin_stale_symmetry() {
        let _g = super::super::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aca-peer-stale-{}", paths::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_bin = dir.join("aca-peer");
        let mut cat = Catalog { entries: vec![peer_entry()], ..Default::default() };
        cat.wants.insert(
            "aca.peer".into(),
            plugin::decl::Want {
                settings: [("max_rounds".into(), toml::Value::Integer(3))].into_iter().collect(),
                ..Default::default()
            },
        );
        for kind in ["claude", "codex", "agy"] {
            let ctx = ResolveCtx { kind, tool: kind, ..Default::default() };
            let plan = mount::resolve(&cat, &ctx);
            assert!(plan.peer_enabled);

            // Missing binary: build=true and build=false produce identical receipts, non-empty signature
            let (launch_r, reeval_r, sig_missing) = mount::with_peer_bin_for_test(Some(fake_bin.clone()), || {
                let mut lb = LaunchBindings::default();
                let r1 = plan.receipt(&cat, kind, Some((&mut lb, None)));
                assert!(!lb.peer_enabled);
                let r2 = plan.receipt(&cat, kind, None);
                let sig = mount::signature(&cat, &ctx);
                (r1, r2, sig)
            });
            assert_eq!(launch_r, reeval_r, "missing bin must not be stale for {kind}");
            assert!(!launch_r.plugins.iter().any(|p| p == "aca.peer"));
            assert!(launch_r.notes.iter().any(|n| n == "aca.peer:missing-bin"));
            assert!(sig_missing.contains("aca.peer:missing-bin"));

            // Add executable binary: both receipt and Legacy signature flip to stale
            make_exec(&fake_bin, "#!/bin/sh\necho aca-peer 0.1.5\n");
            let (present_r, sig_present) = mount::with_peer_bin_for_test(Some(fake_bin.clone()), || {
                let mut lb = LaunchBindings::default();
                let r = plan.receipt(&cat, kind, Some((&mut lb, None)));
                assert!(lb.peer_enabled);
                (r, mount::signature(&cat, &ctx))
            });
            assert_ne!(present_r, launch_r);
            assert_ne!(sig_present, sig_missing);
            assert!(present_r.plugins.iter().any(|p| p == "aca.peer"));
            assert!(sig_present.contains("aca.peer:enabled"));

            // Changing max_rounds setting must not change settings_digest
            let mut cat2 = Catalog { entries: vec![peer_entry()], ..Default::default() };
            cat2.wants.insert(
                "aca.peer".into(),
                plugin::decl::Want {
                    settings: [("max_rounds".into(), toml::Value::Integer(9))].into_iter().collect(),
                    ..Default::default()
                },
            );
            let present_r2 = mount::with_peer_bin_for_test(Some(fake_bin.clone()), || {
                mount::resolve(&cat2, &ctx).receipt(&cat2, kind, None)
            });
            assert_eq!(present_r.settings_digest, present_r2.settings_digest);

            // Remove binary: flips back to stale compared to present_r
            std::fs::remove_file(&fake_bin).unwrap();
            let (gone_r, sig_gone) = mount::with_peer_bin_for_test(Some(fake_bin.clone()), || {
                (plan.receipt(&cat, kind, None), mount::signature(&cat, &ctx))
            });
            assert_ne!(gone_r, present_r);
            assert_ne!(sig_gone, sig_present);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peer_adapter_three_clients_enabled_vs_disabled() {
        let _g = super::super::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _kept = super::super::test_home();
        let dir = std::env::temp_dir().join(format!("aca-peer-clients-{}", paths::uuid4()));
        let home = dir.join("home");
        let codex_home = dir.join("codex-home");
        let inbox = dir.join("state/inbox");
        let peer_dir = dir.join("state/peer");
        let caps = dir.join("state/peer-caps");
        let data = dir.join("data");
        for d in [&home, &codex_home, &inbox, &peer_dir, &caps, &data] {
            std::fs::create_dir_all(d).unwrap();
        }
        let gemini_settings = home.join(".gemini/antigravity-cli/settings.json");
        std::fs::create_dir_all(gemini_settings.parent().unwrap()).unwrap();
        let orig_gemini = r#"{"permissions":{"allow":["command(echo)"]}}"#;
        std::fs::write(&gemini_settings, orig_gemini).unwrap();

        // Claude: mcp coexistence + always-on notices Read + gated peer MCP allow rules
        let c_off: Value = serde_json::from_str(&claude::settings_for_session("/bin/aca", "sid1", false)).unwrap();
        let c_off_allow = c_off["permissions"]["allow"].as_array().unwrap();
        assert_eq!(c_off_allow.len(), 1);
        assert!(c_off_allow[0].as_str().unwrap().contains("notices/sid1"));
        let c_on: Value = serde_json::from_str(&claude::settings_for_session("/bin/aca", "sid1", true)).unwrap();
        let c_on_allow = c_on["permissions"]["allow"].as_array().unwrap();
        assert_eq!(c_on_allow.len(), 5);
        for t in ["peer_submit", "peer_read", "peer_ack", "peer_reply"] {
            assert!(c_on_allow.iter().any(|v| v.as_str() == Some(&format!("mcp__aca_peer__{t}"))));
        }
        let mcp_json: Value = serde_json::from_str(&claude::claude_mcp_config_with_peer(
            "/bin/aca",
            &[("aca".into(), vec!["plugin".into(), "gateway".into(), "connect".into()])],
            Some("/bin/aca-peer"),
        ))
        .unwrap();
        assert!(mcp_json["mcpServers"].get("aca").is_some());
        assert_eq!(mcp_json["mcpServers"]["aca_peer"]["command"], "/bin/aca-peer");
        assert_eq!(mcp_json["mcpServers"]["aca_peer"]["args"], json!(["mcp"]));

        // agy: disabled has notice read_file + live allow merge, no --add-dir, no peer rules
        let s = Session { id: "agysid1".into(), dir: dir.to_string_lossy().into_owned(), ..Default::default() };
        let agy_off = agy::agy_argv_with_home(&Tool::default(), &s, &How::Fresh, "/bin/aca", &home).unwrap();
        assert!(!agy_off.iter().any(|a| a == "--add-dir"));
        let agy_off_s: Value = serde_json::from_str(&agy_off[2]).unwrap();
        let off_allow = agy_off_s["permissions"]["allow"].as_array().unwrap();
        assert!(off_allow.iter().any(|v| v == "command(echo)"));
        assert!(off_allow.iter().any(|v| v.as_str().is_some_and(|x| x.contains("notices/agysid1"))));
        assert!(!off_allow.iter().any(|v| v.as_str().is_some_and(|x| x.contains("aca-peer_aca_peer"))));

        // agy: enabled adds --add-dir + 4 mcp rules + cap read_file + deny command(aca), never modifies ~/.gemini
        let peer_bin = dir.join("aca-peer");
        make_exec(&peer_bin, "#!/bin/sh\necho aca-peer 0.1.5\n");
        let agy_tool = Tool { bindings: LaunchBindings { peer_enabled: true, ..Default::default() }, ..Default::default() };
        let agy_on = mount::with_peer_bin_for_test(Some(peer_bin), || {
            agy::agy_argv_with_home(&agy_tool, &s, &How::Fresh, "/bin/aca", &home).unwrap()
        });
        assert!(agy_on.iter().any(|a| a == "--add-dir"));
        let agy_on_s: Value = serde_json::from_str(&agy_on[2]).unwrap();
        let on_allow = agy_on_s["permissions"]["allow"].as_array().unwrap();
        for t in ["peer_submit", "peer_read", "peer_ack", "peer_reply"] {
            assert!(on_allow.iter().any(|v| v.as_str() == Some(&format!("mcp(aca-peer_aca_peer/{t})"))));
        }
        assert!(on_allow.iter().any(|v| v.as_str().is_some_and(|x| x.contains("agysid1.cap"))));
        assert!(agy_on_s["permissions"]["deny"].as_array().unwrap().iter().any(|v| v == "command(aca)"));
        assert_eq!(std::fs::read_to_string(&gemini_settings).unwrap(), orig_gemini);

        // Codex: state/peer allowed only when peer_dir is Some; peer-caps/data always forbidden
        let roots_off = codex::merged_writable_roots_with_peer(&codex_home, &[], inbox.clone(), None, None);
        assert!(roots_off.iter().any(|r| r.ends_with("/state/inbox")));
        assert!(!roots_off.iter().any(|r| r.ends_with("/state/peer")));
        let roots_on = codex::merged_writable_roots_with_peer(&codex_home, &[], inbox, Some(peer_dir), None);
        assert!(roots_on.iter().any(|r| r.ends_with("/state/peer")));
        assert!(!roots_on.iter().any(|r| r.ends_with("/state/peer-caps")));
        assert!(!roots_on.iter().any(|r| r.ends_with("/data")));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&_kept);
    }

    #[test]
    fn peer_adapter_mcp_jsonrpc_and_g2_ten_fields() {
        // Initialize and tools/list schema checks (always safe without touching global state)
        let init = handle(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}})).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "aca-peer");
        let listed = handle(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4);
        for t in tools {
            let props = t["inputSchema"]["properties"].as_object().unwrap();
            for forbidden in ["target", "from", "socket", "home"] {
                assert!(!props.contains_key(forbidden), "forbidden param {forbidden}");
            }
        }
        // Full MCP roundtrip using shared isolated home from peer::test_home
        let _g = super::super::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ws = super::super::test_home();
        std::fs::create_dir_all(ws.join("reviews/m1")).unwrap();
        let _ = std::fs::remove_file(paths::config_dir().join("plugins.toml"));
        let _ = std::fs::remove_file(paths::config_dir().join("plugins.json"));
        let req_body = "mcp request\n";
        let rep_body = "mcp reply\n";
        std::fs::write(ws.join("reviews/m1/req.md"), req_body).unwrap();
        std::fs::write(ws.join("reviews/m1/rep.md"), rep_body).unwrap();
        let req_d = sha(req_body.as_bytes());
        let rep_d = sha(rep_body.as_bytes());

        let _ = plugin::install("aca.peer", None);
        let reg = Store::open().unwrap();
        let sa = Session { id: "mcpa0001".into(), title: "MA".into(), tool: "claude".into(), dir: ws.to_string_lossy().into_owned(), ..Default::default() };
        let sb = Session { id: "mcpb0001".into(), title: "MB".into(), tool: "claude".into(), dir: ws.to_string_lossy().into_owned(), ..Default::default() };
        reg.insert(&sa).unwrap();
        reg.insert(&sb).unwrap();
        runtime::update(&sa.id, |r| r.run_gen = 1);
        runtime::update(&sb.id, |r| r.run_gen = 1);
        super::super::issue_cap(&sa.id, 1, "mtok-a", "claude").unwrap();
        super::super::issue_cap(&sb.id, 1, "mtok-b", "claude").unwrap();
        reg.bind_pair(&sa.id, &sb.id, 3).unwrap();

        let call = |id, tool, args, sid, tok| {
            let r = handle_with_env(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":args}}), sid, "1", tok).unwrap();
            let text = r["result"]["content"][0]["text"].as_str().unwrap();
            serde_json::from_str::<Value>(text).unwrap()
        };
        let sub = call(3, "peer_submit", json!({"artifact_ref":"reviews/m1/req.md","digest":req_d}), &sa.id, "mtok-a");
        assert_eq!(sub["ok"], true, "{sub}");
        assert_eq!(sub["origin_kind"], "peer_agent");
        for k in ["schema_version", "ok", "request_id", "origin_kind", "sender_session_id", "sender_role", "state", "round", "digest", "error_code"] {
            assert!(sub.get(k).is_some(), "missing G2 key {k}");
        }
        let rid = sub["request_id"].as_str().unwrap();
        let rd = call(4, "peer_read", json!({"request_id":rid}), &sb.id, "mtok-b");
        assert_eq!(rd["ok"], true);
        let ak = call(5, "peer_ack", json!({"request_id":rid,"digest":req_d}), &sb.id, "mtok-b");
        assert_eq!(ak["state"], "ACKED");
        let rep = call(6, "peer_reply", json!({"request_id":rid,"artifact_ref":"reviews/m1/rep.md","digest":rep_d}), &sb.id, "mtok-b");
        assert_eq!(rep["state"], "REPLIED");
        // Port mismatch when switching to CLI after MCP lock
        let pm = super::super::read_with_env(Port::Cli, Some(&sb.id), Some("1"), Some("mtok-b"), rid);
        assert_eq!(pm.error_code.as_deref(), Some("PORT_MISMATCH"));
        let _ = std::fs::remove_dir_all(&ws);
    }
}
