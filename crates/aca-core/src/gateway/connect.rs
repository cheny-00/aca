//! The relay (`aca plugin gateway connect`): this is the MCP server agents start. stdio in, the gateway's Unix socket out; it only
//! passes bytes and doesn't run MCP — MCP is still the one copy under the gateway. On connecting it first says "which session I
//! am" (`ACA_SESSION_ID` from the environment). If the gateway isn't running: take a lock (two agents starting at once start only
//! one), look again, start one if there's still none, and connect once it's listening.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{dir, lock_path, sock_path};
use crate::paths::Res;
use crate::{t, tr};

fn incompatible() -> String {
    tr!("gateway 未确认 v2 握手，请重启 gateway", "gateway did not acknowledge v2, restart the gateway")
}

pub fn connect() -> Res<i32> {
    let s = reach()?;
    let mut w = s.try_clone().map_err(|e| e.to_string())?;
    let mut r = BufReader::new(s);
    let env = |key| std::env::var(key).unwrap_or_default();
    let session =
        std::env::var_os("ACA_SESSION_ID").unwrap_or_default().into_string().map_err(|_| tr!("会话 ID 无效", "invalid session ID"))?;
    let pid = std::process::id();
    let legacy = !session.is_empty() && std::env::var_os("ACA_INSTANCE_TOKEN").is_none();
    let backend = env("ACA_BACKEND");
    let endpoint = match backend.as_str() {
        "rex" => env("REX_SERVER"),
        "tern" => std::env::var("TERN_DAEMON_SOCKET").unwrap_or_else(|_| env("TERN_SOCK")),
        _ => env("ACA_TMUX_SOCKET"),
    };
    if legacy {
        // Pre-token agents may already have ACA_RUN_GEN. Only the gateway can admit a legacy connection.
        writeln!(w, "{}", json!({"aca":"hello", "session":session, "pid":pid,"backend":backend,"backend_endpoint":endpoint}))
            .map_err(|e| e.to_string())?;
    } else {
        let hello = json!({
            "aca_hello": 2, "session": session, "pid": pid,
            "run_gen": if session.is_empty() { None } else { env("ACA_RUN_GEN").parse::<u64>().ok() },
            "instance_token": if session.is_empty() { String::new() } else { env("ACA_INSTANCE_TOKEN") },
            "backend": backend, "backend_endpoint": endpoint, "router_shift": env("ACA_ROUTER_SHIFT"),
        });
        writeln!(w, "{hello}").map_err(|e| e.to_string())?;
        r.get_ref().set_read_timeout(Some(Duration::from_secs(3))).map_err(|e| e.to_string())?;
        let mut line = String::new();
        let ack = r.read_line(&mut line).ok().and_then(|_| serde_json::from_str::<Value>(&line).ok());
        match ack {
            Some(v) if v["aca_hello_ack"] == 2 => {
                if v["ok"] != true {
                    return Err(tr!("gateway 拒绝了会话身份", "gateway rejected the session identity"));
                }
            }
            _ => return Err(incompatible()),
        }
        r.get_ref().set_read_timeout(None).map_err(|e| e.to_string())?;
    }
    let writer = Arc::new(Mutex::new(w));
    let w = writer.clone();
    let pending = Arc::new(Mutex::new(HashSet::new()));
    let lists = pending.clone();
    let (finished, reader) = std::sync::mpsc::channel();
    // agent → gateway: when the agent closes its input, half-close the socket so the gateway side sees the end
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        // A silent v1 hello cannot confirm that the server enforces the v1 ban.
        if legacy
            && input.fill_buf().is_ok_and(|buf| !buf.is_empty())
            && !super::ctl_within(json!({"cmd":"status"}), Duration::from_secs(3)).is_ok_and(|status| status["aca_hello"] == 2)
        {
            eprintln!("aca: {}", incompatible());
            let _ = w.lock().unwrap().shutdown(std::net::Shutdown::Both);
            return;
        }
        while let Some(mut line) = super::serve::line(&mut input) {
            if !legacy && let Ok(msg) = serde_json::from_slice::<Value>(&line) {
                if msg.get("aca_listed_ack").is_some() {
                    continue;
                }
                if msg["method"] == "tools/list"
                    && let Some(id) = msg.get("id")
                {
                    lists.lock().unwrap().insert(id.clone());
                } else if msg["method"] == "notifications/cancelled" {
                    lists.lock().unwrap().remove(&msg["params"]["requestId"]);
                }
            }
            if !line.ends_with(b"\n") {
                line.push(b'\n');
            }
            if w.lock().unwrap().write_all(&line).is_err() {
                break;
            }
        }
        drop(input);
        // A one-shot agent can close stdin before the list reaches stdout.
        let eof = Instant::now();
        while !lists.lock().unwrap().is_empty() && eof.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = w.lock().unwrap().shutdown(std::net::Shutdown::Write);
        // The gateway drains list replies for up to three seconds. A silent peer must not strand the relay after EOF.
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = reader.recv_timeout(Duration::from_secs(4)) {
            let _ = w.lock().unwrap().shutdown(std::net::Shutdown::Read);
        }
    });
    let mut out = std::io::stdout().lock();
    let mut shift = std::env::var_os("ACA_ROUTER_SHIFT").is_some();
    while let Some(line) = super::serve::line(&mut r) {
        if out.write_all(&line).and_then(|_| out.flush()).is_err() {
            break;
        }
        let Ok(reply) = serde_json::from_slice::<Value>(&line) else { continue };
        let Some(id) = reply.get("id") else { continue };
        if reply["result"]["tools"].is_array() {
            if shift && crate::plugin::tools::note_listed(&reply) {
                shift = false;
            }
            if !legacy && writeln!(writer.lock().unwrap(), "{}", json!({"aca_listed_ack":2,"id":id})).is_err() {
                break;
            }
        }
        pending.lock().unwrap().remove(id);
    }
    let _ = finished.send(());
    Ok(0)
}

/// Connect to the running gateway; start one if it isn't running
pub fn reach() -> Res<UnixStream> {
    let sock = sock_path();
    if let Ok(s) = UnixStream::connect(&sock) {
        return Ok(s);
    }
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(lock_path()).map_err(|e| e.to_string())?;
    // Queue up: if another relay is starting it, wait until it's done
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
    if let Ok(s) = UnixStream::connect(&sock) {
        return Ok(s);
    }
    let log = std::fs::OpenOptions::new().create(true).append(true).open(dir().join("gateway.log")).map_err(|e| e.to_string())?;
    let err = log.try_clone().map_err(|e| e.to_string())?;
    // Its own group: it keeps running when the relay that started it (and the agent) exit
    crate::proc::detach(super::pool::serve_command().stdin(Stdio::null()).stdout(log).stderr(err))
        .map_err(|e| tr!("无法启动 gateway:{e}", "can't start the gateway: {e}"))?;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(10) {
        if let Ok(s) = UnixStream::connect(&sock) {
            return Ok(s);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(t!(
        "gateway 已启动但未开始监听(见 state/gateway/gateway.log)",
        "the gateway started but never listened (see state/gateway/gateway.log)"
    )
    .into())
}
