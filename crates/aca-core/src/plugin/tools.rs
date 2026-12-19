//! `aca plugin tools`: wraps the commands enabled plugins expose to agents (`expose = ["agent"]`) as MCP tools. When
//! mounted, this server is called `aca`.
//!
//! stdio, one JSON-RPC message per line. An agent starts it, and `ACA_SESSION_ID` in its environment is the calling
//! session: only plugins that reach this session (`agents` in plugins.toml) are listed, and a call hands the plugin
//! command that same session.
//!
//! Tools only: initialize / tools/list / tools/call / ping. Follows the 2025-11-25 version (one handshake); clients of
//! the new version (2026-07-28) that ask `server/discover` first get "method not found" here and fall back to the old
//! handshake — both agents accept both versions for now. A call runs for at most [`TIMEOUT`] (Codex stops waiting after
//! 300 seconds by default); for longer waits (until a worker finishes) have the command answer "still running" first and
//! ask again later.

use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Action, Entry, Manifest, decl, read_manifest, registry};
use crate::paths::Res;
use crate::tr;

const PROTOCOL: &str = "2025-11-25";
const KNOWN: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
pub const TIMEOUT: Duration = Duration::from_secs(280);

pub fn serve() -> Res<i32> {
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
            && flush_reply(&mut out, &format!("{r}\n"), || std::env::var_os("ACA_GATEWAY_TOOLS").is_none() && note_listed(&r)).is_err()
        {
            break;
        }
    }
    Ok(0)
}

pub(crate) fn flush_reply(out: &mut impl Write, line: &str, listed: impl FnOnce() -> bool) -> std::io::Result<bool> {
    out.write_all(line.as_bytes())?;
    out.flush()?;
    Ok(listed())
}

/// Called only after the list reply has been written to the agent, including through the gateway relay.
pub(crate) fn note_listed(reply: &Value) -> bool {
    if !reply["result"]["tools"]
        .as_array()
        .is_some_and(|ts| ts.iter().any(|t| t["name"].as_str().is_some_and(|n| n.starts_with("aca-router__"))))
    {
        return false;
    }
    let (Ok(id), Ok(shift)) = (std::env::var("ACA_SESSION_ID"), std::env::var("ACA_ROUTER_SHIFT")) else { return false };
    mark_listed(&id, &shift, crate::runtime::SourceGen::from_env_for(&id))
}

fn mark_listed(id: &str, shift: &str, source: crate::runtime::SourceGen) -> bool {
    let crate::runtime::SourceGen::Gen(generation) = source else { return false };
    if shift.is_empty() {
        return false;
    }
    crate::runtime::try_update_with(id, |r| {
        let current = r.shift == shift && r.run_gen == generation;
        if current {
            r.tools_listed = true;
        }
        Ok(current)
    })
    .is_ok_and(|(_, _, current)| current)
}

/// One message → the reply (notifications get none)
pub(crate) fn handle(msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => {
            let want = msg["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL);
            let v = if KNOWN.contains(&want) { want } else { PROTOCOL };
            Ok(json!({
                "protocolVersion": v,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "aca", "version": env!("CARGO_PKG_VERSION") },
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": offered().iter().map(|t| t.schema()).collect::<Vec<_>>() })),
        "tools/call" => Ok(call(&msg["params"])),
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err((code, m)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": m } }),
    })
}

/// A command exposed to agents
struct Offered {
    entry: Entry,
    manifest: Manifest,
    action: Action,
}

impl Offered {
    /// Tool name: `<plugin>__<command>` (only letters, digits, _ -; Claude adds mcp__aca__ in front)
    fn name(&self) -> String {
        format!("{}__{}", super::safe(&self.entry.id), self.action.id)
    }

    fn schema(&self) -> Value {
        let a = &self.action;
        let mut props = serde_json::Map::new();
        let mut required = vec![];
        for name in a.args.keys() {
            let (ty, optional) = a.arg(name).unwrap_or(("string", true));
            let p = match ty {
                "int" => json!({ "type": "integer" }),
                "bool" => json!({ "type": "boolean" }),
                "path" => json!({ "type": "string", "description": "a file or directory path" }),
                _ => json!({ "type": "string" }),
            };
            props.insert(name.clone(), p);
            if !optional {
                required.push(name.clone());
            }
        }
        let desc = if a.desc.is_empty() { &a.title } else { &a.desc };
        json!({
            "name": self.name(),
            "description": format!("{desc}({}:{})", self.manifest.name, a.id),
            "inputSchema": { "type": "object", "properties": props, "required": required, "additionalProperties": false },
        })
    }
}

/// Which session is calling: requests forwarded by the gateway say so in `_meta` (`dev.aca/session`); a directly attached
/// server looks at `ACA_SESSION_ID` in its environment
pub(crate) fn caller(params: &Value) -> super::Context {
    let direct = super::agent_context();
    if !direct.session.is_empty() || std::env::var_os("ACA_GATEWAY_TOOLS").is_none() {
        return direct;
    }
    match params.pointer("/_meta/dev.aca~1session").and_then(Value::as_str) {
        Some(s) => super::agent_context_for(s),
        None => direct,
    }
}

/// What this session (`ACA_SESSION_ID` in the environment) can use: the commands exposed to agents by enabled plugins
/// that reach it. The shared copy (under the gateway, no session) lists all of them and the gateway picks per session
fn offered() -> Vec<Offered> {
    offered_for(&super::agent_context(), registry())
}

/// Check one enabled tool for a specific destination without launching a plugin.
pub fn offers(session: &str, plugin: &str, action: &str) -> bool {
    let Ok(entries) = super::read_registry_ro() else { return false };
    let Some(entry) = entries.into_iter().find(|e| e.id == plugin) else { return false };
    let Ok(st) = crate::store::Store::open_scoped() else { return false };
    let Ok(s) = st.get(session) else { return false };
    let Ok(role) = st.router_role(session) else { return false };
    s.id == session && offered_to(Some(&s), role, vec![entry]).iter().any(|o| o.action.id == action)
}

pub(crate) fn router_tools(session: &crate::store::Session, role: crate::store::RouterRole) -> Vec<String> {
    offered_to(Some(session), Some(role), registry())
        .into_iter()
        .filter(|t| t.entry.id == "aca.router" && t.manifest.id == "aca.router")
        .map(|t| t.action.id)
        .collect()
}

pub(crate) struct ToolSchema {
    pub provider_id: String,
    pub digest: String,
    pub tool: Value,
}

pub(crate) fn schemas_for(session: &str) -> Vec<ToolSchema> {
    use sha2::{Digest, Sha256};
    offered_for(&super::agent_context_for(session), super::read_registry_ro().unwrap_or_default())
        .into_iter()
        .map(|o| {
            let tool = o.schema();
            let settings = decl::settings(&o.entry.id, &o.manifest);
            let spec =
                (&o.entry.id, &o.entry.path, &o.manifest.version, settings, &o.action.command, &o.action.input, &o.action.cwd, &tool);
            let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&spec).unwrap()));
            ToolSchema { provider_id: o.entry.id, digest, tool }
        })
        .collect()
}

fn offered_for(ctx: &super::Context, entries: Vec<Entry>) -> Vec<Offered> {
    let role = match crate::store::Store::open().and_then(|st| st.router_role(&ctx.session)) {
        Ok(role) => role,
        Err(_) => return vec![],
    };
    let s = (!ctx.session.is_empty()).then(|| crate::store::Store::open().ok()?.raw_get_exact(&ctx.session).ok().flatten()).flatten();
    offered_to(s.as_ref(), role, entries)
}

fn offered_to(s: Option<&crate::store::Session>, role: Option<crate::store::RouterRole>, entries: Vec<Entry>) -> Vec<Offered> {
    let cfg = crate::config::load();
    let (tool, account) = s.map(|s| (s.tool.as_str(), s.account.as_str())).unwrap_or_default();
    let kind = crate::agent::tool(&cfg, tool).map(|t| t.kind).unwrap_or_default();
    let wants = decl::wants().unwrap_or_default();
    let mut out = vec![];
    for e in entries {
        let want = wants.get(&e.id);
        if !e.reaches(role, s.and(want), tool, &kind, account) {
            continue;
        }
        let allowed = e.tools_for(want, role);
        if allowed.is_empty() {
            continue;
        }
        let Ok((m, _)) = read_manifest(Path::new(&e.path)) else { continue };
        for a in m.actions.iter().filter(|a| allowed.contains(&a.id)) {
            out.push(Offered { entry: e.clone(), manifest: m.clone(), action: a.clone() });
        }
    }
    out
}

pub(crate) fn text(t: String, error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": t }], "isError": error })
}

/// Calls a tool: checks the arguments against the manifest's types, runs the command (arguments in
/// `ACA_PLUGIN_ARGS_JSON`), and hands the output back as it is. Errors (wrong arguments, non-zero exit code, timeout)
/// are normal answers too, marked with `isError`, so the agent sees why
fn call(params: &Value) -> Value {
    execute(params, &caller(params), None).unwrap_or_else(|e| text(e, true))
}

pub(crate) struct Invocation<'a> {
    pub configure: &'a dyn Fn(&mut Command),
    pub authorized: &'a dyn Fn() -> bool,
    pub cancelled: &'a AtomicBool,
}

impl Invocation<'_> {
    // input_text and registration hotkeys use a process-wide backend.
    fn helper(&self, action: &str, arg: &str) -> Res<String> {
        let mut cmd = Command::new(crate::agent::self_exe());
        cmd.args(["plugin", "gateway", action, arg]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        (self.configure)(&mut cmd);
        let f = run_cancellable(cmd, Duration::from_secs(30), None, self.cancelled)?;
        if f.ok { Ok(f.out) } else { Err(f.text()) }
    }
}

/// Only authorization failures escape as RPC errors. Command failures are MCP tool results.
pub(crate) fn execute(params: &Value, ctx: &super::Context, host: Option<Invocation<'_>>) -> Res<Value> {
    let name = params["name"].as_str().unwrap_or("");
    let missing = || tr!("没有工具 {name}(插件已关闭,或未提供给此会话)", "no tool {name} (plugin off, or not for this session)");
    let find = || {
        let entries = if host.is_some() { super::read_registry_ro()? } else { registry() };
        offered_for(ctx, entries).into_iter().find(|o| o.name() == name).ok_or_else(missing)
    };
    let mut o = find()?;
    if o.entry.source == super::first_party::SOURCE {
        if let Some(h) = &host {
            if super::first_party::needs_refresh(&o.entry.id) {
                h.helper("refresh", &o.entry.id)?;
            }
            if !(h.authorized)() {
                return Err(missing());
            }
        } else {
            super::first_party::refresh_one(&o.entry.id);
        }
        o = find()?;
    }
    let args = match check(&o.action, &params["arguments"]) {
        Ok(a) => a,
        Err(e) => return Ok(text(e, true)),
    };
    let mut c = super::command(&o.entry, &o.manifest, &o.action.command, ctx, &super::command_ids(&o.action.id, &args), &o.action.cwd);
    if let Some(h) = &host {
        (h.configure)(&mut c);
    }
    if o.entry.id == "aca.router" {
        match router_group(&ctx.session, &o.action.id, &params["arguments"]) {
            Ok(group) => {
                c.env("ACA_ROUTER_GROUP", group);
            }
            Err(err) => return Ok(text(err, true)),
        }
    }
    for key in o.action.args.keys().filter(|k| params["arguments"].get(k).is_none()) {
        c.env_remove(super::manifest::var("ACA_ARG_", key));
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let fed = match (&host, o.action.input.as_str()) {
        (_, "") => None,
        (Some(h), kind) if kind != "reply" => match h.helper("input", kind) {
            Ok(input) => Some(input),
            Err(err) => return Ok(text(err, true)),
        },
        (_, kind) => Some(super::input_text(kind, ctx)),
    };
    let result = if let Some(h) = &host {
        let current = find()?;
        if current.action != o.action || current.entry.path != o.entry.path || !(h.authorized)() {
            return Err(missing());
        }
        run_cancellable(c, TIMEOUT, fed, h.cancelled)
    } else {
        run_fed(c, TIMEOUT, fed)
    };
    Ok(match result {
        Ok(f) => text(f.text(), !f.ok),
        Err(e) => text(e, true),
    })
}

fn router_group(session: &str, action: &str, args: &Value) -> Res<String> {
    let st = crate::store::Store::open()?.scoped_to_session(session)?;
    let role = st.router_role(session)?.ok_or_else(|| tr!("会话不是 router", "session is not a router"))?;
    let me = st.get(session)?;
    let group = args["group"].as_str().unwrap_or(&me.group);
    // Positional operands are ids or tool names, never command-line switches.
    for key in ["id", "to", "ids", "tool"] {
        if let Some(value) = args[key].as_str()
            && value.split_whitespace().any(|s| s.starts_with('-') && !(action == "give" && key == "to" && s == "-"))
        {
            return Err(tr!("参数 {key} 无效", "invalid {key}"));
        }
    }
    if role == crate::store::RouterRole::Project && group != me.group {
        return Err(tr!("这个 router 只负责 {}", "this router only handles {}", me.group));
    }
    if let Some(n) = args["ticket"].as_i64() {
        let t = st.task(n)?;
        if (role == crate::store::RouterRole::Project || action == "start") && t.group != group {
            return Err(tr!("任务 #{n} 不在项目 {group}", "ticket #{n} is outside project {group}"));
        }
    }
    if !st.groups()?.iter().any(|g| g.path == group) {
        return Err(tr!("没有分组 {group}", "no group {group}"));
    }
    Ok(group.to_string())
}

/// Checks the arguments MCP gave (already JSON) against the manifest's types: missing required ones, undeclared extras
/// and wrong types are all reported. Returns the JSON handed to the command
pub(crate) fn check(a: &Action, given: &Value) -> Res<String> {
    let empty = serde_json::Map::new();
    let given = given.as_object().unwrap_or(&empty);
    for (k, v) in given {
        let Some((ty, _)) = a.arg(k) else {
            return Err(tr!("{} 没有参数 {k}", "{} has no argument {k}", a.id));
        };
        let ok = match ty {
            "int" => v.is_i64() || v.is_u64(),
            "bool" => v.is_boolean(),
            _ => v.is_string(),
        };
        if !ok {
            return Err(tr!("参数 {k} 应为 {ty}", "argument {k} must be {ty}"));
        }
    }
    if let Some(k) = a.args.keys().find(|k| !given.contains_key(*k) && a.arg(k).is_some_and(|(_, opt)| !opt)) {
        return Err(tr!("{} 需要参数 {k}", "{} needs argument {k}", a.id));
    }
    let mut v = given.clone();
    for (k, val) in v.iter_mut() {
        if a.arg(k).is_some_and(|(t, _)| t == "path") {
            *val = crate::paths::expand(val.as_str().unwrap_or_default()).into();
        }
    }
    Ok(Value::Object(v).to_string())
}

/// What a finished plugin command produced
#[derive(Debug, PartialEq)]
pub struct Fed {
    pub ok: bool,
    /// Exit code; None when killed by a signal or stopped
    pub code: Option<i32>,
    pub out: String,
    pub err: String,
    /// Still not done after this many seconds, so it was stopped
    pub late: Option<u64>,
}

impl Fed {
    /// For people and agents to read: stdout followed by stderr; a stopped one says so
    pub fn text(&self) -> String {
        let mut text = self.out.clone();
        if !self.err.trim().is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&self.err);
        }
        match self.late {
            Some(secs) => tr!("{text}\n(超过 {secs} 秒未完成,已停止)", "{text}\n(still running after {secs} s; stopped)"),
            None => text,
        }
    }
}

/// After it exits (or is killed), wait at most this long more
/// for output (don't keep waiting when a background process holds on to the pipe)
const GRACE: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(3) };

/// Runs it to the end (waiting at most `limit`). When time's up, TERM its process group first, then KILL if it doesn't
/// exit. `input`, if given, is written to its stdin (the plugin's `input`)
pub(crate) fn run_fed(c: Command, limit: Duration, input: Option<String>) -> Res<Fed> {
    run_cancellable(c, limit, input, &AtomicBool::new(false))
}

fn run_cancellable(mut c: Command, limit: Duration, input: Option<String>, cancelled: &AtomicBool) -> Res<Fed> {
    const OUTPUT_LIMIT: usize = 1024 * 1024;
    use std::os::unix::process::CommandExt;
    if input.is_some() {
        c.stdin(Stdio::piped());
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(tr!("已取消", "cancelled"));
    }
    let mut child = c.process_group(0).spawn().map_err(|e| tr!("无法启动:{e}", "can't start: {e}"))?;
    if let (Some(text), Some(mut w)) = (input, child.stdin.take()) {
        // Written from another thread: if it doesn't read everything this side doesn't get stuck (a full pipe only blocks that
        // thread)
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = w.write_all(text.as_bytes());
        });
    }
    // Keep what's read as it comes: when a process it left in the background holds on to the output, this side takes what
    // it has and goes, instead of waiting along
    type Got = (std::sync::Arc<std::sync::Mutex<Vec<u8>>>, std::sync::mpsc::Receiver<()>);
    let read = |r: Option<Box<dyn Read + Send>>| -> Got {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let (tx, rx) = std::sync::mpsc::channel();
        let b = buf.clone();
        std::thread::spawn(move || {
            if let Some(mut r) = r {
                let mut chunk = [0u8; 8192];
                loop {
                    match r.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut bytes = b.lock().unwrap();
                            if bytes.len() <= OUTPUT_LIMIT {
                                bytes.extend_from_slice(&chunk[..n]);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            }
            let _ = tx.send(());
        });
        (buf, rx)
    };
    let out = read(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let err = read(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let start = Instant::now();
    let status = loop {
        if cancelled.load(Ordering::Acquire) || start.elapsed() >= limit {
            crate::proc::terminate_group(&mut child);
            break None;
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break Some(status);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let take = |(buf, done): Got| {
        let _ = done.recv_timeout(GRACE);
        String::from_utf8_lossy(&std::mem::take(&mut *buf.lock().unwrap())).into_owned()
    };
    let (out, err) = (take(out), take(err));
    if out.len() > OUTPUT_LIMIT || err.len() > OUTPUT_LIMIT {
        return Err(tr!("插件输出过大", "plugin output too large"));
    }
    Ok(match status {
        Some(st) => Fed { ok: st.success(), code: st.code(), out, err, late: None },
        None => Fed { ok: false, code: None, out, err, late: Some(limit.as_secs()) },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_flushed_current_generation_releases_the_router() {
        use crate::runtime::{self, SourceGen};
        crate::paths::keep_in(std::env::temp_dir().join(format!("aca-core-unit-{}", std::process::id())));
        let id = crate::paths::short_id();
        runtime::try_update(&id, |r| {
            r.shift = "shift".into();
            r.run_gen = 17;
        })
        .unwrap();
        let _guard = crate::router::lock_shift(&id).unwrap();
        for old in [SourceGen::Legacy, SourceGen::Invalid, SourceGen::Gen(16)] {
            assert!(!mark_listed(&id, "shift", old));
        }
        assert!(!mark_listed(&id, "previous", SourceGen::Gen(17)));
        assert!(!mark_listed("different", "shift", SourceGen::Gen(17)));
        struct Unflushed;
        impl Write for Unflushed {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("disconnected"))
            }
        }
        let listed = || mark_listed(&id, "shift", SourceGen::Gen(17));
        assert!(flush_reply(&mut Unflushed, "reply", listed).is_err());
        assert!(!runtime::load(&id).tools_listed);
        let mut out = Vec::new();
        assert!(flush_reply(&mut out, "reply", listed).unwrap());
        assert_eq!(out, b"reply");
        assert!(runtime::load(&id).tools_listed);
    }

    fn action() -> Action {
        let (m, _) = super::super::parse(
            "id = \"p\"\nname = \"x\"\nversion = \"1\"\n[[commands]]\nid = \"go\"\ntitle = \"走\"\nargs = { task = \"string\", n = \"int?\", dir = \"path?\" }\nexpose = [\"agent\"]\ncommand = [\"true\"]",
        )
        .unwrap();
        m.actions[0].clone()
    }

    #[test]
    fn the_handshake_and_unknown_methods_answer_like_mcp() {
        let r =
            handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } })).unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["capabilities"]["tools"]["listChanged"], false);
        let r =
            handle(&json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": { "protocolVersion": "2099-01-01" } })).unwrap();
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL);
        // What new-version clients probe first: the method doesn't exist, so they fall back to the old handshake
        let r = handle(&json!({ "jsonrpc": "2.0", "id": 3, "method": "server/discover" })).unwrap();
        assert_eq!(r["error"]["code"], -32601);
        assert!(handle(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).is_none());
        assert_eq!(handle(&json!({ "jsonrpc": "2.0", "id": "x", "method": "ping" })).unwrap()["result"], json!({}));
    }

    #[test]
    fn arguments_from_an_agent_are_checked_against_the_manifest() {
        let a = action();
        let v: Value = serde_json::from_str(&check(&a, &json!({ "task": "修", "n": 2 })).unwrap()).unwrap();
        assert_eq!(v, json!({ "task": "修", "n": 2 }));
        assert!(check(&a, &json!({ "n": 2 })).unwrap_err().contains("task"));
        assert!(check(&a, &json!({ "task": "x", "n": "2" })).unwrap_err().contains("n"));
        assert!(check(&a, &json!({ "task": "x", "who": 1 })).unwrap_err().contains("who"));
    }

    #[test]
    fn input_goes_to_the_commands_stdin() {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "tr a-z A-Z"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let f = run_fed(c, TIMEOUT, Some("hi\n".into())).unwrap();
        assert_eq!((f.ok, f.out.as_str()), (true, "HI\n"));
    }

    fn sh(script: &str) -> std::process::Command {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", script]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        c
    }

    #[test]
    fn a_command_that_runs_too_long_is_stopped_and_says_so() {
        let f = run_fed(sh("echo started; sleep 5"), Duration::from_millis(300), None).unwrap();
        assert!(!f.ok && f.late == Some(0) && f.text().contains("started") && f.text().contains("0 秒"), "{f:?}");
        let f = run_fed(sh("echo out; echo err >&2; exit 3"), TIMEOUT, None).unwrap();
        assert_eq!((f.ok, f.out.as_str(), f.err.as_str(), f.text()), (false, "out\n", "err\n", "out\nerr\n".to_string()));
    }

    #[test]
    fn one_that_ignores_term_is_killed_and_one_that_leaves_a_process_holding_its_output_does_not_hang() {
        let t = std::time::Instant::now();
        let f = run_fed(sh("trap '' TERM; echo stubborn; sleep 30"), Duration::from_millis(200), None).unwrap();
        assert!(!f.ok && f.out == "stubborn\n" && f.late.is_some(), "{f:?}");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        // It exited, but a background process still holds its stdout: take what's there and return
        let t = std::time::Instant::now();
        let f = run_fed(sh("sleep 3 & echo done"), TIMEOUT, None).unwrap();
        assert!(f.ok && f.out == "done\n", "{f:?}");
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }
}
