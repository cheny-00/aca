//! Timers: `[[timers]]` in the manifest — runs one of the plugin's commands (`run`) every so often.
//!
//! aca has no resident process, so firing relies on macOS's launchd: one LaunchAgent per timer that's on
//! (`~/Library/LaunchAgents/com.aca.timer.<plugin>.<command>.plist`, `StartInterval` = every), which runs
//! `aca plugin timer tick <plugin.command>` when due. Runs missed while the lid was closed are made up only once on wake.
//!
//! aca records whether it's on (`on` in `~/.local/state/aca/timers/<plugin.command>.json`); launchd only wakes it when due:
//! - Without `manual`: on whenever the plugin is enabled. Linking, installing, updating, enabling / disabling and removing a
//!   plugin run [`sync`] / [`drop_plugin`] to check it against the manifest
//! - With `manual = true`: normally off; the plugin itself runs `aca plugin timer on / off` (on only while there's work:
//!   it fetches every 5 minutes only while some remote task is pending, and switches off once all are settled — on days
//!   with no delegated tasks nothing runs). Doesn't run while the plugin is disabled; re-enabled, it keeps its on / off
//!
//! When it fires ([`tick`]): it runs only if the plugin and this timer in its manifest still exist and are on, otherwise
//! it unloads itself; output goes to the plugin's log, at most [`LIMIT`]; afterwards it records the time, how long it
//! took and the exit code (listed by `aca plugin timer`).
//! When the plugin says on / off during the running fire (say, everything is settled): it's only recorded at first, and
//! launchd is loaded / unloaded after the run ends — unloading makes launchd take down the running fire along with the
//! processes it started.
//!
//! Tests and benchmarks (`ACA_HOME` or `ACA_TMUX_SOCKET` set) don't touch launchd: the plist written in `timers/` counts
//! as loaded, and the test calls `tick` itself.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::tools::{Fed, run_fed};
use super::{
    Context, Entry, Manifest, command, command_ids, first_party, log_file, read_manifest, read_registry, registry, split_qualified,
};
use crate::paths::{self, Res};
use crate::tr;

pub use super::manifest::Timer;

/// How long one run may take: then TERM its process group, KILL if it hasn't exited after 3 seconds (a stuck run blocks
/// every later one: launchd doesn't start two at once)
pub const LIMIT: Duration = Duration::from_secs(600);
/// The shortest interval
pub const MIN_EVERY: u64 = 60;
/// How long reloading a timer waits for the old job to leave launchd ([`reload`]). A fire (`aca plugin timer tick`) has
/// no TERM handler and goes at once; the rest is launchd tearing the job down, well under a second in practice
const RELOAD: Duration = Duration::from_secs(5);
/// How often [`reload`] looks again while the old job is still leaving launchd
const STEP: Duration = Duration::from_millis(100);

/// How `every` is written: 30s / 10m / 2h / 1d; a bare number is seconds
pub fn parse_every(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, unit) = match s.char_indices().last()? {
        (i, 's') => (&s[..i], 1),
        (i, 'm') => (&s[..i], 60),
        (i, 'h') => (&s[..i], 3600),
        (i, 'd') => (&s[..i], 86400),
        _ => (s, 1),
    };
    num.trim().parse::<u64>().ok().filter(|n| *n > 0).and_then(|n| n.checked_mul(unit))
}

/// A duration: 45s / 5m / 2h30m / 1d6h
pub fn span(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => match (secs / 3600, secs % 3600 / 60) {
            (h, 0) => format!("{h}h"),
            (h, m) => format!("{h}h{m}m"),
        },
        _ => match (secs / 86400, secs % 86400 / 3600) {
            (d, 0) => format!("{d}d"),
            (d, h) => format!("{d}d{h}h"),
        },
    }
}

/// A timer as aca records it
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct State {
    pub plugin: String,
    pub run: String,
    /// Wanted on: for manual ones the plugin says; others are on whenever the plugin is
    pub on: bool,
    pub every: u64,
    /// The every launchd was loaded with (0 = not loaded): reload if it differs from every
    pub installed: u64,
    /// When it was switched on
    pub since: u64,
    /// Last run: start time (0 = never run), seconds taken, exit code (None = stopped for running over / couldn't start,
    /// the reason is in why)
    pub last: u64,
    pub secs: u64,
    pub rc: Option<i32>,
    pub why: String,
}

impl State {
    fn new(plugin: &str, t: &Timer) -> State {
        State { plugin: plugin.into(), run: t.run.clone(), every: t.secs(), ..Default::default() }
    }

    pub fn qualified(&self) -> String {
        format!("{}.{}", self.plugin, self.run)
    }
}

fn dir() -> PathBuf {
    paths::state_dir().join("timers")
}

fn file(q: &str) -> PathBuf {
    dir().join(format!("{q}.json"))
}

fn load(q: &str) -> Option<State> {
    serde_json::from_str(&std::fs::read_to_string(file(q)).ok()?).ok()
}

fn save(st: &State) -> Res<()> {
    let _ = std::fs::create_dir_all(dir());
    paths::write_atomic(&file(&st.qualified()), &serde_json::to_string_pretty(st).unwrap_or_default())
        .map_err(|e| tr!("无法记录:{e}", "can't record it: {e}"))
}

fn forget(q: &str) {
    let _ = std::fs::remove_file(file(q));
}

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

/// The label in launchd: `com.aca.timer.<plugin>.<command>` (dots and colons turned into -)
pub fn label(plugin: &str, run: &str) -> String {
    format!("com.aca.timer.{}.{}", super::mount::safe(plugin), super::mount::safe(run))
}

/// Tests and benchmarks don't touch launchd (services follow the same rule)
pub(super) fn isolated() -> bool {
    ["ACA_HOME", "ACA_TMUX_SOCKET"].iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

fn plist_path(label: &str) -> PathBuf {
    if isolated() { dir().join(format!("{label}.plist")) } else { paths::home().join(format!("Library/LaunchAgents/{label}.plist")) }
}

pub(super) fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Keep the environment recorded when the timer was enabled. Add only locale keys the caller actually has.
pub(super) fn environment(old: &str, path: &str, locale: &[(&str, String)], current: bool) -> Option<String> {
    let saved = old
        .split_once("<key>EnvironmentVariables</key>")
        .and_then(|(_, tail)| tail.trim_start().strip_prefix("<dict>"))
        .and_then(|tail| tail.split_once("</dict>"));
    let mut env = saved.map_or_else(
        || format!("\n        <key>PATH</key>\n        <string>{}</string>", xml(path)),
        |(env, _)| env.trim_end().to_owned(),
    );
    let mut added = false;
    for (key, value) in locale {
        let tag = format!("<key>{key}</key>");
        if !env.contains(&tag) {
            env.push_str(&format!("\n        {tag}\n        <string>{}</string>", xml(value)));
            added = true;
        }
    }
    (!current || added).then_some(env)
}

pub(super) fn locales() -> Vec<(&'static str, String)> {
    ["LANG", "LC_ALL", "LC_CTYPE"].into_iter().filter_map(|k| Some((k, std::env::var(k).ok()?))).collect()
}

/// Runs `<this aca> plugin timer tick <plugin.command>` when due with the enabling shell's PATH and locales.
pub fn plist(label: &str, exe: &str, q: &str, every: u64, path: &str, log: &str) -> String {
    plist_text(label, exe, q, every, &environment("", path, &locales(), false).unwrap(), log)
}

fn plist_text(label: &str, exe: &str, q: &str, every: u64, env: &str, log: &str) -> String {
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
        <string>timer</string>
        <string>tick</string>
        <string>{q}</string>
    </array>
    <!-- 周期性一次性任务:不用 KeepAlive,不然每次正常退出 launchd 都立刻重跑 -->
    <key>StartInterval</key>
    <integer>{every}</integer>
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

pub(super) fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

pub(super) fn ctl(args: &[&str]) -> Res<()> {
    let o = Command::new("launchctl").args(args).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if o.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&o.stderr);
        Err(err.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string())
    }
}

/// Whether launchd has it loaded (in tests: whether the plist exists)
fn loaded(label: &str) -> bool {
    if isolated() {
        return plist_path(label).exists();
    }
    launchd_has(&format!("{}/{label}", domain()))
}

/// `launchctl print <domain>/<label>` succeeds: launchd has this job (loaded, or still on its way out)
pub(super) fn launchd_has(service: &str) -> bool {
    Command::new("launchctl")
        .args(["print", service])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Which step of [`reload`] failed, with launchctl's words
#[derive(Debug, PartialEq)]
pub(super) enum Failed {
    /// `bootout` of the loaded job
    Unload(String),
    /// `bootstrap` of the new plist
    Load(String),
}

/// Loads `plist` as `service` (`<domain>/<label>`), unloading the loaded one first when `up`. `bootout` returns as soon as
/// it has asked: the old job may still be exiting (a service's wrapper first stops its command, which can take its GRACE),
/// and a `bootstrap` sent meanwhile only says "5: Input/output error" and loads nothing. So it waits until `print` no
/// longer finds the job, and if `bootstrap` still fails while the job is there, tries again a little later; at most
/// `limit` of waiting in all, then the last error. `ctl` runs launchctl with these arguments and `pause` sleeps: tests hand
/// in fakes, the real ones are [`relaunch`]'s
pub(super) fn reload(
    ctl: &mut dyn FnMut(&[&str]) -> Res<()>,
    pause: &mut dyn FnMut(Duration),
    service: &str,
    plist: &str,
    up: bool,
    limit: Duration,
) -> Result<(), Failed> {
    let domain = service.rsplit_once('/').map_or(service, |(d, _)| d);
    let mut waited = Duration::ZERO;
    let mut wait = |waited: &mut Duration| {
        pause(STEP);
        *waited += STEP;
    };
    if up {
        ctl(&["bootout", service]).map_err(Failed::Unload)?;
        while waited < limit && ctl(&["print", service]).is_ok() {
            wait(&mut waited);
        }
    }
    // For a service that was once on the disabled list, bootstrap only reports "5: Input/output error"
    let _ = ctl(&["enable", service]);
    let mut gone_once = false;
    loop {
        let Err(err) = ctl(&["bootstrap", domain, plist]) else { return Ok(()) };
        if ctl(&["print", service]).is_err() {
            // It may have left between the two calls: once more at once, then it's a real failure
            if gone_once {
                return Err(Failed::Load(err));
            }
            gone_once = true;
            continue;
        }
        if waited >= limit {
            let secs = limit.as_secs_f32();
            return Err(Failed::Load(tr!("{err}(原任务 {secs} 秒后仍未退出)", "{err} (the old job still hadn't exited after {secs} s)")));
        }
        wait(&mut waited);
    }
}

/// [`reload`] with the real launchctl, holding `<lock>` meanwhile: two acas reloading the same job at once (both just
/// rewrote a built-in plugin, say) would otherwise each find the other's new job in the way. `up` is read under the lock
pub(super) fn relaunch(label: &str, plist: &Path, lock: &Path, limit: Duration) -> Result<(), Failed> {
    let _ = std::fs::create_dir_all(lock.parent().unwrap_or(Path::new(".")));
    let held = std::fs::OpenOptions::new().create(true).append(true).open(lock).ok();
    if let Some(f) = &held {
        let _ = f.lock();
    }
    let service = format!("{}/{label}", domain());
    let up = launchd_has(&service);
    reload(&mut |args| ctl(args), &mut std::thread::sleep, &service, &plist.to_string_lossy(), up, limit)
}

/// Makes launchd match the record: load it if `want` (reload if every changed), otherwise unload
fn apply(st: &mut State, want: bool) -> Res<()> {
    reconcile(st, want, false)
}

fn reconcile(st: &mut State, want: bool, upgrade_locale: bool) -> Res<()> {
    let label = label(&st.plugin, &st.run);
    let path = plist_path(&label);
    if !want {
        st.installed = 0;
        // Delete the file before unloading: the running fire was started by it and gets taken down with the unload
        let _ = std::fs::remove_file(&path);
        if !isolated() && loaded(&label) {
            let service = format!("{}/{label}", domain());
            ctl(&["bootout", &service]).map_err(|e| tr!("无法卸载系统定时器:{e}", "the system timer didn't uninstall: {e}"))?;
        }
        return Ok(());
    }
    let up = loaded(&label);
    let current = up && st.installed == st.every;
    if current && !upgrade_locale {
        return Ok(());
    }
    if let Some(env) = read_environment(&path, &locales(), current)? {
        install(st, &label, &path, &env)?;
        st.installed = st.every;
    }
    Ok(())
}

fn read_environment(path: &Path, locale: &[(&str, String)], current: bool) -> Res<Option<String>> {
    let old = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(tr!("无法读取定时器的 plist:{e}", "can't read the timer's plist: {e}")),
    };
    let locale = if !old.is_empty() && std::env::var_os("ACA_PLUGIN_TIMER").is_some() { &[] } else { locale };
    Ok(environment(&old, &std::env::var("PATH").unwrap_or_default(), locale, current))
}

/// Writes the plist and loads it, unloading the loaded one first (see [`reload`])
fn install(st: &State, label: &str, path: &Path, env: &str) -> Res<()> {
    let log = dir().join("launchd.log");
    let text = plist_text(label, &crate::agent::self_exe(), &st.qualified(), st.every, env, &log.to_string_lossy());
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    // Written before the old job is unloaded: launchd goes by the label, the file is only read when loading
    paths::write_atomic(path, &text).map_err(|e| tr!("无法写入定时器的 plist:{e}", "can't write the timer's plist: {e}"))?;
    if isolated() {
        return Ok(());
    }
    relaunch(label, path, &dir().join(format!("{label}.lock")), RELOAD).map_err(|f| match f {
        Failed::Unload(e) => tr!("无法卸载系统定时器:{e}", "the system timer didn't unload: {e}"),
        Failed::Load(e) => tr!("系统定时器安装失败:{e}", "the system timer didn't install: {e}"),
    })
}

/// Opening the UI or explicitly syncing plugins also checks already-installed timers after an upgrade.
pub fn refresh_locales() -> Vec<String> {
    let locale = locales();
    if locale.is_empty() || std::env::var_os("ACA_PLUGIN_TIMER").is_some() {
        return vec![];
    }
    let refresh = |st: &State| -> Res<()> {
        let label = label(&st.plugin, &st.run);
        let path = plist_path(&label);
        // A current plist needs no launchctl process on startup or sync.
        if let Some(env) = read_environment(&path, &locale, true)?
            && loaded(&label)
        {
            install(st, &label, &path, &env)?;
        }
        Ok(())
    };
    all()
        .into_iter()
        .filter(|st| st.on && st.installed != 0 && st.installed == st.every)
        .filter_map(|st| refresh(&st).err().map(|e| format!("{}: {e}", st.qualified())))
        .collect()
}

/// Inside this timer's own running fire (its command called `aca plugin timer on / off` again): launchd waits until this
/// run ends before changing
fn inside(q: &str) -> bool {
    std::env::var("ACA_PLUGIN_TIMER").is_ok_and(|v| v == q)
}

/// `plugin.command` → registry entry, manifest, and this timer in the manifest
fn declared(q: &str) -> Res<(Entry, Manifest, Timer)> {
    let (pid, run) = split_qualified(q)?;
    let mut e = registry().into_iter().find(|e| e.id == pid).ok_or_else(|| tr!("未链接插件 {pid}", "{pid} isn't linked"))?;
    // Built-in: right after an aca upgrade, switch to the freshly written copy first
    if e.source == first_party::SOURCE && first_party::refresh_one(pid) {
        e = registry().into_iter().find(|e| e.id == pid).unwrap_or(e);
    }
    let (m, _) = read_manifest(Path::new(&e.path))?;
    let t = m
        .timers
        .iter()
        .find(|t| t.run == run)
        .cloned()
        .ok_or_else(|| tr!("{pid} 没有定时任务 {run}(见清单的 [[timers]])", "{pid} has no timer {run} ([[timers]] in its manifest)"))?;
    Ok((e, m, t))
}

/// `aca plugin timer on <plugin.command>`
pub fn on(q: &str) -> Res<String> {
    let (e, _, t) = declared(q)?;
    if !e.enabled {
        return Err(tr!("{} 已关闭:先运行 aca plugin enable {}", "{} is paused: aca plugin enable {} first", e.id, e.id));
    }
    let mut st = load(q).unwrap_or_else(|| State::new(&e.id, &t));
    let was = st.on;
    if !st.on {
        st.since = paths::now();
    }
    st.on = true;
    st.every = t.secs();
    let r = if inside(q) { Ok(()) } else { reconcile(&mut st, true, std::env::var_os("ACA_PLUGIN_TIMER").is_none()) };
    save(&st)?;
    r?;
    Ok(if was {
        tr!("{q} 已开启:每 {} 运行一次", "{q} is on: runs every {}", span(st.every))
    } else {
        tr!("已开启 {q}:每 {} 运行一次", "turned on {q}: runs every {}", span(st.every))
    })
}

/// `aca plugin timer off <plugin.command>`. Works even when the plugin or the timer in its manifest is gone (cleaning up
/// what's left)
pub fn off(q: &str) -> Res<String> {
    let found = declared(q);
    if let Ok((e, _, t)) = &found
        && !t.manual
        && e.enabled
    {
        return Err(tr!(
            "{q} 随插件开关(清单中未写 manual):如需关闭,运行 aca plugin disable {}",
            "{q} follows its plugin (no manual in the manifest): to stop it, aca plugin disable {}",
            e.id
        ));
    }
    let (pid, run) = split_qualified(q)?;
    let mut st = load(q).unwrap_or(State { plugin: pid.into(), run: run.into(), ..Default::default() });
    let was = st.on || loaded(&label(pid, run));
    st.on = false;
    let r = if inside(q) { Ok(()) } else { apply(&mut st, false) };
    if found.is_ok() {
        save(&st)?;
    } else {
        forget(q);
    }
    r?;
    Ok(if was { tr!("已关闭 {q}", "turned off {q}") } else { tr!("{q} 已是关闭状态", "{q} was already off") })
}

/// After a plugin is registered, updated, enabled or disabled: checks its timers against the manifest — ones gone from
/// the manifest are unloaded and forgotten; ones whose every changed are reloaded; without manual, on while the plugin is
/// enabled; a disabled plugin's are all unloaded (on / off stays as recorded, for when it's re-enabled). Returns what
/// didn't work (a note when linking)
pub fn sync(id: &str) -> Vec<String> {
    // Not through registry(): it re-registers your own plugin first, which comes back here
    let Some(e) = read_registry().into_iter().find(|e| e.id == id) else {
        drop_plugin(id);
        return vec![];
    };
    let timers = read_manifest(Path::new(&e.path)).map(|(m, _)| m.timers).unwrap_or_default();
    let mut problems = vec![];
    let mut fix = |st: &mut State, want: bool| {
        let q = st.qualified();
        if !inside(&q)
            && let Err(err) = apply(st, want)
        {
            problems.push(format!("{q}:{err}"));
        }
        let _ = save(st);
    };
    for mut st in all().into_iter().filter(|s| s.plugin == id) {
        match timers.iter().find(|t| t.run == st.run) {
            None => {
                let _ = apply(&mut st, false);
                forget(&st.qualified());
            }
            Some(t) => {
                st.every = t.secs();
                if !t.manual && !st.on {
                    st.on = true;
                    st.since = paths::now();
                }
                let want = st.on && e.enabled;
                fix(&mut st, want);
            }
        }
    }
    for t in timers.iter().filter(|t| !t.manual) {
        if load(&format!("{id}.{}", t.run)).is_none() {
            let mut st = State { on: true, since: paths::now(), ..State::new(id, t) };
            fix(&mut st, e.enabled);
        }
    }
    problems
}

/// The plugin is gone (removed, unlinked): unload and forget all its timers
pub fn drop_plugin(id: &str) {
    for mut st in all().into_iter().filter(|s| s.plugin == id) {
        let _ = apply(&mut st, false);
        forget(&st.qualified());
    }
}

/// Runs once: the plugin's environment, `ACA_INVOKED_BY=timer`, `ACA_PLUGIN_TIMER=<plugin.command>`, no session, at most
/// [`LIMIT`]
fn fire(e: &Entry, m: &Manifest, t: &Timer) -> Res<Fed> {
    let a = m.actions.iter().find(|a| a.id == t.run).ok_or_else(|| tr!("{} 没有能力 {}", "{} has no command {}", e.id, t.run))?;
    let q = format!("{}.{}", e.id, t.run);
    let ctx = Context { source: "timer".into(), ..Default::default() };
    let mut extra: Vec<(&str, &str)> = command_ids(&a.id, "{}").to_vec();
    extra.push(("ACA_PLUGIN_TIMER", &q));
    let mut c = command(e, m, &a.command, &ctx, &extra, &a.cwd);
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    run_fed(c, LIMIT, None).map_err(|err| tr!("{} {err}", "{} {err}", a.command[0]))
}

/// After a run: record it (re-read first: the plugin may have switched it on or off while it ran), then make launchd
/// match the record — unloading comes last: it takes this run down with it
fn settle(q: &str, enabled: bool, started: u64, got: &Res<Fed>) {
    let Some(mut st) = load(q) else { return };
    st.last = started;
    st.secs = paths::now().saturating_sub(started);
    (st.rc, st.why) = match got {
        Ok(f) => (f.code, f.late.map(|s| tr!("超过 {s} 秒未完成,已停止", "still running after {s} s; stopped")).unwrap_or_default()),
        Err(e) => (None, e.clone()),
    };
    let want = st.on && enabled;
    if !want {
        // Unloading takes this run down along with aca, so nothing after it gets saved: record it as not loaded first
        st.installed = 0;
    }
    let _ = save(&st);
    if apply(&mut st, want).is_ok() {
        let _ = save(&st);
    }
}

/// What launchd runs when due: `aca plugin timer tick <plugin.command>`. When it shouldn't run (plugin gone or disabled,
/// no such timer in the manifest, switched off) it unloads itself. Output goes to the plugin's log; what happened is
/// recorded in `aca plugin timer`
pub fn tick(q: &str) -> i32 {
    let found = declared(q);
    let st = load(q);
    let run = match (&found, &st) {
        (Ok((e, _, _)), Some(s)) => e.enabled && s.on,
        _ => false,
    };
    if !run {
        let Ok((pid, name)) = split_qualified(q) else { return 0 };
        let mut s = st.unwrap_or(State { plugin: pid.into(), run: name.into(), ..Default::default() });
        // Plugin and timer are both there, just disabled / off: on / off stays as recorded; gone: forget it
        if found.is_ok() {
            s.installed = 0;
            let _ = save(&s);
        } else {
            forget(q);
        }
        let _ = apply(&mut s, false);
        return 0;
    }
    let Ok((e, m, t)) = found else { return 0 };
    let started = paths::now();
    let got = fire(&e, &m, &t);
    {
        use std::io::Write;
        let log = log_file(&e.id);
        let _ = std::fs::create_dir_all(log.parent().unwrap_or(Path::new(".")));
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
            let _ = writeln!(f, "--- {started} timer {}", t.run);
            let text = match &got {
                Ok(fed) if fed.ok => fed.text(),
                Ok(fed) => match fed.code {
                    Some(c) => format!("{}\n{}", fed.text().trim_end(), tr!("(退出码 {c})", "(exit code {c})")),
                    None => fed.text(),
                },
                Err(err) => err.clone(),
            };
            if !text.trim().is_empty() {
                let _ = writeln!(f, "{}", text.trim_end());
            }
        }
    }
    settle(q, e.enabled, started, &got);
    0
}

/// `aca plugin timer run <plugin.command>`: runs it once now, as if it were due (output printed, runs even when off),
/// and returns its exit code
pub fn run_now(q: &str) -> Res<i32> {
    let (e, m, t) = declared(q)?;
    if !e.enabled {
        return Err(tr!("{} 已关闭:先运行 aca plugin enable {}", "{} is paused: aca plugin enable {} first", e.id, e.id));
    }
    let started = paths::now();
    let got = fire(&e, &m, &t);
    settle(q, e.enabled, started, &got);
    let fed = got?;
    let text = fed.text();
    if !text.is_empty() {
        print!("{text}");
        if !text.ends_with('\n') {
            println!();
        }
    }
    Ok(fed.code.unwrap_or(1))
}

/// A row listed by `aca plugin timer`
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Row {
    pub id: String,
    pub every: u64,
    pub manual: bool,
    /// Wanted on (also as recorded while the plugin is disabled)
    pub on: bool,
    /// The plugin is enabled
    pub enabled: bool,
    /// launchd has it loaded
    pub scheduled: bool,
    pub last: u64,
    pub secs: u64,
    pub rc: Option<i32>,
    pub why: String,
}

/// Timers of all plugins, in registration order
pub fn list() -> Vec<Row> {
    let mut out = vec![];
    for e in registry() {
        let Ok((m, _)) = read_manifest(Path::new(&e.path)) else { continue };
        for t in &m.timers {
            let q = format!("{}.{}", e.id, t.run);
            let st = load(&q).unwrap_or_default();
            out.push(Row {
                id: q,
                every: t.secs(),
                manual: t.manual,
                on: st.on || !t.manual,
                enabled: e.enabled,
                scheduled: loaded(&label(&e.id, &t.run)),
                last: st.last,
                secs: st.secs,
                rc: st.rc,
                why: st.why,
            });
        }
    }
    out
}

impl Row {
    /// One line: ● on / ○ off, how often, how the last run went
    pub fn text(&self, now: u64) -> String {
        let mark = if self.on && self.enabled { "●" } else { "○" };
        let mut parts = vec![tr!("每 {}", "every {}", span(self.every))];
        if self.manual {
            parts.push(tr!("由插件自行开关", "switched by its plugin"));
        }
        parts.push(match (self.enabled, self.on) {
            (false, _) => tr!("插件已关闭", "plugin paused"),
            (true, true) => tr!("已开启", "on"),
            (true, false) => tr!("已关闭", "off"),
        });
        if self.last > 0 {
            let ago = span(now.saturating_sub(self.last));
            parts.push(match self.rc {
                Some(0) => tr!("上次 {ago} 前 ✓", "last ran {ago} ago ✓"),
                Some(c) => tr!("上次 {ago} 前 ✕ 退出码 {c}", "last ran {ago} ago ✕ exit code {c}"),
                None => tr!("上次 {ago} 前 ✕ {}", "last ran {ago} ago ✕ {}", self.why),
            });
        }
        format!("{mark} {}  {}", self.id, parts.join(" · "))
    }

    /// The record and launchd disagree: one sentence on what to do
    pub fn mismatch(&self) -> Option<String> {
        let want = self.on && self.enabled;
        match (want, self.scheduled) {
            (true, false) => Some(tr!(
                "{} 已开启,但系统定时器未安装:运行 aca plugin timer on {} 重新安装",
                "{} is on but the system timer isn't installed: aca plugin timer on {} to install it again",
                self.id,
                self.id
            )),
            (false, true) => Some(tr!(
                "{} 已关闭,但系统定时器仍在:到时会自动卸载,如需立即卸载:aca plugin timer off {}",
                "{} is off but the system timer is still installed: it removes itself when it fires; now: aca plugin timer off {}",
                self.id,
                self.id
            )),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reads_seconds_minutes_hours_days_and_spans_write_them_back() {
        assert_eq!(parse_every("90"), Some(90));
        assert_eq!(parse_every("30s"), Some(30));
        assert_eq!(parse_every(" 5m "), Some(300));
        assert_eq!(parse_every("2h"), Some(7200));
        assert_eq!(parse_every("1d"), Some(86400));
        for bad in ["", "0m", "-5m", "5x", "m", "1.5h"] {
            assert_eq!(parse_every(bad), None, "{bad}");
        }
        assert_eq!(span(45), "45s");
        assert_eq!(span(300), "5m");
        assert_eq!(span(9000), "2h30m");
        assert_eq!(span(7200), "2h");
        assert_eq!(span(86400 + 6 * 3600), "1d6h");
    }

    #[test]
    fn the_launchd_job_runs_this_aca_on_the_timer_with_the_path_it_was_given() {
        assert_eq!(label("aca.remote", "collect"), "com.aca.timer.aca-remote.collect");
        assert_eq!(label("me.x", "a:b"), "com.aca.timer.me-x.a-b");
        let p = plist("com.aca.timer.aca-remote.collect", "/u/bin/aca", "aca.remote.collect", 300, "/opt/bin:/usr/bin", "/s/launchd.log");
        assert!(p.contains("<string>/u/bin/aca</string>\n        <string>plugin</string>\n        <string>timer</string>\n        <string>tick</string>\n        <string>aca.remote.collect</string>"), "{p}");
        assert!(p.contains("<key>StartInterval</key>\n    <integer>300</integer>"));
        assert!(p.contains("<string>/opt/bin:/usr/bin</string>") && !p.contains("KeepAlive</key>"));
        assert!(plist("l", "/a&b/aca", "q", 60, "", "").contains("<string>/a&amp;b/aca</string>"));
    }

    #[test]
    fn a_locale_upgrade_adds_only_missing_keys_from_any_shell_locale() {
        let ctype = [("LC_CTYPE", "UTF-8".into())];
        let env = environment("", "/opt/bin", &ctype, false).unwrap();
        let old = plist_text("label", "aca", "p.c", 60, &env, "log");
        assert!(old.contains("<key>LC_CTYPE</key>\n        <string>UTF-8</string>"));
        assert!(!old.contains("<key>LANG</key>") && !old.contains("<key>LC_ALL</key>"));
        let env = environment(&old, "", &[("LC_ALL", "C".into())], true).unwrap();
        assert!(env.contains("<key>LC_ALL</key>\n        <string>C</string>"));
        assert!(!env.contains("<key>LANG</key>"));
        let all = [("LANG", "zh_TW.UTF-8".into()), ("LC_ALL", "C<&>".into()), ("LC_CTYPE", "C".into())];
        let env = environment(&old, "/other", &all, true).unwrap();
        let new = plist_text("label", "aca", "p.c", 60, &env, "log");
        for value in ["/opt/bin", "UTF-8", "zh_TW.UTF-8", "C&lt;&amp;&gt;"] {
            assert!(new.contains(&format!("<string>{value}</string>")), "{new}");
        }
        assert_eq!(environment(&new, "", &all, true), None);
        assert_eq!(environment(&new, "", &[], true), None);
    }

    /// launchd as a reload sees it: after `bootout` the old job is still there for `exiting` more `print`s, and a `bootstrap`
    /// meanwhile says "5: Input/output error" (as the real one did); `stuck` = it never leaves
    struct FakeLaunchd {
        calls: Vec<String>,
        loaded: bool,
        exiting: usize,
        stuck: bool,
        /// `print` already misses it, but this many more `bootstrap`s still fail (it left between the two calls)
        late: usize,
        slept: Duration,
    }

    impl FakeLaunchd {
        fn new(exiting: usize) -> FakeLaunchd {
            FakeLaunchd { calls: vec![], loaded: true, exiting, stuck: false, late: 0, slept: Duration::ZERO }
        }

        fn there(&self) -> bool {
            self.loaded || self.exiting > 0 || self.stuck
        }

        fn ctl(&mut self, args: &[&str]) -> Res<()> {
            self.calls.push(args.join(" "));
            match args[0] {
                "bootout" => {
                    self.loaded = false;
                    Ok(())
                }
                "print" if self.there() => {
                    self.exiting = self.exiting.saturating_sub(1);
                    Ok(())
                }
                "print" => Err("Could not find service".into()),
                "enable" => Ok(()),
                "bootstrap" if self.there() || self.late > 0 => {
                    self.late = self.late.saturating_sub(1);
                    Err("Bootstrap failed: 5: Input/output error".into())
                }
                "bootstrap" => {
                    self.loaded = true;
                    Ok(())
                }
                other => panic!("unexpected launchctl {other}"),
            }
        }

        fn reload(&mut self, up: bool, limit: Duration) -> Result<(), Failed> {
            let cell = std::cell::RefCell::new(self);
            reload(&mut |a| cell.borrow_mut().ctl(a), &mut |d| cell.borrow_mut().slept += d, S, "/p/x.plist", up, limit)
        }
    }

    const S: &str = "gui/501/com.aca.service.x.bot";

    /// bootout returns while the old job is still exiting: the reload waits until launchd no longer has it, then loads
    #[test]
    fn a_reload_waits_for_the_old_job_to_leave_launchd_before_loading_the_new_one() {
        let mut d = FakeLaunchd::new(3);
        assert_eq!(d.reload(true, Duration::from_secs(10)), Ok(()));
        let print = format!("print {S}");
        let want = [
            vec![format!("bootout {S}")],
            vec![print; 4],
            vec![format!("enable {S}"), "bootstrap gui/501 /p/x.plist".into()],
        ]
        .concat();
        assert_eq!(d.calls, want);
        assert!(d.loaded);
        assert_eq!(d.slept, 3 * STEP);
        // Not loaded: nothing to unload or wait for
        let mut d = FakeLaunchd { loaded: false, ..FakeLaunchd::new(0) };
        assert_eq!(d.reload(false, Duration::from_secs(10)), Ok(()));
        assert_eq!(d.calls, [format!("enable {S}"), "bootstrap gui/501 /p/x.plist".into()]);
        // It left between a failed bootstrap and the print after it: tried once more at once
        let mut d = FakeLaunchd { late: 1, ..FakeLaunchd::new(0) };
        assert_eq!(d.reload(true, Duration::from_secs(10)), Ok(()));
        assert_eq!(d.calls.iter().filter(|c| c.starts_with("bootstrap")).count(), 2, "{:?}", d.calls);
        // A bootstrap that fails for another reason, with nothing in the way: said at once, not waited on
        let mut d = FakeLaunchd { late: 5, ..FakeLaunchd::new(0) };
        assert_eq!(d.reload(true, Duration::from_secs(10)), Err(Failed::Load("Bootstrap failed: 5: Input/output error".into())));
        assert_eq!(d.slept, Duration::ZERO);
    }

    /// An old job that never leaves: it gives up after the limit with launchctl's error and why
    #[test]
    fn a_reload_gives_up_once_the_old_job_is_still_there_after_the_limit() {
        crate::i18n::with(crate::i18n::Lang::En, || {
            let mut d = FakeLaunchd { stuck: true, ..FakeLaunchd::new(0) };
            let r = d.reload(true, Duration::from_secs(2));
            assert_eq!(
                r,
                Err(Failed::Load("Bootstrap failed: 5: Input/output error (the old job still hadn't exited after 2 s)".into()))
            );
            assert!(d.slept >= Duration::from_secs(2) && d.slept <= Duration::from_secs(2) + STEP, "{:?}", d.slept);
            assert!(d.calls.last().unwrap().starts_with("print"), "{:?}", d.calls);
            assert!(!d.loaded);
            // bootout itself failing: said as such, nothing loaded
            let mut calls = vec![];
            let r = reload(
                &mut |a| {
                    calls.push(a[0].to_string());
                    Err("Boot-out failed: 150".into())
                },
                &mut |_| {},
                S,
                "/p",
                true,
                Duration::from_secs(2),
            );
            assert_eq!(r, Err(Failed::Unload("Boot-out failed: 150".into())));
            assert_eq!(calls, ["bootout"]);
        });
    }

    #[test]
    fn a_row_says_how_often_whether_its_on_and_how_the_last_run_went() {
        crate::i18n::with(crate::i18n::Lang::Zh, rows_in_chinese);
    }

    fn rows_in_chinese() {
        let r = Row {
            id: "aca.remote.collect".into(),
            every: 300,
            manual: true,
            on: true,
            enabled: true,
            scheduled: true,
            last: 1000,
            secs: 2,
            rc: Some(0),
            why: String::new(),
        };
        assert_eq!(r.text(1180), "● aca.remote.collect  每 5m · 由插件自行开关 · 已开启 · 上次 3m 前 ✓");
        assert_eq!(r.mismatch(), None);
        let bad = Row { rc: Some(2), scheduled: false, ..r.clone() };
        assert!(bad.text(1180).ends_with("上次 3m 前 ✕ 退出码 2"));
        assert!(bad.mismatch().unwrap().contains("系统定时器未安装"));
        let off = Row { on: false, last: 0, ..r.clone() };
        assert_eq!(off.text(1180), "○ aca.remote.collect  每 5m · 由插件自行开关 · 已关闭");
        assert!(off.mismatch().unwrap().contains("仍在"));
        let paused = Row { enabled: false, scheduled: false, manual: false, ..r };
        assert!(paused.text(1180).starts_with("○ aca.remote.collect  每 5m · 插件已关闭"));
        assert_eq!(paused.mismatch(), None);
    }
}
