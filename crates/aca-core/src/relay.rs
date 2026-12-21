//! `aca pty -- <command…>`: a thin pseudo-terminal between tmux and the agent, so the agent can tell its own state over the
//! program status protocol (OSC 7501, <https://www.superlogical.com/rex/docs/build/program-status>).
//!
//! Why it's needed: tmux doesn't know OSC 7501. It neither answers the feature query (`ESC ] 7501 ; ? ST`) nor passes the
//! reports on. Claude Code only reports after the terminal answers the query, so inside tmux it never turns it on; Codex
//! reports without asking, and tmux drops them. The relay answers the query, takes the reports out of the output and records
//! the root record in the session's state file ([`crate::runtime::Program`]); every other byte passes through untouched, both
//! ways, but for ⌃Z on its way to the agent ([`NoSuspend`]).
//!
//! With a report on record, [`crate::status::merge`] goes by it instead of the screen: pressing Esc to interrupt and approving
//! a permission prompt — the two things hooks don't report — are known the moment they happen. An agent that never reports
//! (one that doesn't speak the protocol, an old version) changes nothing: screen + hooks as before. That is the detection:
//! nothing is configured per tool, a report showing up is what turns it on, for this start of the agent only.
//!
//! Under Rex (`aca rex-run`, see [`crate::rex_run`]) the terminal outside knows the protocol itself, so the relay runs in
//! [`Mode::Pass`]: the query and the reports go on to Rex untouched (Rex answers, and shows the state in its tabs), and the
//! reports are recorded on the side all the same. tmux keeps [`Mode::Answer`].
//!
//! Rules: never get in the way. Output is passed on first; recording happens on its own thread, and a failure there is
//! dropped. The relay exits when the agent does, with the agent's exit status.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use crate::{paths, runtime};

const PREFIX: &[u8] = b"\x1b]7501;";
/// The answer to the feature query: supported, with the default states and kinds
const REPLY: &[u8] = b"\x1b]7501;?\x1b\\";
/// A sequence longer than this isn't a report (the protocol's own limits are well under it): pass it on as it is
const MAX: usize = 8192;

/// One OSC 7501 sequence taken out of the output
#[derive(Debug, PartialEq)]
pub enum Seq {
    /// The feature query
    Query,
    /// A report: the body after `7501;`
    Report(String),
}

/// Finds OSC 7501 sequences in output that arrives in pieces: a sequence can be cut anywhere, so an unfinished tail is held
/// until the next piece
#[derive(Default)]
pub struct Scan {
    held: Vec<u8>,
}

impl Scan {
    /// The bytes to pass on (everything except the sequences), and the sequences found
    pub fn feed(&mut self, data: &[u8]) -> (Vec<u8>, Vec<Seq>) {
        // Nothing held and no ESC at all: the common case, no copying around
        if self.held.is_empty() && !data.contains(&0x1b) {
            return (data.to_vec(), vec![]);
        }
        let mut buf = std::mem::take(&mut self.held);
        buf.extend_from_slice(data);
        let (mut out, mut seqs, mut i) = (Vec::with_capacity(buf.len()), vec![], 0);
        loop {
            let rest = &buf[i..];
            let Some(at) = find(rest, PREFIX) else {
                // Hold a tail that could be the start of the prefix
                let keep = (1..PREFIX.len()).rev().find(|&n| rest.ends_with(&PREFIX[..n])).unwrap_or(0);
                out.extend_from_slice(&rest[..rest.len() - keep]);
                self.held = rest[rest.len() - keep..].to_vec();
                break;
            };
            out.extend_from_slice(&rest[..at]);
            let start = at + PREFIX.len();
            match end(&rest[start..]) {
                Some((n, skip)) => {
                    let body = String::from_utf8_lossy(&rest[start..start + n]).into_owned();
                    seqs.push(if body.trim() == "?" { Seq::Query } else { Seq::Report(body) });
                    i += start + n + skip;
                }
                None if rest.len() - start > MAX => {
                    out.extend_from_slice(&rest[at..start]);
                    i += start;
                }
                None => {
                    self.held = rest[at..].to_vec();
                    break;
                }
            }
        }
        (out, seqs)
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Where the body ends: (its length, how many terminator bytes to drop). BEL or ST (`ESC \`); an ESC followed by anything
/// else also ends it (a terminal aborts the string there), and that ESC stays in the output. None = not ended yet
fn end(body: &[u8]) -> Option<(usize, usize)> {
    let n = body.iter().position(|&b| b == 0x07 || b == 0x1b)?;
    match (body[n], body.get(n + 1)) {
        (0x07, _) => Some((n, 1)),
        (_, Some(b'\\')) => Some((n, 2)),
        (_, Some(_)) => Some((n, 0)),
        (_, None) => None,
    }
}

/// A report, read by the protocol's rules: a malformed pair is skipped; a `msg` / `title` that isn't base64 of single-line
/// text throws the whole report away; a missing or unknown `state` too
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub state: String,
    /// The record it's about; empty = the root record (the program itself)
    pub id: String,
    pub kind: String,
    pub msg: String,
    pub title: String,
    pub app: String,
}

pub const STATES: &[&str] = &["idle", "working", "done", "blocked", "error"];

pub fn parse(body: &str) -> Option<Report> {
    let mut r = Report::default();
    for pair in body.split(':') {
        let Some((k, v)) = pair.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim());
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_lowercase()) || !v.bytes().all(value_byte) {
            continue;
        }
        match k {
            "state" => r.state = v.into(),
            "id" => r.id = v.into(),
            "kind" => r.kind = v.into(),
            "app" => r.app = v.into(),
            "msg" => r.msg = text(v)?,
            "title" => r.title = text(v)?,
            _ => {}
        }
    }
    if r.state != "blocked" || !matches!(r.kind.as_str(), "permission" | "question" | "auth") {
        r.kind.clear();
    }
    (STATES.contains(&r.state.as_str()) || r.state == "clear").then_some(r)
}

fn value_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b)
}

/// Standard base64 of UTF-8 text with no control characters; padding optional
fn text(v: &str) -> Option<String> {
    let mut out = Vec::with_capacity(v.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for b in v.bytes().filter(|&b| b != b'=') {
        let n = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | n as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    let s = String::from_utf8(out).ok()?;
    (!s.chars().any(char::is_control)).then_some(s)
}

/// Records one report of the root record for this session. Records of the agent's own sub-tasks (`id`, e.g. Claude's subagents)
/// aren't used yet. `clear` with no id removes every record: the state is then unknown, and the list goes back to screen + hooks
pub fn record(id: &str, pid: u32, r: &Report) {
    record_gen(id, pid, runtime::SourceGen::from_env_for(id), r);
}

fn record_gen(id: &str, pid: u32, source_gen: runtime::SourceGen, r: &Report) {
    if id.is_empty() || !r.id.is_empty() || source_gen == runtime::SourceGen::Invalid {
        return;
    }
    let state = if r.state == "clear" { "" } else { r.state.as_str() };
    let Ok(cur) = runtime::try_load(id) else {
        return;
    };
    if !source_gen.matches(cur.run_gen) || cur.ps.is_some_and(|p| p.pid == pid && p.state == state && p.kind == r.kind && p.msg == r.msg) {
        return;
    }
    let ps =
        runtime::Program { pid, state: state.into(), kind: r.kind.clone(), msg: r.msg.clone(), at: paths::now(), ..Default::default() };
    crate::hook::record_gen(id, source_gen, ps);
}

/// Extracts `ACA_RUN_GEN` configured on `cmd` (used by reused Tern/Rex runners), falling back to our own environment for `id`.
fn cmd_run_gen(cmd: &Command, id: &str) -> runtime::SourceGen {
    let mut explicit = None;
    for (k, v) in cmd.get_envs() {
        if k == "ACA_RUN_GEN" {
            explicit = Some(match v {
                Some(val) => runtime::SourceGen::parse(Some(&val.to_string_lossy())),
                None => runtime::SourceGen::Legacy,
            });
        }
    }
    explicit.unwrap_or_else(|| runtime::SourceGen::from_env_for(id))
}

/// What the relay does with the program status sequences in the agent's output
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    /// The terminal outside doesn't know OSC 7501 (tmux): answer the query for it and take the reports out of the output
    Answer,
    /// The terminal outside knows it (Rex): every byte goes on as it came, the query and the reports too, so that terminal
    /// answers and shows the state itself; the reports are still recorded on the side
    Pass,
}

/// What one piece of the agent's output comes to
#[derive(Debug, Default, PartialEq)]
pub struct Step {
    /// For our terminal
    pub out: Vec<u8>,
    /// For the agent: the answer to its query
    pub reply: Vec<u8>,
    /// Reports to record
    pub reports: Vec<Report>,
}

/// The agent's output, piece by piece, in one [`Mode`]
pub struct Filter {
    scan: Scan,
    mode: Mode,
}

impl Filter {
    pub fn new(mode: Mode) -> Filter {
        Filter { scan: Scan::default(), mode }
    }

    pub fn feed(&mut self, data: &[u8]) -> Step {
        let (out, seqs) = self.scan.feed(data);
        // Passing on: the bytes as they came, not what's left with the sequences out; a sequence cut in two isn't held back
        // either, the scan only keeps its own copy to read it whole
        let out = if self.mode == Mode::Pass { data.to_vec() } else { out };
        let mut step = Step { out, ..Step::default() };
        for s in seqs {
            match s {
                Seq::Query if self.mode == Mode::Answer => step.reply.extend_from_slice(REPLY),
                Seq::Query => {}
                Seq::Report(body) => step.reports.extend(parse(&body)),
            }
        }
        step
    }
}

/// The master side of the agent running now, for the SIGWINCH handler (-1 = none)
static MASTER: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_winch(_: libc::c_int) {
    copy_size(0, MASTER.load(Ordering::Relaxed));
}

/// The window size of `from` onto `to` (only system calls: called from a signal handler too). Setting it on the master
/// sends the agent its own SIGWINCH
fn copy_size(from: RawFd, to: RawFd) {
    if to < 0 {
        return;
    }
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(from, libc::TIOCGWINSZ, &mut ws) == 0 {
            libc::ioctl(to, libc::TIOCSWINSZ, &ws);
        }
    }
}

fn cloexec(fd: RawFd) {
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
}

/// Our own terminal's settings, when stdin is one
fn settings() -> Option<libc::termios> {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        (libc::isatty(0) == 1 && libc::tcgetattr(0, &mut t) == 0).then_some(t)
    }
}

/// A new pty pair, starting with these terminal settings (our own terminal's, from before it went raw) and our terminal's
/// window size
fn open_pty(start: Option<&libc::termios>) -> std::io::Result<(OwnedFd, OwnedFd)> {
    let (mut m, mut s) = (-1, -1);
    unsafe {
        let mut t = start.copied();
        let mut ws: libc::winsize = std::mem::zeroed();
        let tp = t.as_mut().map_or(std::ptr::null_mut(), |t| t as *mut libc::termios);
        let wp = if libc::isatty(0) == 1 && libc::ioctl(0, libc::TIOCGWINSZ, &mut ws) == 0 {
            &mut ws as *mut libc::winsize
        } else {
            std::ptr::null_mut()
        };
        if libc::openpty(&mut m, &mut s, std::ptr::null_mut(), tp as _, wp as _) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        cloexec(m);
        cloexec(s);
        Ok((OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)))
    }
}

/// Puts our own terminal in raw mode (the agent's pty does the line discipline), or back to `saved`
fn set_raw(saved: Option<&libc::termios>, raw: bool) {
    let Some(t) = saved else { return };
    let mut t = *t;
    unsafe {
        if raw {
            libc::cfmakeraw(&mut t);
        }
        libc::tcsetattr(0, libc::TCSANOW, &t);
    }
}

/// Hangs the agent's process group up, as closing its terminal would. SIGCONT after it: a stopped process only takes the
/// hangup once it runs again, and one waiting on its own for a SIGCONT (a suspend that didn't hold, see [`NoSuspend`]) may
/// be deaf to the rest until then
fn hang_up(agent: u32) {
    unsafe {
        libc::kill(-(agent as i32), libc::SIGHUP);
        libc::kill(-(agent as i32), libc::SIGTERM);
        libc::kill(-(agent as i32), libc::SIGCONT);
    }
}

fn code(st: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    st.code().or_else(|| st.signal().map(|s| 128 + s)).unwrap_or(1)
}

/// How one run behind the relay went
#[derive(Debug, PartialEq)]
pub enum Ran {
    /// It ran behind the relay and exited with this status
    Exited(i32),
    /// No pty to be had: it ran directly on our terminal, without status reports; its exit status (127: it couldn't start)
    Direct(i32),
    /// It couldn't be started: why
    NoStart(String),
    /// The new pty couldn't be handed to it
    Broken,
}

/// Changes the agent's output on its way to our terminal (`aca rex-run`: the session's letter before the tab's title, see
/// [`crate::backend::rex::keys::Titles`]). A [`Term`] without one passes it on as it came
pub trait Retouch: Send {
    /// One piece of output, as it goes on
    fn pass(&mut self, out: Vec<u8>) -> Vec<u8>;
    /// Nothing came for a while: what to write now, if anything
    fn quiet(&mut self) -> Vec<u8>;
}

/// Our own terminal, held while one agent after another runs behind the relay (only `aca rex-run` runs more than one).
/// Nothing is done to it until the first agent is running on its own pty (as `aca pty` always did): then it goes raw and
/// window size changes are passed on. Keys are passed on by a thread started once an agent is there to take them. Between
/// two agents that thread is still waiting on the terminal: the first keys typed then are read by it and dropped as it stops
/// (there's no agent to take them), and later ones wait in the terminal for the thread the next agent starts. A next agent
/// that comes before any key is typed takes the same thread over. Dropping it gives the terminal its old settings back
pub struct Term {
    mode: Mode,
    /// Our terminal's settings from before: each new pty starts with them, and they come back at the end
    saved: Option<libc::termios>,
    /// Where keys go: the agent running now, none between two
    to_agent: Arc<Mutex<Keys>>,
    /// An agent has been put on its own pty: the terminal is raw and window size changes are passed on
    started: AtomicBool,
    /// What the output goes through on its way (see [`Retouch`]), for every agent this runs
    retouch: Mutex<Option<Box<dyn Retouch>>>,
}

/// Where keys go, and whether a thread is passing them on (both changed only under the one lock, so an agent coming never
/// misses a thread going)
#[derive(Default)]
struct Keys {
    to: Option<File>,
    passing: bool,
}

/// Takes ⌃Z out of the keys on their way to the agent. The agent runs in a session of its own (see [`Term::run`]), so its
/// process group is orphaned and the kernel discards the SIGTSTP it sends itself on ⌃Z. Claude Code (and Codex) then
/// still say "suspended, run `fg`", leave raw mode and wait for a SIGCONT that never comes: the pane takes no more keys.
/// There is no shell behind the relay to `fg` it anyway. Every encoding goes: the plain control byte, the kitty keyboard
/// protocol's `CSI 122;5u` (any event: press, repeat, release), xterm's modifyOtherKeys `CSI 27;5;122~`; with Alt the same
/// (the plain byte's ESC prefix goes with it, or the agent would take it for Esc and interrupt). Inside a bracketed paste
/// nothing is touched. A sequence cut across two reads passes on as it came
#[derive(Default)]
struct NoSuspend {
    /// Between a paste's start and end markers (they may come in different reads)
    paste: bool,
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const CTRL_Z: u8 = 0x1a;

impl NoSuspend {
    fn keys(&mut self, buf: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(buf.len());
        let mut i = 0;
        while i < buf.len() {
            let rest = &buf[i..];
            if self.paste {
                if rest.starts_with(PASTE_END) {
                    self.paste = false;
                    out.extend_from_slice(PASTE_END);
                    i += PASTE_END.len();
                } else {
                    out.push(buf[i]);
                    i += 1;
                }
                continue;
            }
            if rest.starts_with(PASTE_START) {
                self.paste = true;
                out.extend_from_slice(PASTE_START);
                i += PASTE_START.len();
                continue;
            }
            if buf[i] == CTRL_Z {
                // Alt+⌃Z: the ESC just before it is part of the key
                if i > 0 && buf[i - 1] == 0x1b && out.last() == Some(&0x1b) {
                    out.pop();
                }
                i += 1;
                continue;
            }
            if let Some(n) = rest.strip_prefix(b"\x1b[").and_then(ctrl_z_csi) {
                i += 2 + n;
                continue;
            }
            out.push(buf[i]);
            i += 1;
        }
        out
    }
}

/// `rest` (what follows `ESC [`) starts with ⌃Z as a CSI sequence (kitty `122;5u`, modifyOtherKeys `27;5;122~`; Alt and
/// the lock keys may be in the modifiers too): its length
fn ctrl_z_csi(rest: &[u8]) -> Option<usize> {
    let end = rest.iter().position(|b| !(0x30..=0x3f).contains(b))?;
    let params = std::str::from_utf8(&rest[..end]).ok()?;
    let fields: Vec<&str> = params.split(';').collect();
    let first = |f: &str| f.split(':').next().unwrap_or("").to_string();
    // Modifiers are 1 + a bit set: shift 1, alt 2, ctrl 4, …, caps lock 64, num lock 128
    let ctrl = |m: &str| first(m).parse::<u32>().is_ok_and(|m| m >= 1 && (m - 1) & !(2 | 64 | 128) == 4);
    let is = match rest.get(end)? {
        b'u' => fields.len() >= 2 && first(fields[0]) == "122" && ctrl(fields[1]),
        b'~' => fields.len() == 3 && fields[0] == "27" && ctrl(fields[1]) && fields[2] == "122",
        _ => false,
    };
    is.then_some(end + 1)
}

/// Remove inherited identities here so spawn observes the actual agent, not an env wrapper.
pub(crate) fn runner_command(argv: &[String], env: &[(String, String)], dir: &str, token: &str) -> Command {
    let (prog, args) = argv.split_first().map_or(("", &[][..]), |(p, a)| (p.as_str(), a));
    let mut cmd = Command::new(prog);
    for key in crate::agent::FOREIGN {
        cmd.env_remove(key);
    }
    cmd.env_remove("ACA_ROUTER_SHIFT").args(args).envs(env.iter().map(|(k, v)| (k, v))).env_remove(token).env_remove("ACA_ATTEMPT_ID");
    if !dir.is_empty() {
        cmd.current_dir(dir);
    }
    cmd
}

impl Term {
    pub fn open(mode: Mode) -> Term {
        Term { mode, saved: settings(), to_agent: Arc::default(), started: AtomicBool::new(false), retouch: Mutex::new(None) }
    }

    /// The agents' output goes through `r` on its way
    pub fn retouched(self, r: Box<dyn Retouch>) -> Term {
        *self.retouch.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
        self
    }

    /// One piece of output through the [`Retouch`], if there is one
    fn touch(&self, out: Vec<u8>) -> Vec<u8> {
        match self.retouch.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            Some(r) => r.pass(out),
            None => out,
        }
    }

    /// What the [`Retouch`] has to write while the agent is quiet
    fn quiet(&self) -> Vec<u8> {
        self.retouch.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map_or(vec![], |r| r.quiet())
    }

    /// Keys from now on go to `agent`, by a thread passing them on (started if none is)
    fn keys_to(&self, agent: File) {
        let mut keys = self.to_agent.lock().unwrap_or_else(|e| e.into_inner());
        keys.to = Some(agent);
        if std::mem::replace(&mut keys.passing, true) {
            return;
        }
        let to_agent = self.to_agent.clone();
        std::thread::spawn(move || {
            let mut stdin = unsafe { File::from_raw_fd(0) };
            let mut buf = [0u8; 4096];
            let mut no_suspend = NoSuspend::default();
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let keys_out = no_suspend.keys(&buf[..n]);
                        if keys_out.is_empty() {
                            continue;
                        }
                        let mut keys = to_agent.lock().unwrap_or_else(|e| e.into_inner());
                        if !keys.to.as_mut().is_some_and(|f| f.write_all(&keys_out).is_ok()) {
                            keys.to = None;
                            keys.passing = false;
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            to_agent.lock().unwrap_or_else(|e| e.into_inner()).passing = false;
            std::mem::forget(stdin);
        });
    }

    /// Runs one agent behind the relay until it exits. Its reports are recorded for session `id`. `stop`: once raised, the
    /// agent is hung up as if its terminal closed (it's then up to the caller what comes next)
    pub fn run(&self, cmd: Command, id: &str, stop: Option<&AtomicBool>) -> Ran {
        self.run_with_confirm(cmd, id, stop, |_| {})
    }

    pub(crate) fn run_with_confirm(&self, cmd: Command, id: &str, stop: Option<&AtomicBool>, confirm: impl FnOnce(bool)) -> Ran {
        self.run_on(cmd, id, stop, open_pty(self.saved.as_ref()), confirm)
    }

    fn run_on<F: FnOnce(bool)>(
        &self,
        mut cmd: Command,
        id: &str,
        stop: Option<&AtomicBool>,
        pty: std::io::Result<(OwnedFd, OwnedFd)>,
        confirm: F,
    ) -> Ran {
        let source_gen = cmd_run_gen(&cmd, id);
        let spawn = |cmd: &mut Command, confirm: F| {
            let result = cmd.spawn();
            confirm(result.is_ok());
            result
        };
        let (master, slave) = match pty {
            Ok(p) => p,
            // No pty to be had: run it directly, without status reports. Nothing of ours is set up for it (a terminal an
            // earlier agent left raw is put back for it)
            Err(_) => {
                let raw = self.started.load(Ordering::Relaxed);
                if raw {
                    set_raw(self.saved.as_ref(), false);
                }
                let ran = match spawn(&mut cmd, confirm) {
                    Ok(mut child) => Ran::Direct(child.wait().map_or(127, code)),
                    Err(e) => Ran::NoStart(e.to_string()),
                };
                if raw {
                    set_raw(self.saved.as_ref(), true);
                }
                return ran;
            }
        };
        let io = |fd: &OwnedFd| fd.try_clone().map(Stdio::from);
        let (Ok(i), Ok(o), Ok(e)) = (io(&slave), io(&slave), io(&slave)) else {
            confirm(false);
            return Ran::Broken;
        };
        cmd.stdin(i).stdout(o).stderr(e);
        // Its own session with the new pty as its controlling terminal: job control, ^C and SIGWINCH reach it as before
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = match spawn(&mut cmd, confirm) {
            Ok(c) => c,
            Err(e) => return Ran::NoStart(e.to_string()),
        };
        drop(slave);
        let first = !self.started.swap(true, Ordering::Relaxed);
        if first {
            set_raw(self.saved.as_ref(), true);
        }
        MASTER.store(master.as_raw_fd(), Ordering::Relaxed);
        if first {
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = on_winch as *const () as usize;
                sa.sa_flags = libc::SA_RESTART;
                libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
            }
        }
        // The size may have changed between opening the pty and installing the handler
        copy_size(0, master.as_raw_fd());
        let Ok(m) = master.try_clone() else { return Ran::Broken };
        self.keys_to(File::from(m));
        // Recording: off the output path
        let (tx, rx) = mpsc::channel::<Report>();
        let recorder = {
            let (id, pid) = (id.to_string(), std::process::id());
            std::thread::spawn(move || {
                for r in rx {
                    record_gen(&id, pid, source_gen, &r);
                }
            })
        };
        // Output: the agent → our terminal
        let mut from_agent = File::from(master);
        let mut stdout = unsafe { File::from_raw_fd(1) };
        let mut filter = Filter::new(self.mode);
        let mut buf = vec![0u8; 65536];
        let fd = from_agent.as_raw_fd();
        let mut hung_up = false;
        loop {
            if !hung_up && stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                hang_up(child.id());
                hung_up = true;
            }
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let n = unsafe { libc::poll(&mut pfd, 1, if stop.is_some() { 200 } else { 1000 }) };
            if n == 0 {
                // Quiet: if the agent is gone (something it started may still hold the pty open), stop here
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
                let late = self.quiet();
                if !late.is_empty() && stdout.write_all(&late).is_err() {
                    break;
                }
                continue;
            }
            if n < 0 {
                if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let got = match from_agent.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                // EIO: every holder of the agent's side has closed it
                Err(_) => break,
            };
            let step = filter.feed(&buf[..got]);
            let out = self.touch(step.out);
            if !out.is_empty() && stdout.write_all(&out).is_err() {
                break;
            }
            if !step.reply.is_empty() {
                let mut keys = self.to_agent.lock().unwrap_or_else(|e| e.into_inner());
                let _ = keys.to.as_mut().map(|f| f.write_all(&step.reply));
            }
            for r in step.reports {
                let _ = tx.send(r);
            }
        }
        let _ = stdout.flush();
        std::mem::forget(stdout);
        self.to_agent.lock().unwrap_or_else(|e| e.into_inner()).to = None;
        MASTER.store(-1, Ordering::Relaxed);
        // Our terminal went away while the agent still runs (the pane was closed): hang it up, as closing its terminal would
        if matches!(child.try_wait(), Ok(None)) {
            hang_up(child.id());
        }
        let status = child.wait().map_or(1, code);
        drop(tx);
        let _ = recorder.join();
        Ran::Exited(status)
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        if self.started.load(Ordering::Relaxed) {
            set_raw(self.saved.as_ref(), false);
        }
    }
}

/// Runs `argv` behind the relay, answering the query for the terminal outside (tmux); returns its exit status
pub fn run(argv: &[String]) -> i32 {
    let Some((prog, args)) = argv.split_first() else {
        eprintln!("aca pty: no command");
        return 2;
    };
    let mut cmd = Command::new(prog);
    cmd.args(args);
    let id = std::env::var("ACA_SESSION_ID").unwrap_or_default();
    // The terminal gets its settings back (the Term is dropped at the end of this statement) before anything else happens
    let ran = Term::open(Mode::Answer).run(cmd, &id, None);
    let status = match ran {
        Ran::Exited(st) => st,
        Ran::Direct(st) => return st,
        Ran::Broken => return 1,
        Ran::NoStart(e) => {
            eprintln!("aca pty: {prog}: {e}");
            return 127;
        }
    };
    // Ended by itself (/exit): a session inside a sandbox has no hook to say so
    if let Ok(id) = std::env::var("ACA_SESSION_ID") {
        crate::hook::reported_gen(&id, runtime::SourceGen::from_env_for(&id), "exited", "", "");
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_exec_restores_router_state_on_both_terminal_paths_without_losing_hooks() {
        use crate::runtime::{Attempt, BackendState, CommittedMount, Confirmation, MountReceipt, MountState, Program, Run, UserWords};
        use crate::store::{Session, Store};
        paths::keep_in(std::env::temp_dir().join(format!("aca-core-unit-{}", std::process::id())));
        let term = Term::open(Mode::Pass);
        for with_pty in [true, false] {
            let store = Store::memory();
            let id = paths::short_id();
            let mut s = Session { id: id.clone(), conv: "registered".into(), ..Default::default() };
            store.insert(&s).unwrap();
            s.conv = "next".into();
            let words = UserWords { text: "old".into(), chars: 3, via: "desk".into(), ts: 10, sent_to: vec![] };
            let old = Run {
                state_version: runtime::STATE_VERSION,
                run_gen: 7,
                mounts: "previous".into(),
                conv: "old".into(),
                convs: vec!["first".into(), "old".into()],
                transcript: "/old".into(),
                status: "waiting".into(),
                user_words: Some(words.clone()),
                turn_via: "desk".into(),
                bell_via: Some("channel".into()),
                bell: true,
                router_input: Some((99, Some(words))),
                opening_mail: Some(vec!["old".into()]),
                tools_listed: true,
                shift: "old".into(),
                ask: "still here?".into(),
                ask_kind: "choice".into(),
                ask_opts: vec!["yes".into()],
                ask_multi: true,
                ask_seq: 8,
                error: "problem".into(),
                error_kind: "fatal".into(),
                ps: Some(Program { pid: 41, ..Default::default() }),
                compacting: 11,
                bg: 2,
                started_file: "old".into(),
                started_len: 45,
                turn: 12,
                done: 13,
                peer: "socket".into(),
                started: 10,
                idle_stopped: 9,
                codex_submit_pid: Some(42),
                ..Default::default()
            };
            runtime::try_update(&id, |r| *r = old.clone()).unwrap();
            let receipt = MountReceipt { version: 1, state: MountState::Committed, ..Default::default() };
            let previous = CommittedMount {
                run_gen: 7,
                instance_token: runtime::new_instance_token(),
                receipt: receipt.clone(),
                ..Default::default()
            };
            runtime::update_mount_record(&id, |m| {
                m.committed = Some(previous.clone());
                Ok(())
            })
            .unwrap();
            let rendered = crate::launch::Rendered {
                launch: crate::agent::Launch { handoff: Some("opening".into()), ..Default::default() },
                receipt,
                signature: "current".into(),
                mail: vec![crate::inbox::Msg { id: "next".into(), ..Default::default() }],
            };
            let key = Attempt::next(&id).unwrap();
            let staged = crate::session::prepare_start(&store, &s, None, &key, &rendered, false, crate::backend::current_kind()).unwrap();
            assert_eq!(staged.run_gen, 8);
            assert_eq!(staged.shift, "next");
            assert_eq!(store.get(&id).unwrap().conv, "next");
            assert!(!staged.tools_listed && staged.ask.is_empty() && staged.error.is_empty() && staged.ps.is_none());
            let backend = BackendState { kind: "tern".into(), pane: "7".into(), runner_pid: Some(44), ..Default::default() };
            runtime::try_update(&id, |r| {
                r.event = "SessionStart".into();
                r.backend = Some(backend.clone());
                r.event_seq = 77;
                if !with_pty {
                    r.peer = "early".into();
                }
            })
            .unwrap();
            let cmd = runner_command(&["/nonexistent/aca-missing-agent".into()], &[], "", "OSC7577_TOKEN");
            let pty = if with_pty { Ok(open_pty(None).unwrap()) } else { Err(std::io::Error::other("no pty")) };
            let result = term.run_on(cmd, &id, None, pty, |ok| {
                assert!(!ok);
                assert_eq!(key.rollback_start(&id, &store).unwrap(), Confirmation::RolledBack);
            });
            assert!(matches!(result, Ran::NoStart(_)));
            let after = runtime::load_mount_record(&id).unwrap().unwrap();
            assert!(after.pending.is_none());
            assert_eq!(after.committed, Some(previous));
            assert_eq!(store.get(&id).unwrap().conv, "registered");
            let mut expected = Run { backend: Some(backend), event: "SessionStart".into(), event_seq: 77, ..old };
            if !with_pty {
                expected.peer = "early".into();
            }
            assert_eq!(runtime::try_load(&id).unwrap(), expected);
            assert_eq!(key.commit_start(&id, None).unwrap(), Confirmation::Ignored);
        }
    }

    #[test]
    fn direct_spawn_is_acknowledged_before_wait_even_when_the_program_exits_nonzero() {
        let term = Term::open(Mode::Pass);
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 17"]);
        let mut ack = None;
        let ran = term.run_on(cmd, "", None, Err(std::io::Error::other("no pty")), |ok| ack = Some(ok));
        assert!(matches!(ran, Ran::Direct(17)));
        assert_eq!(ack, Some(true));
    }

    fn feed_all(parts: &[&[u8]]) -> (Vec<u8>, Vec<Seq>) {
        let mut s = Scan::default();
        let (mut out, mut seqs) = (vec![], vec![]);
        for p in parts {
            let (o, q) = s.feed(p);
            out.extend(o);
            seqs.extend(q);
        }
        (out, seqs)
    }

    #[test]
    fn sequences_are_taken_out_and_everything_else_passes_through() {
        let (out, seqs) = feed_all(&[b"a\x1b]7501;state=working:app=claude-code\x1b\\b\x1b]7501;?\x07c\x1b]0;title\x07"]);
        assert_eq!(out, b"abc\x1b]0;title\x07");
        assert_eq!(seqs, vec![Seq::Report("state=working:app=claude-code".into()), Seq::Query]);
    }

    #[test]
    fn a_sequence_cut_anywhere_is_still_found() {
        let whole: &[u8] = b"x\x1b]7501;state=done\x1b\\y";
        for cut in 1..whole.len() {
            let (out, seqs) = feed_all(&[&whole[..cut], &whole[cut..]]);
            assert_eq!(out, b"xy", "cut at {cut}");
            assert_eq!(seqs, vec![Seq::Report("state=done".into())], "cut at {cut}");
        }
    }

    #[test]
    fn other_escapes_and_a_lone_esc_at_the_end_are_left_alone() {
        let (out, seqs) = feed_all(&[b"\x1b[31mred\x1b[0m\x1b", b"[K"]);
        assert_eq!(out, b"\x1b[31mred\x1b[0m\x1b[K");
        assert!(seqs.is_empty());
    }

    #[test]
    fn an_unterminated_sequence_too_long_to_be_a_report_is_passed_on() {
        let mut big = b"\x1b]7501;".to_vec();
        big.extend(std::iter::repeat_n(b'a', MAX + 10));
        let (out, seqs) = feed_all(&[&big]);
        assert_eq!(out, big);
        assert!(seqs.is_empty());
    }

    #[test]
    fn an_esc_inside_ends_the_body_and_stays_in_the_output() {
        let (out, seqs) = feed_all(&[b"\x1b]7501;state=idle\x1b[0m"]);
        assert_eq!(out, b"\x1b[0m");
        assert_eq!(seqs, vec![Seq::Report("state=idle".into())]);
    }

    /// The pieces' steps put together
    fn steps(mode: Mode, parts: &[&[u8]]) -> Step {
        let mut f = Filter::new(mode);
        let mut all = Step::default();
        for p in parts {
            let s = f.feed(p);
            all.out.extend(s.out);
            all.reply.extend(s.reply);
            all.reports.extend(s.reports);
        }
        all
    }

    const QUERY_AND_REPORT: &[u8] = b"a\x1b]7501;?\x1b\\b\x1b]7501;state=blocked:kind=permission:msg=YXBwcm92ZQ==\x07c";

    #[test]
    fn passing_on_leaves_every_byte_as_it_was_and_still_records_the_reports() {
        let report = parse("state=blocked:kind=permission:msg=YXBwcm92ZQ==").unwrap();
        for cut in 0..QUERY_AND_REPORT.len() {
            let s = steps(Mode::Pass, &[&QUERY_AND_REPORT[..cut], &QUERY_AND_REPORT[cut..]]);
            // The query and the report reach the terminal outside as they are, and the terminal answers the query itself
            assert_eq!(s.out, QUERY_AND_REPORT, "cut at {cut}");
            assert!(s.reply.is_empty(), "cut at {cut}");
            assert_eq!(s.reports, vec![report.clone()], "cut at {cut}");
        }
        assert_eq!(report.msg, "approve");
    }

    #[test]
    fn answering_takes_the_sequences_out_and_answers_the_query() {
        let s = steps(Mode::Answer, &[QUERY_AND_REPORT]);
        assert_eq!((s.out.as_slice(), s.reply.as_slice()), (&b"abc"[..], REPLY));
        assert_eq!(s.reports.len(), 1);
    }

    fn keys(parts: &[&[u8]]) -> Vec<u8> {
        let mut n = NoSuspend::default();
        parts.iter().flat_map(|p| n.keys(p)).collect()
    }

    #[test]
    fn ctrl_z_never_reaches_the_agent_in_any_encoding() {
        for z in [
            &b"\x1a"[..],
            b"\x1b\x1a",               // Alt+⌃Z, plain
            b"\x1b[122;5u",            // kitty: disambiguate
            b"\x1b[122;5:1u",          // kitty: press event
            b"\x1b[122;5:3u",          // kitty: release event
            b"\x1b[122:90;5u",         // kitty: alternate keys
            b"\x1b[122;7u",            // kitty: Alt+⌃Z
            b"\x1b[122;69u",           // kitty: ⌃Z with caps lock on
            b"\x1b[122;133u",          // kitty: ⌃Z with num lock on
            b"\x1b[122;5;26u",         // kitty: with the text field
            b"\x1b[27;5;122~",         // modifyOtherKeys
        ] {
            assert_eq!(keys(&[b"a", z, b"b"]), b"ab", "{z:?}");
            assert_eq!(keys(&[&[b"a", z, b"b"].concat()]), b"ab", "{z:?} in one read");
        }
    }

    #[test]
    fn other_keys_pass_through_as_they_came() {
        for k in [
            &b"\x1b"[..],          // Esc alone
            b"\x1b[122;6u",        // ⌃⇧Z
            b"\x1b[122;3u",        // Alt+Z
            b"\x1b[99;5u",         // ⌃C
            b"\x1b[27;5;99~",      // ⌃C, modifyOtherKeys
            b"\x1b[1;5A",          // ⌃↑
            b"\x03\x04\x19\x1b",   // ⌃C ⌃D ⌃Y, Esc
            b"\x1b[122",           // cut: passes on
            "中文 z Z 122".as_bytes(),
        ] {
            assert_eq!(keys(&[k]), k, "{k:?}");
        }
    }

    #[test]
    fn a_paste_is_left_alone_even_across_reads() {
        let pasted: &[&[u8]] = &[b"x\x1b[200~a\x1a", b"b\x1b[122;5u", b"\x1b[201~", b"\x1ay"];
        assert_eq!(keys(pasted), b"x\x1b[200~a\x1ab\x1b[122;5u\x1b[201~y");
    }

    #[test]
    fn reports_read_by_the_protocol() {
        // From a real Claude Code 2.1.322: "approve Bash: touch marker1.txt"
        let r = parse("state=blocked:app=claude-code:kind=permission:msg=YXBwcm92ZSBCYXNoOiB0b3VjaCBtYXJrZXIxLnR4dA==").unwrap();
        assert_eq!((r.state.as_str(), r.kind.as_str(), r.msg.as_str()), ("blocked", "permission", "approve Bash: touch marker1.txt"));
        // Padding is optional; unknown keys and malformed pairs are skipped
        let r = parse("state=working:x=1:bad:=2:id=a2b2:title=UmVwbHkgd2l0aCBwb25n").unwrap();
        assert_eq!((r.id.as_str(), r.title.as_str()), ("a2b2", "Reply with pong"));
        // kind only goes with blocked, and only the known ones
        assert_eq!(parse("state=working:kind=permission").unwrap().kind, "");
        assert_eq!(parse("state=blocked:kind=nope").unwrap().kind, "");
        // No state / an unknown one / bad base64 / control characters: the whole report is dropped
        assert!(parse("app=x").is_none() && parse("state=sleeping").is_none());
        assert!(parse("state=done:msg=/w==").is_none(), "not UTF-8");
        // A byte outside the value set only skips that pair
        assert_eq!(parse("state=done:msg=@@@").unwrap().msg, "");
        assert!(parse("state=done:msg=YQpi").is_none(), "a\\nb");
        assert_eq!(parse("state=clear").unwrap().state, "clear");
    }
}
