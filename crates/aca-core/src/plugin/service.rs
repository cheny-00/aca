//! Services: `[[services]]` in the manifest — one of the plugin's commands (`run`) kept running while the plugin is on
//! (a bot that stays connected, say).
//!
//! aca has no resident process of its own, so keeping one up relies on macOS's launchd: one LaunchAgent per service
//! (`~/Library/LaunchAgents/com.aca.service.<plugin>.<command>.plist`, `KeepAlive`, `ThrottleInterval` 10, `RunAtLoad`)
//! that runs aca's own wrapper `aca plugin service run <plugin.command>` ([`run`]). The wrapper starts the command with the
//! plugin's environment, sends its output to the plugin's log (rotated past [`LOG_MAX`]), starts it again [`AGAIN`] after it
//! exits, and stops it and unloads itself once the plugin, or this service in its manifest, is gone or off. launchd only
//! keeps the wrapper itself up.
//!
//! On whenever the plugin is: linking, installing, updating, enabling / disabling and removing a plugin run [`sync`] /
//! [`drop_plugin`] (the same moments as timers). Registering a plugin again (link, install, update, an aca upgrade
//! rewriting a built-in one) restarts its running services, so they run the new code.
//!
//! What happened is recorded in `~/.local/state/aca/services/<plugin.command>.json` by the wrapper: its own pid, the
//! command's pid, when that last started, when it last exited and how (`aca plugin service ls`).
//! `aca plugin service restart` asks the running wrapper (SIGHUP) to stop the command and start it again at once.
//!
//! Tests and benchmarks (`ACA_HOME` or `ACA_TMUX_SOCKET` set) don't touch launchd: the plist written in `services/` counts
//! as loaded, and the test starts the wrapper itself; the wrapper notices its plist is gone and exits by itself.
//! Elsewhere than macOS there's no launchd: services are listed as not supported here and never set up, without an error.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::timer::{Failed, ctl, domain, environment, isolated, launchd_has, locales, relaunch, xml};
use super::{Action, Context, Entry, Manifest, command, command_ids, log_file, read_manifest, read_registry, registry, split_qualified};
use crate::paths::{self, Res};
use crate::{proc, tr};

pub use super::manifest::Service;

/// How long after the command exits it's started again
pub const AGAIN: Duration = Duration::from_secs(10);
/// launchd's `ThrottleInterval` for the wrapper itself: it isn't started more often than this
pub const THROTTLE: u64 = 10;
/// Stopping the command: TERM to its process group, KILL if it's still there after this long
const GRACE: Duration = Duration::from_secs(3);
/// How often the wrapper looks at its command, its plist and the signals it got
const POLL: Duration = Duration::from_millis(200);
/// How often it also reads the registry: its plugin may have been switched off from inside its own command, which `sync`
/// leaves alone
const RECHECK: Duration = Duration::from_secs(2);
/// How long reloading a service waits for the old wrapper to leave launchd ([`super::timer::reload`]). On TERM it notices
/// within [`POLL`], gives its command up to [`GRACE`] before KILL, records the exit and goes: about 3.5 s at worst, so 10 s
/// leaves room for a slow machine. A wrapper still there after that is stuck (launchd KILLs it itself after its
/// ExitTimeOut), and whoever reloads (an event hook, say) shouldn't wait on it longer
const RELOAD: Duration = Duration::from_secs(10);
const _: () = assert!(RELOAD.as_millis() > 2 * (GRACE.as_millis() + POLL.as_millis()));
/// The plugin's log past this size is moved to `<id>.log.1` (one older copy kept) and started afresh
pub const LOG_MAX: u64 = 1 << 20;

/// A service as its wrapper records it
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct State {
    pub plugin: String,
    pub run: String,
    /// The wrapper's pid while it runs; 0 = not running
    pub wrapper: u32,
    /// The command's pid while it runs; 0 = not running now
    pub pid: u32,
    /// When the command last started (0 = never)
    pub started: u64,
    /// When it last exited (0 = never) and its exit code (None = killed by a signal or couldn't start; why says which)
    pub exited: u64,
    pub rc: Option<i32>,
    pub why: String,
    /// The last exit was aca stopping it (restart, the plugin switched off or updated), not the command failing
    pub stopped: bool,
}

impl State {
    fn new(plugin: &str, run: &str) -> State {
        State { plugin: plugin.into(), run: run.into(), ..Default::default() }
    }

    pub fn qualified(&self) -> String {
        format!("{}.{}", self.plugin, self.run)
    }

    /// The recorded command is still that process: alive, and started when it was recorded to (a pid reused after a
    /// reboot doesn't count)
    fn alive(&self) -> bool {
        self.pid != 0 && proc::alive(self.pid) && started_at(self.pid).is_some_and(|t| t.abs_diff(self.started) <= 5)
    }

    /// The last run failed by itself (not stopped by aca): when it ended
    pub(crate) fn failed(&self) -> Option<u64> {
        (self.exited != 0 && !self.stopped && self.rc != Some(0)).then_some(self.exited)
    }
}

fn dir() -> PathBuf {
    paths::state_dir().join("services")
}

fn file(q: &str) -> PathBuf {
    dir().join(format!("{q}.json"))
}

fn load(q: &str) -> Option<State> {
    serde_json::from_str(&std::fs::read_to_string(file(q)).ok()?).ok()
}

fn save(st: &State) {
    let _ = std::fs::create_dir_all(dir());
    let _ = paths::write_atomic(&file(&st.qualified()), &serde_json::to_string_pretty(st).unwrap_or_default());
}

fn forget(q: &str) {
    let _ = std::fs::remove_file(file(q));
}

/// Every recorded service, by `plugin.command`
pub(crate) fn all() -> Vec<State> {
    let mut out: Vec<State> = std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_str::<State>(&std::fs::read_to_string(e.path()).ok()?).ok())
        .filter(|s| !s.plugin.is_empty() && !s.run.is_empty())
        .collect();
    out.sort_by_key(State::qualified);
    out
}

/// The label in launchd: `com.aca.service.<plugin>.<command>` (dots and colons turned into -)
pub fn label(plugin: &str, run: &str) -> String {
    format!("com.aca.service.{}.{}", super::mount::safe(plugin), super::mount::safe(run))
}

/// Whether services can run on this system: launchd keeps them up, so macOS only (tests, which don't touch launchd,
/// anywhere)
pub fn supported() -> bool {
    isolated() || cfg!(target_os = "macos")
}

fn plist_path(label: &str) -> PathBuf {
    if isolated() { dir().join(format!("{label}.plist")) } else { paths::home().join(format!("Library/LaunchAgents/{label}.plist")) }
}

/// Runs `<this aca> plugin service run <plugin.command>` at once and keeps it running, with the enabling shell's PATH and
/// locales
pub fn plist(label: &str, exe: &str, q: &str, path: &str, log: &str) -> String {
    plist_text(label, exe, q, &environment("", path, &locales(), false).unwrap_or_default(), log)
}

fn plist_text(label: &str, exe: &str, q: &str, env: &str, log: &str) -> String {
    let (label, exe, q, log) = (xml(label), xml(exe), xml(q), xml(log));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>plugin</string>
        <string>service</string>
        <string>run</string>
        <string>{q}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>{THROTTLE}</integer>
    <key>EnvironmentVariables</key>
    <dict>{env}
    </dict>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

/// Whether launchd has it loaded (in tests: whether the plist exists)
fn loaded(label: &str) -> bool {
    if isolated() {
        return plist_path(label).exists();
    }
    launchd_has(&format!("{}/{label}", domain()))
}

/// Writes the plist and loads it (unloading the old one first, which stops the running wrapper and its command; the new
/// one starts at once). Keeps the environment recorded when it was first set up, adding locale keys the caller has and it
/// lacks — not from inside a timer's or a service's run, whose environment is launchd's
fn install(plugin: &str, run: &str) -> Res<()> {
    let label = label(plugin, run);
    let path = plist_path(&label);
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let launched = ["ACA_PLUGIN_TIMER", "ACA_PLUGIN_SERVICE"].iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
    let locale = if !old.is_empty() && launched { vec![] } else { locales() };
    let env = environment(&old, &std::env::var("PATH").unwrap_or_default(), &locale, false).unwrap_or_default();
    let log = dir().join("launchd.log");
    let text = plist_text(&label, &crate::agent::self_exe(), &format!("{plugin}.{run}"), &env, &log.to_string_lossy());
    let _ = std::fs::create_dir_all(dir());
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    // Written before the old job is unloaded: launchd goes by the label, and the running wrapper only checks the file is there
    paths::write_atomic(&path, &text).map_err(|e| tr!("无法写入常驻服务的 plist:{e}", "can't write the service's plist: {e}"))?;
    if isolated() {
        return Ok(());
    }
    relaunch(&label, &path, &dir().join(format!("{label}.lock")), RELOAD).map_err(|f| match f {
        Failed::Unload(e) => tr!("无法卸载系统服务:{e}", "the system service didn't unload: {e}"),
        Failed::Load(e) => tr!("系统服务安装失败:{e}", "the system service didn't install: {e}"),
    })
}

/// [`install`], and when it fails, that's recorded as a start that failed (like a command that can't start): `aca plugin
/// service` says why, and the health check names it. launchd has nothing of it now, so nothing else would
fn set_up(plugin: &str, run: &str) -> Res<()> {
    install(plugin, run).inspect_err(|err| {
        let q = format!("{plugin}.{run}");
        let mut st = load(&q).unwrap_or_else(|| State::new(plugin, run));
        (st.exited, st.rc, st.why, st.stopped, st.pid) = (paths::now(), None, err.clone(), false, 0);
        save(&st);
    })
}

/// Removes the plist and unloads it: launchd stops the wrapper, and the wrapper its command (in tests the wrapper sees
/// its plist gone). The file goes first: unloading from inside the service's own run takes that run down with it
fn uninstall(plugin: &str, run: &str) -> Res<()> {
    let label = label(plugin, run);
    let _ = std::fs::remove_file(plist_path(&label));
    if !isolated() && loaded(&label) {
        let service = format!("{}/{label}", domain());
        ctl(&["bootout", &service]).map_err(|e| tr!("无法卸载系统服务:{e}", "the system service didn't uninstall: {e}"))?;
    }
    Ok(())
}

/// The service this process runs (set by the wrapper)
static SELF: OnceLock<String> = OnceLock::new();

/// Inside this service's own wrapper or command (its command called back into aca): leave it alone, restarting it from
/// in there would take the caller down halfway
fn inside(q: &str) -> bool {
    SELF.get().is_some_and(|s| s == q) || std::env::var("ACA_PLUGIN_SERVICE").is_ok_and(|v| v == q)
}

/// After a plugin is registered, updated, enabled or disabled: checks its services against the manifest — ones gone from
/// the manifest are stopped and forgotten; the others run while the plugin is enabled. `fresh` = the plugin was registered
/// again (its code may have changed): running ones start again. Returns what didn't work (a note when linking)
pub fn sync(id: &str, fresh: bool) -> Vec<String> {
    // Not through registry(): it re-registers your own plugin first, which comes back here
    let Some(e) = read_registry().into_iter().find(|e| e.id == id) else {
        drop_plugin(id);
        return vec![];
    };
    let services = read_manifest(Path::new(&e.path)).map(|(m, _)| m.services).unwrap_or_default();
    for st in all().into_iter().filter(|s| s.plugin == id) {
        if !services.iter().any(|s| s.run == st.run) {
            let _ = uninstall(id, &st.run);
            forget(&st.qualified());
        }
    }
    let mut problems = vec![];
    for s in &services {
        let q = format!("{id}.{}", s.run);
        if load(&q).is_none() {
            save(&State::new(id, &s.run));
        }
        if !supported() {
            if fresh && e.enabled {
                problems.push(tr!(
                    "常驻服务 {q} 不会运行:常驻服务只支持 macOS(由 launchd 运行)",
                    "service {q} won't run: services need macOS (launchd keeps them running)"
                ));
            }
            continue;
        }
        if inside(&q) {
            continue;
        }
        let r = match (e.enabled, loaded(&label(id, &s.run))) {
            (false, _) => uninstall(id, &s.run),
            (true, false) => set_up(id, &s.run),
            (true, true) if fresh => again(id, &s.run),
            (true, true) => Ok(()),
        };
        if let Err(err) = r {
            problems.push(tr!("常驻服务设置失败:{q}:{err}", "service not set up: {q}: {err}"));
        }
    }
    problems
}

/// Already set up and the plugin was registered again: launchd loads it afresh (the wrapper starts again on the current
/// aca); in tests the plist is rewritten and the running wrapper starts its command again
fn again(plugin: &str, run: &str) -> Res<()> {
    set_up(plugin, run)?;
    if isolated() {
        let q = format!("{plugin}.{run}");
        if let Some(st) = load(&q).filter(|st| wrapper_alive(&q, st)) {
            unsafe { libc::kill(st.wrapper as i32, libc::SIGHUP) };
        }
    }
    Ok(())
}

/// The plugin is gone (removed, unlinked): stop and forget all its services
pub fn drop_plugin(id: &str) {
    for st in all().into_iter().filter(|s| s.plugin == id) {
        let _ = uninstall(id, &st.run);
        forget(&st.qualified());
    }
}

/// `plugin.command` → registry entry, manifest, and this service's command. Read straight from the registry: the wrapper
/// mustn't re-register anything (that comes back here and restarts it)
fn declared(q: &str) -> Option<(Entry, Manifest, Action)> {
    let (pid, run) = split_qualified(q).ok()?;
    let e = read_registry().into_iter().find(|e| e.id == pid)?;
    let (m, _) = read_manifest(Path::new(&e.path)).ok()?;
    m.services.iter().find(|s| s.run == run)?;
    let a = m.actions.iter().find(|a| a.id == run)?.clone();
    Some((e, m, a))
}

/// When this process started (seconds), from `ps -o etime=`; gone or unreadable = None
fn started_at(pid: u32) -> Option<u64> {
    let o = std::process::Command::new("ps")
        .args(["-o", "etime=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let secs = elapsed(String::from_utf8_lossy(&o.stdout).trim())?;
    Some(paths::now().saturating_sub(secs))
}

/// `ps`'s etime: `[[dd-]hh:]mm:ss`
fn elapsed(s: &str) -> Option<u64> {
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, s),
    };
    let parts: Vec<u64> = rest.split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let (h, m, sec) = match parts.as_slice() {
        [m, s] => (0, *m, *s),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    Some(days * 86400 + h * 3600 + m * 60 + sec)
}

/// Its plugin is on, yet nothing will start it: no wrapper of it runs and launchd doesn't have it (a reload that failed, or
/// one unloaded from outside). launchd is only asked while no wrapper runs: while loaded, one is nearly always running
pub(crate) fn down(st: &State) -> bool {
    supported() && !wrapper_alive(&st.qualified(), st) && !loaded(&label(&st.plugin, &st.run))
}

/// The recorded wrapper is still running for this service: it's that program with those arguments
fn wrapper_alive(q: &str, st: &State) -> bool {
    st.wrapper != 0
        && proc::alive(st.wrapper)
        && proc::image(st.wrapper).is_some_and(|im| im.argv.ends_with(&["plugin", "service", "run", q].map(String::from)))
}

/// TERM to the process group; KILL if its leader is still there after [`GRACE`]. Returns how the leader ended when it's
/// our child
fn stop_child(child: &mut Child) -> Option<ExitStatus> {
    let pid = child.id() as i32;
    unsafe { libc::killpg(pid, libc::SIGTERM) };
    let until = Instant::now() + GRACE;
    while Instant::now() < until {
        if let Ok(Some(st)) = child.try_wait() {
            return Some(st);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    unsafe { libc::killpg(pid, libc::SIGKILL) };
    child.wait().ok()
}

/// A command left by an earlier wrapper that was killed outright (it isn't our child): TERM its process group, KILL
/// after [`GRACE`]
fn stop_orphan(pid: u32) {
    unsafe { libc::killpg(pid as i32, libc::SIGTERM) };
    let until = Instant::now() + GRACE;
    while Instant::now() < until && proc::alive(pid) {
        std::thread::sleep(Duration::from_millis(50));
    }
    if proc::alive(pid) {
        unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
static HUP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(sig: libc::c_int) {
    if sig == libc::SIGHUP { HUP.store(true, Ordering::SeqCst) } else { STOP.store(true, Ordering::SeqCst) }
}

/// TERM / INT (launchd unloading it, logout): stop the command and exit. HUP: start the command again now
fn catch_signals() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// Back to the default: TERM ends this process at once. Before it unloads itself, launchd's TERM must take it down (the
/// handler would only note it while this process waits for `launchctl bootout` to finish, and both would wait for the other)
fn default_signals() {
    unsafe {
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(sig, libc::SIG_DFL);
        }
    }
}

/// The plugin's log, as the wrapper writes it: moved aside to `.1` past [`LOG_MAX`]. Goes by the file at the path, not
/// the one it has open: another service of the same plugin may have moved it aside, or you deleted it
struct Log {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl Log {
    fn write(&mut self, bytes: &[u8]) {
        use std::os::unix::fs::MetadataExt;
        let now = std::fs::metadata(&self.path).ok();
        if now.as_ref().is_some_and(|m| m.len() + bytes.len() as u64 > LOG_MAX) {
            let mut old = self.path.clone().into_os_string();
            old.push(".1");
            let _ = std::fs::rename(&self.path, old);
            self.file = None;
        } else if self.file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.ino()) != now.map(|m| m.ino()) {
            self.file = None;
        }
        if self.file.is_none() {
            let _ = std::fs::create_dir_all(self.path.parent().unwrap_or(Path::new(".")));
            self.file = std::fs::OpenOptions::new().create(true).append(true).open(&self.path).ok();
        }
        if let Some(f) = &mut self.file {
            let _ = f.write_all(bytes);
        }
    }

    fn line(&mut self, text: &str) {
        self.write(format!("{text}\n").as_bytes());
    }
}

/// Copies one of the command's outputs into the log, a line at a time
fn pump(from: impl Read + Send + 'static, log: Arc<Mutex<Log>>) {
    std::thread::spawn(move || {
        let mut r = BufReader::new(from);
        let mut buf = vec![];
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if !buf.ends_with(b"\n") {
                        buf.push(b'\n');
                    }
                    if let Ok(mut l) = log.lock() {
                        l.write(&buf);
                    }
                }
            }
        }
    });
}

/// Starts the command: the plugin's environment (as `aca plugin run` gives it, no session), `ACA_INVOKED_BY=service`,
/// `ACA_PLUGIN_SERVICE=<plugin.command>`, empty stdin, its own process group, output into the log
fn spawn(e: &Entry, m: &Manifest, a: &Action, q: &str, log: &Arc<Mutex<Log>>) -> Res<Child> {
    let ctx = Context { source: "service".into(), ..Default::default() };
    let mut extra: Vec<(&str, &str)> = command_ids(&a.id, "{}").to_vec();
    extra.push(("ACA_PLUGIN_SERVICE", q));
    let mut c = command(e, m, &a.command, &ctx, &extra, &a.cwd);
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = c.spawn().map_err(|err| tr!("无法启动 {}:{err}", "can't start {}: {err}", a.command[0]))?;
    if let Some(out) = child.stdout.take() {
        pump(out, log.clone());
    }
    if let Some(err) = child.stderr.take() {
        pump(err, log.clone());
    }
    Ok(child)
}

fn exit_text(rc: Option<i32>, why: &str) -> String {
    match rc {
        Some(c) => tr!("退出码 {c}", "exit code {c}"),
        None => why.to_string(),
    }
}

/// What woke the wrapper up while it watched
enum Wake {
    /// TERM / INT: stop and exit
    Stop,
    /// HUP: start the command again now
    Again,
    /// Its plist is gone (the plugin was switched off, removed, or dropped this service), or the registry no longer has
    /// its plugin on: stop and unload
    Gone,
}

/// What the wrapper watches. The registry only every [`RECHECK`] (`checked` = when it last did), and not the manifest: one
/// half-written while you edit it mustn't unload the service
struct Watch<'a> {
    q: &'a str,
    plist: &'a Path,
    checked: Instant,
}

impl Watch<'_> {
    fn wake(&mut self) -> Option<Wake> {
        if STOP.load(Ordering::SeqCst) {
            return Some(Wake::Stop);
        }
        if HUP.swap(false, Ordering::SeqCst) {
            return Some(Wake::Again);
        }
        if !self.plist.exists() {
            return Some(Wake::Gone);
        }
        if self.checked.elapsed() >= RECHECK {
            self.checked = Instant::now();
            let pid = self.q.rsplit_once('.').map_or("", |(p, _)| p);
            if !read_registry().iter().any(|e| e.id == pid && e.enabled) {
                return Some(Wake::Gone);
            }
        }
        None
    }
}

/// What launchd runs: `aca plugin service run <plugin.command>`. Starts the command and keeps it running (again
/// [`AGAIN`] after it exits), until it's told to stop (TERM) or finds its plugin or this service gone or off — then it
/// stops the command and unloads itself. Output goes to the plugin's log; each start and exit is recorded for
/// `aca plugin service ls`
pub fn run(q: &str) -> i32 {
    let Ok((pid, name)) = split_qualified(q) else { return 0 };
    let _ = SELF.set(q.to_string());
    let plist = plist_path(&label(pid, name));
    if declared(q).is_none_or(|(e, ..)| !e.enabled) || !plist.exists() {
        give_up(q);
        return 0;
    }
    catch_signals();
    let me = std::process::id();
    let mut st = load(q).unwrap_or_else(|| State::new(pid, name));
    // Only one wrapper per service: a second one (started by hand, say) takes over from the first
    if st.wrapper != me && wrapper_alive(q, &st) {
        unsafe { libc::kill(st.wrapper as i32, libc::SIGTERM) };
        let until = Instant::now() + GRACE + Duration::from_secs(1);
        while Instant::now() < until && proc::alive(st.wrapper) {
            std::thread::sleep(Duration::from_millis(50));
        }
        st = load(q).unwrap_or(st);
    }
    // A command left by a wrapper that was killed outright keeps running on its own: stop it before starting another
    if st.alive() && !wrapper_alive(q, &st) {
        stop_orphan(st.pid);
    }
    st.wrapper = me;
    st.pid = 0;
    save(&st);
    let log = Arc::new(Mutex::new(Log { path: log_file(pid), file: None }));
    let say = |text: String| {
        if let Ok(mut l) = log.lock() {
            l.line(&text);
        }
    };
    let mut watch = Watch { q, plist: &plist, checked: Instant::now() };
    let mut wait = None;
    loop {
        // After an exit: wait before starting again, still listening
        if let Some(until) = wait.take() {
            while Instant::now() < until {
                match watch.wake() {
                    Some(Wake::Stop) => return finish(q, false),
                    Some(Wake::Gone) => return finish(q, true),
                    Some(Wake::Again) => break,
                    None => std::thread::sleep(POLL),
                }
            }
        }
        if STOP.load(Ordering::SeqCst) {
            return finish(q, false);
        }
        // Read afresh each time: an update may have changed the command
        let Some((e, m, a)) = declared(q).filter(|(e, ..)| e.enabled && plist.exists()) else { return finish(q, true) };
        let started = paths::now();
        let mut child = match spawn(&e, &m, &a, q, &log) {
            Ok(c) => c,
            Err(err) => {
                say(format!("--- {started} service {name} {err}"));
                record(q, |s| (s.started, s.exited, s.rc, s.why, s.stopped, s.pid) = (started, started, None, err.clone(), false, 0));
                wait = Some(Instant::now() + AGAIN);
                continue;
            }
        };
        let cpid = child.id();
        say(format!("--- {started} service {name}"));
        record(q, |s| (s.started, s.pid) = (started, cpid));
        let (status, stopped, then) = loop {
            if let Ok(Some(status)) = child.try_wait() {
                // Background processes it left in its group go with it
                unsafe { libc::killpg(cpid as i32, libc::SIGTERM) };
                break (Some(status), false, None);
            }
            match watch.wake() {
                Some(w) => break (stop_child(&mut child), true, Some(w)),
                None => std::thread::sleep(POLL),
            }
        };
        let (rc, why) = match status {
            Some(s) => (s.code(), s.signal().map(|sig| tr!("被信号 {sig} 终止", "killed by signal {sig}")).unwrap_or_default()),
            None => (None, tr!("无法确认是否已退出", "couldn't tell how it ended")),
        };
        let now = paths::now();
        let how = if stopped { tr!("已停止", "stopped") } else { exit_text(rc, &why) };
        say(format!("--- {now} service {name} {how}"));
        record(q, |s| (s.pid, s.exited, s.rc, s.why, s.stopped) = (0, now, rc, why.clone(), stopped));
        match then {
            Some(Wake::Stop) => return finish(q, false),
            Some(Wake::Gone) => return finish(q, true),
            Some(Wake::Again) => {}
            None => wait = Some(Instant::now() + AGAIN),
        }
    }
}

/// Changes this service's record (re-read first: only the wrapper writes runtime fields, but sync may have created it)
fn record(q: &str, f: impl FnOnce(&mut State)) {
    let Ok((pid, name)) = split_qualified(q) else { return };
    let mut st = load(q).unwrap_or_else(|| State::new(pid, name));
    st.wrapper = std::process::id();
    f(&mut st);
    save(&st);
}

/// The wrapper is done: told to stop (`gone` false: just record that it isn't running), or its plugin / service is gone or
/// off (unload itself too)
fn finish(q: &str, gone: bool) -> i32 {
    if gone {
        give_up(q);
    } else if let Some(mut st) = load(q) {
        (st.wrapper, st.pid) = (0, 0);
        save(&st);
    }
    0
}

/// Not wanted (plugin gone or off, no such service in its manifest, no plist): forget it if it's gone, otherwise record it
/// as not running; then unload itself — last, since in launchd that takes this process down
fn give_up(q: &str) {
    let Ok((pid, name)) = split_qualified(q) else { return };
    let exists = read_registry()
        .into_iter()
        .find(|e| e.id == pid)
        .and_then(|e| read_manifest(Path::new(&e.path)).ok())
        .is_some_and(|(m, _)| m.services.iter().any(|s| s.run == name));
    if !exists {
        forget(q);
    } else if let Some(mut st) = load(q).filter(|st| st.wrapper == std::process::id()) {
        (st.wrapper, st.pid) = (0, 0);
        save(&st);
    }
    default_signals();
    let _ = uninstall(pid, name);
}

/// `aca plugin service restart <plugin.command>`: stops the command and starts it again at once (sets it up again first
/// if launchd lost it). Waits a moment for the new one and says its pid
pub fn restart(q: &str) -> Res<String> {
    let (pid, name) = split_qualified(q)?;
    let e = registry().into_iter().find(|e| e.id == pid).ok_or_else(|| tr!("未链接插件 {pid}", "{pid} isn't linked"))?;
    let (m, _) = read_manifest(Path::new(&e.path))?;
    if !m.services.iter().any(|s| s.run == name) {
        return Err(tr!("{pid} 没有常驻服务 {name}(见清单的 [[services]])", "{pid} has no service {name} ([[services]] in its manifest)"));
    }
    if !e.enabled {
        return Err(tr!("{} 已关闭:先运行 aca plugin enable {}", "{} is paused: aca plugin enable {} first", e.id, e.id));
    }
    if !supported() {
        return Err(unsupported());
    }
    let before = load(q).unwrap_or_else(|| State::new(pid, name));
    if !loaded(&label(pid, name)) {
        // Loading it starts it at once
        set_up(pid, name)?;
        return Ok(tr!("已重新安装 {q}", "installed {q} again"));
    }
    if wrapper_alive(q, &before) {
        unsafe { libc::kill(before.wrapper as i32, libc::SIGHUP) };
    } else if !isolated() {
        let service = format!("{}/{}", domain(), label(pid, name));
        ctl(&["kickstart", "-k", &service]).map_err(|e| tr!("无法重启系统服务:{e}", "the system service didn't restart: {e}"))?;
    } else {
        return Err(tr!("{q} 未在运行", "{q} isn't running"));
    }
    let until = Instant::now() + Duration::from_secs(8);
    while Instant::now() < until {
        if let Some(st) = load(q).filter(|st| st.pid != 0 && st.pid != before.pid) {
            return Ok(tr!("已重启 {q}(pid {})", "restarted {q} (pid {})", st.pid));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(tr!("已请求重启 {q},尚未看到它启动(aca plugin log {pid})", "asked {q} to restart; it hasn't started yet (aca plugin log {pid})"))
}

fn unsupported() -> String {
    tr!("此系统不支持常驻服务(仅 macOS)", "services aren't supported on this system (macOS only)")
}

/// A row listed by `aca plugin service ls`
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Row {
    pub id: String,
    /// The plugin is enabled (so the service should be running)
    pub enabled: bool,
    /// This system can run services (macOS)
    pub supported: bool,
    /// Set up in launchd
    pub loaded: bool,
    /// Its command is running now, and its pid (0 = not running)
    pub running: bool,
    pub pid: u32,
    /// When the command last started, when it last exited (0 = never) and how
    pub started: u64,
    pub exited: u64,
    pub rc: Option<i32>,
    pub why: String,
    /// That exit was aca stopping it
    pub stopped: bool,
}

/// The services of this plugin
pub fn rows(e: &Entry, m: &Manifest) -> Vec<Row> {
    m.services
        .iter()
        .map(|s| {
            let q = format!("{}.{}", e.id, s.run);
            let st = load(&q).unwrap_or_default();
            let running = st.alive();
            Row {
                id: q,
                enabled: e.enabled,
                supported: supported(),
                loaded: supported() && loaded(&label(&e.id, &s.run)),
                running,
                pid: if running { st.pid } else { 0 },
                started: st.started,
                exited: st.exited,
                rc: st.rc,
                why: st.why,
                stopped: st.stopped,
            }
        })
        .collect()
}

/// Services of all plugins, in registration order
pub fn list() -> Vec<Row> {
    registry().into_iter().filter_map(|e| Some(rows(&e, &read_manifest(Path::new(&e.path)).ok()?.0))).flatten().collect()
}

impl Row {
    /// Running or not, with its pid (the plugins page writes this after the command id)
    pub fn state(&self) -> String {
        match (self.supported, self.running) {
            (false, _) => unsupported(),
            (true, true) => tr!("运行中 · pid {}", "running · pid {}", self.pid),
            (true, false) => tr!("未运行", "not running").to_string(),
        }
    }

    /// One line: ● running / ○ not, on or off, running with its pid, when it last started, how it last exited
    pub fn text(&self, now: u64) -> String {
        let mark = if self.running { "●" } else { "○" };
        let mut parts = vec![if self.enabled { tr!("已开启", "on") } else { tr!("插件已关闭", "plugin paused") }, self.state()];
        if self.started > 0 {
            parts.push(tr!("{} 前启动", "started {} ago", super::timer::span(now.saturating_sub(self.started))));
        }
        if self.exited > 0 {
            parts.push(match (self.stopped, self.rc) {
                (true, _) => tr!("上次由 aca 停止", "last stopped by aca"),
                (false, Some(c)) => tr!("上次退出码 {c}", "last exit code {c}"),
                (false, None) => tr!("上次退出:{}", "last exit: {}", self.why),
            });
        }
        format!("{mark} {}  {}", self.id, parts.join(" · "))
    }

    /// The record and launchd disagree: one sentence on what to do
    pub fn mismatch(&self) -> Option<String> {
        if !self.supported {
            return None;
        }
        let plugin = self.id.rsplit_once('.').map_or("", |(p, _)| p);
        match (self.enabled, self.loaded) {
            (true, false) => Some(tr!(
                "{} 已开启,但系统服务未安装:运行 aca plugin service restart {} 重新安装",
                "{} is on but the system service isn't installed: aca plugin service restart {} to install it again",
                self.id,
                self.id
            )),
            (false, true) => Some(tr!(
                "{} 的插件已关闭,但系统服务仍在:运行 aca plugin disable {} 卸载",
                "{}'s plugin is paused but the system service is still installed: aca plugin disable {} removes it",
                self.id,
                plugin
            )),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_launchd_job_keeps_this_acas_wrapper_running_with_the_path_it_was_given() {
        assert_eq!(label("aca.discord", "bot"), "com.aca.service.aca-discord.bot");
        let p = plist("com.aca.service.aca-discord.bot", "/u/bin/aca", "aca.discord.bot", "/opt/bin:/usr/bin", "/s/launchd.log");
        assert!(
            p.contains("<string>/u/bin/aca</string>\n        <string>plugin</string>\n        <string>service</string>\n        <string>run</string>\n        <string>aca.discord.bot</string>"),
            "{p}"
        );
        for key in [
            "<key>RunAtLoad</key>\n    <true/>",
            "<key>KeepAlive</key>\n    <true/>",
            "<key>ThrottleInterval</key>\n    <integer>10</integer>",
        ] {
            assert!(p.contains(key), "{key}: {p}");
        }
        assert!(p.contains("<string>/opt/bin:/usr/bin</string>") && !p.contains("StartInterval"));
        assert!(plist("l", "/a&b/aca", "q", "", "").contains("<string>/a&amp;b/aca</string>"));
    }

    #[test]
    fn ps_elapsed_times_read_in_seconds() {
        assert_eq!(elapsed("00:07"), Some(7));
        assert_eq!(elapsed("12:34"), Some(754));
        assert_eq!(elapsed("1:02:03"), Some(3723));
        assert_eq!(elapsed("2-01:02:03"), Some(2 * 86400 + 3723));
        for bad in ["", "x", "1:2:3:4", "-1:00"] {
            assert_eq!(elapsed(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_row_says_whether_its_on_running_when_it_started_and_how_it_last_exited() {
        crate::i18n::with(crate::i18n::Lang::Zh, rows_in_chinese);
    }

    fn rows_in_chinese() {
        let r = Row {
            id: "aca.discord.bot".into(),
            enabled: true,
            supported: true,
            loaded: true,
            running: true,
            pid: 4242,
            started: 1000,
            exited: 990,
            rc: Some(1),
            why: String::new(),
            stopped: false,
        };
        assert_eq!(r.text(1180), "● aca.discord.bot  已开启 · 运行中 · pid 4242 · 3m 前启动 · 上次退出码 1");
        assert_eq!(r.mismatch(), None);
        let down = Row { running: false, pid: 0, exited: 1100, rc: None, why: "被信号 9 终止".into(), loaded: false, ..r.clone() };
        assert_eq!(down.text(1180), "○ aca.discord.bot  已开启 · 未运行 · 3m 前启动 · 上次退出:被信号 9 终止");
        assert!(down.mismatch().unwrap().contains("aca plugin service restart aca.discord.bot"));
        let paused = Row { enabled: false, running: false, pid: 0, stopped: true, ..r.clone() };
        assert_eq!(paused.text(1180), "○ aca.discord.bot  插件已关闭 · 未运行 · 3m 前启动 · 上次由 aca 停止");
        assert!(paused.mismatch().unwrap().contains("aca plugin disable aca.discord"));
        let never = Row { supported: false, running: false, pid: 0, started: 0, exited: 0, loaded: false, ..r };
        assert_eq!(never.text(1180), "○ aca.discord.bot  已开启 · 此系统不支持常驻服务(仅 macOS)");
        assert_eq!(never.mismatch(), None);
    }

    #[test]
    fn a_failure_is_an_exit_aca_didnt_ask_for() {
        let st = State { exited: 50, rc: Some(2), ..Default::default() };
        assert_eq!(st.failed(), Some(50));
        assert_eq!(State { stopped: true, ..st.clone() }.failed(), None);
        assert_eq!(State { rc: Some(0), ..st.clone() }.failed(), None);
        assert_eq!(State { exited: 0, ..st }.failed(), None);
    }
}
