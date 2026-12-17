//! MCP gateway (the first-party plugin `aca.gateway`): a registry for MCP. Optional to install, and can be switched on and off.
//!
//! When on, aca mounts only one MCP server, `aca`, on each agent; it's a very thin relay (`aca plugin gateway connect`, see
//! [`connect`]): stdio in, a local Unix socket out, connected to the gateway. The gateway is one process with the MCP servers
//! under it:
//! - plugins' MCP servers (`[agent.mcp]` whose `via` isn't direct)
//! - commands plugins expose to agents (in process)
//! - user stdio MCPs selected by config.toml, the session group or the legacy servers list
//!
//! Each server starts according to its `scope`: shared (the default) starts once, shared by all sessions — request ids are
//! rewritten before forwarding, so they don't collide; project shares one per worktree, session gives each session its own (stateful ones, such as a browser),
//! cleaned up when that session's last connection closes. All start only when first asked for.
//!
//! Who's calling: the relay says "which session I am" first when it connects; when forwarding a call, the gateway adds
//! `dev.aca/session` to the request's `_meta` (the spec has no standard caller field, and prefixes whose second label is mcp /
//! modelcontextprotocol are reserved, hence dev.aca). Shared plugin MCP servers read the caller from there; per-session ones also
//! have `ACA_SESSION_ID` in their environment. The tools each session sees follow the agents setting in plugins.toml (a plugin
//! that can't reach this session doesn't get its tools offered).
//!
//! This doesn't break "the core has no resident process": the first relay that finds the gateway not running starts it (under a
//! lock, so two arriving at once start only one), and it exits by itself after the set number of minutes with nobody connected;
//! once a plugin is stopped it's no longer mounted, so nobody connects to it. The socket, pid and logs are all in
//! `state/gateway/`, and any aca command can check it (`aca plugin gateway status`) and stop it.

pub mod connect;
mod down;
mod executor;
pub mod import;
mod pool;
mod schema;
mod serve;

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{self, Mcp, Scope, Via};
use crate::mount::{self, Catalog, ResolveCtx, ResolvedMcp, Route};
use crate::paths::{self, Res};
use crate::plugin::{self, decl, health::Problem, offer};
use crate::store::{RouterRole, Session, Store};
use crate::{t, tr};

pub(crate) use pool::live_schema_keys;
pub use schema::{ProcessState, SchemaState, gc};
pub use serve::serve;

pub const PLUGIN: &str = mount::GATEWAY_PLUGIN;
pub use mount::RELAY_SERVER as SERVER;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstanceView {
    pub instance_id: String,
    pub name: String,
    pub scope: Scope,
    pub project_root: Option<PathBuf>,
    pub session: String,
    pub process_state: ProcessState,
    pub schema_state: SchemaState,
    pub lazy: bool,
    pub attached_conns: usize,
    pub in_flight_leases: usize,
    pub tools: usize,
    pub error: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientView {
    pub session: String,
    pub secs: u64,
    pub agent_kind: String,
    pub supports_refresh: bool,
    pub delivered_digest: String,
    pub sent_digest: String,
    pub current_digest: String,
    pub refresh_state: String,
    pub stale_call_seen: bool,
}

impl InstanceView {
    pub fn label(&self) -> String {
        match self.process_state {
            ProcessState::Starting => t!("启动中", "starting").into(),
            ProcessState::Draining => t!("回收中", "draining").into(),
            ProcessState::Failed => t!("已崩溃", "crashed").into(),
            ProcessState::Stopped if self.lazy && self.schema_state == SchemaState::Valid => {
                t!("已缓存 · 尚未启动", "cached · not started").into()
            }
            ProcessState::Stopped => t!("空闲", "idle").into(),
            ProcessState::Ready if self.attached_conns > 0 && self.scope != Scope::Session => {
                tr!("共享中 · {} 连接", "shared · {} conns", self.attached_conns)
            }
            ProcessState::Ready => t!("运行中", "running").into(),
        }
    }

    pub fn scope_label(&self, short: bool) -> String {
        match self.scope {
            Scope::Shared => "shared".into(),
            Scope::Session if self.session.is_empty() => "session".into(),
            Scope::Session => format!("session:{}", self.session),
            Scope::Project => {
                let Some(root) = self.project_root.as_deref() else { return "project".into() };
                let dir = if short { root.file_name().map(Path::new).unwrap_or(root) } else { root };
                format!("project:{}", dir.display())
            }
        }
    }

    pub fn log_path(&self) -> PathBuf {
        instance_log(&self.name, &self.session, self.project_root.as_deref())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Selector {
    pub server: String,
    pub instance_id: String,
    pub session: String,
    pub project: Option<PathBuf>,
    pub all: bool,
}

impl Selector {
    pub fn matches(&self, v: &InstanceView) -> bool {
        (self.server.is_empty() || self.server == "all" || self.server == v.name)
            && v.instance_id.starts_with(&self.instance_id)
            && (self.session.is_empty() || self.session == v.session)
            && (self.project.is_none() || self.project == v.project_root)
    }

    pub fn matches_session(&self, id: &str) -> bool {
        (self.session.is_empty() || self.session == id)
            && self.project.as_ref().is_none_or(|root| {
                SessionContext::load(id)
                    .is_some_and(|c| crate::worktree::worktree_root(Path::new(&c.session.dir)).as_ref().ok() == Some(root))
            })
    }

    fn empty(&self) -> bool {
        !self.all && self.server.is_empty() && self.instance_id.is_empty() && self.session.is_empty() && self.project.is_none()
    }

    pub fn control(&self, cmd: &str, status: &Status) -> Res<Value> {
        if self.empty() {
            return Err(tr!("请指定实例或 --all", "select an instance or use --all"));
        }
        // Older daemons ignore selectors and interpret every stop as a daemon shutdown.
        if !status.instance_control {
            return Err(tr!("请先重启旧版 gateway", "restart the older gateway first"));
        }
        let mut request = json!(self);
        request["cmd"] = json!(cmd);
        let response = ctl(request)?;
        if let Some(error) = response["error"].as_str() {
            return Err(error.into());
        }
        Ok(response)
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub up: u64,
    #[serde(default)]
    pub instance_control: bool,
    pub clients: Vec<ClientView>,
    pub servers: Vec<InstanceView>,
}

pub fn status() -> Res<Status> {
    serde_json::from_value(ctl_within(json!({"cmd":"status"}), GATEWAY_WAIT)?)
        .map_err(|_| tr!("无法解析 gateway 的状态", "can't read gateway status"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Refresh {
    pub refresh_state: &'static str,
    pub restart_reason: Option<&'static str>,
}

impl Refresh {
    pub const FRESH: Self = Self { refresh_state: "fresh", restart_reason: None };
    pub fn label(&self) -> &'static str {
        match self.refresh_state {
            "restart_required" => t!("需重启会话", "session restart required"),
            "waiting_refresh" => t!("等待工具刷新", "waiting for tool refresh"),
            _ => t!("最新", "up to date"),
        }
    }

    fn restart(reason: &'static str) -> Self {
        Self { refresh_state: "restart_required", restart_reason: Some(reason) }
    }
}

impl ClientView {
    pub fn refresh(&self) -> Refresh {
        match self.refresh_state.as_str() {
            _ if self.stale_call_seen => Refresh::restart("stale_call"),
            "restart_required" => Refresh::restart("tools_changed"),
            "waiting_refresh" => Refresh { refresh_state: "waiting_refresh", restart_reason: None },
            _ => Refresh::FRESH,
        }
    }
}

/// Merge all connections for each session. A static change takes precedence over a tool refresh.
pub fn session_refresh_hints(status: Option<&Status>) -> BTreeMap<String, Refresh> {
    let mut hints = BTreeMap::new();
    if let Some(status) = status {
        for c in &status.clients {
            let entry = hints.entry(c.session.clone()).or_insert(Refresh::FRESH);
            if entry.restart_reason.is_none() && c.refresh() != Refresh::FRESH {
                *entry = c.refresh();
            }
        }
    }
    let Ok(store) = Store::open_scoped() else { return BTreeMap::new() };
    if !store.is_owner() {
        hints.retain(|id, _| store.get(id).is_ok_and(|s| s.id == *id));
    }
    mount::running_mounts(&store, |s, changed, relay| {
        if changed {
            hints.insert(s.id.clone(), Refresh::restart("mounts_changed"));
        } else if relay && status.is_some() {
            hints.entry(s.id.clone()).or_insert(Refresh::restart("relay_disconnected"));
        }
    });
    hints
}

/// Whether the gateway is on: the `aca.gateway` plugin is installed and enabled
pub fn enabled() -> bool {
    plugin::registry().iter().any(|e| e.enabled && e.id == PLUGIN)
}

pub fn dir() -> PathBuf {
    paths::state_dir().join("gateway")
}

/// The socket's path. A Unix socket path is at most a hundred-odd bytes: when the state directory is too deep (tests, a different
/// ACA_HOME), put it in /tmp instead, named after the state directory
pub fn sock_path() -> PathBuf {
    let p = dir().join("gw.sock");
    if p.as_os_str().len() < 100 {
        return p;
    }
    let mut h = DefaultHasher::new();
    p.hash(&mut h);
    PathBuf::from(format!("/tmp/aca-gw-{:012x}.sock", h.finish() & 0xffff_ffff_ffff))
}

fn lock_path() -> PathBuf {
    dir().join("gw.lock")
}

fn pid_path() -> PathBuf {
    dir().join("gw.pid")
}

pub fn log_dir() -> PathBuf {
    dir().join("logs")
}

/// A server's lifecycle log.
pub fn log_of(server: &str) -> PathBuf {
    log_dir().join(format!("{}.log", plugin::safe(server)))
}

pub fn instance_log(server: &str, session: &str, project: Option<&Path>) -> PathBuf {
    if let Some(root) = project {
        log_of(&format!("{server}-project-{}", schema::digest(root)))
    } else if !session.is_empty() {
        log_of(&format!("{server}-{session}"))
    } else {
        log_of(server)
    }
}

fn calls_log() -> PathBuf {
    dir().join("calls.jsonl")
}

/// How to start a downstream MCP server
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Spec {
    pub provider_id: String,
    pub lazy: bool,
    pub idle_minutes: Option<u64>,
    /// Name: the prefix of the tool names (`<name>__<tool>`)
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub scope: Scope,
    /// Which plugin it belongs to (the agents setting in plugins.toml decides who gets it); None = everyone
    pub plugin: Option<String>,
    /// aca's own plugin-commands server: the tool names already carry the plugin name, so no prefix is added, and the plugin in the tool
    /// name decides who gets it
    pub tools: bool,
}

/// The gateway's settings (`[plugins."aca.gateway"] settings` in plugins.toml; the manifest has the defaults)
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// The `[mcps.<name>]` to offer agents through the gateway
    pub servers: Vec<String>,
    /// How long with nobody connected before exiting
    pub idle: Duration,
}

pub fn settings() -> Settings {
    let manifest = plugin::registry().into_iter().find(|e| e.id == PLUGIN).and_then(|e| plugin::read_manifest(Path::new(&e.path)).ok());
    let all = match manifest {
        Some((m, _)) => decl::settings(PLUGIN, &m),
        None => decl::want(PLUGIN).settings,
    };
    let servers = mount::server_names(&all);
    let mins = all.get("idle_minutes").and_then(|v| v.as_integer()).unwrap_or(10).max(1) as u64;
    Settings { servers, idle: Duration::from_secs(mins.saturating_mul(60)) }
}

fn plugin_scope(scope: &str) -> Scope {
    match scope {
        "project" => Scope::Project,
        "session" => Scope::Session,
        _ => Scope::Shared,
    }
}

fn plugin_server(e: &plugin::Entry, aca: &str, warn: impl FnOnce(&str)) -> Option<Spec> {
    let m = offer::supported_mcp(e, |mode| warn(&offer::mcp_warning(&e.id, mode))).filter(|m| m.via != "direct")?;
    Some(Spec {
        provider_id: e.id.clone(),
        lazy: e.mcp_ext.as_ref().is_some_and(|x| x.lazy),
        idle_minutes: e.mcp_ext.as_ref().and_then(|x| x.idle_minutes),
        name: plugin::safe(&e.id),
        command: aca.into(),
        args: vec!["plugin".into(), "mcp".into(), e.id.clone()],
        env: vec![],
        scope: plugin_scope(&m.scope),
        plugin: Some(e.id.clone()),
        tools: false,
    })
}

/// Which servers should be under the gateway now (recomputed every time someone lists tools, so changes to config.toml /
/// plugins.toml need no gateway restart)
pub fn catalog() -> Vec<Spec> {
    let Ok(catalog) = Catalog::load() else { return vec![] };
    catalog_specs(&catalog)
}

pub fn catalog_specs(catalog: &Catalog) -> Vec<Spec> {
    let conflicts = catalog.conflicts(false);
    let users = catalog.user_mcps(None, &conflicts, |id, reason| {
        if let Some(mode) = reason {
            mount::note(&offer::mcp_warning(id, mode));
        }
    });
    specs(catalog, &users, &conflicts)
}

fn specs(catalog: &Catalog, mcps: &[ResolvedMcp], conflicts: &mount::Conflicts<'_>) -> Vec<Spec> {
    let aca = crate::agent::self_exe();
    let mut out = vec![];
    let reg = &catalog.entries;
    out.extend(
        reg.iter()
            .filter(|e| e.enabled && e.id != PLUGIN && conflicts.allows_mcp(&e.id, true))
            .filter_map(|e| plugin_server(e, &aca, mount::note)),
    );
    if reg.iter().any(|e| e.enabled && !offer::agent_tools(e, catalog.wants.get(&e.id)).is_empty()) {
        out.push(Spec {
            provider_id: "tools".into(),
            lazy: false,
            idle_minutes: None,
            name: "tools".into(),
            command: String::new(),
            args: vec![],
            env: vec![],
            scope: Scope::Shared,
            plugin: None,
            tools: true,
        });
    }
    for m in mcps.iter().filter(|m| !m.plugin && m.route == Route::Gateway) {
        let def = &catalog.mcps[&m.id];
        out.push(Spec {
            provider_id: m.id.clone(),
            lazy: def.lazy,
            idle_minutes: def.idle_minutes,
            name: m.transport_name(),
            command: paths::expand(&def.command),
            args: def.args.clone(),
            env: def.env.iter().filter(|(k, _)| pool::allowed(k)).map(|(k, v)| (k.clone(), paths::expand(v))).collect(),
            scope: def.scope.unwrap_or_default(),
            plugin: None,
            tools: false,
        });
    }
    out
}

fn available(catalog: &Catalog, ctx: &ResolveCtx<'_>) -> Vec<Spec> {
    let conflicts = catalog.conflicts(false);
    let mcps = catalog.mcps_for(ctx, &conflicts, |id, why| {
        // Group-only selections are absent from the gateway-wide inventory's diagnostics.
        if catalog.group_mounts.mcps.contains(id) {
            let warning = match why {
                Some(mode) => offer::mcp_warning(id, mode),
                None => tr!("{id} 需要 gateway，但它未开启", "{id} requires the gateway, which is off"),
            };
            mount::note(&warning);
        }
    });
    let tools = mount::resolve_tools(catalog, ctx);
    specs(catalog, &mcps, &conflicts)
        .into_iter()
        .filter(|s| match (&s.plugin, s.tools) {
            (Some(id), _) => mcps.iter().any(|m| m.plugin && m.route == Route::Gateway && &m.id == id),
            (None, true) => !tools.is_empty(),
            (None, false) => true,
        })
        .collect()
}

fn off_file(session: &str) -> Res<PathBuf> {
    if session.is_empty() || session.contains('/') || session.contains('\0') {
        return Err(t!("会话 ID 无效", "invalid session ID").into());
    }
    Ok(dir().join("off").join(format!("{session}.json")))
}

fn read_off(file: &Path) -> Res<Vec<String>> {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| tr!("会话 MCP 开关文件损坏", "invalid session MCP switch file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(tr!("无法读取会话 MCP 开关：{e}", "can't read session MCP switches: {e}")),
    }
}

/// A reader sees either complete revision, even during an edit.
pub fn session_off_list(session: &str) -> Res<Vec<String>> {
    if session.is_empty() {
        return Ok(vec![]);
    }
    Ok(read_off(&off_file(session)?)?.iter().map(|n| plugin::safe(n)).collect())
}

pub fn off_for(session: &str) -> Vec<String> {
    session_off_list(session).unwrap_or_default()
}

pub(crate) fn clear_off(session: &str) -> Res<()> {
    match std::fs::remove_file(off_file(session)?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(tr!("无法删除会话 MCP 开关：{e}", "can't remove session MCP switches: {e}"))
        }
        _ => Ok(()),
    }
}

fn edit_off(file: &Path, server: &str, off: bool) -> Res<bool> {
    let io = |e: std::io::Error| tr!("无法保存会话 MCP 开关：{e}", "can't save session MCP switches: {e}");
    std::fs::create_dir_all(file.parent().unwrap()).map_err(io)?;
    let lock = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(file.with_extension("lock")).map_err(io)?;
    lock.lock().map_err(io)?;
    let mut names = read_off(file)?;
    let name = plugin::safe(server);
    let was = names.len();
    names.retain(|n| plugin::safe(n) != name);
    let was_off = names.len() != was;
    if off {
        names.push(name);
    }
    let tmp = file.with_extension(format!("{}.tmp", paths::uuid4()));
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).map_err(io)?;
    if let Err(e) = out.write_all(serde_json::to_string(&names).unwrap().as_bytes()).and_then(|_| std::fs::rename(&tmp, file)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io(e));
    }
    Ok(was_off)
}

/// Return the previous switch value from inside the lock, for undo.
pub fn set_session_off(session: &str, server: &str, off: bool) -> Res<bool> {
    let was_off = edit_off(&off_file(session)?, server, off)?;
    if was_off != off {
        let _ = ctl(json!({ "cmd": "changed" }));
    }
    Ok(was_off)
}

/// Servers this session can see through the gateway (filtered by who each plugin is for; ones switched off on the M page are
/// included): (server, switched off)
pub fn seen_by(session: &str) -> Vec<(Spec, bool)> {
    SessionContext::load(session).map(|ctx| ctx.servers()).unwrap_or_default()
}

struct SessionContext {
    store: Store,
    session: Session,
    role: Option<RouterRole>,
}

impl SessionContext {
    fn agent_kind(&self) -> String {
        crate::agent::tool(&config::load(), &self.session.tool).map(|t| t.kind).unwrap_or_default()
    }

    fn load(id: &str) -> Option<Self> {
        let store = Store::open().ok()?;
        if id.is_empty() {
            return Some(Self { store, session: Session::default(), role: None });
        }
        // Store::get also accepts prefixes and titles, which are never identities.
        let session = store.raw_get_exact(id).ok()??;
        if session.archived != 0 || session.tool.is_empty() {
            return None;
        }
        // A History restart can connect before the parent observes the successful spawn.
        let role = store.start_role(&session).ok()?;
        Some(Self { store, session, role })
    }

    fn servers(&self) -> Vec<(Spec, bool)> {
        let s = &self.session;
        let Ok(off) = session_off_list(&s.id) else { return vec![] };
        let Ok(mut catalog) = Catalog::load() else { return vec![] };
        if !catalog.gateway_enabled {
            return vec![];
        }
        catalog.select_group(&self.store, s, self.role);
        let kind = self.agent_kind();
        available(&catalog, &ResolveCtx { tool: &s.tool, kind: &kind, account: &s.account, role: self.role, project_root: None })
            .into_iter()
            .filter(|spec| spec.scope == Scope::Shared || !s.id.is_empty() && !s.dir.is_empty())
            .map(|spec| {
                let disabled = off.contains(&spec.name);
                (spec, disabled)
            })
            .collect()
    }
}

/// How many times each server was called in the last day, and which sessions use it (counted from the call log)
pub fn usage() -> std::collections::HashMap<String, (usize, Vec<String>)> {
    let since = paths::now().saturating_sub(86_400);
    let mut out: std::collections::HashMap<String, (usize, Vec<String>)> = Default::default();
    for l in std::fs::read_to_string(calls_log()).unwrap_or_default().lines() {
        let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
        if v["ts"].as_u64().unwrap_or(0) < since {
            continue;
        }
        let e = out.entry(v["server"].as_str().unwrap_or("").to_string()).or_default();
        e.0 += 1;
        let who = v["session"].as_str().unwrap_or("").to_string();
        if !who.is_empty() && !e.1.contains(&who) {
            e.1.push(who);
        }
    }
    out
}

/// Put `[mcps.<name>]` into / take it out of the gateway (changes the gateway's servers setting in plugins.toml). The next one to
/// list tools gets the new set
pub fn set_served(name: &str, on: bool) -> Res<()> {
    let cfg = config::load_ro()?.unwrap_or_default();
    match cfg.mcps.get(name) {
        Some(m) => check_served(name, m, on)?,
        None if on => return Err(tr!("config.toml 中没有有效的 [mcps.{name}]", "no valid [mcps.{name}] in config.toml")),
        None => {}
    }
    let mut servers = settings().servers;
    servers.retain(|s| s != name);
    if on {
        servers.push(name.to_string());
    }
    let mut table = decl::want(PLUGIN).settings;
    table.insert("servers".into(), toml::Value::Array(servers.into_iter().map(toml::Value::String).collect()));
    decl::set(PLUGIN, "settings", Some(toml::Value::Table(table)))?;
    let _ = ctl(json!({ "cmd": "changed" }));
    Ok(())
}

fn check_served(name: &str, m: &Mcp, on: bool) -> Res<()> {
    let key = format!("config.toml [mcps.{name}]");
    if !on {
        return if m.global == Some(true) {
            Err(tr!(
                "{key} 的 global = true 仍会挂载此服务，请先修改该配置",
                "{key} still mounts this server with global = true, change that setting first"
            ))
        } else {
            Ok(())
        };
    }
    if m.global == Some(false) {
        return Err(tr!("{key} 的 global = false 与 gateway 冲突", "{key} has global = false, conflicting with gateway"));
    }
    if m.via == Via::Direct {
        return Err(tr!("{key} 的 via = direct 与 gateway 冲突", "{key} has via = direct, conflicting with gateway"));
    }
    if !m.stdio() {
        return Err(tr!("{key} 不是 stdio 服务，请使用原生配置", "{key} requires native configuration, the gateway only supports stdio"));
    }
    Ok(())
}

/// Names of `[mcps.*]` in config.toml
pub fn mcps_names() -> Vec<String> {
    let cfg: toml::Table =
        std::fs::read_to_string(paths::config_dir().join("config.toml")).ok().and_then(|t| t.parse().ok()).unwrap_or_default();
    cfg.get("mcps").and_then(|m| m.as_table()).map(|t| t.keys().cloned().collect()).unwrap_or_default()
}

/// Keep the restart request for older gateways. Current gateways resolve plugin tools on demand.
pub fn notify_tools_changed() {
    let _ = ctl(json!({ "cmd": "restart", "server": "tools" }));
    let _ = ctl(json!({ "cmd": "changed" }));
}

/// How long to wait for the gateway at most (the status bar asks every few seconds and can't be held up by it)
const GATEWAY_WAIT: Duration = Duration::from_millis(300);

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
struct Identity {
    session: String,
    run_gen: u64,
    token_hash: String,
}

impl Identity {
    fn new(session: &str, run_gen: u64, token: &str) -> Self {
        Self { session: session.into(), run_gen, token_hash: format!("{:x}", Sha256::digest(token.as_bytes())) }
    }

    fn matches(&self, run_gen: u64, token: &str) -> bool {
        self.run_gen == run_gen && !token.is_empty() && self.token_hash == format!("{:x}", Sha256::digest(token.as_bytes()))
    }

    fn remember(&self) -> Res<()> {
        // Generation zero only disconnects legacy clients. SQLite owns the permanent v1 ban.
        if self.run_gen == 0 {
            return Ok(());
        }
        let io = |e: std::io::Error| tr!("无法保存 gateway 撤销记录：{e}", "can't save gateway revocations: {e}");
        std::fs::create_dir_all(dir()).map_err(io)?;
        let lock = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(dir().join("revoked.lock")).map_err(io)?;
        lock.lock().map_err(io)?;
        let mut records = revocations()?;
        if records.insert(self.clone()) {
            paths::write_private(&dir().join("revoked.json"), &serde_json::to_string(&records).unwrap()).map_err(io)?;
        }
        Ok(())
    }
}

fn revocations() -> Res<BTreeSet<Identity>> {
    match std::fs::read(dir().join("revoked.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| tr!("gateway 撤销记录损坏", "invalid gateway revocations")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(tr!("无法读取 gateway 撤销记录：{e}", "can't read gateway revocations: {e}")),
    }
}

/// Persist before detaching a session, even when no gateway is listening.
pub(crate) fn record_revocation(session: &str, run_gen: u64, instance_token: &str) -> Res<()> {
    Identity::new(session, run_gen, instance_token).remember()
}

pub fn revoke(session: &str, run_gen: u64, instance_token: &str) {
    let identity = Identity::new(session, run_gen, instance_token);
    // An unadvertised listener gets only a generic invalidation until it confirms v2.
    if !pid_path().is_file() && !ctl_within(json!({"cmd":"changed"}), GATEWAY_WAIT).is_ok_and(|v| v["aca_hello"] == 2) {
        return;
    }
    let _ = ctl_within(json!({"cmd":"revoke", "session":session, "run_gen":run_gen, "token_hash":identity.token_hash}), GATEWAY_WAIT);
}

/// Servers under the gateway that kept failing and were stopped (they only start again after `aca plugin gateway restart`
/// or a config change)
pub fn health_problems() -> Vec<Problem> {
    if !sock_path().exists() || !enabled() {
        return vec![];
    }
    let Ok(v) = ctl_within(json!({ "cmd": "status" }), GATEWAY_WAIT) else { return vec![] };
    stopped(PLUGIN, &v, paths::now())
}

fn stopped(plugin: &str, status: &serde_json::Value, now: u64) -> Vec<Problem> {
    status["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["stopped"].as_bool() == Some(true))
        .map(|s| {
            let name = s["name"].as_str().unwrap_or("");
            let what = match s["session"].as_str().filter(|x| !x.is_empty()) {
                Some(sess) => tr!("服务 {name}(会话 {sess})", "server {name} (session {sess})"),
                None => tr!("服务 {name}", "server {name}"),
            };
            let err = s["error"].as_str().unwrap_or("");
            Problem {
                plugin: plugin.into(),
                what,
                detail: tr!(
                    "连续失败,已停止:{err}(aca plugin gateway restart {name})",
                    "failed repeatedly and stopped: {err} (aca plugin gateway restart {name})"
                ),
                at: now,
            }
        })
        .collect()
}

/// Keep the registry order, with stopped servers after the gateway plugin's own failures.
pub fn all_health_problems() -> Vec<Problem> {
    let mut problems = plugin::health::plugin_problems();
    let servers = health_problems();
    if !servers.is_empty() {
        problems.extend(servers);
        let reg = plugin::read_registry_ro().unwrap_or_default();
        problems.sort_by_key(|p| reg.iter().position(|e| e.id == p.plugin));
    }
    problems
}

/// Send a control command to the running gateway and read the line it replies
pub fn ctl(cmd: Value) -> Res<Value> {
    ctl_within(cmd, Duration::from_secs(10))
}

/// Same as [`ctl`], waiting at most `wait` (things like the status bar asking every few seconds mustn't get held up by it)
pub fn ctl_within(cmd: Value, wait: Duration) -> Res<Value> {
    let s = UnixStream::connect(sock_path()).map_err(|_| t!("gateway 未运行", "the gateway isn't running").to_string())?;
    s.set_read_timeout(Some(wait)).ok();
    s.set_write_timeout(Some(wait)).ok();
    let mut w = s.try_clone().map_err(|e| e.to_string())?;
    let mut msg = json!({ "aca": "ctl" });
    if let (Some(o), Value::Object(c)) = (msg.as_object_mut(), cmd) {
        o.extend(c);
    }
    writeln!(w, "{msg}").map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).map_err(|e| e.to_string())?;
    serde_json::from_str(&line).map_err(|_| t!("无法解析 gateway 的响应", "can't read the gateway's answer").to_string())
}

/// `aca plugin gateway status`: whether it's running, who's connected, how each server under it is doing, the last few calls
pub fn status_text() -> String {
    let mut out = vec![];
    if !enabled() {
        out.push(
            t!(
                "gateway 未开启(aca plugin enable aca.gateway;未安装:aca plugin install <aca 仓库>/plugins/gateway)",
                "the gateway is off (aca plugin enable aca.gateway; not installed: aca plugin install <aca repo>/plugins/gateway)"
            )
            .to_string(),
        );
    }
    match ctl(json!({ "cmd": "status" })) {
        Err(e) => out.push(tr!("{e}(第一个 agent 连接时会自动启动)", "{e} (it starts when the first agent connects)")),
        Ok(v) => {
            out.push(tr!(
                "运行中:pid {},已运行 {} 秒,{} 个连接",
                "running: pid {}, up {} s, {} connections",
                v["pid"],
                v["up"],
                v["clients"].as_array().map_or(0, Vec::len)
            ));
            for c in v["clients"].as_array().into_iter().flatten() {
                let s = c["session"].as_str().filter(|s| !s.is_empty()).unwrap_or("-");
                out.push(tr!("  已连接:会话 {s},{} 秒", "  connected: session {s}, {} s", c["secs"]));
            }
            for s in v["servers"].as_array().into_iter().flatten() {
                let who = s["session"].as_str().filter(|x| !x.is_empty()).map(|x| tr!("(会话 {x})", " (session {x})")).unwrap_or_default();
                let err = s["error"].as_str().filter(|x| !x.is_empty()).map(|x| format!(" · {x}")).unwrap_or_default();
                out.push(tr!(
                    "  服务 {}{who}:{} · {} 个工具{err}",
                    "  server {}{who}: {} · {} tools{err}",
                    s["name"].as_str().unwrap_or(""),
                    s["state"].as_str().unwrap_or(""),
                    s["tools"]
                ));
            }
        }
    }
    let calls = std::fs::read_to_string(calls_log()).unwrap_or_default();
    let recent: Vec<&str> = calls.lines().rev().take(5).collect();
    if !recent.is_empty() {
        out.push(t!("最近调用:", "recent calls:").to_string());
        for l in recent.into_iter().rev() {
            let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
            let ok = if v["ok"].as_bool() == Some(true) { "✓" } else { "✕" };
            out.push(format!(
                "  {ok} {} {} {} ms({})",
                v["server"].as_str().unwrap_or(""),
                v["tool"].as_str().unwrap_or(""),
                v["ms"],
                v["session"].as_str().unwrap_or("-")
            ));
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_commands_explain_explicit_and_unsupported_settings() {
        let mut m = Mcp { command: "example".into(), global: Some(true), ..Default::default() };
        assert!(check_served("x", &m, false).unwrap_err().contains("global = true"));
        m.global = Some(false);
        assert!(check_served("x", &m, true).unwrap_err().contains("global = false"));
        m.global = None;
        m.via = Via::Direct;
        assert!(check_served("x", &m, true).unwrap_err().contains("via = direct"));
        m.via = Via::Auto;
        assert!(check_served("x", &m, true).is_ok());
        m.lazy = true;
        assert!(check_served("x", &m, true).is_ok());
        m.via = Via::Direct;
        assert!(check_served("x", &m, true).is_err());
    }

    #[test]
    fn gateway_specs_use_only_selected_user_stdio_servers() {
        let mut cat = Catalog { gateway_enabled: true, ..Default::default() };
        let ctx = ResolveCtx { tool: "custom", kind: "claude", account: "work", ..Default::default() };
        let m = Mcp { command: "x".into(), agents: vec!["custom:work".into()], scope: Some(Scope::Session), ..Default::default() };
        cat.mcps.insert("x.y".into(), m.clone());
        assert!(available(&cat, &ctx).is_empty());
        cat.group_mounts.mcps.insert("x.y".into());
        let specs = available(&cat, &ctx);
        assert_eq!(specs.len(), 1);
        assert!(specs[0].scope == Scope::Session && specs[0].name == "x-y");
        assert!(available(&cat, &ResolveCtx { account: "private", ..ctx }).is_empty());
        cat.group_mounts.mcps.clear();
        let m = Mcp { global: Some(true), ..m };
        let project = Mcp { scope: Some(Scope::Project), ..m.clone() };
        assert!(check_served("x.y", &project, true).is_ok());
        cat.mcps.insert("x.y".into(), project.clone());
        assert_eq!(available(&cat, &ctx)[0].scope, Scope::Project);
        cat.mcps.insert("x.y".into(), Mcp { lazy: true, idle_minutes: Some(3), ..m.clone() });
        let specs = available(&cat, &ctx);
        assert!(specs[0].lazy && specs[0].idle_minutes == Some(3));
        for rejected in [
            Mcp { via: Via::Direct, lazy: true, ..m.clone() },
            Mcp { via: Via::Direct, ..project },
            Mcp { via: Via::Direct, ..m.clone() },
            Mcp { url: Some("https://example.org".into()), ..m },
        ] {
            cat.mcps.insert("x.y".into(), rejected);
            assert!(available(&cat, &ctx).is_empty());
            assert!(cat.user_mcps(None, &cat.conflicts(false), |_, _| {}).iter().all(|s| s.route != Route::Gateway));
        }
    }

    #[test]
    fn concurrent_switches_preserve_unlisted_names_and_reject_corrupt_state() {
        let dir = std::env::temp_dir().join(format!("aca-off-{}", paths::uuid4()));
        let file = dir.join("session.json");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&file, r#"["not.shown","old.name","old-name"]"#).unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                barrier.wait();
                edit_off(&file, "old-name", false).unwrap()
            });
            barrier.wait();
            assert!(!edit_off(&file, "new.server", true).unwrap());
            assert!(other.join().unwrap());
        });
        assert_eq!(read_off(&file).unwrap(), ["not.shown", "new-server"]);
        assert!(edit_off(&file, "new-server", true).unwrap());
        assert!(edit_off(&file, "new.server", false).unwrap());
        assert_eq!(read_off(&file).unwrap(), ["not.shown"]);
        std::fs::write(&file, "{").unwrap();
        assert!(edit_off(&file, "x", true).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{");
        assert!(off_file("../outside").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_gateway_servers_that_gave_up_count() {
        let status = serde_json::json!({ "servers": [
            { "name": "web", "session": "", "state": "failed", "error": "退出了 (×5)", "stopped": true },
            { "name": "fs", "session": "", "state": "failed", "error": "退出了 (×2)", "stopped": false },
            { "name": "pw", "session": "ab12", "state": "failed", "error": "x (×5)", "stopped": true },
            { "name": "ok", "session": "", "state": "ready", "error": "" }
        ]});
        crate::i18n::with(crate::i18n::Lang::Zh, || {
            let got = stopped("aca.gateway", &status, 7);
            let whats: Vec<&str> = got.iter().map(|p| p.what.as_str()).collect();
            assert_eq!(whats, ["服务 web", "服务 pw(会话 ab12)"]);
            assert!(got[0].detail.contains("退出了 (×5)") && got[0].detail.contains("restart web"));
        });
    }

    #[test]
    fn plugin_specs_preserve_scope_lazy_and_idle() {
        for (scope, lazy, expected) in [
            ("project", false, Some(Scope::Project)),
            ("shared", true, Some(Scope::Shared)),
            ("project", true, Some(Scope::Project)),
            ("shared", false, Some(Scope::Shared)),
            ("session", false, Some(Scope::Session)),
        ] {
            let entry =
                serde_json::from_value(json!({"mcp":{"via":"gateway","scope":scope},"mcp_ext":{"lazy":lazy,"idle_minutes":0}})).unwrap();
            let mut warning = String::new();
            let server = plugin_server(&entry, "aca", |s| warning.push_str(s));
            assert!(server.as_ref().is_some_and(|s| s.lazy == lazy && s.idle_minutes == Some(0)));
            assert_eq!(server.map(|s| s.scope), expected);
            assert_eq!(warning.is_empty(), expected.is_some());
        }
    }

    #[test]
    fn direct_and_gateway_use_the_same_targets_account_and_role() {
        let mut catalog = Catalog { gateway_enabled: true, ..Default::default() };
        catalog.entries.push(
            serde_json::from_value(json!({
                "id":"x", "enabled":true, "mcp":{"targets":["claude"]}
            }))
            .unwrap(),
        );
        catalog.wants.insert("x".into(), decl::Want { agents: vec!["custom:work".into()], ..Default::default() });
        let yes = ResolveCtx { kind: "claude", tool: "custom", account: "work", ..Default::default() };
        for (via, route) in [("direct", Route::Direct), ("gateway", Route::Gateway), ("auto", Route::Gateway)] {
            catalog.entries[0].mcp.as_mut().unwrap().via = via.into();
            for ctx in [
                ResolveCtx { kind: "codex", ..yes },
                ResolveCtx { account: "other", ..yes },
                ResolveCtx { role: Some(crate::store::RouterRole::Project), ..yes },
            ] {
                assert!(mount::resolve_mcps(&catalog, &ctx).is_empty());
                assert!(available(&catalog, &ctx).is_empty());
                assert!(!mount::resolve(&catalog, &ctx).needs_relay());
                assert!(mount::signature(&catalog, &ctx).is_empty());
            }
            let plan = mount::resolve(&catalog, &yes);
            assert_eq!(plan.mcps, mount::resolve_mcps(&catalog, &yes));
            assert_eq!(plan.mcps.len(), 1);
            assert_eq!(plan.mcps[0].route, route);
            assert_eq!(plan.needs_relay(), route == Route::Gateway);
            assert_eq!(available(&catalog, &yes).len(), usize::from(route == Route::Gateway));
            assert_eq!(mount::signature(&catalog, &yes), format!("x:mcp-{via} gateway"));
            let bindings = mount::materialize(&plan, None);
            assert_eq!(bindings.mcp[0].0, if route == Route::Gateway { SERVER } else { "aca-x" });
        }
    }

    #[test]
    fn a_deep_state_directory_gets_a_short_socket_path() {
        let p = sock_path();
        assert!(p.as_os_str().len() < 104, "{}", p.display());
    }
}
