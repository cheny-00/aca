//! One reader and bounded writer per relay. Only request workers wait for discovery or execution.
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use super::down::{Down, DownGen, Lease};
use super::executor::{self, Limit};
use super::pool::{self, BackendHandle, InstanceKey, InstanceScope, Pool};
use super::schema::{Schema, digest};
use super::{ClientView, Identity, InstanceView, Selector, SessionContext, Spec, catalog, dir, pid_path, revocations, settings, sock_path};
use crate::paths::Res;
use crate::runtime::{self, MountState};
use crate::{plugin::tools, tr};
use serde_json::{Value, json};

const KNOWN: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const PROTOCOL: &str = "2025-11-25";
pub(super) const MAX_LINE: usize = 8 * 1024 * 1024;

pub(super) fn line(input: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut buf = vec![];
    input.take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf).ok()?;
    (!buf.is_empty() && buf.len() <= MAX_LINE).then_some(buf)
}

#[derive(Clone)]
enum Source {
    Plugin { provider_id: String, digest: String },
    // The immutable instance key binds the provider, server, scope and launch digest.
    Server { target_down: Arc<Down>, schema: Arc<Schema> },
}

#[derive(Clone)]
struct ToolRoute {
    tool_name: String,
    source: Source,
}

impl ToolRoute {
    fn label(&self) -> String {
        match &self.source {
            Source::Plugin { provider_id, .. } => format!("plugin[{provider_id}].commands"),
            Source::Server { target_down: d, .. } if d.spec.plugin.is_some() => format!("plugin[{}].mcp", d.spec.provider_id),
            Source::Server { target_down: d, .. } => format!("[mcps.{}]", d.spec.provider_id),
        }
    }
}

#[derive(Default)]
struct Listing {
    revision: u64,
    tools: Vec<Value>,
    routes: HashMap<String, ToolRoute>,
    collisions: HashSet<String>,
    digest: String,
}

impl Listing {
    fn add(&mut self, tool: Value, route: ToolRoute) {
        let name = tool["name"].as_str().unwrap();
        if self.collisions.contains(name) {
            return;
        }
        if let Some(old) = self.routes.remove(name) {
            let (a, b) = (old.label(), route.label());
            crate::mount::note(&tr!("工具名 {name} 冲突，已跳过 {a} 和 {b}", "conflicting tool {name}, skipping {a} and {b}"));
            self.collisions.insert(name.into());
            return;
        }
        self.routes.insert(name.into(), route);
        self.tools.push(tool);
    }
}

#[derive(Default)]
struct Delivery {
    revision: u64,
    view: ClientView,
    routes: HashMap<String, ToolRoute>,
    collisions: HashSet<String>,
    pending: VecDeque<(Value, u64, String)>,
    seq: u64,
    delivered: u64,
    stale_calls: u32,
}

impl Delivery {
    fn sent(&mut self, id: &Value, list: Listing) {
        self.seq += 1;
        self.routes = list.routes;
        // A notification can overtake a slow discovery or a queued list response.
        if list.revision == self.revision {
            self.collisions = list.collisions;
            self.view.current_digest = list.digest.clone();
        }
        self.view.sent_digest = list.digest.clone();
        self.pending.push_back((id.clone(), self.seq, list.digest));
        if self.pending.len() > 64 {
            self.pending.pop_front();
        }
    }

    fn ack(&mut self, id: &Value) {
        let Some(i) = self.pending.iter().position(|p| p.0 == *id) else { return };
        let (_, seq, digest) = self.pending.remove(i).unwrap();
        if seq > self.delivered {
            self.delivered = seq;
            if digest == self.view.current_digest {
                self.stale_calls = 0;
                self.view.stale_call_seen = false;
            }
            self.view.delivered_digest = digest;
        }
    }

    fn status(&self, secs: u64) -> ClientView {
        let mut v = self.view.clone();
        v.secs = secs;
        let stale = v.delivered_digest != v.current_digest;
        v.refresh_state = if v.stale_call_seen || stale && !v.supports_refresh {
            "restart_required"
        } else if stale {
            "waiting_refresh"
        } else {
            "fresh"
        }
        .into();
        v
    }
}

struct Out {
    bytes: Vec<u8>,
    last: bool,
}

pub(super) struct Client {
    pub id: u64,
    pub session: String,
    pub identity: Option<Identity>,
    token: String,
    pub backend: BackendHandle,
    since: Instant,
    socket: UnixStream,
    out: mpsc::SyncSender<Out>,
    bytes: AtomicUsize,
    closed: AtomicBool,
    // Each connection has its own request-id namespace.
    active: Mutex<HashMap<Value, Arc<Request>>>,
    versioned: bool,
    delivery: Mutex<Delivery>,
}

pub(super) struct Request {
    pub client: Weak<Client>,
    id: Value,
    list: bool,
    pub cancelled: AtomicBool,
    target: Mutex<Option<(Weak<DownGen>, u64)>>,
    pub lease: Mutex<Option<Lease>>,
}

impl Request {
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let target = self.target.lock().unwrap().take();
        if let Some((g, id)) = target
            && let Some(g) = g.upgrade()
        {
            g.cancel(id);
        }
        self.lease.lock().unwrap().take();
    }

    pub fn downstream(&self, g: &Arc<DownGen>, id: u64) {
        *self.target.lock().unwrap() = Some((Arc::downgrade(g), id));
        if self.cancelled() {
            self.cancel();
        }
    }

    fn complete(&self, mut msg: Value, last: bool, list: Option<Listing>) {
        self.lease.lock().unwrap().take();
        let Some(c) = self.client.upgrade() else { return };
        let mut active = c.active.lock().unwrap();
        if !active.get(&self.id).is_some_and(|req| std::ptr::eq(req.as_ref(), self)) {
            return;
        }
        msg["id"] = self.id.clone();
        if let Some(list) = list {
            c.delivery.lock().unwrap().sent(&self.id, list);
        }
        c.queue(&msg, last);
        active.remove(&self.id);
    }

    pub fn finish(&self, msg: Value) {
        self.complete(msg, false, None);
    }

    pub fn result(&self, result: Value) {
        self.finish(json!({"jsonrpc":"2.0","result":result}));
    }

    pub fn fail(&self, message: String) {
        self.finish(json!({"jsonrpc":"2.0","error":{"code":-32000,"message":message}}));
    }

    pub fn deny(&self, message: String) {
        self.finish(json!({"jsonrpc":"2.0","error":{"code":-32001,"message":message}}));
    }

    fn caller(&self, gw: &Gw, client: &Client) -> Option<SessionContext> {
        if self.cancelled() || client.closed.load(Ordering::Acquire) {
            return None;
        }
        let ctx = client.context(gw);
        if ctx.is_none() {
            self.complete(json!({"jsonrpc":"2.0","error":{"code":-32001,"message":invalid_identity()}}), true, None);
        }
        ctx
    }
}

#[derive(PartialEq)]
struct Access {
    group: String,
    dir: String,
    tool: String,
    account: String,
    role: Option<crate::store::RouterRole>,
}

impl From<&SessionContext> for Access {
    fn from(ctx: &SessionContext) -> Self {
        let s = &ctx.session;
        Self { group: s.group.clone(), dir: s.dir.clone(), tool: s.tool.clone(), account: s.account.clone(), role: ctx.role }
    }
}

pub(super) struct Call {
    pub gw: Arc<Gw>,
    pub client: Arc<Client>,
    pub req: Arc<Request>,
    route: ToolRoute,
    access: Access,
}

impl Call {
    pub fn tool(&self) -> &str {
        &self.route.tool_name
    }

    pub fn authorized(&self) -> bool {
        let Some(ctx) = self.req.caller(&self.gw, &self.client) else { return false };
        let route = match &self.route.source {
            Source::Plugin { provider_id, digest } => {
                let mut plugins = tools::schemas_for(&self.client.session).into_iter().filter(|t| t.tool["name"] == self.tool());
                plugins.next().is_some_and(|t| t.provider_id == *provider_id && t.digest == *digest) && plugins.next().is_none()
            }
            Source::Server { target_down: d, .. } => InstanceKey::resolve(&d.spec, &ctx, &self.client).is_some_and(|key| {
                key == d.key && self.gw.pool.lock().unwrap().downs.get(&key).is_some_and(|current| Arc::ptr_eq(d, current))
            }),
        };
        // Resolving the project root can itself block in git.
        let Some(ctx) = self.req.caller(&self.gw, &self.client) else { return false };
        if !route
            || self.access != Access::from(&ctx)
            || !ctx.servers().iter().any(|(spec, off)| {
                !off && match &self.route.source {
                    Source::Plugin { .. } => spec.tools,
                    Source::Server { target_down, schema } => *spec == target_down.spec && target_down.matches(schema, self.tool()),
                }
            })
        {
            self.gw.stale(&self.client, &self.req, self.tool());
            return false;
        }
        !self.req.cancelled()
    }
}

impl Client {
    fn hello(hello: &Value, socket: UnixStream, id: u64, out: mpsc::SyncSender<Out>) -> Option<Self> {
        let session = hello["session"].as_str()?.to_string();
        let identity = if let Some(version) = hello.get("aca_hello") {
            if version != 2 {
                return None;
            }
            let token = hello["instance_token"].as_str()?;
            if session.is_empty() {
                if !token.is_empty() || !hello["run_gen"].is_null() {
                    return None;
                }
                None
            } else {
                let generation = hello["run_gen"].as_u64()?;
                if generation == 0 || token.trim().is_empty() {
                    return None;
                }
                Some(Identity::new(&session, generation, token))
            }
        } else {
            if hello.get("run_gen").is_some() || hello.get("instance_token").is_some() {
                return None;
            }
            None
        };
        let mut backend = BackendHandle {
            kind: hello["backend"].as_str().unwrap_or_default().into(),
            endpoint: hello["backend_endpoint"].as_str().unwrap_or_default().into(),
        };
        if let Some(identity) = &identity {
            let record = runtime::load_mount_record(&session).ok()??;
            let (kind, endpoint) = if let Some(c) = record.committed.filter(|c| identity.matches(c.run_gen, &c.instance_token)) {
                // After commit tmux records pid:start_time, not the socket label from the relay.
                let endpoint = if c.backend_kind == "tmux" { String::new() } else { c.backend_endpoint };
                (c.backend_kind, endpoint)
            } else {
                let p = record.pending.filter(|p| identity.matches(p.run_gen, &p.instance_token))?;
                (p.backend_kind, p.backend_endpoint)
            };
            if backend.kind.is_empty() {
                backend.kind = kind;
            }
            if backend.endpoint.is_empty() {
                backend.endpoint = endpoint;
            }
        }
        if !matches!(backend.kind.as_str(), "" | "tmux" | "tern" | "rex") {
            return None;
        }
        Some(Self {
            id,
            session,
            identity,
            backend,
            socket,
            out,
            token: hello["instance_token"].as_str().unwrap_or_default().into(),
            since: Instant::now(),
            bytes: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            active: Mutex::default(),
            versioned: hello.get("aca_hello").is_some(),
            delivery: Mutex::default(),
        })
    }

    pub fn instance(&self) -> InstanceScope {
        InstanceScope::Session {
            id: self.session.clone(),
            run_gen: self.identity.as_ref().map_or(0, |i| i.run_gen),
            instance_token: self.token.clone(),
        }
    }

    fn context(&self, gw: &Gw) -> Option<SessionContext> {
        let ctx = SessionContext::load(&self.session)?;
        if self.session.is_empty() {
            return Some(ctx);
        }
        let record = runtime::load_mount_record(&self.session).ok()??;
        let Some(identity) = &self.identity else {
            let legacy = ctx.session.history == 0
                && record.pending.is_none()
                && record.committed.is_some_and(|c| {
                    c.instance_token.is_empty()
                        && c.run_gen == 0
                        && matches!(c.receipt.state, MountState::Unstarted | MountState::Adopted | MountState::Legacy)
                });
            return (legacy && !ctx.store.is_v1_forbidden(&self.session).ok()?).then_some(ctx);
        };
        let matches_backend = |kind: &str, endpoint: &str| {
            (kind.is_empty() || self.backend.kind == kind) && (endpoint.is_empty() || self.backend.endpoint == endpoint)
        };
        let committed = record.committed.as_ref().is_some_and(|c| {
            c.receipt.state == MountState::Committed
                && matches_backend(&c.backend_kind, if c.backend_kind == "tmux" { "" } else { &c.backend_endpoint })
                && identity.matches(c.run_gen, &c.instance_token)
        });
        let pending = record.pending.is_some_and(|p| {
            !p.attempt_id.is_empty()
                && record.committed.is_none_or(|c| c.run_gen < p.run_gen)
                && p.receipt.state == MountState::Committed
                && matches_backend(&p.backend_kind, &p.backend_endpoint)
                && identity.matches(p.run_gen, &p.instance_token)
        });
        if (!committed && !pending) || gw.revoked.lock().unwrap().contains(identity) || revocations().ok()?.contains(identity) {
            return None;
        }
        Some(ctx)
    }

    pub fn send(&self, msg: &Value) {
        self.queue(msg, false);
    }

    fn queue(&self, msg: &Value, last: bool) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut bytes = serde_json::to_vec(msg).unwrap();
        bytes.push(b'\n');
        if self.bytes.fetch_add(bytes.len(), Ordering::Relaxed) + bytes.len() > MAX_LINE || self.out.try_send(Out { bytes, last }).is_err()
        {
            self.close();
        }
    }

    fn write_loop(me: Weak<Self>, mut socket: UnixStream, rx: mpsc::Receiver<Out>) {
        for out in rx {
            let Some(client) = me.upgrade() else { break };
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut bytes = &out.bytes[..];
            while !bytes.is_empty() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if socket.set_write_timeout(Some(remaining)).is_err() {
                    return client.close();
                }
                match socket.write(bytes) {
                    Ok(0) | Err(_) => return client.close(),
                    Ok(n) => bytes = &bytes[n..],
                }
            }
            client.bytes.fetch_sub(out.bytes.len(), Ordering::Relaxed);
            if out.last {
                return client.close();
            }
        }
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }

    fn cancel_all(&self) {
        let active = std::mem::take(&mut *self.active.lock().unwrap());
        for req in active.into_values() {
            req.cancel();
        }
    }
}

pub(super) struct Gw {
    pool: Mutex<Pool>,
    specs: Mutex<Vec<Spec>>,
    revoked: Mutex<BTreeSet<Identity>>,
    last: Mutex<Instant>,
    next: AtomicU64,
    started: Instant,
    pub executor: Limit,
    workers: AtomicUsize,
}

/// `aca plugin gateway serve`: runs until nobody has been connected for longer than the set minutes, or someone sends stop
pub fn serve() -> Res<i32> {
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    // Direct CLI starts need the same clean environment as relay starts, before spawning threads.
    if std::env::args_os().next().is_none_or(|name| name != "aca-gateway") {
        return Err(pool::serve_command().exec().to_string());
    }
    pool::base();
    let sock = sock_path();
    // A leftover socket file: if it can't be connected to, nobody is listening, so delete it and create it again
    if sock.exists() {
        if UnixStream::connect(&sock).is_ok() {
            return Err(tr!("gateway 已在运行({})", "the gateway is already running ({})", sock.display()));
        }
        let _ = std::fs::remove_file(&sock);
    }
    let listener = UnixListener::bind(&sock).map_err(|e| tr!("无法监听 {}:{e}", "can't listen on {}: {e}", sock.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
    }
    let _ = std::fs::write(pid_path(), std::process::id().to_string());
    let gw = Arc::new(Gw {
        pool: Mutex::default(),
        executor: Limit::new(16, 4, 2),
        workers: AtomicUsize::new(0),
        specs: Mutex::new(catalog()),
        revoked: Mutex::new(BTreeSet::new()),
        last: Mutex::new(Instant::now()),
        next: AtomicU64::new(1),
        started: Instant::now(),
    });
    let unit_ms = cfg!(debug_assertions)
        .then(|| std::env::var("ACA_GATEWAY_IDLE_UNIT_MS").ok()?.parse::<u64>().ok())
        .flatten()
        .filter(|ms| *ms > 0)
        .unwrap_or(60_000);
    let idle = Duration::from_millis((settings().idle.as_secs() / 60).saturating_mul(unit_ms));
    let g = gw.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis((unit_ms / 10).clamp(5, 5000)));
            g.shutdown(Some((unit_ms, idle)));
        }
    });
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        let g = gw.clone();
        std::thread::spawn(move || g.handle(conn));
    }
    Ok(0)
}

impl Gw {
    fn shutdown(&self, timer: Option<(u64, Duration)>) {
        let (clients, downs) = {
            let mut p = self.pool.lock().unwrap();
            if p.stopping {
                return;
            }
            if let Some((unit, idle)) = timer {
                let now = Instant::now();
                let mut last = self.last.lock().unwrap();
                if p.clients.is_empty() && p.downs.values().any(|d| d.leased()) {
                    *last = now;
                }
                if !p.clients.is_empty() || now.duration_since(*last) < idle {
                    p.downs.retain(|_, d| !d.reap_idle(now, unit, idle));
                    return;
                }
            }
            p.stopping = true;
            (std::mem::take(&mut p.clients), std::mem::take(&mut p.downs))
        };
        for c in clients {
            c.close();
            c.cancel_all();
        }
        for d in downs.into_values() {
            d.reset(true);
        }
        self.executor.drain();
        super::down::drain();
        let _ = std::fs::remove_file(sock_path());
        let _ = std::fs::remove_file(pid_path());
        std::process::exit(0)
    }

    fn handle(self: &Arc<Self>, conn: UnixStream) {
        let Ok(mut out) = conn.try_clone() else { return };
        let _ = out.set_write_timeout(Some(Duration::from_secs(3)));
        let mut input = BufReader::new(conn);
        let Some(first) = line(&mut input) else { return };
        let hello: Value = serde_json::from_slice(&first).unwrap_or_default();
        if hello["aca"] == "ctl" {
            let reply = self.ctl(&hello);
            let _ = writeln!(out, "{reply}");
            if reply["shutdown"] == true {
                self.shutdown(None);
            }
            return;
        }
        let versioned = hello.get("aca_hello").is_some();
        let Ok(socket) = out.try_clone() else { return };
        let (tx, rx) = mpsc::sync_channel(64);
        let client = Client::hello(&hello, socket, self.next.fetch_add(1, Ordering::Relaxed), tx);
        let mut pool = self.pool.lock().unwrap();
        if pool.stopping {
            return;
        }
        let mut kind = String::new();
        let Some(client) = client.filter(|c| {
            c.context(self).is_some_and(|ctx| {
                kind = ctx.agent_kind();
                c.identity.is_none() || ctx.store.is_v1_forbidden(&c.session) == Ok(true) || ctx.store.forbid_v1(&c.session).is_ok()
            })
        }) else {
            drop(pool);
            if versioned {
                let _ = writeln!(out, "{}", json!({"aca_hello_ack":2,"ok":false,"error":invalid_identity()}));
            }
            return;
        };
        if versioned && writeln!(out, "{}", json!({"aca_hello_ack":2,"ok":true})).is_err() {
            return;
        }
        client.delivery.lock().unwrap().view =
            ClientView { session: client.session.clone(), supports_refresh: kind != "codex", agent_kind: kind, ..Default::default() };
        let client = Arc::new(client);
        pool.clients.push(client.clone());
        drop(pool);
        let weak = Arc::downgrade(&client);
        std::thread::spawn(move || Client::write_loop(weak, out, rx));
        while let Some(bytes) = line(&mut input) {
            if client.closed.load(Ordering::Acquire) {
                break;
            }
            if bytes.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice(&bytes) {
                Ok(msg) => self.on_message(&client, msg),
                Err(_) => client.send(&json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}})),
            }
        }
        // One-shot relays half-close stdin immediately after tools/list. Let the writer flush that reply.
        let eof = Instant::now();
        while !client.closed.load(Ordering::Acquire)
            && eof.elapsed() < Duration::from_secs(3)
            && (client.active.lock().unwrap().values().any(|r| r.list) || client.bytes.load(Ordering::Acquire) != 0)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.gone(&client);
    }

    fn gone(&self, client: &Client) {
        client.close();
        client.cancel_all();
        let mut pool = self.pool.lock().unwrap();
        let retired = pool.remove(client);
        if pool.clients.is_empty() {
            *self.last.lock().unwrap() = Instant::now();
        }
        drop(pool);
        for d in retired {
            d.reset(true);
        }
    }

    fn on_message(self: &Arc<Self>, client: &Arc<Client>, mut msg: Value) {
        let method = msg["method"].as_str().unwrap_or("");
        let Some(id) = msg.get("id").cloned() else {
            if method == "notifications/cancelled" {
                let req = client.active.lock().unwrap().remove(&msg["params"]["requestId"]);
                if let Some(req) = req {
                    req.cancel();
                }
            }
            return;
        };
        if client.versioned && msg["aca_listed_ack"] == 2 && method.is_empty() {
            client.delivery.lock().unwrap().ack(&id);
            return;
        }
        let reply = |result: Value| client.send(&json!({"jsonrpc":"2.0","id":id,"result":result}));
        match method {
            "initialize" => {
                let want = msg["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL);
                let v = if KNOWN.contains(&want) { want } else { PROTOCOL };
                reply(json!({
                    "protocolVersion": v, "capabilities": { "tools": { "listChanged": true } },
                    "serverInfo": { "name": "aca-gateway", "version": env!("CARGO_PKG_VERSION") },
                }));
            }
            "ping" => reply(json!({})),
            "tools/list" | "tools/call" => {
                let list = method == "tools/list";
                let req = Arc::new(Request {
                    client: Arc::downgrade(client),
                    list,
                    id: id.clone(),
                    cancelled: AtomicBool::new(false),
                    target: Mutex::default(),
                    lease: Mutex::default(),
                });
                let mut active = client.active.lock().unwrap();
                if active.contains_key(&id) || active.len() >= 64 || client.closed.load(Ordering::Acquire) {
                    drop(active);
                    return client.close();
                }
                active.insert(id, req.clone());
                drop(active);
                if self.workers.fetch_add(1, Ordering::Relaxed) >= 128 {
                    self.workers.fetch_sub(1, Ordering::Relaxed);
                    return req.fail(tr!("gateway 忙，请稍后重试", "gateway busy, please retry"));
                }
                let client = client.clone();
                let gw = self.clone();
                std::thread::spawn(move || {
                    if let Some(ctx) = req.caller(&gw, &client) {
                        if list {
                            let mut list = gw.list(&client, &ctx, &req);
                            if req.caller(&gw, &client).is_some() {
                                let tools = std::mem::take(&mut list.tools);
                                req.complete(json!({"jsonrpc":"2.0","result":{"tools":tools}}), false, Some(list));
                            }
                        } else {
                            gw.call(client, ctx, req, msg["params"].take());
                        }
                    }
                    gw.workers.fetch_sub(1, Ordering::Relaxed);
                });
            }
            _ => client.send(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":format!("method not found: {method}")}})),
        }
    }

    fn refresh(self: &Arc<Self>) {
        let now = catalog();
        let mut specs = self.specs.lock().unwrap();
        if *specs == now {
            return;
        }
        let retired: Vec<_> = self
            .pool
            .lock()
            .unwrap()
            .downs
            .extract_if(|key, d| specs.iter().any(|s| s.name == key.server_id) && !now.contains(&d.spec))
            .map(|(_, d)| d)
            .collect();
        *specs = now;
        drop(specs);
        for d in retired {
            d.reset(true);
            d.key.schema.invalidate();
        }
        self.changed();
    }

    fn changed(self: &Arc<Self>) {
        let clients = self.pool.lock().unwrap().clients.clone();
        for c in clients {
            self.notify(&c);
        }
    }

    fn notify(self: &Arc<Self>, client: &Client) {
        if let Some(ctx) = client.context(self) {
            let current = self.inventory(client, &ctx, None);
            let mut delivery = client.delivery.lock().unwrap();
            delivery.revision += 1;
            delivery.view.current_digest = current.digest;
            delivery.collisions = current.collisions;
        }
        client.send(&json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}));
    }

    fn stale(self: &Arc<Self>, client: &Client, req: &Request, name: &str) {
        {
            let mut delivery = client.delivery.lock().unwrap();
            delivery.stale_calls += 1;
            delivery.view.stale_call_seen = delivery.stale_calls > 1;
        }
        self.notify(client);
        let session = &client.session;
        let mut message = tr!("工具 {name} 已更改或不可用，请刷新工具列表", "tool {name} changed or is unavailable, refresh the tool list");
        if !session.is_empty() {
            message.push_str(&format!(" (aca restart {session})"));
        }
        req.deny(message);
    }

    fn down(self: &Arc<Self>, spec: &Spec, key: InstanceKey, ctx: &SessionContext, client: &Client) -> Option<Arc<Down>> {
        let mut pool = self.pool.lock().unwrap();
        if client.closed.load(Ordering::Acquire) || !pool.clients.iter().any(|c| c.id == client.id) {
            return None;
        }
        let retired: Vec<_> =
            pool.downs.extract_if(|k, _| k.server_id == key.server_id && k.scope == key.scope && *k != key).map(|(_, d)| d).collect();
        let me = Arc::downgrade(self);
        let down = pool
            .downs
            .entry(key.clone())
            .or_insert_with(|| {
                Down::new(spec.clone(), key, client.backend.clone(), &ctx.session.dir, move || {
                    if let Some(g) = me.upgrade() {
                        g.changed();
                    }
                })
            })
            .clone();
        down.attach(client.id);
        drop(pool);
        for d in retired {
            d.reset(true);
            d.key.schema.invalidate();
        }
        Some(down)
    }

    fn list(self: &Arc<Self>, client: &Client, ctx: &SessionContext, req: &Arc<Request>) -> Listing {
        self.refresh();
        let list = self.inventory(client, ctx, Some(req));
        let revision = client.delivery.lock().unwrap().revision;
        if list.revision != revision
            && let Some(now) = req.caller(self, client)
        {
            return self.inventory(client, &now, None);
        }
        list
    }

    // Change notifications compute the same view without discovering or starting any server.
    fn inventory(self: &Arc<Self>, client: &Client, ctx: &SessionContext, req: Option<&Arc<Request>>) -> Listing {
        let mut list = Listing { revision: client.delivery.lock().unwrap().revision, ..Default::default() };
        let mut sources = Vec::new();
        let mut downs = vec![];
        for (s, off) in ctx.servers() {
            if off || req.is_some_and(|r| r.cancelled()) {
                continue;
            }
            if s.tools {
                let _permit = if let Some(r) = req {
                    let Ok(permit) = self.executor.acquire(&client.session, &r.cancelled) else { continue };
                    Some(permit)
                } else {
                    None
                };
                for t in tools::schemas_for(&client.session) {
                    let tool_name = t.tool["name"].as_str().unwrap().into();
                    sources.push(t.digest.clone());
                    let source = Source::Plugin { provider_id: t.provider_id, digest: t.digest };
                    list.add(t.tool, ToolRoute { tool_name, source });
                }
            } else if let Some(key) = InstanceKey::resolve(&s, ctx, client) {
                sources.push(key.spec_digest.clone());
                let down = if req.is_some() { self.down(&s, key, ctx, client) } else { self.pool.lock().unwrap().downs.get(&key).cloned() };
                downs.extend(down);
            }
        }
        if req.is_some_and(|r| r.cancelled()) {
            return list;
        }
        let retired: Vec<_> = self
            .pool
            .lock()
            .unwrap()
            .downs
            .extract_if(|_, d| !downs.iter().any(|active| Arc::ptr_eq(active, d)) && d.detach(client.id))
            .map(|(_, d)| d)
            .collect();
        for d in retired {
            d.reset(true);
        }
        if let Some(req) = req {
            let jobs = Mutex::new(downs.iter());
            std::thread::scope(|sc| {
                for _ in 0..downs.len().min(8) {
                    sc.spawn(|| {
                        loop {
                            let next = jobs.lock().unwrap().next();
                            let Some(d) = next else { break };
                            d.discover(req);
                        }
                    });
                }
            });
        }
        for d in downs {
            let Some(schema) = d.snapshot() else { continue };
            sources.push(schema.key_hash.clone());
            sources.push(schema.schema_digest.clone());
            for mut t in schema.tools.iter().cloned() {
                let tool_name = t["name"].as_str().unwrap().to_owned();
                t["name"] = json!(format!("{}__{tool_name}", d.spec.name));
                let source = Source::Server { target_down: d.clone(), schema: schema.clone() };
                list.add(t, ToolRoute { tool_name, source });
            }
        }
        list.tools.retain(|t| !list.collisions.contains(t["name"].as_str().unwrap()));
        list.digest = digest(sources);
        list
    }

    fn call(self: &Arc<Self>, client: Arc<Client>, ctx: SessionContext, req: Arc<Request>, mut params: Value) {
        let name = params["name"].as_str().unwrap_or("").to_string();
        let (route, collision) = {
            let delivery = client.delivery.lock().unwrap();
            (delivery.routes.get(&name).cloned(), delivery.collisions.contains(&name))
        };
        if collision {
            return self.stale(&client, &req, &name);
        }
        let route = route.or_else(|| {
            let mut matches = tools::schemas_for(&client.session).into_iter().filter(|t| t.tool["name"] == name);
            let t = matches.next()?;
            matches
                .next()
                .is_none()
                .then(|| ToolRoute { tool_name: name.clone(), source: Source::Plugin { provider_id: t.provider_id, digest: t.digest } })
        });
        let Some(route) = route else {
            return req.result(tools::text(tr!("没有工具 {name}", "no tool {name}"), true));
        };
        let call = Arc::new(Call { gw: self.clone(), access: Access::from(&ctx), client, req, route });
        if !call.authorized() {
            return;
        }
        params["name"] = json!(call.tool());
        if !params["_meta"].is_object() {
            params["_meta"] = json!({});
        }
        params["_meta"]["dev.aca/session"] = json!(call.client.session);
        match &call.route.source {
            Source::Plugin { .. } => executor::run(&call, &params),
            Source::Server { target_down: d, .. } => {
                {
                    let pool = self.pool.lock().unwrap();
                    if !pool.downs.get(&d.key).is_some_and(|now| Arc::ptr_eq(d, now)) {
                        drop(pool);
                        return self.stale(&call.client, &call.req, &name);
                    }
                    let mut lease = call.req.lease.lock().unwrap();
                    if call.req.cancelled() || call.client.closed.load(Ordering::Acquire) {
                        return;
                    }
                    *lease = Some(d.lease(call.client.id));
                }
                match d.ensure(&call.req) {
                    Ok(g) if call.authorized() => g.forward(call, params),
                    Ok(_) => (),
                    Err(e) if call.authorized() => call.req.result(tools::text(e, true)),
                    Err(_) => (),
                }
            }
        }
    }

    fn revoke(&self, msg: &Value) -> Res<()> {
        let session = msg["session"].as_str().filter(|s| !s.is_empty()).ok_or_else(invalid_identity)?;
        let run_gen = msg["run_gen"].as_u64().ok_or_else(invalid_identity)?;
        let identity = if let Some(hash) = msg["token_hash"].as_str() {
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid_identity());
            }
            Identity { session: session.into(), run_gen, token_hash: hash.to_ascii_lowercase() }
        } else {
            let token = msg["instance_token"].as_str().ok_or_else(invalid_identity)?;
            if (run_gen == 0) != token.is_empty() {
                return Err(invalid_identity());
            }
            Identity::new(session, run_gen, token)
        };
        if run_gen != 0 {
            self.revoked.lock().unwrap().insert(identity.clone());
        }
        let clients = self.pool.lock().unwrap().clients.clone();
        for c in clients {
            if c.session != session {
                continue;
            }
            // The sidecar may already be missing when a session is released.
            if c.identity.as_ref() == Some(&identity) || (run_gen == 0 && (c.identity.is_none() || c.context(self).is_none())) {
                self.gone(&c);
            }
        }
        identity.remember()
    }

    fn ctl(self: &Arc<Self>, msg: &Value) -> Value {
        let cmd = msg["cmd"].as_str().unwrap_or("");
        if cmd == "stop" && ["server", "instance_id", "session", "project", "all"].iter().all(|k| msg.get(k).is_none()) {
            return json!({ "ok": true, "shutdown": true });
        }
        let Ok(selector) = serde_json::from_value::<Selector>(msg.clone()) else {
            return json!({"ok":false, "error":tr!("实例选择器无效", "invalid instance selector")});
        };
        match cmd {
            "status" => {
                let p = self.pool.lock().unwrap();
                let mut clients: Vec<_> =
                    p.clients.iter().map(|c| c.delivery.lock().unwrap().status(c.since.elapsed().as_secs())).collect();
                let downs: Vec<_> = p.downs.values().cloned().collect();
                drop(p);
                clients.retain(|c| selector.matches_session(&c.session));
                let mut servers: Vec<Value> = downs.iter().filter_map(|d| d.status(&selector)).collect();
                // Ones nobody has asked for yet and that aren't started are listed too
                for s in self.specs.lock().unwrap().iter() {
                    let mut instance = InstanceView { name: s.name.clone(), scope: s.scope, lazy: s.lazy, ..Default::default() };
                    if s.tools {
                        instance.instance_id = "tools".into();
                        instance.process_state = super::ProcessState::Ready;
                        instance.schema_state = super::SchemaState::Valid;
                        instance.tools = tools::schemas_for("").len();
                    }
                    if selector.matches(&instance) && !servers.iter().any(|x| x["name"] == s.name) {
                        let mut row = json!(instance);
                        row["state"] = json!(if s.tools { "ready" } else { "idle" });
                        servers.push(row);
                    }
                }
                json!({ "aca_hello": 2, "instance_control": true, "pid": std::process::id(), "up": self.started.elapsed().as_secs(), "clients": clients, "servers": servers })
            }
            "revoke" => match self.revoke(msg) {
                Ok(()) => json!({"ok":true}),
                Err(e) => json!({"ok":false, "error":e}),
            },
            "restart" | "stop" => {
                if cmd == "stop" && selector.empty() {
                    return json!({"ok":false, "error":tr!("请指定实例或 --all", "select an instance or use --all")});
                }
                let downs: Vec<_> = self.pool.lock().unwrap().downs.values().filter(|d| selector.matches(&d.identity())).cloned().collect();
                if !selector.instance_id.is_empty() && downs.len() > 1 {
                    return json!({"ok":false, "error":tr!("实例 ID 前缀不唯一", "ambiguous instance ID prefix")});
                }
                for d in &downs {
                    d.reset(false);
                }
                if cmd == "stop" {
                    return json!({ "ok": true, "stopped": downs.len() });
                }
                let tools = selector.matches(&InstanceView { name: "tools".into(), instance_id: "tools".into(), ..Default::default() })
                    && self.specs.lock().unwrap().iter().any(|s| s.tools);
                json!({ "ok": true, "restarted": downs.len() + usize::from(tools) })
            }
            // What someone sees changed (one switched off for a session on the M page): everyone connected fetches the tool list again
            "changed" => {
                self.changed();
                json!({ "ok": true, "aca_hello": 2 })
            }
            other => json!({ "error": format!("unknown command {other}") }),
        }
    }
}

fn invalid_identity() -> String {
    tr!("gateway 会话身份无效或已撤销", "invalid or revoked gateway session identity")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_ack_and_unrelated_ids_cannot_confirm_or_roll_back_a_new_list() {
        let mut d = Delivery::default();
        d.view.supports_refresh = true;
        let listed = |digest: &str| Listing { digest: digest.into(), ..Default::default() };
        d.sent(&json!(1), listed("a"));
        d.sent(&json!(2), listed("b"));
        d.ack(&json!("2"));
        assert!(d.view.delivered_digest.is_empty());
        d.ack(&json!(2));
        d.ack(&json!(1));
        assert_eq!(d.status(1).refresh_state, "fresh");
        assert_eq!(d.view.delivered_digest, "b");
        d.sent(&json!(2), listed("c"));
        d.revision += 1;
        d.view.current_digest = "d".into();
        d.ack(&json!(2));
        assert_eq!(d.status(2).refresh_state, "waiting_refresh");
        d.sent(&json!(3), listed("c"));
        d.ack(&json!(3));
        assert_eq!(d.status(3).refresh_state, "waiting_refresh");
    }
}
