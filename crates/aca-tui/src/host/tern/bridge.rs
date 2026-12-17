//! One Tern window's JSON Lines stream and long-lived host connection.

use std::io::{self, BufRead, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use aca_core::{backend::tern, paths, proc, tr};
use serde::Deserialize;
use serde_json::json;

use crate::host::control::{ControlClient, EndpointKey, Message, Origin, Role, Wake};

const RETRY_MS: [u64; 8] = [10, 25, 50, 100, 250, 500, 1000, 2000];
const RETURN_TTL: Duration = Duration::from_secs(15);
const VISIT_DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Input {
    Focus { active: bool },
    CtrlQ { origin: String, return_id: Option<String> },
    Visit { pane: String },
    Refresh,
    Ping,
}

pub(super) fn return_focus(seq: u64, pane: &str, id: &str) -> Message {
    Message::Focus { seq, active: true, origin: Some(Origin { kind: "tern".into(), target: pane.into() }), return_id: Some(id.into()) }
}

#[derive(Clone)]
struct Return {
    pane: String,
    id: String,
    expires: Instant,
}

#[derive(Default)]
struct State {
    focus: Option<bool>,
    ctrl_q: Option<Return>,
    refresh: bool,
    reconnect_now: bool,
    pings: usize,
    eof: bool,
}

impl State {
    fn push(&mut self, input: Input) -> Option<String> {
        match input {
            Input::Focus { active } => {
                self.focus = Some(active);
                self.reconnect_now = true;
            }
            Input::CtrlQ { origin, return_id } => {
                if origin.is_empty() || !origin.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let id = return_id.filter(|s| !s.is_empty()).unwrap_or_else(paths::short_id);
                self.focus = Some(true);
                self.ctrl_q = Some(Return { pane: origin, id, expires: Instant::now() + RETURN_TTL });
                self.reconnect_now = true;
            }
            Input::Visit { pane } => {
                if !pane.is_empty() && pane.bytes().all(|b| b.is_ascii_digit()) {
                    return Some(pane);
                }
            }
            Input::Refresh => {
                self.refresh = true;
                self.reconnect_now = true;
            }
            Input::Ping => self.pings += 1,
        }
        None
    }

    // Focus has no receipt. Retain just the latest return for replay on a new connection.
    fn pending_return(&mut self, sent: Option<&str>) -> Option<Return> {
        self.ctrl_q.take_if(|r| r.expires <= Instant::now());
        self.ctrl_q.as_ref().filter(|r| Some(r.id.as_str()) != sent).cloned()
    }
}

#[derive(Default)]
struct VisitState {
    pending: Option<(String, Instant)>,
    eof: bool,
}

struct VisitQueue {
    state: Mutex<VisitState>,
    cvar: Condvar,
    debounce: Duration,
}

impl VisitQueue {
    fn new(debounce: Duration) -> Self {
        Self { state: Mutex::default(), cvar: Condvar::new(), debounce }
    }

    fn schedule(&self, pane: String) {
        let mut guard = self.state.lock().unwrap();
        if !guard.eof {
            guard.pending = Some((pane, Instant::now() + self.debounce));
            self.cvar.notify_one();
        }
    }

    fn close(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.eof = true;
        guard.pending = None;
        self.cvar.notify_one();
    }

    fn run(&self, mut visit: impl FnMut(&str)) {
        let mut guard = self.state.lock().unwrap();
        loop {
            if guard.eof {
                return;
            }
            let Some((_, at)) = guard.pending.as_ref() else {
                guard = self.cvar.wait(guard).unwrap();
                continue;
            };
            let now = Instant::now();
            if *at > now {
                let wait = at.saturating_duration_since(now);
                guard = self.cvar.wait_timeout(guard, wait).unwrap().0;
                continue;
            }
            let Some((pane, _)) = guard.pending.take() else { continue };
            drop(guard);
            visit(&pane);
            guard = self.state.lock().unwrap();
        }
    }
}

// ControlClient keeps its fd private. Notice removal or replacement even when the host is idle.
fn socket_id(path: &Path) -> io::Result<(u64, i64, i64)> {
    let m = path.symlink_metadata()?;
    Ok((m.ino(), m.ctime(), m.ctime_nsec()))
}

struct Link {
    client: ControlClient,
    socket: (u64, i64, i64),
    pid: Option<u32>,
    seq: u64,
    active: Option<bool>,
    returned: Option<String>,
}

impl Link {
    fn connect(key: &EndpointKey, path: &Path) -> io::Result<Self> {
        let socket = socket_id(path)?;
        let client = ControlClient::connect(key, Role::Host)?;
        // SIGKILL leaves the socket behind. Only trust a marker for this exact handshake.
        let marker = tern::tui_home_path_for(key.server.as_deref(), key.surface.as_deref());
        let pid = std::fs::read(marker)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<tern::TuiHome>(&bytes).ok())
            .filter(|home| home.instance == client.instance && home.pid > 0)
            .map(|home| home.pid);
        Ok(Self { client, socket, pid, seq: 0, active: None, returned: None })
    }

    fn alive(&self, path: &Path) -> bool {
        !self.client.peer_closed() && self.pid.is_none_or(proc::alive) && socket_id(path).ok() == Some(self.socket)
    }

    fn send(&mut self, focus: Option<bool>, ctrl_q: Option<Return>, refresh: bool) -> io::Result<()> {
        // A return is itself an active snapshot. A later blur must still win on replay.
        if let Some(request) = ctrl_q {
            self.seq += 1;
            self.client.send(&return_focus(self.seq, &request.pane, &request.id))?;
            self.active = Some(true);
            self.returned = Some(request.id);
        }
        if let Some(active) = focus
            && self.active != Some(active)
        {
            self.seq += 1;
            self.client.send(&Message::Focus { seq: self.seq, active, return_id: None, origin: None })?;
            self.active = Some(active);
        }
        if refresh {
            self.client.send(&Message::Refresh { id: paths::short_id() })?;
        }
        Ok(())
    }
}

fn wait_event(wake: &Wake, client: Option<&ControlClient>, timeout: Option<Duration>) {
    let ms = timeout.map_or(-1, |d| d.as_millis().min(i32::MAX as u128) as i32);
    let mut fds = [
        libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: client.map_or(-1, ControlClient::as_raw_fd), events: libc::POLLIN, revents: 0 },
    ];
    let count = if client.is_some() { 2 } else { 1 };
    // SAFETY: wake and any active client stream stay open for the entire poll.
    let _ = unsafe { libc::poll(fds.as_mut_ptr(), count, ms) };
}

fn write_line(out: &Mutex<impl Write>, line: &serde_json::Value) -> io::Result<()> {
    let mut guard = out.lock().unwrap();
    writeln!(*guard, "{line}")?;
    guard.flush()
}

fn serve(key: EndpointKey, shared: &Mutex<State>, wake: &Wake, out: &Mutex<impl Write>) -> io::Result<()> {
    let path = key.socket_path()?;
    let mut link = None;
    let mut retry = Instant::now();
    let mut step = 0;
    loop {
        wake.drain();
        let reconnect = {
            let mut state = shared.lock().unwrap();
            if state.eof {
                return Ok(());
            }
            std::mem::take(&mut state.reconnect_now)
        };
        if link.is_none() && reconnect {
            retry = Instant::now();
            step = 0;
        }
        let due = Instant::now() >= retry;
        if link.is_none()
            && due
            && let Ok(new) = Link::connect(&key, &path)
        {
            write_line(out, &json!({"op":"ready", "pane":new.client.pane, "instance":new.client.instance}))?;
            link = Some(new);
            step = 0;
        }
        // Never hold the input lock across socket or pipe I/O.
        let mut state = shared.lock().unwrap();
        if state.eof {
            return Ok(());
        }
        let pings = std::mem::take(&mut state.pings);
        let focus = state.focus;
        let ctrl_q = link.as_ref().and_then(|host| state.pending_return(host.returned.as_deref()));
        let refresh = link.is_some() && std::mem::take(&mut state.refresh);
        drop(state);
        let was_offline = link.is_none();
        if let Some(host) = &mut link
            && (!host.alive(&path) || host.send(focus, ctrl_q, refresh).is_err())
        {
            shared.lock().unwrap().refresh |= refresh;
            link = None;
            retry = Instant::now() + Duration::from_millis(RETRY_MS[0]);
            step = 1;
            write_line(out, &json!({"op":"disconnected"}))?;
        }
        for _ in 0..pings {
            let client = link.as_ref().map(|h| &h.client);
            write_line(
                out,
                &json!({
                    "op":"pong", "connected":client.is_some(),
                    "pane":client.map(|c| &c.pane), "instance":client.map(|c| &c.instance)
                }),
            )?;
        }
        if was_offline && link.is_none() && due {
            retry = Instant::now() + Duration::from_millis(RETRY_MS[step]);
            step = (step + 1).min(RETRY_MS.len() - 1);
        }
        // Block indefinitely while connected; the kernel wakes client_fd on server exit or SIGKILL.
        let timeout = link.is_none().then(|| retry.saturating_duration_since(Instant::now()));
        wait_event(wake, link.as_ref().map(|h| &h.client), timeout);
    }
}

fn read_input(
    mut input: impl BufRead,
    shared: &Mutex<State>,
    wake: &Wake,
    visits: &VisitQueue,
    worker: &thread::JoinHandle<()>,
) -> io::Result<()> {
    // Leave room for the v1 envelope and origin fields within the control socket's 16 KiB limit.
    const LIMIT: u64 = 15 * 1024;
    let mut line = Vec::new();
    while !worker.is_finished() {
        line.clear();
        if input.by_ref().take(LIMIT).read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.last() != Some(&b'\n') {
            input.skip_until(b'\n')?;
            continue;
        }
        if let Ok(event) = serde_json::from_slice(&line) {
            if let Some(pane) = shared.lock().unwrap().push(event) {
                visits.schedule(pane);
            } else {
                wake.wake();
            }
        }
    }
    Ok(())
}

fn stream() -> io::Result<()> {
    let key = super::endpoint()?;
    let shared = Arc::new(Mutex::new(State::default()));
    let wake = Arc::new(Wake::new()?);
    let visits = Arc::new(VisitQueue::new(VISIT_DEBOUNCE));
    let out = Arc::new(Mutex::new(io::stdout()));
    let state = shared.clone();
    let worker_wake = wake.clone();
    let worker_out = out.clone();
    let (tx, rx) = mpsc::channel();
    let worker = thread::Builder::new().name("tern-bridge".into()).spawn(move || {
        let _ = tx.send(serve(key, &state, &worker_wake, &worker_out));
    })?;
    let visit_queue = visits.clone();
    let visit_out = out.clone();
    let _visit_worker = thread::Builder::new().name("tern-visit".into()).spawn(move || {
        visit_queue.run(|pane| {
            if let Ok(v) = super::cli::visit_pane(pane)
                && let (Some(id), Some(title)) = (v.id, v.title)
            {
                let _ = write_line(&visit_out, &json!({"op":"visited", "pane":pane, "id":id, "title":title}));
            }
        });
    })?;
    // The CLI exits on EOF even if the control handshake, a receipt, or a visit call is in flight.
    let result = read_input(io::stdin().lock(), &shared, &wake, &visits, &worker);
    shared.lock().unwrap().eof = true;
    wake.wake();
    visits.close();
    result?;
    match rx.recv_timeout(Duration::from_millis(20)) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(()),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::ErrorKind::BrokenPipe.into()),
    }
}

pub(super) fn run() -> Result<(), String> {
    stream().map_err(|e| tr!("Tern 桥接失败:{e}", "Tern bridge failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::ReturnOrigin;
    use crate::host::control::{ControlEvent, ControlServer};
    use aca_core::backend::Kind;
    use serde_json::Value;
    use std::fs;
    use std::io::BufReader;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::process::{Child, Command, Stdio};

    struct Lab(EndpointKey);

    impl Lab {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("aca-bridge-{}", paths::short_id()));
            fs::create_dir(&dir).unwrap();
            let state = dir.join("state");
            fs::create_dir(&state).unwrap();
            Self(EndpointKey { state_root: state.canonicalize().unwrap(), host: Kind::Tern, server: None, surface: Some("w1".into()) })
        }

        fn server(&self, pane: &str) -> ControlServer {
            let marker = self.0.state_root.join("marker");
            ControlServer::bind(&self.0, pane, |instance| {
                paths::write_private(&marker, &json!({"instance":instance}).to_string())?;
                Ok(marker)
            })
            .unwrap()
            .unwrap()
        }

        fn start(&self, verb: &str) -> Pipe {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "host::tern::bridge::tests::focus_and_return_over_pipes", "--nocapture", "--test-threads=1"])
                .env("ACA_TEST_TERN_VERB", verb)
                .env("ACA_HOME", self.0.state_root.parent().unwrap())
                .env("TERN_WINDOW_KEY", "w1")
                .env("TERN_EXE", self.0.state_root.join("tern"))
                .env_remove("TERN_DAEMON_SOCKET")
                .env_remove("TERN_PANE")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let out = BufReader::new(child.stdout.take().unwrap());
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                for line in out.lines().map_while(Result::ok).skip_while(|l| !l.starts_with('{')) {
                    if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                        break;
                    }
                }
            });
            Pipe { child, rx }
        }
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0.socket_path().unwrap().with_extension("lock"));
            let _ = fs::remove_dir_all(self.0.state_root.parent().unwrap());
        }
    }

    struct Pipe {
        child: Child,
        rx: mpsc::Receiver<Value>,
    }

    impl Pipe {
        fn send(&mut self, line: &str) {
            writeln!(self.child.stdin.as_mut().unwrap(), "{line}").unwrap();
        }

        fn read(&self) -> Value {
            self.rx.recv_timeout(Duration::from_secs(3)).unwrap()
        }

        fn ready(&self, pane: &str) -> String {
            let msg = self.read();
            assert_eq!(msg["op"], "ready");
            assert_eq!(msg["pane"], pane);
            msg["instance"].as_str().filter(|s| !s.is_empty()).unwrap().to_owned()
        }

        fn ping(&mut self) -> Value {
            self.send(r#"{"op":"ping"}"#);
            let msg = self.read();
            assert_eq!(msg["op"], "pong");
            msg
        }

        // Refresh waits for a receipt on the same stream, so the preceding snapshots have arrived.
        fn flush(&mut self) {
            self.send(r#"{"op":"refresh"}"#);
            assert_eq!(self.ping()["connected"], true);
        }

        fn close(&mut self) {
            let start = Instant::now();
            let limit = Duration::from_millis(500);
            drop(self.child.stdin.take());
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    assert!(status.success(), "{status}");
                    break;
                }
                assert!(start.elapsed() < limit, "bridge didn't exit on EOF within {:?}", start.elapsed());
                thread::sleep(Duration::from_millis(2));
            }
            assert!(start.elapsed() < limit, "bridge took {:?} to exit on EOF", start.elapsed());
            assert!(matches!(self.rx.recv_timeout(Duration::from_secs(1)), Err(mpsc::RecvTimeoutError::Disconnected)));
        }
    }

    impl Drop for Pipe {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn focus_and_return_over_pipes() {
        // Re-enter the CLI with real pipes without depending on a previously built aca binary.
        if let Ok(verb) = std::env::var("ACA_TEST_TERN_VERB") {
            println!();
            if verb == "server" {
                let _server = super::super::register_home("42").unwrap().unwrap();
                println!("{}", json!({"listening":true}));
                io::stdin().read_line(&mut String::new()).unwrap();
                return;
            }
            let mut args = vec![verb];
            if args[0] == "tui" {
                args.extend(["--from".into(), "527".into()]);
            }
            std::process::exit(crate::ternui::run(&args));
        }
        let lab = Lab::new();
        let server = lab.server("42");
        let mut pipe = lab.start("bridge");
        let instance = pipe.ready("42");
        assert_eq!(pipe.ping(), json!({"op":"pong","connected":true,"pane":"42","instance":instance}));
        pipe.send("\nnot json\n{\"op\":\"unknown\"}");
        pipe.send(&format!(r#"{}{{"op":"ctrl_q","origin":"8"}}"#, " ".repeat(16 * 1024)));
        pipe.send(r#"{"op":"focus","active":false}"#);
        pipe.flush();
        assert!(matches!(
            &server.drain_events()[..],
            [ControlEvent::Focus { seq: 1, active: false, origin: None, return_id: None }, ControlEvent::Refresh]
        ));
        pipe.send(r#"{"op":"ctrl_q","origin":"527","return_id":"r-1"}"#);
        pipe.flush();
        assert!(matches!(&server.drain_events()[..], [
            ControlEvent::Focus { seq: 2, active: true, origin: Some(ReturnOrigin { kind: Kind::Tern, target }), return_id: Some(id) },
            ControlEvent::Refresh
        ] if target == "527" && id == "r-1"));
        pipe.close();
    }

    #[test]
    fn only_the_latest_unexpired_return_is_replayed() {
        let mut state = State::default();
        for id in ["r1", "r2"] {
            state.push(Input::CtrlQ { origin: "527".into(), return_id: Some(id.into()) });
        }
        let latest = state.pending_return(None).unwrap();
        assert_eq!(latest.id, "r2");
        assert!(latest.expires > Instant::now() + Duration::from_secs(14));
        assert!(latest.expires <= Instant::now() + Duration::from_secs(15));
        assert!(state.pending_return(Some("r2")).is_none());
        state.ctrl_q.as_mut().unwrap().expires = Instant::now();
        assert!(state.pending_return(None).is_none());
        assert_eq!(state.focus, Some(true));
    }

    #[test]
    fn visit_queue_coalesces_rapid_switches_and_cancels_on_close() {
        let queue = Arc::new(VisitQueue::new(Duration::from_millis(40)));
        let (tx, rx) = mpsc::channel();
        let worker_q = queue.clone();
        let handle = thread::spawn(move || {
            worker_q.run(|pane| {
                let _ = tx.send(pane.to_owned());
            });
        });
        queue.schedule("10".into());
        thread::sleep(Duration::from_millis(10));
        queue.schedule("20".into());
        thread::sleep(Duration::from_millis(10));
        queue.schedule("30".into());
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), "30");
        assert!(rx.try_recv().is_err());
        // Closing before debounce elapses drops the pending visit and exits promptly.
        queue.schedule("40".into());
        queue.close();
        handle.join().unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn focus_burst_keeps_the_last_snapshot() {
        let lab = Lab::new();
        let server = lab.server("42");
        let mut pipe = lab.start("bridge");
        pipe.ready("42");
        let started = Instant::now();
        for n in 0..100 {
            pipe.send(&json!({"op":"focus","active":n % 2 == 1}).to_string());
        }
        pipe.flush();
        assert!(started.elapsed() < Duration::from_secs(1));
        let events = server.drain_events();
        assert!(matches!(&events[..], [.., ControlEvent::Focus { active: true, .. }, ControlEvent::Refresh]), "{events:?}");
        pipe.close();
    }

    #[test]
    fn restart_replays_return_then_newer_blur_and_merges_refresh() {
        let lab = Lab::new();
        let old = lab.server("42");
        let mut pipe = lab.start("bridge");
        let instance = pipe.ready("42");
        pipe.send(r#"{"op":"ctrl_q","origin":"527"}"#);
        pipe.send(r#"{"op":"focus","active":false}"#);
        pipe.flush();
        let events = old.drain_events();
        let [ControlEvent::Focus { return_id: Some(id), .. }, ControlEvent::Focus { active: false, .. }, ControlEvent::Refresh] =
            &events[..]
        else {
            panic!("{events:?}")
        };
        assert!(!id.is_empty());
        drop(old);
        assert_eq!(pipe.read(), json!({"op":"disconnected"}));
        pipe.send("{\"op\":\"refresh\"}\n{\"op\":\"refresh\"}");
        assert_eq!(pipe.ping(), json!({"op":"pong","connected":false,"pane":null,"instance":null}));
        let new = lab.server("43");
        assert_ne!(instance, pipe.ready("43"));
        assert_eq!(pipe.ping()["connected"], true);
        let events = new.drain_events();
        assert!(
            matches!(&events[..], [
            ControlEvent::Focus { seq: 1, active: true, origin: Some(origin), return_id: Some(replayed) },
            ControlEvent::Focus { seq: 2, active: false, .. },
            ControlEvent::Refresh,
        ] if origin.target == "527" && replayed == id),
            "{events:?}"
        );
        pipe.close();
    }

    #[test]
    fn eof_interrupts_offline_backoff() {
        let lab = Lab::new();
        let mut pipe = lab.start("bridge");
        assert_eq!(pipe.ping()["connected"], false);
        // Wait past RETRY_MS[0..6] (935ms total) so stdin closes during the 1000ms backoff step,
        // keeping Pipe::close()'s 500ms bound strictly shorter than waiting for the timer.
        thread::sleep(Duration::from_millis(1000));
        assert_eq!(pipe.ping()["connected"], false);
        pipe.close();
    }

    #[test]
    fn idle_bridge_notices_a_killed_server_even_with_a_stale_socket() {
        let lab = Lab::new();
        let server = lab.start("server");
        assert_eq!(server.read(), json!({"listening":true}));
        let mut pipe = lab.start("bridge");
        pipe.ready("42");
        drop(server);
        assert!(lab.0.socket_path().unwrap().exists());
        assert_eq!(pipe.read(), json!({"op":"disconnected"}));
        let _next = lab.server("43");
        pipe.ready("43");
        pipe.close();
    }

    #[test]
    fn eof_interrupts_a_stalled_handshake() {
        use std::os::fd::AsRawFd;
        let lab = Lab::new();
        drop(lab.server("42"));
        let socket = lab.0.socket_path().unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let mut pipe = lab.start("bridge");
        let mut fd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: the listener stays open and fd is writable throughout the call.
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 3000) }, 1);
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let hello = BufReader::new(&stream).lines().next().unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&hello).unwrap(), json!({"op":"hello","v":1,"role":"host"}));
        pipe.close();
        fs::remove_file(socket).unwrap();
    }

    #[test]
    fn simultaneous_launchers_share_one_tab_before_registration_then_use_socket() {
        let lab = Lab::new();
        let tern = lab.0.state_root.join("tern");
        fs::write(
            &tern,
            r#"#!/bin/sh
case "$1" in
  inspect) echo '{"sessions":[{"tabs":[{"blocks":[{"id":42},{"id":44}]}]}]}' ;;
  new) echo new >> "$ACA_HOME/state/opened"; echo '{"block":42}' ;;
  focus|rename) exit 0 ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&tern, fs::Permissions::from_mode(0o700)).unwrap();
        let first = lab.start("tui");
        let second = lab.start("tui");
        let (a, b) = (first.read(), second.read());
        assert_eq!(a["pane"], "42");
        assert_eq!(b["pane"], "42");
        assert_ne!(a["created"], b["created"]);
        assert_eq!(fs::read_to_string(lab.0.state_root.join("opened")).unwrap(), "new\n");
        let handoff = lab.0.state_root.join("tern-tui/from-w1.json");
        let origin: Value = serde_json::from_slice(&fs::read(&handoff).unwrap()).unwrap();
        assert_eq!(origin["pane"], "527");
        let restarting = json!({"v":1, "phase":"restarting", "pid":std::process::id(), "pane":"44", "window":"w1"});
        paths::write_private(&lab.0.state_root.join("tern-tui/win-w1.json"), &restarting.to_string()).unwrap();
        assert_eq!(lab.start("tui").read(), json!({"pane":"44","created":false}));
        fs::remove_file(&handoff).unwrap();

        let server = lab.server("43");
        let hot = lab.start("tui");
        assert_eq!(hot.read(), json!({"pane":"43","created":false}));
        assert!(!handoff.exists());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let events = server.drain_events();
            if !events.is_empty() {
                assert!(
                    matches!(&events[..], [ControlEvent::Focus {
                    seq: 1, active: true, origin: Some(origin), return_id: Some(id)
                }] if origin.kind == Kind::Tern && origin.target == "527" && !id.is_empty()),
                    "{events:?}"
                );
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
    }
}
