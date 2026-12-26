//! Zero-control-plane peer collaboration core (`aca.peer` plugin).
//!
//! Enforces strict session/generation capability tokens, runtime plugin enablement + scope checks,
//! POSIX `openat(O_NOFOLLOW)` artifact pointer verification, single-in-flight state machine
//! (`SUBMITTED -> ACKED -> REPLIED`), per-port locking, and compile-time `origin_kind = "peer_agent"`.

pub mod cap;
pub mod mcp;
pub mod pointer;
pub mod store;
mod wake;

use std::path::Path;
use std::process::Command;

use serde::Serialize;

use crate::paths::{self, Res};
use crate::plugin::{self, PEER_AGENTS};
use crate::runtime;
use crate::store::{PairBinding, RouterRole, Store};

pub use cap::{issue_cap, revoke_cap};
pub use store::reset_pair_state;

pub const SCHEMA_VERSION: u32 = 1;
/// Compile-time projected origin classification; never deserialized from SQLite.
pub const ORIGIN_KIND_PEER: &str = "peer_agent";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Port {
    Mcp,
    Cli,
}

impl Port {
    pub fn as_str(self) -> &'static str {
        match self {
            Port::Mcp => "mcp",
            Port::Cli => "cli",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerError {
    pub code: &'static str,
    pub message: String,
}

impl PeerError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

/// Canonical G2 JSON response. The 10 required keys are always serialized.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PeerResponse {
    pub schema_version: u32,
    pub ok: bool,
    pub request_id: String,
    pub origin_kind: &'static str,
    pub sender_session_id: String,
    pub sender_role: String,
    pub state: String,
    pub round: u64,
    pub digest: String,
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_artifact_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_content: Option<String>,
}

impl PeerResponse {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ok(
        request_id: String,
        sender_session_id: String,
        sender_role: String,
        state: impl Into<String>,
        round: u64,
        digest: String,
        port: Option<&str>,
        artifact_ref: Option<String>,
        content: Option<String>,
        reply_artifact_ref: Option<String>,
        reply_digest: Option<String>,
        reply_content: Option<String>,
    ) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            ok: true,
            request_id,
            origin_kind: ORIGIN_KIND_PEER,
            sender_session_id,
            sender_role,
            state: state.into(),
            round,
            digest,
            error_code: None,
            message: None,
            port: port.map(String::from),
            artifact_ref,
            content,
            reply_artifact_ref,
            reply_digest,
            reply_content,
        }
    }

    pub fn err(err: PeerError, request_id: &str) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            ok: false,
            request_id: request_id.to_string(),
            origin_kind: ORIGIN_KIND_PEER,
            sender_session_id: String::new(),
            sender_role: String::new(),
            state: String::new(),
            round: 0,
            digest: String::new(),
            error_code: Some(err.code.to_string()),
            message: Some(err.message),
            port: None,
            artifact_ref: None,
            content: None,
            reply_artifact_ref: None,
            reply_digest: None,
            reply_content: None,
        }
    }
}

pub struct Caller {
    pub sid: String,
    pub run_gen: u64,
    pub dir: String,
    pub origin_dir: String,
    pub backend_ns: String,
    pub sender_role: String,
}

fn check_plugin_enabled_for_session(s: &crate::store::Session, role: Option<RouterRole>) -> Result<(), PeerError> {
    let reg = plugin::read_registry_ro()
        .map_err(|e| PeerError::new("PLUGIN_DISABLED", format!("cannot read plugin registry: {e}")))?;
    let Some(entry) = reg.into_iter().find(|e| e.id == "aca.peer") else {
        return Err(PeerError::new("PLUGIN_DISABLED", "aca.peer is not installed"));
    };
    if !entry.enabled {
        return Err(PeerError::new("PLUGIN_DISABLED", "aca.peer is disabled"));
    }
    let wants = plugin::decl::wants()
        .map_err(|e| PeerError::new("PLUGIN_DISABLED", format!("cannot read plugins.toml: {e}")))?;
    let cfg = crate::config::load_ro()
        .map_err(|e| PeerError::new("PLUGIN_DISABLED", format!("cannot read config.toml: {e}")))?
        .unwrap_or_default();
    let kind = crate::agent::tool(&cfg, &s.tool).map(|t| t.kind).unwrap_or_default();
    if !PEER_AGENTS.contains(&kind.as_str()) {
        return Err(PeerError::new("PLUGIN_DISABLED", format!("agent kind '{kind}' is not supported by aca.peer")));
    }
    if !entry.reaches(role, wants.get("aca.peer"), &s.tool, &kind, &s.account) {
        return Err(PeerError::new("PLUGIN_DISABLED", "aca.peer is excluded for this session"));
    }
    Ok(())
}

pub fn verify_caller(env_sid: Option<&str>, env_gen: Option<&str>, env_token: Option<&str>) -> Result<(Caller, PairBinding), PeerError> {
    let sid = env_sid.map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| {
        PeerError::new("STALE_GEN", "missing ACA_SESSION_ID")
    })?;
    if runtime::check_id(sid).is_err() {
        return Err(PeerError::new("STALE_GEN", "invalid ACA_SESSION_ID"));
    }
    let run_gen = env_gen
        .map(str::trim)
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| PeerError::new("STALE_GEN", "missing or invalid ACA_RUN_GEN"))?;
    let _cap = cap::read_and_verify_cap(sid, run_gen, env_token)?;
    if let Ok(cur_r) = runtime::try_load(sid)
        && cur_r.run_gen > 0
        && cur_r.run_gen != run_gen
    {
        return Err(PeerError::new("STALE_GEN", "session generation has advanced"));
    }
    let reg_store = Store::open().map_err(|e| PeerError::new("INTERNAL_ERROR", format!("cannot open registry: {e}")))?;
    let Some(session) = reg_store.raw_get_exact(sid).map_err(|e| PeerError::new("INTERNAL_ERROR", e))? else {
        return Err(PeerError::new("STALE_GEN", "session no longer exists"));
    };
    let role = reg_store.router_role(sid).unwrap_or(None);
    check_plugin_enabled_for_session(&session, role)?;
    let Some(binding) = reg_store.pair_for(sid).map_err(|e| PeerError::new("INTERNAL_ERROR", e))? else {
        return Err(PeerError::new("NOT_PAIRED", "session is not paired"));
    };
    let sender_role = match role {
        Some(RouterRole::Desk) => "desk",
        Some(RouterRole::Project) => "router",
        None => "session",
    }
    .to_string();
    let backend_ns = std::env::var("ACA_BACKEND").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| crate::backend::get().kind().to_string());
    let origin_dir = paths::real(&session.dir);
    let caller = Caller {
        sid: session.id,
        run_gen,
        dir: session.dir,
        origin_dir,
        backend_ns,
        sender_role,
    };
    Ok((caller, binding))
}

fn env_identity() -> (Option<String>, Option<String>, Option<String>) {
    (
        std::env::var("ACA_SESSION_ID").ok(),
        std::env::var("ACA_RUN_GEN").ok(),
        std::env::var("ACA_INSTANCE_TOKEN").ok(),
    )
}

pub fn submit_with_env(
    port: Port,
    env_sid: Option<&str>,
    env_gen: Option<&str>,
    env_token: Option<&str>,
    artifact_ref: &str,
    digest: &str,
) -> PeerResponse {
    match verify_caller(env_sid, env_gen, env_token)
        .and_then(|(c, b)| store::submit(&c, &b, port, artifact_ref, digest).map(|r| (c.sid, r)))
    {
        Ok((caller_sid, r)) => {
            wake::notify(&caller_sid, &r.request_id);
            r
        }
        Err(e) => PeerResponse::err(e, ""),
    }
}

pub fn read_with_env(
    port: Port,
    env_sid: Option<&str>,
    env_gen: Option<&str>,
    env_token: Option<&str>,
    request_id: &str,
) -> PeerResponse {
    match verify_caller(env_sid, env_gen, env_token).and_then(|(c, b)| store::read(&c, &b, port, request_id)) {
        Ok(r) => r,
        Err(e) => PeerResponse::err(e, request_id),
    }
}

pub fn ack_with_env(
    port: Port,
    env_sid: Option<&str>,
    env_gen: Option<&str>,
    env_token: Option<&str>,
    request_id: &str,
    digest: &str,
) -> PeerResponse {
    match verify_caller(env_sid, env_gen, env_token).and_then(|(c, b)| store::ack(&c, &b, port, request_id, digest)) {
        Ok(r) => r,
        Err(e) => PeerResponse::err(e, request_id),
    }
}

pub fn reply_with_env(
    port: Port,
    env_sid: Option<&str>,
    env_gen: Option<&str>,
    env_token: Option<&str>,
    request_id: &str,
    artifact_ref: &str,
    digest: &str,
) -> PeerResponse {
    match verify_caller(env_sid, env_gen, env_token)
        .and_then(|(c, b)| store::reply(&c, &b, port, request_id, artifact_ref, digest).map(|r| (c.sid, r)))
    {
        Ok((caller_sid, r)) => {
            wake::notify(&caller_sid, &r.request_id);
            r
        }
        Err(e) => PeerResponse::err(e, request_id),
    }
}

pub fn submit(port: Port, artifact_ref: &str, digest: &str) -> PeerResponse {
    let (sid, run_gen, tok) = env_identity();
    submit_with_env(port, sid.as_deref(), run_gen.as_deref(), tok.as_deref(), artifact_ref, digest)
}

pub fn read(port: Port, request_id: &str) -> PeerResponse {
    let (sid, run_gen, tok) = env_identity();
    read_with_env(port, sid.as_deref(), run_gen.as_deref(), tok.as_deref(), request_id)
}

pub fn ack(port: Port, request_id: &str, digest: &str) -> PeerResponse {
    let (sid, run_gen, tok) = env_identity();
    ack_with_env(port, sid.as_deref(), run_gen.as_deref(), tok.as_deref(), request_id, digest)
}

pub fn reply(port: Port, request_id: &str, artifact_ref: &str, digest: &str) -> PeerResponse {
    let (sid, run_gen, tok) = env_identity();
    reply_with_env(port, sid.as_deref(), run_gen.as_deref(), tok.as_deref(), request_id, artifact_ref, digest)
}

/// Checks that the sibling `aca-peer` executable exists and reports the same package version as `aca`.
pub fn check_peer_bin_version(peer_bin: &Path) -> Res<()> {
    let meta = std::fs::metadata(peer_bin)
        .map_err(|_| crate::tr!("找不到 aca-peer 执行档:{}", "missing aca-peer binary: {}", peer_bin.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !meta.is_file() || (meta.permissions().mode() & 0o111 == 0) {
            return Err(crate::tr!("aca-peer 不可执行:{}", "aca-peer is not executable: {}", peer_bin.display()));
        }
    }
    let out = Command::new(peer_bin)
        .arg("--version")
        .output()
        .map_err(|e| crate::tr!("无法运行 aca-peer --version:{e}", "failed to run aca-peer --version: {e}"))?;
    if !out.status.success() {
        return Err(crate::tr!("VERSION_MISMATCH: aca-peer --version 退出码异常", "VERSION_MISMATCH: aca-peer --version failed"));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let reported = stdout
        .trim()
        .strip_prefix("aca-peer ")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or("");
    if reported != env!("CARGO_PKG_VERSION") {
        return Err(crate::tr!(
            "VERSION_MISMATCH: aca-peer 版本为 {reported},需要 {}",
            "VERSION_MISMATCH: aca-peer version is {reported}, expected {}",
            env!("CARGO_PKG_VERSION")
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn test_home() -> std::path::PathBuf {
    static KEPT_HOME: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let root = KEPT_HOME.get_or_init(|| {
        let p = std::env::temp_dir().join(format!("aca-peer-home-{}", paths::uuid4()));
        std::fs::create_dir_all(&p).unwrap();
        paths::keep_in(p.clone());
        p
    });
    let _ = root;
    let dir = std::env::temp_dir().join(format!("aca-peer-test-{}", paths::uuid4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    fn sha(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn setup_home() -> std::path::PathBuf {
        super::test_home()
    }

    fn write_artifact(base: &Path, rel: &str, body: &str) -> String {
        let full = base.join(rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, body).unwrap();
        sha(body.as_bytes())
    }

    #[test]
    fn peer_plugin_manifest_and_sweep_and_constants() {
        let _g = super::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = setup_home();
        assert_eq!(PEER_AGENTS, ["claude", "codex", "agy"]);
        assert_eq!(plugin::SCHEMA, 2);

        let m = plugin::first_party::manifest("aca.peer").unwrap();
        assert_eq!(m.id, "aca.peer");
        assert!(m.agent.mcp.is_none());
        assert!(m.needs.is_empty());
        assert!(m.actions.iter().all(|a| !a.exposed("agent") && !a.agent_opt_in()));
        assert!(m.keys.iter().any(|k| k.key == "p" && k.run == "pairs"));

        // Install, create cache/peer-agy/, remove -> swept
        let _ = std::fs::remove_file(paths::config_dir().join("plugins.json"));
        let _ = std::fs::remove_file(paths::config_dir().join("plugins.toml"));
        plugin::install("aca.peer", None).unwrap();
        let cache = paths::peer_agy_cache_dir();
        let _ = std::fs::remove_file(&cache);
        let _ = std::fs::remove_dir_all(&cache);
        std::fs::create_dir_all(cache.join("sub")).unwrap();
        std::fs::write(cache.join("sub/file"), "x").unwrap();
        assert!(cache.is_dir());
        plugin::remove("aca.peer").unwrap();
        assert!(!cache.exists());

        // Link, create cache/peer-agy/, unlink -> swept
        let plug_dir = dir.join("peer-linked");
        std::fs::create_dir_all(&plug_dir).unwrap();
        std::fs::write(plug_dir.join("aca-plugin.toml"), include_str!("../../../../plugins/peer/aca-plugin.toml")).unwrap();
        std::fs::write(plug_dir.join("peer.sh"), include_str!("../../../../plugins/peer/peer.sh")).unwrap();
        plugin::link(&plug_dir.to_string_lossy()).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("keep"), "y").unwrap();
        plugin::unlink("aca.peer").unwrap();
        assert!(!cache.exists());

        // Symlink at cache/peer-agy/ must not follow or delete target
        let target = dir.join("real-target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("safe"), "ok").unwrap();
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &cache).unwrap();
        plugin::install("aca.peer", None).unwrap();
        plugin::remove("aca.peer").unwrap();
        assert!(target.join("safe").exists());
        let _ = std::fs::remove_file(&cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peer_pointer_rejects_traversal_symlinks_hardlinks_nul_size_and_bad_digest() {
        let dir = std::env::temp_dir().join(format!("aca-ptr-{}", paths::uuid4()));
        std::fs::create_dir_all(dir.join("reviews/r1")).unwrap();
        let body = "hello peer\n";
        let d = write_artifact(&dir, "reviews/r1/req.md", body);
        assert!(pointer::parse_pointer_line(&format!("reviews/r1/req.md {d}\n")).is_ok());
        assert!(pointer::parse_pointer_line(&format!("reviews/r1/req.md  {d}")).is_err());
        assert!(pointer::parse_pointer_line(&format!("reviews/r1/req.md {d}\r\n")).is_err());
        assert!(pointer::verify_artifact(&dir, "reviews/r1/req.md", &d).is_ok());
        assert_eq!(pointer::verify_artifact(&dir, "reviews/r1/req.md", &"0".repeat(64)).unwrap_err().code, "DIGEST_MISMATCH");
        for bad in ["../req.md", "/abs.md", "reviews//req.md", "reviews/./req.md", "reviews\\r1\\req.md", "reviews/r 1/req.md"] {
            assert!(pointer::verify_artifact(&dir, bad, &d).is_err(), "expected err for {bad}");
        }
        // Directory symlink escape
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let out_d = write_artifact(&outside, "secret.md", body);
        std::os::unix::fs::symlink(&outside, dir.join("linkdir")).unwrap();
        assert!(pointer::verify_artifact(&dir, "linkdir/secret.md", &out_d).is_err());
        // File symlink escape
        std::os::unix::fs::symlink(outside.join("secret.md"), dir.join("linkfile.md")).unwrap();
        assert!(pointer::verify_artifact(&dir, "linkfile.md", &out_d).is_err());
        // Hard link
        std::fs::hard_link(dir.join("reviews/r1/req.md"), dir.join("reviews/r1/hard.md")).unwrap();
        assert!(pointer::verify_artifact(&dir, "reviews/r1/hard.md", &d).is_err());
        // NUL byte
        std::fs::write(dir.join("reviews/r1/nul.bin"), b"a\0b").unwrap();
        assert!(pointer::verify_artifact(&dir, "reviews/r1/nul.bin", &sha(b"a\0b")).is_err());
        // Oversize > 256 KiB
        let big = vec![b'x'; pointer::MAX_POINTER_BYTES + 1];
        std::fs::write(dir.join("reviews/r1/big.txt"), &big).unwrap();
        assert!(pointer::verify_artifact(&dir, "reviews/r1/big.txt", &sha(&big)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peer_pointer_rejects_fifo_without_blocking() {
        let dir = std::env::temp_dir().join(format!("aca-fifo-{}", paths::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let body = "ok\n";
        let d = write_artifact(&dir, "ok.md", body);
        assert!(pointer::verify_pointer_line(&dir, &format!("ok.md {d}\n")).is_ok());
        assert!(pointer::verify_pointer_line(&dir, &format!("ok.md  {d}")).is_err());

        let fifo_path = dir.join("pipe.fifo");
        use std::os::unix::ffi::OsStrExt;
        let c_fifo = std::ffi::CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let started = std::time::Instant::now();
        let err = pointer::verify_artifact(&dir, "pipe.fifo", &"0".repeat(64)).unwrap_err();
        assert_eq!(err.code, "INVALID_POINTER");
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "FIFO check blocked: {:?}", started.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peer_state_machine_cap_plugin_gates_and_v8_store() {
        let _g = super::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = setup_home();
        let ws = dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // Reset config/plugins in isolated home
        let _ = std::fs::remove_file(paths::config_dir().join("plugins.json"));
        let _ = std::fs::remove_file(paths::config_dir().join("plugins.toml"));
        let _ = std::fs::remove_file(paths::db());
        let _ = std::fs::remove_file(paths::peer_db());

        let reg = Store::open().unwrap();
        let raw_conn = rusqlite::Connection::open(paths::db()).unwrap();
        assert!(!raw_conn.table_exists(None, "session_caps").unwrap());
        assert!(!raw_conn.table_exists(None, "pair_bindings").unwrap());

        let sa = crate::store::Session { id: "peera001".into(), title: "A".into(), tool: "claude".into(), dir: ws.to_string_lossy().into_owned(), ..Default::default() };
        let sb = crate::store::Session { id: "peerb001".into(), title: "B".into(), tool: "codex".into(), dir: ws.to_string_lossy().into_owned(), ..Default::default() };
        reg.insert(&sa).unwrap();
        reg.insert(&sb).unwrap();
        runtime::update(&sa.id, |r| r.run_gen = 1);
        runtime::update(&sb.id, |r| r.run_gen = 1);

        let cap_a = issue_cap(&sa.id, 1, "tok-a", "claude").unwrap();
        issue_cap(&sb.id, 1, "tok-b", "codex").unwrap();
        assert_eq!(std::fs::metadata(&cap_a).unwrap().permissions().mode() & 0o777, 0o600);

        let req_d = write_artifact(&ws, "reviews/r1/request.md", "Please review patch 1\n");
        let rep_d = write_artifact(&ws, "reviews/r1/reply.md", "Looks good\n");

        // Plugin not installed -> PLUGIN_DISABLED
        let r = submit_with_env(Port::Mcp, Some(&sa.id), Some("1"), Some("tok-a"), "reviews/r1/request.md", &req_d);
        assert!(!r.ok);
        assert_eq!(r.error_code.as_deref(), Some("PLUGIN_DISABLED"));

        // Install aca.peer; not paired yet -> NOT_PAIRED
        plugin::install("aca.peer", None).unwrap();
        let r = submit_with_env(Port::Mcp, Some(&sa.id), Some("1"), Some("tok-a"), "reviews/r1/request.md", &req_d);
        assert!(!r.ok);
        assert_eq!(r.error_code.as_deref(), Some("NOT_PAIRED"));

        // Bind pair (on-demand creation of pair_bindings in v8 db)
        let binding = reg.bind_pair(&sa.id, &sb.id, 2).unwrap();
        assert_eq!(binding.max_rounds, 2);

        // Submit -> verify 10 G2 fields and origin_kind constant projection
        let sub = submit_with_env(Port::Mcp, Some(&sa.id), Some("1"), Some("tok-a"), "reviews/r1/request.md", &req_d);
        assert!(sub.ok, "{sub:?}");
        assert_eq!(sub.origin_kind, "peer_agent");
        assert_eq!(sub.state, "SUBMITTED");
        assert_eq!(sub.round, 1);
        assert_eq!(sub.request_id.len(), 32);
        let j = serde_json::to_value(&sub).unwrap();
        for key in ["schema_version", "ok", "request_id", "origin_kind", "sender_session_id", "sender_role", "state", "round", "digest", "error_code"] {
            assert!(j.get(key).is_some(), "missing key {key}");
        }

        // Single in-flight enforced
        let dup = submit_with_env(Port::Mcp, Some(&sa.id), Some("1"), Some("tok-a"), "reviews/r1/request.md", &req_d);
        assert_eq!(dup.error_code.as_deref(), Some("IN_FLIGHT_EXISTS"));

        // Recipient reads on CLI -> locks recipient port to CLI
        let rd = read_with_env(Port::Cli, Some(&sb.id), Some("1"), Some("tok-b"), &sub.request_id);
        assert!(rd.ok);
        assert_eq!(rd.state, "SUBMITTED");
        assert_eq!(rd.content.as_deref(), Some("Please review patch 1\n"));

        // Port switch rejected
        let pm = read_with_env(Port::Mcp, Some(&sb.id), Some("1"), Some("tok-b"), &sub.request_id);
        assert_eq!(pm.error_code.as_deref(), Some("PORT_MISMATCH"));

        // Reply before ack rejected
        let ar = reply_with_env(Port::Cli, Some(&sb.id), Some("1"), Some("tok-b"), &sub.request_id, "reviews/r1/reply.md", &rep_d);
        assert_eq!(ar.error_code.as_deref(), Some("ACK_REQUIRED"));

        // Ack -> Reply
        let ak = ack_with_env(Port::Cli, Some(&sb.id), Some("1"), Some("tok-b"), &sub.request_id, &req_d);
        assert!(ak.ok);
        assert_eq!(ak.state, "ACKED");
        let rep = reply_with_env(Port::Cli, Some(&sb.id), Some("1"), Some("tok-b"), &sub.request_id, "reviews/r1/reply.md", &rep_d);
        assert!(rep.ok);
        assert_eq!(rep.state, "REPLIED");
        assert_eq!(rep.reply_content.as_deref(), Some("Looks good\n"));

        // Round 2 ok, Round 3 exceeds max_rounds=2
        let sub2 = submit_with_env(Port::Mcp, Some(&sa.id), Some("1"), Some("tok-a"), "reviews/r1/request.md", &req_d);
        assert!(sub2.ok && sub2.round == 2);
        assert!(ack_with_env(Port::Cli, Some(&sb.id), Some("1"), Some("tok-b"), &sub2.request_id, &req_d).ok);
        assert!(reply_with_env(Port::Cli, Some(&sb.id), Some("1"), Some("tok-b"), &sub2.request_id, "reviews/r1/reply.md", &rep_d).ok);
        let sub3 = submit_with_env(Port::Mcp, Some(&sa.id), Some("1"), Some("tok-a"), "reviews/r1/request.md", &req_d);
        assert_eq!(sub3.error_code.as_deref(), Some("MAX_ROUNDS_EXCEEDED"));

        // Excluding agent via plugins.toml -> immediate PLUGIN_DISABLED
        std::fs::write(paths::config_dir().join("plugins.toml"), "[plugins.\"aca.peer\"]\nagents = [\"codex\"]\n").unwrap();
        let ex = submit_with_env(Port::Mcp, Some(&sa.id), Some("1"), Some("tok-a"), "reviews/r1/request.md", &req_d);
        assert_eq!(ex.error_code.as_deref(), Some("PLUGIN_DISABLED"));
        let _ = std::fs::remove_file(paths::config_dir().join("plugins.toml"));

        // Corrupt plugins.toml -> fail-closed PLUGIN_DISABLED
        std::fs::write(paths::config_dir().join("plugins.toml"), "[broken").unwrap();
        let cr = submit_with_env(Port::Mcp, Some(&sa.id), Some("1"), Some("tok-a"), "reviews/r1/request.md", &req_d);
        assert_eq!(cr.error_code.as_deref(), Some("PLUGIN_DISABLED"));
        let _ = std::fs::remove_file(paths::config_dir().join("plugins.toml"));

        // Version mismatch in .cap -> VERSION_MISMATCH
        let bad_cap = serde_json::json!({ "sid": sa.id, "run_gen": 1, "token": "tok-a", "aca_version": "0.0.0-old", "kind": "claude" });
        paths::write_private(&cap_a, &bad_cap.to_string()).unwrap();
        let vm = submit_with_env(Port::Mcp, Some(&sa.id), Some("1"), Some("tok-a"), "reviews/r1/request.md", &req_d);
        assert_eq!(vm.error_code.as_deref(), Some("VERSION_MISMATCH"));

        // Re-issue and revoke cap (same path as session::revoke_mount) -> STALE_GEN
        issue_cap(&sa.id, 1, "tok-a", "claude").unwrap();
        revoke_cap(&sa.id).unwrap();
        let sg = submit_with_env(Port::Mcp, Some(&sa.id), Some("1"), Some("tok-a"), "reviews/r1/request.md", &req_d);
        assert_eq!(sg.error_code.as_deref(), Some("STALE_GEN"));

        // Store::remove cleans pair_bindings
        reg.remove(&sa.id).unwrap();
        assert!(reg.pair_for(&sb.id).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
