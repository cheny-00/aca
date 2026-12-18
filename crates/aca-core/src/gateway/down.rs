//! Each process owns its reader, bounded writer and all request/progress translations.
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use super::executor::Limit;
use super::pool::{self, BackendHandle, InstanceKey, InstanceScope};
use super::schema::{MAX_TOOLS, ProcessState as State, Schema, SchemaState, digest};
use super::serve::{Call, MAX_LINE, Request, line};
use super::{InstanceView, Spec, calls_log, instance_log, log_of};
use crate::paths::{self, Res};
use crate::tr;
use serde_json::{Value, json};

const START_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = if cfg!(test) { Duration::from_millis(250) } else { Duration::from_secs(5) };
static STARTS: LazyLock<Limit> = LazyLock::new(|| Limit::new(8, 8, 0));
const GIVE_UP: u32 = 5;

// Queue failure can be detected on a client reader. Never wait for TERM on that thread.
static REAPERS: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());

pub(super) fn drain() {
    for reaper in std::mem::take(&mut *REAPERS.lock().unwrap()) {
        let _ = reaper.join();
    }
}

struct Failure {
    msg: String,
    at: Instant,
    fails: u32,
}

#[derive(Default)]
struct Slot {
    epoch: u64,
    current: Option<Arc<DownGen>>,
    state: State,
    failure: Option<Failure>,
    retired: bool,
    schema: Option<Arc<Schema>>,
    refreshing: bool,
    refresh_again: bool,
    attached: HashSet<u64>,
    leases: usize,
    last_call_finished_at: Option<Instant>,
    unreferenced_since: Option<Instant>,
}

impl Slot {
    fn idle(&self, now: Instant, active: Duration, warm: Duration) -> bool {
        if self.leases > 0 {
            return false;
        }
        if self.attached.is_empty() {
            return self.unreferenced_since.is_some_and(|t| now.duration_since(t) >= warm);
        }
        self.state == State::Ready && !active.is_zero() && self.last_call_finished_at.is_some_and(|t| now.duration_since(t) >= active)
    }

    fn schema_state(&self) -> SchemaState {
        match &self.schema {
            None => SchemaState::Missing,
            Some(s) if self.refreshing || self.state != State::Ready && (s.protocol_version.is_empty() || !s.valid_at(paths::now())) => {
                SchemaState::Stale
            }
            Some(_) => SchemaState::Valid,
        }
    }
}

pub(super) struct Lease {
    down: Arc<Down>,
    pub dispatched: bool,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut slot = self.down.slot.lock().unwrap();
        slot.leases -= 1;
        if self.dispatched {
            slot.last_call_finished_at = Some(Instant::now());
        }
    }
}

pub(super) struct Down {
    pub spec: Spec,
    pub key: InstanceKey,
    backend: BackendHandle,
    root: Option<PathBuf>,
    slot: Mutex<Slot>,
    changed: Condvar,
    on_change: Box<dyn Fn() + Send + Sync>,
}

impl Down {
    pub fn new(spec: Spec, key: InstanceKey, backend: BackendHandle, dir: &str, on_change: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        let root = match &key.scope {
            InstanceScope::Shared => None,
            InstanceScope::Session { .. } => Some(PathBuf::from(dir)),
            InstanceScope::Project(root) => Some(root.clone()),
        };
        Arc::new(Self { spec, key, backend, root, slot: Mutex::default(), changed: Condvar::new(), on_change: Box::new(on_change) })
    }

    pub fn identity(&self) -> InstanceView {
        let project_root = match &self.key.scope {
            InstanceScope::Project(root) => Some(root.clone()),
            _ => None,
        };
        InstanceView {
            instance_id: digest((&self.key.server_id, &self.key.scope, &self.key.spec_digest)),
            name: self.spec.name.clone(),
            session: self.key.scope.session().into(),
            scope: self.spec.scope,
            project_root,
            lazy: self.spec.lazy,
            ..Default::default()
        }
    }

    pub fn status(&self, selector: &super::Selector) -> Option<Value> {
        let identity = self.identity();
        if !selector.matches(&identity) {
            return None;
        }
        let slot = self.slot.lock().unwrap();
        let view = InstanceView {
            process_state: slot.state,
            schema_state: slot.schema_state(),
            attached_conns: slot.attached.len(),
            in_flight_leases: slot.leases,
            tools: slot.schema.as_ref().map_or(0, |s| s.tools.len()),
            error: slot.failure.as_ref().map_or_else(String::new, |f| format!("{} (×{})", f.msg, f.fails)),
            ..identity
        };
        let state = match view.process_state {
            State::Ready => "ready",
            State::Failed => "failed",
            _ => "idle",
        };
        let mut v = json!(view);
        v["state"] = json!(state);
        v["project"] = json!(view.project_root);
        v["stopped"] = json!(slot.failure.as_ref().is_some_and(|f| f.fails >= GIVE_UP));
        Some(v)
    }

    pub fn attach(&self, id: u64) {
        let mut slot = self.slot.lock().unwrap();
        slot.attached.insert(id);
        slot.unreferenced_since = None;
    }

    pub fn detach(&self, id: u64) -> bool {
        let mut slot = self.slot.lock().unwrap();
        if slot.attached.remove(&id) && slot.attached.is_empty() {
            slot.unreferenced_since = Some(Instant::now());
        }
        slot.attached.is_empty() && slot.leases == 0 && matches!(self.key.scope, InstanceScope::Session { .. })
    }

    pub fn leased(&self) -> bool {
        self.slot.lock().unwrap().leases != 0
    }

    pub fn lease(self: &Arc<Self>, id: u64) -> Lease {
        self.attach(id);
        self.slot.lock().unwrap().leases += 1;
        Lease { down: self.clone(), dispatched: false }
    }

    // The pool lock serializes attachment and lease acquisition with idle decisions.
    pub fn reap_idle(&self, now: Instant, unit_ms: u64, global: Duration) -> bool {
        let (minutes, warm) = match self.key.scope {
            InstanceScope::Shared => (10, 2),
            InstanceScope::Project(_) => (5, 2),
            InstanceScope::Session { .. } => (0, 0),
        };
        let duration = |n: u64| Duration::from_millis(unit_ms.saturating_mul(n));
        let active = duration(self.spec.idle_minutes.unwrap_or(minutes));
        let slot = self.slot.lock().unwrap();
        if !slot.idle(now, active, global.min(duration(warm))) {
            return false;
        }
        let retire = slot.attached.is_empty();
        drop(slot);
        self.reset(retire);
        retire
    }

    pub fn snapshot(&self) -> Option<Arc<Schema>> {
        let slot = self.slot.lock().unwrap();
        slot.schema
            .clone()
            .filter(|_| !slot.retired && (slot.state == State::Ready || self.spec.lazy) && slot.schema_state() == SchemaState::Valid)
    }

    pub fn matches(&self, route: &Schema, tool: &str) -> bool {
        let slot = self.slot.lock().unwrap();
        !slot.retired
            && !slot.refreshing
            && slot.schema.as_ref().is_some_and(|s| {
                s.protocol_version == route.protocol_version
                    && s.schema_digest == route.schema_digest
                    && s.tools.iter().any(|t| t["name"] == tool)
            })
    }

    pub fn discover(self: &Arc<Self>, req: &Arc<Request>) {
        {
            let mut slot = self.slot.lock().unwrap();
            if slot.retired || slot.state == State::Ready && !slot.refreshing {
                return;
            }
            if self.spec.lazy && matches!(slot.state, State::Stopped | State::Failed) {
                slot.schema = self.key.schema.load().map(Arc::new);
                if slot.schema.is_some() {
                    slot.refreshing = false;
                    return;
                }
            }
        }
        let _ = self.ensure(req);
    }

    fn publish(&self, slot: &mut Slot, schema: Schema) {
        if self.key.schema.save(&schema).is_err() {
            self.key.schema.invalidate();
            self.note(&tr!("无法保存工具缓存", "cannot save tool cache"));
        }
        slot.schema = Some(Arc::new(schema));
        slot.refreshing = false;
    }

    #[cfg(test)]
    fn ready(&self) -> Option<Arc<DownGen>> {
        let slot = self.slot.lock().unwrap();
        slot.current.clone().filter(|g| slot.state == State::Ready && !g.stopped.load(Ordering::Acquire))
    }

    pub fn ensure(self: &Arc<Self>, request: &Arc<Request>) -> Res<Arc<DownGen>> {
        let start = Instant::now();
        let mut slot = self.slot.lock().unwrap();
        loop {
            if request.cancelled() || slot.retired {
                return Err(tr!("已取消", "cancelled"));
            }
            if start.elapsed() >= START_TIMEOUT * 2 {
                return Err(tr!("等待启动超时", "startup wait timed out"));
            }
            if slot.state == State::Ready && !slot.refreshing {
                return slot.current.clone().ok_or_else(exited);
            }
            if let Some(Failure { msg, at, fails }) = &slot.failure {
                if *fails >= GIVE_UP {
                    return Err(tr!("连续失败 {fails} 次,已停止:{msg}", "failed {fails} times in a row, stopped: {msg}"));
                }
                if at.elapsed() < Duration::from_secs((1u64 << (*fails).min(5)).min(30)) {
                    return Err(tr!("刚刚失败,稍后再启动:{msg}", "failed just now, will retry shortly: {msg}"));
                }
            }
            if matches!(slot.state, State::Stopped | State::Failed) {
                slot.state = State::Starting;
                slot.epoch += 1;
                let epoch = slot.epoch;
                let me = self.clone();
                let req = request.clone();
                // A caller can leave during the handshake without abandoning other callers.
                std::thread::spawn(move || me.start(epoch, req));
            }
            slot = self.changed.wait_timeout(slot, Duration::from_millis(20)).unwrap().0;
        }
    }

    fn start(self: Arc<Self>, epoch: u64, request: Arc<Request>) {
        let permit = STARTS.acquire("", &request.cancelled);
        let mut slot = self.slot.lock().unwrap();
        if slot.epoch != epoch {
            return;
        }
        if request.cancelled() {
            slot.state = State::Stopped;
            self.changed.notify_all();
            return;
        }
        let launched = match &permit {
            Ok(_) => DownGen::spawn(&self, epoch),
            Err(e) => Err(e.clone()),
        };
        if let Ok(g) = &launched {
            slot.current = Some(g.clone());
        }
        drop(slot);
        let result = launched.and_then(|g| g.handshake());
        let mut slot = self.slot.lock().unwrap();
        if slot.epoch != epoch {
            return;
        }
        self.changed.notify_all();
        match result {
            Ok(schema) if slot.current.as_ref().is_some_and(|g| !g.stopped.load(Ordering::Acquire)) => {
                let drift =
                    slot.schema.as_ref().is_some_and(|old| old.key_hash != schema.key_hash || old.schema_digest != schema.schema_digest);
                self.publish(&mut slot, schema);
                slot.state = State::Ready;
                slot.failure = None;
                slot.last_call_finished_at = Some(Instant::now());
                drop(slot);
                if drift {
                    (self.on_change)();
                }
            }
            other => {
                let msg = other.err().unwrap_or_else(exited);
                let fails = slot.failure.as_ref().map_or(1, |f| f.fails + 1);
                slot.state = State::Failed;
                slot.failure = Some(Failure { msg, at: Instant::now(), fails });
                let current = slot.current.take();
                drop(slot);
                if let Some(g) = current {
                    g.stop();
                }
            }
        }
    }

    fn ended(&self, epoch: u64) {
        let mut slot = self.slot.lock().unwrap();
        if slot.epoch == epoch && slot.state == State::Ready {
            slot.current = None;
            slot.state = State::Failed;
            slot.failure = Some(Failure { msg: exited(), at: Instant::now(), fails: 1 });
            self.changed.notify_all();
        }
    }

    pub fn reset(&self, retire: bool) {
        let old = {
            let mut slot = self.slot.lock().unwrap();
            slot.epoch += 1;
            slot.retired |= retire;
            slot.refreshing = false;
            slot.refresh_again = false;
            slot.failure = None;
            slot.state = State::Draining;
            self.changed.notify_all();
            slot.current.take()
        };
        if let Some(g) = old {
            g.stop();
        }
        let mut slot = self.slot.lock().unwrap();
        slot.state = State::Stopped;
        self.changed.notify_all();
    }

    fn note(&self, msg: &str) {
        let project = match &self.key.scope {
            InstanceScope::Project(root) => Some(root.as_path()),
            _ => None,
        };
        let log = instance_log(&self.spec.name, self.key.scope.session(), project);
        if project.is_some() {
            // Keep the aggregate used by `aca plugin gateway log NAME`.
            Self::append(log_of(&self.spec.name), msg);
        }
        Self::append(log, msg);
    }

    fn append(log: PathBuf, msg: &str) {
        let _ = std::fs::create_dir_all(log.parent().unwrap());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = writeln!(f, "--- {} {msg}", paths::now());
        }
    }
}

fn exited() -> String {
    tr!("下游服务已退出", "downstream exited")
}

enum Waiter {
    Sync(mpsc::Sender<Res<Value>>),
    // Keep the progress mapping in the waiter so every terminal path releases both.
    Client { req: Arc<Request>, progress: Option<Value>, started: Instant, tool: String },
}

struct WriteReq {
    data: Vec<u8>,
    deadline: Instant,
    call: Option<(u64, Arc<Call>)>,
}

pub(super) struct DownGen {
    gen_id: u64,
    owner: Weak<Down>,
    child: Mutex<Option<Child>>,
    stdin_tx: mpsc::SyncSender<WriteReq>,
    pending: Mutex<HashMap<u64, Waiter>>,
    next: AtomicU64,
    stopped: AtomicBool,
}

impl DownGen {
    fn spawn(down: &Arc<Down>, gen_id: u64) -> Res<Arc<Self>> {
        let mut cmd = Command::new(&down.spec.command);
        cmd.args(&down.spec.args).env_clear().envs(pool::base()).envs(down.spec.env.iter().map(|(k, v)| (k, v)));
        if down.spec.plugin.is_some() {
            cmd.env("ACA_GATEWAY_TOOLS", "1");
        }
        down.key.scope.apply(&mut cmd, &down.backend);
        cmd.current_dir(down.root.clone().unwrap_or_else(super::dir));
        // Child stderr and protocol log messages may contain credentials.
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);
        let mut child = {
            // Concurrent forks on macOS can inherit another spawn's exec-status pipe before CLOEXEC is set.
            #[cfg(target_os = "macos")]
            let _guard = {
                static SPAWN: Mutex<()> = Mutex::new(());
                SPAWN.lock().unwrap()
            };
            cmd.spawn().map_err(|e| tr!("无法启动服务:{e}", "cannot start server: {e}"))?
        };
        let input = child.stdin.take().unwrap();
        let out = child.stdout.take().unwrap();
        let (stdin_tx, rx) = mpsc::sync_channel(32);
        let g = Arc::new(Self {
            gen_id,
            owner: Arc::downgrade(down),
            child: Mutex::new(Some(child)),
            stdin_tx,
            pending: Mutex::default(),
            next: AtomicU64::new(1),
            stopped: AtomicBool::new(false),
        });
        down.note(&tr!("已启动", "started"));
        let writer = g.clone();
        std::thread::spawn(move || writer.write_loop(input, rx));
        let reader = g.clone();
        std::thread::spawn(move || {
            let mut input = BufReader::new(out);
            while let Some(bytes) = line(&mut input) {
                if reader.stopped.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(msg) = serde_json::from_slice(&bytes) {
                    reader.receive(msg);
                }
            }
            reader.stop();
        });
        Ok(g)
    }

    fn handshake(&self) -> Res<Schema> {
        let init = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25", "capabilities": { "roots": { "listChanged": false } },
                "clientInfo": { "name": "aca-gateway", "version": env!("CARGO_PKG_VERSION") }
            }),
        )?;
        if init.get("error").is_some() || !init["result"].is_object() {
            return Err(tr!("握手被拒绝", "handshake refused"));
        }
        let protocol = init["result"]["protocolVersion"].as_str().unwrap_or_default();
        let d = self.owner.upgrade().ok_or_else(exited)?;
        {
            let mut slot = d.slot.lock().unwrap();
            if slot.epoch != self.gen_id {
                return Err(exited());
            }
            if slot.schema.as_ref().is_some_and(|s| s.protocol_version != protocol) {
                slot.refreshing = true;
                d.key.schema.invalidate();
            }
        }
        self.enqueue(json!({"jsonrpc":"2.0","method":"notifications/initialized"}), None)?;
        Ok(d.key.schema.schema(protocol.into(), self.list_tools()?))
    }

    fn list_tools(&self) -> Res<Vec<Value>> {
        let mut all = vec![];
        let mut cursors = HashSet::new();
        let mut params = json!({});
        let mut size = 0;
        loop {
            let r = self.request("tools/list", params)?;
            let res = &r["result"];
            let tools = res["tools"].as_array().ok_or_else(|| tr!("工具列表无效", "invalid tool list"))?;
            if r.get("error").is_some() || tools.iter().any(|t| t["name"].as_str().is_none_or(str::is_empty)) {
                return Err(tr!("工具列表无效", "invalid tool list"));
            }
            size += res.to_string().len();
            if size > MAX_LINE || all.len() + tools.len() > MAX_TOOLS {
                return Err(tr!("工具列表过大", "tool list too large"));
            }
            all.extend(tools.iter().cloned());
            let Some(next) = res.get("nextCursor").filter(|v| !v.is_null()) else { break };
            let cursor = next.as_str().ok_or_else(|| tr!("工具列表分页无效", "invalid tools pagination"))?;
            if cursor.is_empty() || !cursors.insert(cursor.to_string()) || cursors.len() >= 64 {
                return Err(tr!("工具列表分页无效", "invalid tools pagination"));
            }
            params = json!({"cursor":cursor});
        }
        Ok(all)
    }

    fn request(&self, method: &str, params: Value) -> Res<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.register(id, Waiter::Sync(tx))?;
        self.enqueue(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}), None)?;
        rx.recv_timeout(START_TIMEOUT).map_err(|_| {
            self.pending.lock().unwrap().remove(&id);
            tr!("{method} 无响应", "no answer to {method}")
        })?
    }

    fn register(&self, id: u64, waiter: Waiter) -> Res<()> {
        let mut pending = self.pending.lock().unwrap();
        if self.stopped.load(Ordering::Acquire) {
            return Err(exited());
        }
        pending.insert(id, waiter);
        Ok(())
    }

    pub fn forward(self: &Arc<Self>, call: Arc<Call>, mut params: Value) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let progress = params.pointer_mut("/_meta/progressToken").map(|v| std::mem::replace(v, json!(format!("gw-{id}"))));
        let req = call.req.clone();
        let waiter = Waiter::Client { req: req.clone(), progress, started: Instant::now(), tool: call.tool().into() };
        if let Err(e) = self.register(id, waiter) {
            return req.fail(e);
        }
        req.downstream(self, id);
        let _ = self.enqueue(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":params}), Some((id, call)));
    }

    pub fn cancel(&self, id: u64) {
        let waiter = self.pending.lock().unwrap().remove(&id);
        if waiter.is_some() {
            let _ = self.enqueue(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}}), None);
        }
    }

    fn enqueue(&self, msg: Value, call: Option<(u64, Arc<Call>)>) -> Res<()> {
        let mut data = serde_json::to_vec(&msg).unwrap();
        data.push(b'\n');
        let req = WriteReq { data, deadline: Instant::now() + WRITE_TIMEOUT, call };
        if req.data.len() > MAX_LINE || self.stdin_tx.try_send(req).is_err() {
            self.stop();
            return Err(exited());
        }
        Ok(())
    }

    fn write_loop(&self, mut pipe: ChildStdin, rx: mpsc::Receiver<WriteReq>) {
        let fd = pipe.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return self.stop();
        }
        'writer: while !self.stopped.load(Ordering::Acquire) {
            let Ok(req) = rx.recv_timeout(Duration::from_millis(100)) else { continue };
            let mut bytes = &req.data[..];
            let mut check = true;
            while !bytes.is_empty() {
                if Instant::now() >= req.deadline || self.stopped.load(Ordering::Acquire) {
                    break 'writer;
                }
                if check
                    && let Some((id, call)) = &req.call
                    && !call.authorized()
                {
                    self.pending.lock().unwrap().remove(id);
                    continue 'writer;
                }
                if Instant::now() >= req.deadline || self.stopped.load(Ordering::Acquire) {
                    break 'writer;
                }
                let written = if check && let Some((_, call)) = &req.call {
                    let mut lease = call.req.lease.lock().unwrap();
                    let Some(lease) = lease.as_mut() else { continue 'writer };
                    let written = pipe.write(bytes);
                    lease.dispatched = matches!(written, Ok(n) if n > 0);
                    written
                } else {
                    pipe.write(bytes)
                };
                match written {
                    Ok(0) => break 'writer,
                    Ok(n) => {
                        bytes = &bytes[n..];
                        check = false;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        let mut poll = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                        unsafe {
                            libc::poll(&mut poll, 1, 50);
                        }
                    }
                    Err(_) => break 'writer,
                }
            }
        }
        drop(pipe);
        self.stop();
    }

    fn stop(&self) {
        {
            let mut reapers = REAPERS.lock().unwrap();
            if self.stopped.swap(true, Ordering::AcqRel) {
                return;
            }
            if let Some(mut child) = self.child.lock().unwrap().take() {
                reapers.retain(|r| !r.is_finished());
                reapers.push(std::thread::spawn(move || crate::proc::terminate_group(&mut child)));
            }
        }
        if let Some(d) = self.owner.upgrade() {
            d.ended(self.gen_id);
            d.note(&exited());
        }
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for waiter in pending.into_values() {
            match waiter {
                Waiter::Sync(tx) => {
                    let _ = tx.send(Err(exited()));
                }
                Waiter::Client { req, .. } => req.fail(exited()),
            }
        }
    }

    fn receive(self: &Arc<Self>, mut msg: Value) {
        let Some(d) = self.owner.upgrade() else { return };
        match (msg.get("id"), msg["method"].as_str()) {
            (Some(id), None) if msg.get("result").is_some() || msg.get("error").is_some() => {
                let Some(gid) = id.as_u64() else { return };
                let waiter = self.pending.lock().unwrap().remove(&gid);
                match waiter {
                    Some(Waiter::Sync(tx)) => {
                        let _ = tx.send(Ok(msg));
                    }
                    Some(Waiter::Client { req, started, tool, .. }) => {
                        let ok = msg.get("error").is_none() && msg["result"]["isError"] != true;
                        if let Some(client) = req.client.upgrade() {
                            log_call(&d.spec.name, &tool, &client.session, started.elapsed(), ok);
                        }
                        req.finish(msg);
                    }
                    None => {}
                }
            }
            (Some(id), Some(method)) => {
                let reply = match method {
                    "roots/list" => {
                        let roots = d
                            .root
                            .iter()
                            .map(|root| json!({"uri":format!("file://{}",root.display()),"name":"session"}))
                            .collect::<Vec<_>>();
                        json!({"jsonrpc":"2.0","id":id,"result":{"roots":roots}})
                    }
                    "ping" => json!({"jsonrpc":"2.0","id":id,"result":{}}),
                    _ => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":tr!("不支持此方法","method not supported")}}),
                };
                let _ = self.enqueue(reply, None);
            }
            (None, Some("notifications/tools/list_changed")) => {
                let mut slot = d.slot.lock().unwrap();
                if slot.epoch != self.gen_id || slot.state != State::Ready {
                    return;
                }
                if slot.refreshing {
                    slot.refresh_again = true;
                    return;
                }
                let Some(old) = slot.schema.clone() else { return };
                slot.refreshing = true;
                d.key.schema.invalidate();
                drop(slot);
                let g = self.clone();
                std::thread::spawn(move || {
                    loop {
                        let result = g.list_tools();
                        let mut slot = d.slot.lock().unwrap();
                        if slot.epoch != g.gen_id || slot.state != State::Ready {
                            return;
                        }
                        if std::mem::take(&mut slot.refresh_again) {
                            continue;
                        }
                        if let Ok(tools) = result {
                            d.publish(&mut slot, d.key.schema.schema(old.protocol_version.clone(), tools));
                            d.changed.notify_all();
                            drop(slot);
                        } else {
                            slot.schema = None;
                            drop(slot);
                            g.stop();
                        }
                        (d.on_change)();
                        break;
                    }
                });
            }
            (None, Some("notifications/progress")) => {
                let Some(gid) =
                    msg["params"]["progressToken"].as_str().and_then(|s| s.strip_prefix("gw-")).and_then(|n| n.parse::<u64>().ok())
                else {
                    return;
                };
                let dst = match self.pending.lock().unwrap().get(&gid) {
                    Some(Waiter::Client { req, progress: Some(token), .. }) => req.client.upgrade().map(|c| (c, token.clone())),
                    _ => None,
                };
                if let Some((c, token)) = dst {
                    msg["params"]["progressToken"] = token;
                    c.send(&msg);
                }
            }
            _ => {}
        }
    }
}

/// One line per call (who's using it, what was called, how long, whether it worked): status and the interface read from here
pub(super) fn log_call(server: &str, tool: &str, session: &str, took: Duration, ok: bool) {
    let line = json!({ "ts": paths::now(), "session": session, "server": server, "tool": tool, "ms": took.as_millis() as u64, "ok": ok });
    let path = calls_log();
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 2 * 1024 * 1024) {
        let _ = std::fs::rename(&path, path.with_extension("jsonl.1"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Scope;

    #[test]
    fn idle_deadlines_depend_on_attachment_and_leases_always_win() {
        let start = Instant::now();
        let minute = Duration::from_secs(60);
        let mut slot = Slot { last_call_finished_at: Some(start), state: State::Ready, attached: HashSet::from([1]), ..Default::default() };
        for n in [5, 10] {
            let deadline = start + minute * n;
            assert!(!slot.idle(deadline - Duration::from_millis(1), minute * n, minute));
            assert!(slot.idle(deadline, minute * n, minute));
            assert!(!slot.idle(deadline, Duration::ZERO, minute));
            slot.leases = 1;
            assert!(!slot.idle(deadline, minute * n, minute));
            slot.leases = 0;
        }
        slot.attached.clear();
        slot.unreferenced_since = Some(start + minute);
        assert!(!slot.idle(start + minute, minute, 2 * minute));
        assert!(slot.idle(start + minute, Duration::ZERO, Duration::ZERO));
        assert!(slot.idle(start + 3 * minute, Duration::ZERO, 2 * minute));
        slot.leases = 1;
        assert!(!slot.idle(start + 3 * minute, Duration::ZERO, Duration::ZERO));
    }

    #[test]
    fn a_late_reader_and_writer_finish_only_the_old_generations_waiters() {
        paths::keep_in(std::env::temp_dir().join(format!("aca-core-unit-{}", std::process::id())));
        let spec = Spec {
            name: "late".into(),
            provider_id: "late".into(),
            lazy: false,
            idle_minutes: None,
            scope: Scope::Shared,
            command: "sleep".into(),
            args: vec!["60".into()],
            env: vec![],
            plugin: None,
            tools: false,
        };
        let key = InstanceKey {
            server_id: spec.name.clone(),
            scope: InstanceScope::Shared,
            spec_digest: "digest".into(),
            schema: Default::default(),
        };
        let down = Down::new(spec, key, BackendHandle::default(), "", || {});
        std::fs::create_dir_all(super::super::dir()).unwrap();
        let generation = |id| {
            let g = DownGen::spawn(&down, id).unwrap();
            let (tx, rx) = mpsc::channel();
            g.register(1, Waiter::Sync(tx)).unwrap();
            *down.slot.lock().unwrap() = Slot { epoch: id, current: Some(g.clone()), state: State::Ready, ..Slot::default() };
            (g, rx)
        };
        let (old, first) = generation(1);
        let (current, second) = generation(2);
        old.stop();
        old.stop();
        assert!(first.recv().unwrap().is_err());
        assert!(first.try_recv().is_err());
        assert_eq!(down.slot.lock().unwrap().state, State::Ready);
        assert!(Arc::ptr_eq(&current, &down.ready().unwrap()));
        assert_eq!(current.pending.lock().unwrap().len(), 1);
        current.receive(json!({"id":1,"result":"new"}));
        assert_eq!(second.recv_timeout(Duration::from_secs(1)).unwrap().unwrap()["result"], "new");
        down.reset(true);
        drain();
    }
}
