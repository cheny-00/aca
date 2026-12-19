//! Per-surface control socket. Only the permanent lock's owner may replace a stale socket.

use std::fs::{self, File, TryLockError};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use std::time::Duration;

use aca_core::{backend::Kind as HostKind, paths};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use super::ReturnOrigin;

const MAX_LINE: usize = 16 * 1024;
const MAX_CLIENTS: usize = 16;
const MAX_EVENTS: usize = 256;
const TIMEOUT: Duration = Duration::from_secs(3);

pub struct EndpointKey {
    pub state_root: PathBuf,
    pub host: HostKind,
    pub server: Option<String>,
    pub surface: Option<String>,
}

impl EndpointKey {
    pub fn new(host: HostKind, server: Option<&str>, surface: Option<String>) -> Self {
        let root = paths::state_dir();
        Self { state_root: root.canonicalize().unwrap_or(root), host, server: server.map(paths::real), surface }
    }

    pub fn hash(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(b"aca-ui-v1\0");
        for field in [
            Some(self.state_root.as_os_str().as_encoded_bytes()),
            Some(self.host.as_str().as_bytes()),
            self.server.as_deref().map(str::as_bytes),
            self.surface.as_deref().map(str::as_bytes),
        ] {
            // Reserve the all-ones length for absent fields: an explicit empty window is distinct.
            hash.update(field.map_or(u64::MAX, |s| s.len() as u64).to_be_bytes());
            if let Some(bytes) = field {
                hash.update(bytes);
            }
        }
        format!("{:x}", hash.finalize())[..32].to_owned()
    }

    pub fn socket_path(&self) -> io::Result<PathBuf> {
        let dir = format!("aca-ui-{}", uid());
        let name = format!("{}.sock", self.hash());
        #[cfg(target_os = "linux")]
        if let Some(base) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
            && base.is_absolute()
            && check_dir(&base).is_ok()
            && let Ok(path) = short_path(base.join(&dir).join(&name))
        {
            return Ok(path);
        }
        short_path(Path::new("/tmp").join(dir).join(name))
    }
}

fn short_path(path: PathBuf) -> io::Result<PathBuf> {
    if path.as_os_str().len() >= 103 {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(path)
}

fn uid() -> libc::uid_t {
    unsafe { libc::geteuid() }
}

fn owned_dir(dir: &Path) -> io::Result<fs::Metadata> {
    let m = dir.symlink_metadata()?;
    if !m.is_dir() || m.uid() != uid() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(m)
}

fn check_dir(dir: &Path) -> io::Result<()> {
    if owned_dir(dir)?.mode() & 0o7777 != 0o700 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn private_dir(dir: &Path) -> io::Result<()> {
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(dir)
        && e.kind() != ErrorKind::AlreadyExists
    {
        return Err(e);
    }
    if owned_dir(dir)?.mode() & 0o7777 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    check_dir(dir)
}

fn socket_meta(path: &Path) -> io::Result<fs::Metadata> {
    let m = path.symlink_metadata()?;
    if !m.file_type().is_socket() || m.uid() != uid() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(m)
}

// A concurrent spawn can retain the open file description until exec, keeping flock held past close.
pub(super) struct LockFile(File);

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    private_dir(path.parent().unwrap())?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(path)?;
    let m = lock.metadata()?;
    if !m.is_file() || m.uid() != uid() || m.nlink() != 1 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(lock)
}

/// Serialize launchers independently of the lock the new TUI needs to register.
pub(super) fn launch_lock(key: &EndpointKey) -> io::Result<LockFile> {
    let file = open_lock(&key.socket_path()?.with_extension("launch.lock"))?;
    file.lock()?;
    Ok(LockFile(file))
}

fn bind_locked(path: &Path) -> io::Result<Option<(LockFile, UnixListener)>> {
    let lock = open_lock(&path.with_extension("lock"))?;
    let lock = match lock.try_lock() {
        Ok(()) => LockFile(lock),
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(e),
    };
    lock.0.set_permissions(fs::Permissions::from_mode(0o600))?;
    match socket_meta(path) {
        Ok(_) => fs::remove_file(path)?,
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(Some((lock, listener)))
}

#[cfg(target_os = "linux")]
fn peer_uid(fd: RawFd) -> io::Result<libc::uid_t> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len point to writable storage of the sizes required by SO_PEERCRED.
    if unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != size_of::<libc::ucred>() {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(cred.uid)
}

#[cfg(not(target_os = "linux"))]
fn peer_uid(fd: RawFd) -> io::Result<libc::uid_t> {
    let (mut user, mut group) = (0, 0);
    // SAFETY: both outputs are valid for the duration of getpeereid.
    if unsafe { libc::getpeereid(fd, &mut user, &mut group) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(user)
}

fn verify_peer_uid(stream: &UnixStream) -> io::Result<()> {
    if peer_uid(stream.as_raw_fd())? != uid() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    // macOS inherits O_NONBLOCK from the listener. Each worker uses blocking I/O with timeouts.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))
}

/// A full buffer already signals readiness. Drain before consuming the associated event queue.
pub struct Wake {
    rx: UnixStream,
    tx: UnixStream,
}

impl Wake {
    pub fn new() -> io::Result<Self> {
        let (rx, tx) = UnixStream::pair()?;
        rx.set_nonblocking(true)?;
        tx.set_nonblocking(true)?;
        Ok(Self { rx, tx })
    }

    pub fn wake(&self) {
        let _ = (&self.tx).write_all(&[1]);
    }

    pub(crate) fn writer(&self) -> io::Result<UnixStream> {
        self.tx.try_clone()
    }

    pub fn drain(&self) {
        let mut buf = [0; 1024];
        loop {
            match (&self.rx).read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
}

impl AsRawFd for Wake {
    fn as_raw_fd(&self) -> RawFd {
        self.rx.as_raw_fd()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Host,
    Ctl,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Origin {
    pub kind: String,
    pub target: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Message {
    Hello {
        role: Role,
    },
    Ready {
        instance: String,
        pane: String,
    },
    Focus {
        seq: u64,
        active: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        return_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        origin: Option<Origin>,
    },
    Refresh {
        id: String,
    },
    OpenHistory {
        id: String,
    },
    SelectSession {
        id: String,
        session: String,
    },
    SelectGroup {
        id: String,
        group: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Accepted,
    Applied,
    Busy,
    Missing,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    id: String,
    status: Status,
}

#[derive(Serialize, Deserialize)]
struct Frame<T> {
    v: u32,
    #[serde(flatten)]
    body: T,
}

fn send(mut stream: &UnixStream, body: &impl Serialize) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(&Frame { v: 1, body })?;
    if bytes.len() > MAX_LINE {
        return Err(ErrorKind::InvalidInput.into());
    }
    bytes.push(b'\n');
    stream.write_all(&bytes)
}

fn receive<T: DeserializeOwned>(reader: &mut impl BufRead) -> io::Result<T> {
    let mut line = Vec::new();
    reader.take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err(ErrorKind::InvalidData.into());
    }
    let frame: Frame<T> = serde_json::from_slice(&line)?;
    if frame.v != 1 {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(frame.body)
}

pub struct ControlClient {
    pub instance: String,
    pub pane: String,
    reader: BufReader<UnixStream>,
}

impl ControlClient {
    pub fn connect(key: &EndpointKey, role: Role) -> io::Result<Self> {
        Self::connect_at(&key.socket_path()?, role)
    }

    fn connect_at(path: &Path, role: Role) -> io::Result<Self> {
        let validate = || -> io::Result<_> {
            check_dir(path.parent().unwrap())?;
            let m = socket_meta(path)?;
            if m.mode() & 0o7777 != 0o600 {
                return Err(ErrorKind::PermissionDenied.into());
            }
            Ok((m.dev(), m.ino()))
        };
        let before = validate()?;
        let stream = UnixStream::connect(path)?;
        verify_peer_uid(&stream)?;
        if validate()? != before {
            return Err(ErrorKind::PermissionDenied.into());
        }
        send(&stream, &Message::Hello { role })?;
        let mut reader = BufReader::new(stream);
        let Message::Ready { instance, pane } = receive(&mut reader)? else {
            return Err(ErrorKind::InvalidData.into());
        };
        if pane.is_empty() || instance.is_empty() || !instance.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(Self { instance, pane, reader })
    }

    /// Focus is a one-way snapshot. Requests with an id must receive a matching receipt.
    pub fn send(&mut self, message: &Message) -> io::Result<Option<Status>> {
        let id = match message {
            Message::Hello { .. } | Message::Ready { .. } => return Err(ErrorKind::InvalidInput.into()),
            Message::Focus { .. } => None,
            Message::Refresh { id } | Message::OpenHistory { id } | Message::SelectSession { id, .. } | Message::SelectGroup { id, .. } => {
                Some(id)
            }
        };
        send(self.reader.get_ref(), message)?;
        let Some(id) = id else { return Ok(None) };
        let receipt: Receipt = receive(&mut self.reader)?;
        if receipt.id != *id || (receipt.status == Status::Accepted) != matches!(message, Message::Refresh { .. }) {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(Some(receipt.status))
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.reader.get_ref().as_raw_fd()
    }

    /// True once the server has closed or aborted this connection, without consuming unread bytes.
    pub fn peer_closed(&self) -> bool {
        let mut byte = 0u8;
        // SAFETY: byte points to 1 writable byte and fd belongs to the live client stream.
        let n = unsafe { libc::recv(self.as_raw_fd(), (&raw mut byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
        if n == 0 {
            return true;
        }
        if n > 0 {
            return false;
        }
        !matches!(io::Error::last_os_error().kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
    }
}

#[derive(Debug)]
pub enum ControlEvent {
    Focus { seq: u64, active: bool, origin: Option<ReturnOrigin>, return_id: Option<String> },
    Refresh,
    OpenHistory { reply: Arc<mpsc::Sender<Status>> },
    SelectSession { session: String, reply: Arc<mpsc::Sender<Status>> },
    SelectGroup { group: String, reply: Arc<mpsc::Sender<Status>> },
    HostDisconnected,
}

#[derive(Default)]
struct Queue {
    hosts: usize,
    events: Vec<ControlEvent>,
}

struct Inbox {
    wake: Wake,
    queue: Mutex<Queue>,
    ready: Message,
}

impl Inbox {
    fn push(&self, event: ControlEvent) -> io::Result<()> {
        let mut q = self.queue.lock().unwrap();
        if q.events.len() >= MAX_EVENTS {
            return Err(ErrorKind::WouldBlock.into());
        }
        q.events.push(event);
        self.wake.wake();
        Ok(())
    }

    fn serve(&self, stream: &UnixStream) -> io::Result<()> {
        let mut reader = BufReader::new(stream);
        let Message::Hello { role } = receive(&mut reader)? else {
            return Err(ErrorKind::InvalidData.into());
        };
        if role == Role::Host {
            self.queue.lock().unwrap().hosts += 1;
        }
        let result = send(stream, &self.ready).and_then(|_| self.commands(&mut reader, role));
        if role == Role::Host {
            let mut q = self.queue.lock().unwrap();
            q.hosts -= 1;
            // Reserve an extra slot for disconnect even if the UI hasn't drained accepted commands.
            if q.hosts == 0 && q.events.len() <= MAX_EVENTS {
                q.events.push(ControlEvent::HostDisconnected);
                self.wake.wake();
            }
        }
        result
    }

    fn commands(&self, reader: &mut BufReader<&UnixStream>, role: Role) -> io::Result<()> {
        let mut last_seq = None;
        loop {
            // An idle host is normal. Only a partial frame or an unfinished handshake should time out.
            if role == Role::Host
                && let Err(e) = reader.fill_buf()
            {
                if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                    continue;
                }
                return Err(e);
            }
            let (id, status) = match receive(reader)? {
                Message::Focus { seq, active, origin, return_id } => {
                    if last_seq.is_some_and(|last| seq <= last) {
                        continue;
                    }
                    last_seq = Some(seq);
                    let origin = match origin {
                        None => None,
                        Some(Origin { kind, target }) => {
                            Some(ReturnOrigin { kind: HostKind::parse(&kind).ok_or(ErrorKind::InvalidData)?, target })
                        }
                    };
                    self.push(ControlEvent::Focus { seq, active, origin, return_id })?;
                    continue;
                }
                Message::Refresh { id } => {
                    self.push(ControlEvent::Refresh)?;
                    (id, Status::Accepted)
                }
                Message::OpenHistory { id } => (id, self.select(|reply| ControlEvent::OpenHistory { reply })?),
                Message::SelectSession { id, session } => (id, self.select(|reply| ControlEvent::SelectSession { session, reply })?),
                Message::SelectGroup { id, group } => (id, self.select(|reply| ControlEvent::SelectGroup { group, reply })?),
                _ => return Err(ErrorKind::InvalidData.into()),
            };
            send(reader.get_ref(), &Receipt { id, status })?;
        }
    }

    fn select(&self, event: impl FnOnce(Arc<mpsc::Sender<Status>>) -> ControlEvent) -> io::Result<Status> {
        let (reply, rx) = mpsc::channel();
        let reply = Arc::new(reply);
        self.push(event(reply.clone()))?;
        if let Ok(status) = rx.recv_timeout(Duration::from_secs(2)) {
            return Ok(status);
        }
        // Never apply a timed-out navigation when the UI resumes after an external program.
        self.queue.lock().unwrap().events.retain(|event| match event {
            ControlEvent::OpenHistory { reply: pending }
            | ControlEvent::SelectSession { reply: pending, .. }
            | ControlEvent::SelectGroup { reply: pending, .. } => !Arc::ptr_eq(&reply, pending),
            _ => true,
        });
        Ok(Status::Busy)
    }
}

fn listen(listener: UnixListener, stop: UnixStream, inbox: Arc<Inbox>) {
    let mut clients = Vec::<Weak<UnixStream>>::new();
    let mut fds = [listener.as_raw_fd(), stop.as_raw_fd()].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    loop {
        // SAFETY: both descriptors remain open and fds is writable for the entire poll.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } < 0 {
            if io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[1].revents != 0 || fds[0].revents & libc::POLLIN == 0 {
            break;
        }
        let (stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::ConnectionAborted) => continue,
            Err(_) => break,
        };
        if verify_peer_uid(&stream).is_err() {
            continue;
        }
        clients.retain(|s| s.strong_count() > 0);
        if clients.len() >= MAX_CLIENTS {
            continue;
        }
        let stream = Arc::new(stream);
        clients.push(Arc::downgrade(&stream));
        let inbox = inbox.clone();
        let _ = thread::Builder::new().name("ui-client".into()).spawn(move || {
            let _ = inbox.serve(&stream);
        });
    }
    for client in clients.into_iter().filter_map(|s| s.upgrade()) {
        let _ = client.shutdown(Shutdown::Both);
    }
}

struct Registration {
    _lock: LockFile,
    socket: PathBuf,
    inode: u64,
    instance: String,
    marker: Option<PathBuf>,
    listener: Option<(UnixStream, thread::JoinHandle<()>)>,
}

impl Registration {
    fn own_marker(&self, path: &Path) -> io::Result<serde_json::Value> {
        let record: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
        if record["instance"] != self.instance {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(record)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some((stop, listener)) = self.listener.take() {
            drop(stop);
            let _ = listener.join();
        }
        if let Some(path) = &self.marker {
            if self.own_marker(path).is_err() {
                return;
            }
            let _ = fs::remove_file(path);
        }
        if socket_meta(&self.socket).is_ok_and(|m| m.ino() == self.inode) {
            let _ = fs::remove_file(&self.socket);
        }
    }
}

// The panic hook has no reference to HomeGuard. A weak link lets it release the same registration exactly once.
type Lease = Mutex<Option<Registration>>;
static ACTIVE: Mutex<Weak<Lease>> = Mutex::new(Weak::new());

pub(super) fn is_resident() -> bool {
    ACTIVE.lock().unwrap().upgrade().is_some()
}

pub(super) fn release_home() {
    let Some(lease) = ACTIVE.try_lock().ok().and_then(|mut active| std::mem::take(&mut *active).upgrade()) else { return };
    if let Ok(mut guard) = lease.try_lock() {
        guard.take();
    }
}

pub struct ControlServer {
    lease: Arc<Lease>,
    inbox: Arc<Inbox>,
}

impl ControlServer {
    /// Publish the host-specific marker under the lock. Contention leaves the current home untouched.
    pub fn bind(key: &EndpointKey, pane: &str, publish: impl FnOnce(&str) -> io::Result<PathBuf>) -> io::Result<Option<Self>> {
        Self::bind_at(key.socket_path()?, pane, publish)
    }

    fn bind_at(socket: PathBuf, pane: &str, publish: impl FnOnce(&str) -> io::Result<PathBuf>) -> io::Result<Option<Self>> {
        let Some((lock, listener)) = bind_locked(&socket)? else { return Ok(None) };
        let mut registration = Registration {
            _lock: lock,
            inode: socket_meta(&socket)?.ino(),
            socket,
            instance: paths::uuid4().replace('-', ""),
            marker: None,
            listener: None,
        };
        let ready = Message::Ready { instance: registration.instance.clone(), pane: pane.to_owned() };
        let inbox = Arc::new(Inbox { wake: Wake::new()?, queue: Mutex::default(), ready });
        let (stop, rx) = UnixStream::pair()?;
        listener.set_nonblocking(true)?;
        let events = inbox.clone();
        registration.marker = Some(publish(&registration.instance)?);
        let worker = thread::Builder::new().name("ui-control".into()).spawn(move || listen(listener, rx, events))?;
        registration.listener = Some((stop, worker));
        Ok(Some(Self { lease: Arc::new(Mutex::new(Some(registration))), inbox }))
    }

    pub(super) fn activate(&self) {
        *ACTIVE.lock().unwrap() = Arc::downgrade(&self.lease);
    }

    pub fn is_resident(&self) -> bool {
        self.lease.lock().unwrap().is_some()
    }

    pub(super) fn view_key(&self) -> Option<String> {
        // The socket stem is the hash of the exact endpoint we bound.
        self.lease.lock().unwrap().as_ref()?.socket.file_stem()?.to_str().map(str::to_owned)
    }

    pub fn prepare_relaunch(&self) -> io::Result<()> {
        let lease = self.lease.lock().unwrap();
        let registration = lease.as_ref().ok_or(ErrorKind::NotConnected)?;
        let path = registration.marker.as_ref().ok_or(ErrorKind::NotFound)?;
        let mut record = registration.own_marker(path)?;
        record["phase"] = "restarting".into();
        paths::write_private(path, &record.to_string())
    }

    pub fn wake_fd(&self) -> RawFd {
        self.inbox.wake.as_raw_fd()
    }

    pub fn drain_events(&self) -> Vec<ControlEvent> {
        let mut q = self.inbox.queue.lock().unwrap();
        self.inbox.wake.drain();
        std::mem::take(&mut q.events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{self, HomeGuard};
    use std::collections::HashSet;
    use std::os::unix::fs::symlink;

    struct Lab(PathBuf);

    impl Lab {
        fn new() -> Self {
            let dir = Path::new("/tmp").join(format!("aca-control-{}", paths::short_id()));
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }

        fn socket(&self) -> PathBuf {
            self.0.join("test.sock")
        }

        fn marker(&self) -> PathBuf {
            self.0.join("home.json")
        }

        fn start(&self) -> Option<ControlServer> {
            ControlServer::bind_at(self.socket(), "527", |instance| {
                let record = serde_json::json!({"instance":instance,"pane":"527","phase":"ready"});
                paths::write_private(&self.marker(), &record.to_string())?;
                Ok(self.marker())
            })
            .unwrap()
        }

        fn client(&self, role: Role) -> ControlClient {
            ControlClient::connect_at(&self.socket(), role).unwrap()
        }

        fn record(&self) -> serde_json::Value {
            serde_json::from_slice(&fs::read(self.marker()).unwrap()).unwrap()
        }
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn readable(fd: RawFd, ms: i32) -> bool {
        let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        unsafe { libc::poll(&mut poll, 1, ms) == 1 }
    }

    #[test]
    fn long_chinese_aca_home_and_distinct_daemons_and_windows_have_short_unique_paths() {
        let fixed = EndpointKey { state_root: "/a/state".into(), host: HostKind::Tern, server: None, surface: Some(String::new()) };
        assert_eq!(fixed.hash(), "aaaa2d5e55ebe4f35a98f040295779a0");
        let home = PathBuf::from("/tmp").join("很长的目录/".repeat(60));
        let mut seen = HashSet::new();
        for daemon in [None, Some("/tmp/a.sock"), Some("/tmp/b.sock")] {
            for win in [None, Some(""), Some("w2"), Some("a:b"), Some("a/b")] {
                let mut key = EndpointKey::new(HostKind::Tern, daemon, win.map(str::to_owned));
                key.state_root = home.join("state");
                let socket = key.socket_path().unwrap();
                let hash = key.hash();
                assert_eq!(hash.len(), 32);
                assert!(hash.bytes().all(|c| c.is_ascii_hexdigit()));
                assert_eq!(socket.file_name().unwrap().to_str().unwrap(), format!("{hash}.sock"));
                assert!(socket.as_os_str().len() < 103);
                assert!(socket.with_extension("lock").as_os_str().len() < 103);
                assert!(seen.insert(socket));
                key.host = HostKind::Tmux;
                assert!(seen.insert(key.socket_path().unwrap()));
            }
        }
        assert!(short_path("中".repeat(34).into()).is_ok());
        assert!(short_path(format!("{}x", "中".repeat(34)).into()).is_err());
    }

    #[test]
    fn four_live_daemon_window_pairs_only_wake_the_addressed_home() {
        let lab = Lab::new();
        let mut homes = Vec::new();
        for daemon in ["d1", "d2"] {
            for win in ["", "w2"] {
                let key = EndpointKey::new(HostKind::Tern, Some(daemon), Some(win.into()));
                let socket = lab.0.join(key.socket_path().unwrap().file_name().unwrap());
                let marker = socket.with_extension("json");
                let pane = format!("{daemon}-{win}");
                let server = ControlServer::bind_at(socket.clone(), &pane, |instance| {
                    paths::write_private(&marker, &serde_json::json!({"instance":instance}).to_string())?;
                    Ok(marker)
                })
                .unwrap()
                .unwrap();
                assert_eq!(server.view_key(), Some(key.hash()));
                homes.push((server, socket, pane));
            }
        }
        for (_, path, pane) in &homes {
            let mut client = ControlClient::connect_at(path, Role::Ctl).unwrap();
            assert_eq!(&client.pane, pane);
            assert_eq!(client.send(&Message::Refresh { id: "test".into() }).unwrap(), Some(Status::Accepted));
            for (server, other, _) in &homes {
                assert_eq!(readable(server.wake_fd(), 0), other == path);
                assert_eq!(server.drain_events().len(), usize::from(other == path));
            }
        }
    }

    #[test]
    fn directory_and_file_checks_reject_symlinks_wrong_types_and_unsafe_modes() {
        let lab = Lab::new();
        if uid() != 0 {
            assert!(owned_dir(Path::new("/")).is_err());
        }
        let dir = lab.0.join("runtime");
        symlink(&lab.0, &dir).unwrap();
        assert!(private_dir(&dir).is_err());
        fs::remove_file(&dir).unwrap();
        fs::write(&dir, "keep").unwrap();
        assert!(private_dir(&dir).is_err());
        for path in [lab.socket().with_extension("lock"), lab.socket()] {
            symlink(&dir, &path).unwrap();
            assert!(bind_locked(&lab.socket()).is_err());
            assert!(path.is_symlink());
            fs::remove_file(path).unwrap();
        }
        assert_eq!(fs::read_to_string(dir).unwrap(), "keep");
        fs::write(lab.socket(), "keep").unwrap();
        assert!(bind_locked(&lab.socket()).is_err());
        assert_eq!(fs::read_to_string(lab.socket()).unwrap(), "keep");
        fs::remove_file(lab.socket()).unwrap();
        let _server = lab.start().unwrap();
        fs::set_permissions(&lab.0, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(check_dir(&lab.0).is_err());
        assert!(ControlClient::connect_at(&lab.socket(), Role::Ctl).is_err());
        private_dir(&lab.0).unwrap();
        check_dir(&lab.0).unwrap();
        fs::set_permissions(lab.socket(), fs::Permissions::from_mode(0o666)).unwrap();
        assert!(ControlClient::connect_at(&lab.socket(), Role::Ctl).is_err());
    }

    #[test]
    fn locked_owner_survives_contention_and_sigkill_leaves_a_reclaimable_socket() {
        let lab = Lab::new();
        let lock_path = lab.socket().with_extension("lock");
        let (lock, listener) = bind_locked(&lab.socket()).unwrap().unwrap();
        let inode = lock.0.metadata().unwrap().ino();
        assert_eq!(lock.0.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(socket_meta(&lab.socket()).unwrap().mode() & 0o777, 0o600);
        assert!(lab.start().is_none());
        assert!(!lab.marker().exists());
        // Drop handles directly without running Registration::drop to exercise stale-socket reclamation.
        drop((listener, lock));
        assert!(lab.socket().exists());
        let server = lab.start().unwrap();
        let first = lab.client(Role::Ctl);
        assert!(lab.start().is_none());
        assert_eq!(lab.client(Role::Ctl).instance, first.instance);
        assert_eq!(lab.record()["instance"], first.instance);
        drop(server);
        assert!(!lab.socket().exists() && !lab.marker().exists());
        let _next = lab.start().unwrap();
        assert_ne!(lab.client(Role::Ctl).instance, first.instance);
        assert_eq!(lock_path.metadata().unwrap().ino(), inode);
    }

    #[test]
    fn home_guard_restarts_and_emergency_release_cannot_remove_another_instance() {
        let lab = Lab::new();
        let guard = HomeGuard::resident(lab.start().unwrap());
        assert!(guard.is_resident() && host::is_resident());
        let other = HomeGuard::non_resident();
        assert!(!other.is_resident() && other.wake_fd().is_none() && other.drain_events().is_empty());
        drop(other);
        let instance = lab.record()["instance"].clone();
        guard.prepare_relaunch().unwrap();
        assert_eq!(lab.record()["phase"], "restarting");
        assert_eq!(lab.record()["instance"], instance);
        assert!(lab.start().is_none());
        host::release_home();
        assert!(!guard.is_resident() && !host::is_resident());
        assert!(!lab.socket().exists() && !lab.marker().exists());
        let next = HomeGuard::resident(lab.start().unwrap());
        drop(guard);
        assert!(next.is_resident() && host::is_resident());
        paths::write_private(&lab.marker(), r#"{"instance":"different"}"#).unwrap();
        assert!(next.prepare_relaunch().is_err());
        drop(next);
        assert!(!host::is_resident());
        assert!(lab.socket().exists());
        assert_eq!(lab.record()["instance"], "different");
    }

    #[test]
    fn failed_publication_releases_the_lock_and_removes_the_socket() {
        let lab = Lab::new();
        assert!(ControlServer::bind_at(lab.socket(), "1", |_| Err(ErrorKind::PermissionDenied.into())).is_err());
        assert!(!lab.socket().exists());
        assert!(lab.start().is_some());
    }

    #[test]
    fn dropping_lock_releases_it_even_with_an_inherited_descriptor() {
        let lab = Lab::new();
        let (lock, listener) = bind_locked(&lab.socket()).unwrap().unwrap();
        let inherited = lock.0.try_clone().unwrap();

        assert!(lab.start().is_none());
        drop((listener, lock));

        let _next = lab.start().unwrap();
        drop(inherited);
        assert!(lab.start().is_none());
    }

    #[test]
    fn handshake_focus_wake_and_only_the_last_host_disconnects() {
        let lab = Lab::new();
        let server = lab.start().unwrap();
        let mut first = lab.client(Role::Host);
        let mut second = lab.client(Role::Host);
        assert_eq!(first.pane, "527");
        assert_eq!(first.instance, lab.record()["instance"]);
        let focus = |seq| Message::Focus {
            seq,
            active: true,
            return_id: Some("r-91".into()),
            origin: Some(Origin { kind: "tern".into(), target: "71".into() }),
        };
        assert_eq!(first.send(&focus(19)).unwrap(), None);
        assert!(readable(server.wake_fd(), 2000));
        assert!(matches!(&server.drain_events()[..], [ControlEvent::Focus {
            seq: 19, active: true, return_id: Some(id), origin: Some(ReturnOrigin { kind: HostKind::Tern, target })
        }] if id == "r-91" && target == "71"));
        assert!(!readable(server.wake_fd(), 0));
        first.send(&focus(18)).unwrap();
        drop(first);
        second.send(&focus(1)).unwrap();
        assert_eq!(second.send(&Message::Refresh { id: "c1".into() }).unwrap(), Some(Status::Accepted));
        assert!(matches!(&server.drain_events()[..], [ControlEvent::Focus { seq: 1, .. }, ControlEvent::Refresh]));
        let _ctl = lab.client(Role::Ctl);
        drop(second);
        assert!(readable(server.wake_fd(), 2000));
        assert!(matches!(&server.drain_events()[..], [ControlEvent::HostDisconnected]));
    }

    #[test]
    fn navigation_receipts_come_from_the_ui() {
        let lab = Lab::new();
        let server = lab.start().unwrap();
        let mut ctl = lab.client(Role::Ctl);
        let worker = thread::spawn(move || {
            for status in [Status::Applied, Status::Busy, Status::Missing] {
                let command = if status == Status::Applied {
                    Message::SelectSession { id: "c2".into(), session: "abc".into() }
                } else {
                    Message::SelectGroup { id: "c3".into(), group: "work/aca".into() }
                };
                assert_eq!(ctl.send(&command).unwrap(), Some(status));
            }
        });
        for status in [Status::Applied, Status::Busy, Status::Missing] {
            assert!(readable(server.wake_fd(), 2000));
            let events = server.drain_events();
            let reply = match &events[..] {
                [ControlEvent::SelectSession { session, reply }] if session == "abc" => reply,
                [ControlEvent::SelectGroup { group, reply }] if group == "work/aca" => reply,
                _ => panic!("{events:?}"),
            };
            reply.send(status).unwrap();
        }
        worker.join().unwrap();
    }

    #[test]
    fn open_history_uses_the_v1_navigation_channel() {
        let lab = Lab::new();
        let server = lab.start().unwrap();
        let mut ctl = lab.client(Role::Ctl);
        let request = Message::OpenHistory { id: "h".into() };
        assert_eq!(serde_json::to_value(&request).unwrap(), serde_json::json!({"op": "open_history", "id": "h"}));
        let worker = thread::spawn(move || ctl.send(&request).unwrap());
        assert!(readable(server.wake_fd(), 2000));
        let events = server.drain_events();
        let [ControlEvent::OpenHistory { reply }] = &events[..] else { panic!("{events:?}") };
        reply.send(Status::Applied).unwrap();
        assert_eq!(worker.join().unwrap(), Some(Status::Applied));
    }

    #[test]
    fn timed_out_navigation_is_not_replayed_after_the_ui_resumes() {
        let lab = Lab::new();
        let server = lab.start().unwrap();
        let mut client = lab.client(Role::Ctl);
        let command = Message::SelectGroup { id: "c1".into(), group: "old".into() };
        assert_eq!(client.send(&command).unwrap(), Some(Status::Busy));
        assert!(server.drain_events().is_empty());
    }

    #[test]
    fn rejects_oversize_and_unterminated_lines_without_processing_a_prefix_or_tail() {
        let lab = Lab::new();
        let server = lab.start().unwrap();
        let valid = r#"{"v":1,"op":"refresh","id":"c1"}"#;
        for bytes in
            [format!("{valid}{}\n{valid}\n", " ".repeat(MAX_LINE)), valid.into(), r#"{"v":2,"op":"refresh","id":"c1"}"#.to_owned() + "\n"]
        {
            let mut client = lab.client(Role::Ctl);
            let stream = client.reader.get_mut();
            stream.write_all(bytes.as_bytes()).unwrap();
            let _ = stream.shutdown(Shutdown::Write);
            match stream.read(&mut [0]) {
                Ok(0) => {}
                Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
                other => panic!("{other:?}"),
            }
        }
        assert!(server.drain_events().is_empty());
        let mut client = lab.client(Role::Ctl);
        let max = format!("{valid:MAX_LINE$}\n");
        client.reader.get_mut().write_all(max.as_bytes()).unwrap();
        let reply: Receipt = receive(&mut client.reader).unwrap();
        assert_eq!(reply.status, Status::Accepted);
        assert_eq!(reply.id, "c1");
    }

    #[test]
    fn handshake_requires_v1_hello_and_a_valid_ready_response() {
        let lab = Lab::new();
        let server = lab.start().unwrap();
        let mut stream = UnixStream::connect(lab.socket()).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.write_all(b"{\"v\":1,\"op\":\"refresh\",\"id\":\"c1\"}\n").unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        assert!(server.drain_events().is_empty());
        drop(server);
        let (_lock, fake) = bind_locked(&lab.socket()).unwrap().unwrap();
        let worker = thread::spawn(move || {
            for (v, instance) in [(2, "0123"), (1, "not-hex")] {
                let (mut stream, _) = fake.accept().unwrap();
                let _: Message = receive(&mut BufReader::new(&stream)).unwrap();
                writeln!(stream, r#"{{"v":{v},"op":"ready","pane":"3","instance":"{instance}"}}"#).unwrap();
            }
        });
        for _ in 0..2 {
            assert!(ControlClient::connect_at(&lab.socket(), Role::Ctl).is_err());
        }
        worker.join().unwrap();
    }

    #[test]
    fn a_full_server_keeps_existing_clients_live() {
        let lab = Lab::new();
        let _server = lab.start().unwrap();
        let mut clients: Vec<_> = (0..MAX_CLIENTS).map(|_| lab.client(Role::Host)).collect();
        assert!(ControlClient::connect_at(&lab.socket(), Role::Ctl).is_err());
        assert_eq!(clients[0].send(&Message::Refresh { id: "one".into() }).unwrap(), Some(Status::Accepted));
    }
}
