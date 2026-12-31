//! Running the interface: setting the terminal up and giving it back, the event loop, external programs it hands the screen
//! to, and `aca ui --snapshot`.

use std::io::{self, IsTerminal};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::OnceLock;

use crossterm::queue;
use sha2::{Digest, Sha256};

use super::*;
use crate::host::ReturnOrigin;
use crate::host::control::{ControlEvent, Status, Wake};

/// How long the startup quiet period is. by_hand = opened by your own keypress (in a tmux popup, ^L restart): no Moshi is connecting then,
/// the quiet period would only swallow the ⏎ pressed right after (keys pressed before the popup is drawn are read right after the first
/// frame; any quiet period, however short, swallows them)
pub(super) fn startup_quiet(by_hand: bool) -> Duration {
    if by_hand { Duration::ZERO } else { STARTUP_QUIET }
}

/// Whether to drop this batch of keys (why, see the run loop). quiet = still in the quiet period of startup / just leaving a session. Keys
/// that only move the cursor are never dropped: commands Moshi types and pastes have no arrow keys, while swiping or holding an arrow on a
/// phone sends them one after another — the few landing in the quiet period get dropped, those arriving together extend it, and the whole
/// run is lost
pub(super) fn drops(keys: &[KeyEvent], quiet: bool, typing: bool) -> bool {
    let nav = |k: &KeyEvent| {
        matches!(
            k.code,
            KeyCode::Up
                | KeyCode::Down
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
        )
    };
    !keys.is_empty() && !keys.iter().all(nav) && (quiet || (keys.len() >= 3 && !typing))
}

/// Keys dropped as automatic input are appended to ~/.cache/aca/ignored-input.log (last 200 lines only, mode 600). With ACA_TMUX_SOCKET set
/// it writes ignored-input.<it>.log, so tests don't mix into the real log
fn log_ignored(keys: &[KeyEvent]) {
    let text: String = keys
        .iter()
        .map(|k| match k.code {
            KeyCode::Char(c) if k.modifiers.contains(KeyModifiers::CONTROL) => format!("^{}", c.to_ascii_uppercase()),
            KeyCode::Char(c) => c.to_string(),
            KeyCode::Enter => "⏎".into(),
            KeyCode::Esc => "⎋".into(),
            KeyCode::Tab => "⇥".into(),
            other => format!("<{other:?}>"),
        })
        .collect();
    let Some(home) = std::env::var_os("HOME") else { return };
    let file = match std::env::var("ACA_TMUX_SOCKET") {
        Ok(s) if !s.is_empty() => format!("ignored-input.{s}.log"),
        _ => "ignored-input.log".into(),
    };
    let path = std::path::Path::new(&home).join(".cache/aca").join(file);
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<&str> = old.lines().collect();
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let line = format!("{stamp} {text}");
    lines.push(&line);
    let keep = &lines[lines.len().saturating_sub(200)..];
    let _ = std::fs::write(&path, keep.join("\n") + "\n");
    // Anything pasted into the list by mistake gets logged here too: readable only by you
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
}

/// The terminal supports kitty's extended keyboard protocol (desktop kitty): only with it on can Shift+Enter be told from Enter. Phones go
/// through mosh, which doesn't forward this protocol; there only `E` works
static KBD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn kbd(on: bool) {
    if KBD.load(Ordering::Relaxed) {
        let _ = if on {
            execute!(stdout(), PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))
        } else {
            execute!(stdout(), PopKeyboardEnhancementFlags)
        };
    }
}

/// What the settings page lists under Problems: the theme (config.toml's [theme], files in themes/) and a few other items
fn config_bad() -> Vec<String> {
    [theme::problems(), crate::config::problems()].concat()
}

/// Focus events are needed when managing the input method (desktop) or running resident inside a host tab;
/// turned off before handing over the terminal, since programs inside don't know them
fn focus_events(on: bool) {
    if crate::ime::active() || crate::host::is_resident() {
        let _ = if on { execute!(stdout(), EnableFocusChange) } else { execute!(stdout(), DisableFocusChange) };
    }
}

/// When opened directly in kitty: store the highlighted item in this window's variables (OSC 1337 SetUserVar): `aca_dir` its directory,
/// `aca_sid` which session it is. kitty's floating window (kfloat, run by cmd+enter) opens there and is tied to that session. Empty =
/// delete the variable (on exit)
fn tell_var(name: &str, value: &str) {
    use std::io::Write;
    let v = if value.is_empty() { String::new() } else { format!("={}", crate::clip::base64(value.as_bytes())) };
    let mut out = stdout().lock();
    let _ = write!(out, "\x1b]1337;SetUserVar={name}{v}\x07").and_then(|_| out.flush());
}

/// Whether text can be filled into its input box (E takes the note in, s replies): only the built-in agents (other programs like vim
/// would take pasted text as commands); not while it waits for you to choose (◆) — the text would be taken as a choice
pub(super) fn cant_fill(s: &Session) -> Option<&'static str> {
    match s.state {
        State::Ask => Some(t!("正在等待回应", "it's waiting for your choice")),
        State::Error | State::Exited | State::Stopped | State::Crashed | State::Dead => Some(t!("未运行", "it isn't running")),
        _ if !matches!(s.agent, Agent::Claude | Agent::Codex | Agent::Pi | Agent::Omp | Agent::Opencode | Agent::Agy) => {
            Some(t!("不是内置 agent", "not a built-in agent"))
        }
        _ => None,
    }
}

/// The shell command opening path in $EDITOR at this line. Each editor writes "open at line N" differently: the VS Code family
/// uses -g file:line, helix / zed / sublime use file:line, the rest +line file
fn edit_at(path: &str, line: usize) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let ed = notes::editor();
    match notes::editor_name().as_str() {
        "code" | "code-insiders" | "cursor" | "windsurf" => format!("{ed} -g {}", q(&format!("{path}:{line}"))),
        "hx" | "helix" | "zed" | "subl" => format!("{ed} {}", q(&format!("{path}:{line}"))),
        _ => format!("{ed} +{line} {}", q(path)),
    }
}

/// y / e in the diff view, y in the list: hand over the terminal to run lazygit / an editor / yazi, return what went wrong when back
fn run_external(x: &External) -> Option<String> {
    let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let (name, st) = match x {
        External::Lazygit(dir) => ("lazygit".to_string(), std::process::Command::new("lazygit").arg("-p").arg(dir).status()),
        External::Edit { path, line } => {
            let name = notes::editor_name();
            (name, std::process::Command::new("sh").arg("-c").arg(edit_at(path, *line)).status())
        }
        External::Config { path, template, section } => {
            let p = std::path::Path::new(path);
            let line = match crate::config::prepare_external_config(p, template, *section) {
                Ok(line) => line,
                Err(e) => return Some(e),
            };
            let cmd = match line {
                None => format!("{} {}", notes::editor(), q(path)),
                Some(n) => edit_at(path, n),
            };
            (notes::editor_name(), std::process::Command::new("sh").arg("-c").arg(cmd).status())
        }
        External::View { path, line, temp } => {
            let ed = notes::editor();
            let name = notes::editor_name();
            // Read-only: vim family -M (can't edit or save), no swap file, no prompt if open elsewhere; nano -v; other editors have no
            // read-only mode, open them as usual
            let gui = matches!(name.as_str(), "code" | "code-insiders" | "cursor" | "windsurf" | "zed" | "subl");
            let cmd = match name.as_str() {
                "vi" | "vim" | "nvim" | "view" | "gvim" | "mvim" => format!("{ed} -M -n --cmd 'set shortmess+=A' +{line} {}", q(path)),
                "nano" => format!("{ed} -v +{line} {}", q(path)),
                "code" | "code-insiders" | "cursor" | "windsurf" => format!("{ed} -g {}", q(&format!("{path}:{line}"))),
                "hx" | "helix" | "zed" | "subl" => format!("{ed} {}", q(&format!("{path}:{line}"))),
                _ => format!("{ed} +{line} {}", q(path)),
            };
            let st = std::process::Command::new("sh").arg("-c").arg(cmd).status();
            // Editors that open a window return at once; the file stays (files older than a day are cleared next time)
            if *temp && !gui {
                let _ = std::fs::remove_file(path);
            }
            (name, st)
        }
        External::Yazi(sp) => {
            let dir = aca_records::workdir::find(&sp.w).dir;
            if let Some(e) = yazi_blocked(&dir) {
                return Some(e);
            }
            ("yazi".to_string(), std::process::Command::new("yazi").arg(&dir).status())
        }
        External::Plugin(req) => {
            let (ok, out) = crate::caps::run(req);
            return (!ok).then_some(out);
        }
    };
    match st {
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(not_found(&name)),
        Err(e) => Some(tr!("无法启动 {name}:{e}", "can't start {name}: {e}")),
    }
}

/// How to install a missing program: brew on macOS; elsewhere (Linux mostly has no brew) use your own package manager
fn not_found(name: &str) -> String {
    if cfg!(target_os = "macos") {
        tr!("未找到 {name}(brew install {name})", "{name} not found (brew install {name})")
    } else {
        tr!("未找到 {name}:请用包管理器安装", "{name} not found: install it with your package manager")
    }
}

/// Write the text for e to a temp file: in a directory only you can enter, named like "turn 3-Bash" (shown at the top of the editor); also
/// clear leftovers older than a day
pub(super) fn write_view(name: &str, text: &str, ext: &str) -> std::io::Result<String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = std::env::temp_dir().join("aca-trace-view");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        let old = |e: &std::fs::DirEntry| {
            e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|d| d > Duration::from_secs(86_400)))
        };
        rd.flatten().filter(old).for_each(|e| {
            let _ = std::fs::remove_file(e.path());
        });
    }
    let base: String = name.chars().filter(|c| !c.is_whitespace()).map(|c| if matches!(c, '/' | '·' | ':') { '-' } else { c }).collect();
    let path = dir.join(format!("{}.{ext}", if base.is_empty() { t!("记录", "record") } else { &base }));
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
    std::io::Write::write_all(&mut f, text.as_bytes())?;
    Ok(path.to_string_lossy().into_owned())
}

// Like the watchdog, the wake pipe lives for the lifetime of the UI process.
static WAKE: OnceLock<Wake> = OnceLock::new();

pub(crate) fn wake() {
    if let Some(w) = WAKE.get() {
        w.wake();
    }
}

fn poll_input(tty: RawFd, home: Option<RawFd>, wake: Option<RawFd>, max: Duration) -> io::Result<bool> {
    let mut fds = [tty, home.unwrap_or(-1), wake.unwrap_or(-1)].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    // SAFETY: poll borrows exactly the initialized entries of fds for this call.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, max.as_millis() as _) };
    // macOS returns POLLNVAL for a working /dev/tty when stdin is redirected.
    #[cfg(target_os = "macos")]
    let ready = if ready > 0 && fds[0].revents & libc::POLLNVAL != 0 {
        let highest = tty.max(home.unwrap_or(-1)).max(wake.unwrap_or(-1));
        if highest >= libc::FD_SETSIZE as RawFd {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut timeout = libc::timeval { tv_sec: max.as_secs() as _, tv_usec: max.subsec_micros() as _ };
        // SAFETY: all set indices are nonnegative and below FD_SETSIZE. Both pointers live through select.
        unsafe {
            let mut set = std::mem::zeroed();
            for p in fds.iter().filter(|p| p.fd >= 0) {
                libc::FD_SET(p.fd, &mut set);
            }
            let n = libc::select(highest + 1, &mut set, std::ptr::null_mut(), std::ptr::null_mut(), &mut timeout);
            for p in &mut fds {
                p.revents = if n > 0 && p.fd >= 0 && libc::FD_ISSET(p.fd, &set) { libc::POLLIN } else { 0 };
            }
            n
        }
    } else {
        ready
    };
    if ready < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
        return Ok(false);
    }
    // Never ask crossterm to read an EOF in a loop (see exitlog).
    if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        crate::exitlog::mark_gone();
        return Ok(false);
    }
    Ok(fds[0].revents & libc::POLLIN != 0 && fds[1].revents == 0)
}

// With use-dev-tty, a zero timeout checks the event queue but skips the parser's buffered bytes.
fn input_ready() -> io::Result<bool> {
    if event::poll(Duration::ZERO)? {
        return Ok(true);
    }
    event::poll(Duration::from_micros(100))
}

fn wait_input(tty: RawFd, home: Option<RawFd>, max: Duration, term: bool) -> io::Result<bool> {
    if input_ready()? {
        return Ok(true);
    }
    let wake = WAKE.get().map(AsRawFd::as_raw_fd);
    if wake.is_none() && term {
        let end = Instant::now() + max.min(EVENT_TICK);
        while !crate::term::DIRTY.load(Ordering::Relaxed) && Instant::now() < end {
            if event::poll(Duration::from_millis(8))? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    let max = if wake.is_some() { max } else { max.min(EVENT_TICK) };
    if poll_input(tty, home, wake, max)? {
        return input_ready();
    }
    Ok(false)
}

/// Why yazi can't open: directory gone, not installed
fn yazi_blocked(dir: &str) -> Option<String> {
    if !std::path::Path::new(dir).is_dir() {
        return Some(if dir.is_empty() {
            t!("无法确定会话目录", "no idea which directory it's in").into()
        } else {
            tr!("目录已不存在:{dir}", "the directory is gone: {dir}")
        });
    }
    let found = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("yazi").is_file()));
    (!found).then(|| not_found("yazi"))
}

/// Give the terminal back on error (exitlog's cleanup calls this on the main thread): like a normal exit, turn off keyboard enhancement,
/// focus events and mouse, leave full screen and raw mode. Don't touch the input method: its lock may be held by the code that failed
/// (ime::Guard switches back on exit)
fn release_terminal() -> std::io::Result<()> {
    crate::host::release_home();
    kbd(false);
    // A frame cut short by the error never sent its end of sync (see `frame`): end it, or the terminal keeps the screen frozen
    let _ = execute!(stdout(), EndSynchronizedUpdate, DisableFocusChange, DisableMouseCapture);
    ratatui::try_restore()
}

/// Hand over the terminal (go into a session / fzf / editor). Turn off the extended keyboard protocol first, else programs inside get key
/// codes they don't know
fn suspend(controls: &mut Controls) -> std::io::Result<()> {
    controls.update(|a| a.suspended = true);
    kbd(false);
    focus_events(false);
    crate::ime::english(false);
    execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen)?;
    disable_raw_mode()
}

/// Take the terminal back and draw a frame right away (with the data at hand: what needs rereading goes to the background and is swapped in
/// when read). First send an "end sync": tmux wraps each frame in sync begin / end; if a detach lands mid-frame (the session is flooding
/// output), the unsent second half of the frame and its "end" are thrown away, kitty stays "in sync" and doesn't refresh, aca's drawn frame
/// stays invisible, stuck up to 2 seconds (measured: 7 of 100 detaches in a flooding session). A terminal not stuck in sync does nothing
/// with it. Entering full screen, clearing and drawing this frame are wrapped in one sync too: the terminal swaps it in when done, with no
/// blank screen in between (it used to clear first and then read the list, blank for tens of milliseconds, seen as a flash). Clear with
/// resize, not clear: to put the cursor back, clear first asks the terminal where the cursor is and waits for the answer; on a phone over
/// ssh, one stall (no answer for 2 seconds) is an error and aca exits with it. resize clears too and the next frame redraws the whole
/// screen, but it doesn't ask
fn resume(t: &mut DefaultTerminal, app: &mut App, controls: &mut Controls) -> std::io::Result<()> {
    enable_raw_mode()?;
    execute!(stdout(), EndSynchronizedUpdate, BeginSynchronizedUpdate, EnterAlternateScreen, EnableMouseCapture)?;
    kbd(true);
    focus_events(true);
    t.hide_cursor()?;
    let area = t.size()?.into();
    t.resize(area)?;
    t.draw(|f| draw(f, app))?;
    execute!(stdout(), EndSynchronizedUpdate)?;
    controls.update(|a| a.suspended = false);
    Ok(())
}

/// Draw one frame inside a synchronized update: the terminal shows it only once all of it has arrived. Paging rewrites nearly every
/// cell, about 9 KB on a 200×50 screen (more with links: each link cell is wrapped in OSC 8); without this the terminal can show a
/// frame it has only half read, half old page and half new, seen as a smear while paging. tmux 3.8 holds the pane's redraw the same way
fn frame(t: &mut DefaultTerminal, app: &mut App, activity: &Activity) -> std::io::Result<()> {
    if !activity.is_active() {
        return Ok(());
    }
    queue!(stdout(), BeginSynchronizedUpdate)?;
    t.draw(|f| draw(f, app))?;
    execute!(stdout(), EndSynchronizedUpdate)
}

/// Whether it's Ctrl+\. The terminal sends 0x1C, which crossterm reads as ^4; in terminals with keyboard enhancement it's ^\ itself
/// Whether a key pressed is this one (Shift isn't compared: a terminal reports B as b with or without it)
pub(super) fn key_is(k: KeyEvent, (code, mods): (KeyCode, KeyModifiers)) -> bool {
    let m = KeyModifiers::CONTROL | KeyModifiers::ALT;
    k.code == code && (k.modifiers & m) == (mods & m)
}

/// A tmux key name as the list receives it: `C-b`, `M-x`, `C-M-y`, `F6`, `b`; one it can't tell = None. `prefix b` is two keys:
/// tmux's prefix key (`prefix`, its name in tmux), then b
pub fn list_keys(key: &str, prefix: &str) -> Vec<(KeyCode, KeyModifiers)> {
    fn one(k: &str) -> Option<(KeyCode, KeyModifiers)> {
        if let Some(n) = k.strip_prefix('F').and_then(|n| n.parse::<u8>().ok()).filter(|n| (1..=12).contains(n)) {
            return Some((KeyCode::F(n), KeyModifiers::NONE));
        }
        let (mut rest, mut mods) = (k, KeyModifiers::NONE);
        while rest.chars().count() > 1 {
            let (m, r) = match rest.split_at_checked(2)? {
                ("C-", r) => (KeyModifiers::CONTROL, r),
                ("M-", r) => (KeyModifiers::ALT, r),
                ("S-", r) => (KeyModifiers::SHIFT, r),
                _ => return None,
            };
            (mods, rest) = (mods | m, r);
        }
        let c = rest.chars().next()?;
        Some((KeyCode::Char(if mods.contains(KeyModifiers::CONTROL) { c.to_ascii_lowercase() } else { c }), mods))
    }
    let keys = match crate::host::strip_prefix_key(key) {
        Some(after) => vec![one(prefix.trim()), one(after.trim())],
        None => vec![one(key)],
    };
    keys.into_iter().collect::<Option<Vec<_>>>().unwrap_or_default()
}

pub(super) fn closes_popup(k: KeyEvent) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && matches!(k.code, KeyCode::Char('\\' | '4'))
}

/// Replace this process with itself (same path, i.e. the newly installed one) and keep going: exec, same process, same terminal. Only pass
/// --client (the popup needs it), --insert (still picking a reference) and --restarted (where to open); not the keywords from startup — they'd go straight into that session. The
/// view (groups, scope, layout, highlighted session) is saved anyway, and the new one restores it
fn relaunch(state: &str) -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    let Some(exe) = aca_core::agent::self_path() else {
        return anyhow::anyhow!("{}", t!("找不到 aca 程序,未重启", "can't find the aca program; not restarted"));
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("ui");
    if let Some(c) = crate::data::client() {
        cmd.args(["--client", c]);
    }
    if crate::follow::asked() {
        cmd.arg("--follow");
    }
    if let Some(p) = crate::data::insert_to() {
        cmd.args(["--insert", p]);
    }
    cmd.args(["--restarted", state]);
    anyhow::anyhow!("{}", tr!("重启界面失败:{}", "restarting the interface failed: {}", cmd.exec()))
}

/// When this aca program was installed (the file's mtime): 11:28 for today, 9/29 11:28 for other days
fn installed_at() -> Option<String> {
    let secs = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs() as i64);
    let t = secs(std::fs::metadata(aca_core::agent::self_path()?).ok()?.modified().ok()?)?;
    let now = secs(std::time::SystemTime::now())?;
    Some(local_when(t.max(0) as u64, now.max(0) as u64))
}

/// Applies host-reported side effects (confirmed receipt, legacy read mark, filled note, status flash) to `app`.
fn apply_open_effects(app: &mut App, name: &str, effects: crate::host::OpenEffects) {
    if let Some(id) = effects.confirmed_id {
        app.note_confirmed(&id);
    }
    if effects.mark_seen {
        app.mark_seen(name);
    }
    if let Some(key) = effects.filled_key {
        app.note_filled(&key);
    }
    if let Some(msg) = effects.flash {
        app.flash(&msg);
    }
}

fn spare(reads: &Reads, pins: &Pins, notes: &Notes, id: &str) -> bool {
    (!reads.is_migrated(id) && reads.unread(id)) || pins.rank(id).is_some() || notes.get(id).is_some()
}

/// Read persisted stop times only after a complete main-list observation. The core checks again under lock.
fn stop_times(store: &aca_core::store::Store, snapshot: &crate::data::Snapshot, now: u64) -> Option<StopTimes> {
    if !snapshot.healthy || !aca_core::paths::clock_sane(now, snapshot.sessions.iter().map(|s| s.active_at).max().unwrap_or(0)) {
        return None;
    }
    let mut times = StopTimes::new();
    for s in snapshot.sessions.iter().filter(|s| s.stopped_placeholder()) {
        let id = &s.deck_id;
        let Ok(run) = aca_core::runtime::try_load(id) else { continue };
        let at = if run.stopped_at == 0 { aca_core::session::observe_stopped(store, id, now).unwrap_or(0) } else { run.stopped_at };
        times.insert(id.clone(), (at, run.restored));
    }
    Some(times)
}

/// Stop idle sessions on the timer from config.toml's `[idle] stop_after` (see `session::stop_idle`), sending the stopped ones back to the
/// interface. Re-read settings and legacy unread marks on each tick.
fn idle_watch(tx: mpsc::Sender<IdleTick>) {
    let mut wait = IDLE_FIRST;
    loop {
        thread::sleep(wait);
        wait = IDLE_EVERY;
        let cfg = aca_core::config::load();
        let Ok(store) = aca_core::store::Store::open() else { continue };
        let after = cfg.idle.stop_after().ok().flatten();
        let stopped = if after.is_some() || cfg.router.idle().is_some() {
            let reads = Reads::open(Reads::default_path());
            let pins = Pins::open(Pins::default_path());
            let notes = Notes::open(Notes::default_path());
            aca_core::session::stop_idle(&store, &cfg, after, &|id| spare(&reads, &pins, &notes, id)).unwrap_or_default()
        } else {
            vec![]
        };
        let snapshot = crate::data::collect_first();
        let times = stop_times(&store, &snapshot, aca_core::paths::now());
        if snapshot.healthy
            && let Ok(rows) = aca_core::status::collect(&store, &cfg, false)
        {
            aca_core::boot::note(&rows);
        }
        let history = cfg.idle.history_after().ok().flatten().zip(times);
        if tx.send(IdleTick { stopped, history }).is_err() {
            return;
        }
        wake();
    }
}

/// What `idle_watch` hands back each round.
struct IdleTick {
    stopped: Vec<aca_core::session::Idled>,
    history: Option<(u64, StopTimes)>,
}

/// The bottom bar's line after auto-stopping some idle sessions: which ones (only the first three if many), and the next key: ⏎ starts
/// them again where they're still listed; where they've left the list, the key that shows them (the last 7 days go by how long
/// each was idle)
pub(super) fn idle_note(v: &[aca_core::session::Idled], scope: Scope) -> String {
    let mut names: Vec<String> = v.iter().take(3).map(|s| tr!("「{}」", "“{}”", clip(&s.title, 16).trim_end())).collect();
    if v.len() > 3 {
        names.push(tr!("等 {} 个", "and {} more", v.len() - 3));
    }
    let next = match scope {
        Scope::All => t!("⏎ 启动", "⏎ resumes"),
        Scope::Open => t!("^W 显示已停", "^W show stopped"),
    };
    tr!(
        "{} 自动停止了 {} 个:{} · {next}",
        "{} auto-stopped {}: {} · {next}",
        aca_core::status::IDLE_STOPPED,
        v.len(),
        names.join(t!("", ", "))
    )
}

/// The scratch directory's group, made sure of: by the settings page once the directory is set, and when the interface opens
/// (the setting may have been written into config.toml by hand)
fn scratch_group(dir: &str) -> Result<String, String> {
    aca_core::store::Store::open_scoped().and_then(|s| crate::groups::ensure_scratch(&s, dir))
}

#[derive(Debug, PartialEq, Eq)]
enum RefreshCmd {
    Pause,
    Resume,
    Refresh,
    Stop,
}

fn refresh_loop<T: PartialEq>(req_rx: mpsc::Receiver<RefreshCmd>, mut stamp: impl FnMut() -> T, mut refresh: impl FnMut() -> bool) {
    let (mut seen, mut last) = (stamp(), Instant::now());
    let mut paused = false;
    loop {
        let cmd = if paused {
            let Ok(cmd) = req_rx.recv() else { break };
            cmd
        } else {
            match req_rx.recv_timeout(EVENT_TICK) {
                Ok(cmd) => cmd,
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    if last.elapsed() < REFRESH && (last.elapsed() < EVENT_GAP || stamp() == seen) {
                        continue;
                    }
                    RefreshCmd::Refresh
                }
            }
        };
        // A burst of requests needs one read. While paused, the next Resume covers all of them.
        for cmd in std::iter::once(cmd).chain(req_rx.try_iter()) {
            match cmd {
                RefreshCmd::Pause => paused = true,
                RefreshCmd::Resume => paused = false,
                RefreshCmd::Refresh => {}
                RefreshCmd::Stop => return,
            }
        }
        if !paused {
            (seen, last) = (stamp(), Instant::now());
            if !refresh() {
                break;
            }
        }
    }
}

#[derive(Default)]
struct Activity {
    host_focused: Option<bool>,
    terminal_focused: Option<bool>,
    suspended: bool,
}

impl Activity {
    fn is_active(&self) -> bool {
        !self.suspended && self.host_focused != Some(false) && self.terminal_focused != Some(false)
    }

    fn input(&mut self) {
        if self.host_focused == Some(false) {
            self.host_focused = Some(true);
        }
        if self.terminal_focused == Some(false) {
            self.terminal_focused = Some(true);
        }
    }
}

struct Controls {
    activity: Activity,
    req_tx: mpsc::Sender<RefreshCmd>,
    pending_origin: Option<ReturnOrigin>,
    returns: VecDeque<[u8; 32]>,
}

impl Controls {
    const RECENT: usize = 32;

    fn new(req_tx: mpsc::Sender<RefreshCmd>) -> Self {
        Self { activity: Activity::default(), req_tx, pending_origin: None, returns: VecDeque::new() }
    }

    // A reconnect can replay the last return across exec. Only fixed-size hashes go in argv.
    fn relaunch_state(&self, page: String) -> String {
        if self.returns.is_empty() { page } else { serde_json::to_string(&(&page, &self.returns)).unwrap_or(page) }
    }

    fn restore(&mut self, state: &str) -> String {
        match serde_json::from_str::<(String, VecDeque<[u8; 32]>)>(state) {
            Ok((page, ids)) if ids.len() <= Self::RECENT => {
                self.returns = ids;
                page
            }
            _ => state.into(),
        }
    }

    fn update(&mut self, change: impl FnOnce(&mut Activity)) {
        let was_active = self.activity.is_active();
        change(&mut self.activity);
        if was_active != self.activity.is_active() {
            let _ = self.req_tx.send(if was_active { RefreshCmd::Pause } else { RefreshCmd::Resume });
        }
    }

    fn refresh(&self) {
        let _ = self.req_tx.send(RefreshCmd::Refresh);
    }

    fn origin(&mut self, app: &mut App, origin: ReturnOrigin) {
        self.pending_origin = (app.focus_origin(&origin) != NavigateResult::Applied).then_some(origin);
    }

    fn control(&mut self, app: &mut App, event: ControlEvent) {
        let (reply, result) = match event {
            ControlEvent::Focus { active, origin, return_id, .. } => {
                let was_active = self.activity.is_active();
                self.update(|a| a.host_focused = Some(active));
                let Some(origin) = origin.filter(|_| active) else { return };
                if let Some(id) = return_id {
                    let id = Sha256::digest(id).into();
                    if self.returns.contains(&id) {
                        return;
                    }
                    if self.returns.len() == Self::RECENT {
                        self.returns.pop_front();
                    }
                    self.returns.push_back(id);
                }
                self.origin(app, origin);
                if was_active {
                    self.refresh();
                }
                return;
            }
            ControlEvent::HostDisconnected => return self.update(|a| a.host_focused = None),
            ControlEvent::Refresh => return self.refresh(),
            ControlEvent::OpenHistory { reply } => {
                let status = if app.modal_open() || app.typing() || app.insert_to.is_some() {
                    NavigateResult::Busy
                } else {
                    app.open_history();
                    NavigateResult::Applied
                };
                (reply, status)
            }
            ControlEvent::SelectSession { session, reply } => (reply, app.select_session_by_id(&session)),
            ControlEvent::SelectGroup { group, reply } => (reply, app.select_group_by_name(&group)),
        };
        let status = match result {
            NavigateResult::Applied => {
                self.pending_origin = None;
                Status::Applied
            }
            NavigateResult::Busy => Status::Busy,
            NavigateResult::Missing => Status::Missing,
        };
        let _ = reply.send(status);
    }

    fn input(&mut self, app: &mut App, event: Event) {
        let cursor = |app: &App| (app.space, app.group.clone(), app.rail, app.head.clone(), app.selected.clone());
        let before = self.pending_origin.as_ref().map(|_| cursor(app));
        match event {
            Event::FocusLost => return self.update(|a| a.terminal_focused = Some(false)),
            Event::FocusGained => return self.update(|a| a.terminal_focused = Some(true)),
            Event::Key(k) if k.kind == KeyEventKind::Press => app.on_key(k),
            Event::Mouse(m) => app.on_mouse(m),
            _ => return,
        }
        self.update(Activity::input);
        if before.is_some_and(|old| old != cursor(app)) {
            self.pending_origin = None;
        }
    }
}

fn view_file(key: Option<&str>) -> Option<std::path::PathBuf> {
    match key {
        Some(key) => aca_records::paths::state_file(&format!("view-{key}")),
        None => aca_records::paths::state_file("view"),
    }
}

/// Resolves one `[keys]` entry (`next` / `ref`) against tmux hotkey syntax without invoking tmux.
fn resolve_own_key(set: Option<&str>, default: &str) -> Result<Option<String>, String> {
    let k = set.unwrap_or(default).trim();
    if k.is_empty() {
        return Ok(None);
    }
    aca_core::config::validate_hotkey(k).map(|_| Some(k.to_string()))
}

/// Recomputes `app.sync_failed`, `app.ref_keys` (clearing `app.ref_got`), and rebinds `[keys]`
/// via `bind_fn` whenever `[keys]` changes or `rebind_flag` is set.
///
/// Injects both `bind_fn` (production: `aca_core::plugin::bind_hotkeys`) and `prefix_fn`
/// (production: `crate::host::key_prefix`) so offline tests never touch a real tmux server,
/// including default `prefix b` recomputation.
pub(super) fn sync_config_runtime(
    app: &mut App,
    cfg_text: &str,
    last_keys: &mut (Option<String>, Option<String>),
    rebind_flag: bool,
    mut bind_fn: impl FnMut() -> Vec<(String, String)>,
    mut prefix_fn: impl FnMut() -> String,
) {
    app.sync_failed = aca_core::config::problem_in(cfg_text).into_iter().collect();
    let cfg = aca_core::config::parse(cfg_text);
    let next_key = resolve_own_key(cfg.keys.next.as_deref(), aca_core::config::NEXT_KEY);
    let ref_key = resolve_own_key(cfg.keys.refer.as_deref(), aca_core::config::REF_KEY);
    let same_key = matches!((&next_key, &ref_key), (Ok(Some(n)), Ok(Some(r))) if n == r);
    if same_key {
        app.ref_keys.clear();
        app.ref_got = 0;
    } else if let Ok(Some(k)) = &ref_key {
        let prefix = if crate::host::strip_prefix_key(k).is_some() { prefix_fn() } else { String::new() };
        app.ref_keys = list_keys(k, &prefix);
        app.ref_got = 0;
    } else {
        app.ref_keys.clear();
        app.ref_got = 0;
    }
    let cur_keys = (cfg.keys.next, cfg.keys.refer);
    if rebind_flag || cur_keys != *last_keys {
        *last_keys = cur_keys;
        let notes = bind_fn();
        if let Some((_, msg)) = notes.first() {
            app.flash(msg);
        } else if same_key
            && let Ok(Some(k)) = &ref_key
        {
            app.flash(&tr!(
                "config.toml [keys] ref:{k} 与 next 相同,「插入引用」未绑定",
                "config.toml [keys] ref: {k} is the same as next; “insert a reference” isn't bound"
            ));
        } else if let Err(e) = &next_key {
            app.flash(&tr!("config.toml [keys] next:{e}", "config.toml [keys] next: {e}"));
        } else if let Err(e) = &ref_key {
            app.flash(&tr!("config.toml [keys] ref:{e}", "config.toml [keys] ref: {e}"));
        }
    }
}

fn sync_config_from_disk(app: &mut App, last_keys: &mut (Option<String>, Option<String>), rebind_flag: bool) {
    match aca_core::config::edit::read_strict(&crate::config::path()) {
        Ok(text) => sync_config_runtime(app, &text, last_keys, rebind_flag, aca_core::plugin::bind_hotkeys, crate::host::key_prefix),
        Err(e) => {
            app.sync_failed = vec![e.to_string()];
            app.ref_keys.clear();
            app.ref_got = 0;
        }
    }
}

/// Handles post-`$EDITOR` return for `External::Config`: preserves any config-change signal
/// returned by `refresh_fn` in `app.ime_changed` so the next loop iteration still runs
/// `ime::reconfigure()` and updates focus events after `refresh_fn` advances its mtime stamp.
fn finish_external_config(
    app: &mut App,
    refresh_fn: impl FnOnce() -> bool,
    reload_i18n: impl FnOnce(),
    sync_fn: impl FnOnce(&mut App),
) {
    if refresh_fn() {
        app.ime_changed = true;
    }
    reload_i18n();
    sync_fn(app);
    app.reload_settings();
}

pub fn run(filter: String, restarted: Option<String>, accounts: Option<&str>) -> anyhow::Result<()> {
    let store = aca_core::store::Store::open_scoped().map_err(anyhow::Error::msg)?;
    let owner = store.is_owner();
    if owner {
        let _ = aca_core::trash::migrate_legacy_deleted(&store);
    }
    let host = crate::host::current();
    let tui_home = host.enter_home(accounts.is_some() || !owner);
    let tty = (!io::stdin().is_terminal()).then(|| std::fs::File::open("/dev/tty")).transpose()?;
    let tty_fd = tty.as_ref().map_or(libc::STDIN_FILENO, AsRawFd::as_raw_fd);
    if let Ok(w) = Wake::new() {
        // Window changes and worker completions share one nonblocking self-pipe.
        signal_hook::low_level::pipe::register(libc::SIGWINCH, w.writer()?)?;
        let _ = WAKE.set(w);
    }
    // Before the first read, so its group is in it. Not having one is no reason not to open: the list just has no scratch group
    let scratch = crate::config::scratch_dir();
    if owner && accounts.is_none() && !scratch.is_empty() {
        let _ = scratch_group(&scratch);
    }
    // Draw the first screen once read (~20ms), to avoid flashing an empty list first; read in the background while switching the input
    // method here (~40ms the first time)
    let first = thread::spawn(crate::data::collect_first);
    // Switch the input method first: keys pressed as soon as the popup appears don't get eaten by pinyin.
    // On the main thread, like later switches
    crate::ime::start();
    let _ime = crate::ime::Guard;
    // Opened with keywords: show only the matches, don't restore the group it was last on
    // An account tab or non-owner session has no list selection to restore or save over the owner's workspace.
    let view_key = tui_home.view_key();
    let view_file = if accounts.is_some() || !owner { None } else { view_file(view_key.as_deref()) };
    let restore = filter.is_empty();
    let crate::data::Snapshot { sessions, healthy, history } = first.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
    let mut pins = Pins::open(Pins::default_path());
    let mut notes = Notes::open(Notes::default_path());
    notes.retain_visible(&store).map_err(anyhow::Error::msg)?;
    let mut reads = Reads::open(Reads::default_path());
    let mut spaces = Spaces::open(Spaces::default_path());
    if !owner {
        pins = pins.detached();
        notes = notes.detached();
        reads = reads.detached();
        spaces = spaces.detached();
    }
    let mut app = App::new(filter, sessions)
        .with_pins(pins)
        .with_notes(notes)
        .with_book(crate::book::Book::open_scoped().map_err(anyhow::Error::msg)?)
        .with_marks(reads, spaces)
        .with_group_hints(crate::data::group_hints)
        .with_parent_facts(crate::data::parent_facts)
        .with_adopt(adopt_plan)
        .with_new_group_dir(crate::config::new_group_dir)
        .with_scratch(crate::config::scratch_dir, scratch_group)
        .with_tools(|| Ok(crate::tools::load()))
        .with_accounts(|o| Box::new(crate::acctpage::Page::real(o)))
        .with_login_links(aca_core::paths::state_dir())
        .with_settings(crate::config::ime_auto, config_bad, crate::config::set, crate::accounts::all)
        .with_config_unset(crate::config::unset)
        .with_config_unset_many(crate::config::unset_many)
        .with_mcp(crate::mcp::load)
        .with_groups(crate::groups::load)
        .with_rehome(crate::rehome::quotas, crate::accounts::login, true);
    // The remote tasks server is set in the settings page; P is the plugins page (mounts and remote tasks are plugins now, in the list's ?)
    app = app.with_plugins(|| Box::new(crate::plugins::Page::new(crate::plugins::load))).with_plugin_menu(aca_core::plugin::menu);
    // Whether Claude starts with aca's mod (quota doesn't rely on the status bar)
    app = app.with_setting(Box::new(crate::modrow::ModRow::real()));
    app = app.with_setting(Box::new(crate::trust::TrustRow::real()));
    app = app.with_setting(Box::new(crate::channels::Channels::real()));
    if owner && accounts.is_none() {
        // Upgraded without running install.sh (brew and the like): let adapters refresh their host config for this version
        thread::spawn(crate::host::refresh_configs);
        thread::spawn(aca_core::plugin::timer::refresh_locales);
    }
    if app.reads.live() {
        app.open_visits();
    }
    app.tree.auto = true;
    app.rebuild();
    if let Some(p) = &view_file {
        let legacy = (view_key.is_some() && !p.exists()).then(|| p.with_file_name("view"));
        let view = View::load(legacy.as_ref().unwrap_or(p));
        app = app.restore(if restore { view } else { View { session_order: view.session_order, ..Default::default() } });
    }
    if let Some((session, pane)) = crate::data::client_at() {
        app.highlight_here(&session, &pane);
        if crate::follow::asked() {
            // Closed while on another session, so `switch_to` didn't run: set up the Ctrl+Q binding here once
            aca_core::backend::get().ensure_keys(&aca_core::plugin::hotkey_binds);
            app.follow_from(&session, &pane);
        }
    }
    app.insert_to = crate::data::insert_to().map(String::from);
    // On this machine's terminal the preview keeps up with the highlight; a phone over mosh keeps SETTLE's hold. Read once: a popup
    // belongs to one client
    app.preview_follows = crate::data::local_term();
    // The reference key works in the list too (no multiplexer in between: its prefix key arrives here as is)
    if let Ok(Some(k)) = aca_core::config::load().keys.ref_key() {
        let prefix = crate::host::key_prefix();
        app.ref_keys = list_keys(&k, &prefix);
    }
    app.healthy = healthy;
    app.observe_history(history);
    // config.toml is broken: treat accounts and tools as unset; the settings page's Problems says where
    app.sync_failed = aca_core::config::problem().into_iter().collect();
    let startup_keys = aca_core::config::load().keys;
    if let (Ok(Some(n)), Ok(Some(r))) = (
        resolve_own_key(startup_keys.next.as_deref(), aca_core::config::NEXT_KEY),
        resolve_own_key(startup_keys.refer.as_deref(), aca_core::config::REF_KEY),
    ) && n == r
    {
        app.ref_keys.clear();
        app.ref_got = 0;
    }
    let mut last_keys = (startup_keys.next, startup_keys.refer);
    let (req_tx, req_rx) = mpsc::channel();
    let mut controls = Controls::new(req_tx);
    if let Some(state) = &restarted {
        app.resume(&controls.restore(state), installed_at());
    }
    if let Some(id) = accounts {
        let opening = App::account_for(app.all.iter().find(|s| !id.is_empty() && s.deck_id == id));
        app.open(Box::new(crate::acctpage::Page::real(opening)));
    } else if let Some(m) = crate::exitlog::take_notice() {
        app.flash_for(&m, NOTICE);
    }
    // Consume the legacy cold-start handoff once. Live returns arrive over the control socket.
    if let Some(origin) = host.take_return_origin() {
        controls.origin(&mut app, origin);
    }
    let mut saved = app.view_state();
    let mut lang = i18n::lang();

    // The background rereads every 2 seconds; paused while attached. Track the active preview `(backend, pane)` so lazy-capture
    // backends refresh the visible preview pane without spawning a capture subprocess for every background tab.
    let (tx, rx) = mpsc::channel::<crate::data::Snapshot>();
    // Whether plugins have errors: reread along with the list (the ⚠ cell in the top bar)
    let (alert_tx, alert_rx) = mpsc::channel::<Vec<aca_core::plugin::health::Problem>>();
    let preview_target: Arc<std::sync::Mutex<Option<(aca_core::backend::Kind, String)>>> =
        Arc::new(std::sync::Mutex::new(app.preview_target()));
    {
        let preview_target = preview_target.clone();
        thread::spawn(move || {
            let stamp = || std::fs::metadata(aca_core::paths::events_log()).and_then(|m| m.modified()).ok();
            refresh_loop(req_rx, stamp, || {
                let target = preview_target.lock().ok().and_then(|g| g.clone());
                if tx.send(crate::data::collect_with_preview(target.as_ref())).is_err() {
                    return false;
                }
                wake();
                let sent = alert_tx.send(if owner { aca_core::gateway::all_health_problems() } else { vec![] }).is_ok();
                wake();
                sent
            });
        });
    }

    // Stop idle sessions when their time is up: its own thread, not paused with the refresh —
    // it keeps watch whichever session you're attached to
    let (idle_tx, idle_rx) = mpsc::channel::<IdleTick>();
    if owner && accounts.is_none() {
        thread::spawn(move || idle_watch(idle_tx));
    }

    // Restart / rename / move group / delete run in the background and come back when done along with the reread sessions (rereading takes
    // tens of milliseconds too, kept off the interface)
    let (job_tx, job_rx) = mpsc::channel::<(Job, Outcome, crate::data::Snapshot)>();
    // Background refreshes held back while sliding
    let mut pending: Option<crate::data::Snapshot> = None;
    let mut plugins_stamp = None;
    // Diff view: git diff finished in the background
    let (diff_tx, diff_rx) = mpsc::channel::<(String, Mode, diff::Diff)>();
    let (plug_tx, plug_rx) = mpsc::channel::<(crate::caps::Req, bool, String)>();
    let mut diff_busy = false;
    let (glance_tx, glance_rx) = mpsc::channel::<(u64, String, Glance)>();
    let mut glance_busy = false;
    // On-demand single-pane screen capture for lazy-capture backends when selection moves onto an uncaptured pane.
    let (preview_cap_tx, preview_cap_rx) = mpsc::channel::<(String, String, Vec<String>)>();
    let mut preview_cap_busy = false;
    // Session record: the first full read (the largest over a hundred MB, a fraction of a second) is in the background; later additions are
    // read in place on refresh
    let (history_tx, history_rx) = mpsc::channel();
    let history_gen = Arc::new(std::sync::atomic::AtomicU64::new(app.history.generation));
    let (trace_tx, trace_rx) = mpsc::channel::<(String, Result<crate::trace::Trace, String>)>();
    // Billing panel: the child process aca ui --cost-json does the reading (it needs a hundred-odd MB of memory while reading, returned
    // when the child exits); this thread waits for its result
    let (bill_tx, bill_rx) = mpsc::channel::<Result<aca_records::usage::Report, String>>();
    let (bill_req_tx, bill_req_rx) = mpsc::channel::<Vec<String>>();
    thread::spawn(move || {
        while let Ok(only) = bill_req_rx.recv() {
            if bill_tx.send(read_bill(&only)).is_err() {
                break;
            }
            wake();
        }
    });

    let by_hand = accounts.is_some() || crate::data::in_popup() || restarted.is_some() || host.opened_by_key();
    let mut quiet_until = Instant::now() + startup_quiet(by_hand);
    // ratatui::init installs its own panic cleanup; take out the original one (std's default) first, and after init swap in exitlog's
    let std_hook = std::panic::take_hook();
    let mut terminal = ratatui::init();
    crate::exitlog::install(std_hook, release_terminal);
    execute!(stdout(), EnableMouseCapture)?;
    focus_events(true);
    // Ask only in terminals known to support it: asking waits for the terminal's answer, and with a phone behind mosh that never answers,
    // every open would wait 2 seconds for nothing
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let likely = !env("KITTY_WINDOW_ID").is_empty()
        || ["ghostty", "WezTerm"].contains(&env("TERM_PROGRAM").as_str())
        || ["kitty", "ghostty", "foot"].iter().any(|t| env("TERM").contains(t));
    let ok = likely && matches!(ratatui::crossterm::terminal::supports_keyboard_enhancement(), Ok(true));
    KBD.store(ok, Ordering::Relaxed);
    kbd(true);
    // Tell kitty the highlighted item's directory and session (see `tell_var`); inside tmux it wouldn't reach kitty. told = what was told
    // last, rewrite only when it changes
    let tell = !env("KITTY_WINDOW_ID").is_empty() && aca_core::backend::get().here() == aca_core::backend::Here::Outside;
    let mut told = (String::new(), String::new());
    let res = (|| -> anyhow::Result<()> {
        loop {
            // Drain before inspecting flags and queues, so a concurrent completion wakes the next wait.
            if let Some(w) = WAKE.get() {
                w.drain();
            }
            crate::term::DIRTY.store(false, Ordering::Relaxed);
            // Terminal gone (window closed, ssh dropped): don't wait for a read / write error, clean up and exit (see exitlog.rs)
            if crate::exitlog::gone() {
                return Ok(());
            }
            // A background thread failed: the interface is still up, say so in the bottom bar
            if let Some(m) = crate::exitlog::take_live() {
                app.flash_for(&m, NOTICE);
            }
            let mut refreshed = false;
            // Just moved: hold it and swap in once you stop: a full redraw in the middle of a slide is a stutter on a phone
            while let Ok(mut v) = rx.try_recv() {
                // Invalidate private cards even while scrolling delays a list redraw.
                app.observe_history(v.history.take());
                pending = Some(v);
            }
            // Keep jump letters and the two ends of an in-progress range on the same rows while activity changes.
            if let Some(v) = pending.take_if(|_| !app.just_moved() && app.jump.is_none() && app.anchor.is_none()) {
                app.healthy = v.healthy;
                app.set_sessions(v.sessions);
                if let Some(origin) = controls.pending_origin.take()
                    && app.focus_origin(&origin) == NavigateResult::Busy
                {
                    controls.pending_origin = Some(origin);
                }
                refreshed = true;
            }
            for event in tui_home.drain_events() {
                controls.control(&mut app, event);
            }
            let activity = &controls.activity;
            while let Ok(a) = alert_rx.try_recv() {
                app.plugin_alerts = a;
            }
            while let Ok((job, out, fresh)) = job_rx.try_recv() {
                app.healthy = fresh.healthy;
                app.observe_history(fresh.history);
                app.job_done(&job, out, fresh.sessions);
                refreshed = true;
            }
            while let Ok(t) = idle_rx.try_recv() {
                if !t.stopped.is_empty() {
                    app.flash_for(&idle_note(&t.stopped, app.scope), NOTICE);
                    controls.refresh();
                }
                if let Some((after, times)) = t.history {
                    app.sweep(after, aca_core::paths::now(), &times);
                }
            }
            // Full-screen reader: just opened / session changed / every timed refresh, refetch the history
            // (even 3000 lines take only a few ms)
            if let Some(target) = app.reader_target().filter(|_| std::mem::take(&mut app.reader_load) || refreshed) {
                app.set_reader_lines(crate::data::capture_history_on(app.reader_backend(), &target));
            }
            // Plugin capabilities / views / panes: one thread each, sent back when done
            for req in std::mem::take(&mut app.plugin_q) {
                let tx = plug_tx.clone();
                thread::spawn(move || {
                    let (ok, out) = crate::caps::run(&req);
                    let _ = tx.send((req, ok, out));
                    wake();
                });
            }
            while let Ok((req, ok, out)) = plug_rx.try_recv() {
                app.plugin_done(req, ok, out);
            }
            // Diff view: git runs in the background (a big repo takes a while), only one at a time
            while let Ok((name, mode, d)) = diff_rx.try_recv() {
                diff_busy = false;
                app.set_diff(&name, mode, d);
            }
            if !diff_busy && let Some((name, w, mode)) = app.diff_request(refreshed) {
                diff_busy = true;
                let tx = diff_tx.clone();
                thread::spawn(move || {
                    let _ = tx.send((name, mode, diff::load(&w, mode)));
                    wake();
                });
            }
            history_gen.store(app.history.generation, Ordering::Relaxed);
            while let Ok((req, data)) = history_rx.try_recv() {
                app.history_done(req, data);
            }
            if let Some(req) = app.history.pending.take() {
                history_gen.store(req.generation, Ordering::Relaxed);
                let tx = history_tx.clone();
                let active_gen = Arc::clone(&history_gen);
                thread::spawn(move || {
                    let out = req.run_stream(&active_gen, &|data| {
                        let _ = tx.send((req.clone(), Ok(data)));
                        wake();
                    });
                    if let Err(e) = out {
                        let _ = tx.send((req, Err(e)));
                        wake();
                    }
                });
            }
            while let Ok((name, r)) = trace_rx.try_recv() {
                if app.trace.as_ref().is_some_and(|v| v.history.is_none()) {
                    app.set_trace(&name, r);
                }
            }
            if let Some(s) = app.trace_request() {
                let tx = trace_tx.clone();
                thread::spawn(move || {
                    let r = crate::trace::load(&s);
                    let _ = tx.send((s.name.clone(), r));
                    wake();
                });
            }
            if refreshed {
                app.trace_tail();
            }
            // Diff stats at the top of the preview: for the highlighted one, also read in the background
            while let Ok((generation, name, g)) = glance_rx.try_recv() {
                glance_busy = false;
                if generation == app.glance_generation {
                    app.set_glance(name, g);
                }
            }
            if activity.is_active()
                && !glance_busy
                && let Some((name, w, turn)) = app.glance_request(refreshed)
            {
                glance_busy = true;
                let tx = glance_tx.clone();
                let generation = app.glance_generation;
                let session = app.glance_session(&name);
                thread::spawn(move || {
                    let g = read_glance(&name, &w, turn.as_deref(), session.as_ref());
                    let _ = tx.send((generation, name, g));
                    wake();
                });
            }
            while let Ok((name, pane, lines)) = preview_cap_rx.try_recv() {
                preview_cap_busy = false;
                app.set_preview_screen(&name, &pane, lines);
            }
            if let Ok(mut slot) = preview_target.lock() {
                *slot = app.preview_target();
            }
            if activity.is_active()
                && !preview_cap_busy
                && let Some((name, kind, pane)) = app.preview_capture_request()
            {
                preview_cap_busy = true;
                let tx = preview_cap_tx.clone();
                thread::spawn(move || {
                    let lines = crate::data::capture_screen_on(kind, &pane);
                    let _ = tx.send((name, pane, lines));
                    wake();
                });
            }
            while let Ok(r) = bill_rx.try_recv() {
                app.set_bill(r);
            }
            if activity.is_active()
                && let Some(only) = app.bill_request()
            {
                let _ = bill_req_tx.send(only);
            }
            crate::ime::english(activity.is_active() && !app.typing());
            // Colors changed in config.toml get swapped in; so does the input method switch
            // (changes in the settings page take effect at once)
            let cfg_changed = activity.is_active() && theme::refresh();
            if cfg_changed || std::mem::take(&mut app.ime_changed) {
                let was = crate::ime::active();
                crate::ime::reconfigure();
                let resident = crate::host::is_resident();
                match (was || resident, crate::ime::active() || resident) {
                    (false, true) => execute!(stdout(), EnableFocusChange)?,
                    (true, false) => execute!(stdout(), DisableFocusChange)?,
                    _ => {}
                }
            }
            let in_page_dirty = std::mem::take(&mut app.config_dirty);
            let keys_dirty = std::mem::take(&mut app.keys_dirty);
            if cfg_changed || in_page_dirty || keys_dirty {
                sync_config_from_disk(&mut app, &mut last_keys, keys_dirty);
            }
            if cfg_changed {
                i18n::reload();
                app.reload_settings();
            }
            if refreshed && app.settings.is_some() {
                let stamp = std::fs::metadata(aca_core::plugin::decl::decl_file()).and_then(|m| m.modified()).ok();
                if stamp != plugins_stamp {
                    plugins_stamp = stamp;
                    app.reload_settings();
                }
            }
            if i18n::lang() != lang {
                lang = i18n::lang();
                app.lang_changed();
            }
            frame(&mut terminal, &mut app, activity)?;
            if activity.is_active() && tell {
                let here = (app.here_dir(), app.here_sid());
                if here.0 != told.0 {
                    tell_var("aca_dir", &here.0);
                }
                if here.1 != told.1 {
                    tell_var("aca_sid", &here.1);
                }
                told = here;
            }
            // Background work wakes the pipe on completion, even during the long idle wait.
            let wait = if activity.is_active() {
                app.settle_left().map_or(EVENT_TICK, |d| d.min(EVENT_TICK) + Duration::from_millis(5))
            } else {
                Duration::from_secs(2)
            };
            if wait_input(tty_fd, tui_home.wake_fd(), wait, app.term_on.is_some())? {
                // Read all the events that have arrived at once. 3 or more keys arriving together = not typed by hand: after connecting,
                // Moshi types commands into the shell for you (like cd to the latest directory), but aca is what's taking input then — the
                // "/" in it enters filter mode, the path becomes the filter, Enter confirms it, and the list is filtered to empty, looking
                // like a stuck fzf. Pastes likewise. Drop the whole batch.
                let mut batch = vec![event::read()?];
                while batch.len() < 4096 && input_ready()? {
                    batch.push(event::read()?);
                }
                // The sequence kitty sends back when a desktop notification is clicked isn't keys: pick it out first (else the whole
                // sequence would be dropped as typed-for-you, and muted for a while)
                for osc in crate::clicked::take(&mut batch) {
                    if let Some(id) = crate::clicked::session(&osc) {
                        app.open_clicked(id);
                    }
                }
                let keys: Vec<KeyEvent> = batch
                    .iter()
                    .filter_map(|e| match e {
                        Event::Key(k) if k.kind == KeyEventKind::Press => Some(*k),
                        _ => None,
                    })
                    .collect();
                let now = Instant::now();
                let drop = drops(&keys, now < quiet_until, app.typing());
                if drop {
                    // Log only, no hint in the bottom bar
                    log_ignored(&keys);
                    // Only one key dropped = pressed by a person during the quiet period, don't extend:
                    // extending would swallow every key of a fast typist
                    if keys.len() > 1 {
                        quiet_until = quiet_until.max(now + BURST_QUIET);
                    }
                }
                // Kept while typing: three or more keys together are a paste
                app.burst = keys.len() >= 3;
                for e in batch {
                    if !drop || !matches!(e, Event::Key(_)) {
                        controls.input(&mut app, e);
                    }
                    // Ignore any remaining keystrokes after the last popup closes.
                    if accounts.is_some() && app.overlays.is_empty() {
                        return Ok(());
                    }
                }
                app.burst = false;
            }
            if std::mem::take(&mut app.refresh) {
                controls.refresh();
            }
            if let Some(job) = app.take_job() {
                let tx = job_tx.clone();
                let target = preview_target.lock().ok().and_then(|g| g.clone());
                thread::spawn(move || {
                    let out = ops::run(&job);
                    let _ = tx.send((job, out, crate::data::collect_with_preview(target.as_ref())));
                    wake();
                });
            }
            // Picked: into the pane. Opened by `aca ui --ref`: close (the popup goes with it); started in the list: back to the row it
            // went into, its preview shows it
            if let (Some((text, of)), Some(pane)) = (app.put.take(), app.insert_to.clone()) {
                let paste_kind = crate::host::adapter_for_pane(&pane).kind();
                match crate::data::paste_into_on(paste_kind, &pane, &text) {
                    Ok(()) if app.insert_back.is_none() => return Ok(()),
                    Ok(()) => {
                        app.end_insert();
                        app.flash(&tr!("已插入「{of}」的引用", "inserted the reference to “{of}”"));
                    }
                    Err(e) => app.flash(&tr!("无法插入:{e}", "couldn't insert: {e}")),
                }
            }
            if let Some(c) = app.clip.take() {
                let (_, what, text) = match c {
                    Clip::Last { id, title, screen, agent, asking, backend, pane, stale, .. } => {
                        let got = (!id.is_empty()).then(|| create::last_response(&id)).flatten();
                        let what =
                            if got.is_some() { t!("最后一条回复", "the last reply") } else { t!("屏幕上的内容", "the screen") };
                        let fallback = if got.is_none() && stale && !pane.is_empty() {
                            let kind = backend.unwrap_or_else(aca_core::backend::current_kind);
                            let lines = crate::data::capture_screen_on(kind, &pane);
                            clean_screen(&lines, agent, asking).iter().map(ansi::plain).collect::<Vec<_>>().join("\n")
                        } else {
                            screen
                        };
                        (title, what, got.unwrap_or(fallback))
                    }
                    Clip::Info { title, text } => (title, t!("会话信息", "session info"), text),
                    Clip::Ref { title, text } => (title, t!("引用", "the reference"), text),
                    Clip::Text(text) => (String::new(), "", text),
                };
                let m = if text.trim().is_empty() {
                    t!("没有可复制的内容", "nothing to copy").to_string()
                } else {
                    match crate::clip::copy(&text) {
                        Ok(_) if what.is_empty() => tr!("已复制 {text}", "copied {text}"),
                        Ok(_) => tr!("已复制{what}({} 行)", "copied {what} ({} lines)", text.lines().count()),
                        Err(e) => tr!("复制失败:{e}", "copy failed: {e}"),
                    }
                };
                app.flash(&m);
            }
            // Save the view as soon as it changes (when the connection drops aca is killed outright, never reaching exit)
            let now_view = app.view_state();
            if now_view != saved && !app.just_moved() {
                if let Some(p) = &view_file {
                    let _ = now_view.save(p);
                }
                saved = now_view;
            }
            // Following: once the highlight settles, take this client there; Esc takes it back to where it was, then exits
            if let Some(to) = app.follow_step()
                && let Err(e) = crate::data::show(&to.session, &to.pane)
            {
                app.follow_failed(&to, &e);
                controls.refresh();
            }
            if app.quit {
                app.follow_done();
                return Ok(());
            }
            // fzf before new: Enter in fzf opens it, and new follows right away
            if std::mem::take(&mut app.pick) {
                let size = terminal.size()?;
                if let Some(p) = app.dir_pick(size.width, size.height) {
                    suspend(&mut controls)?;
                    let got = create::pick_dir(&p);
                    app.picked(got);
                    resume(&mut terminal, &mut app, &mut controls)?;
                }
            }
            let mut launched = None;
            if let Some(req) = app.create.take() {
                app.flash(t!("正在新建…", "creating…"));
                frame(&mut terminal, &mut app, &controls.activity)?;
                let draft = app.recall.draft.take();
                let result = match &draft {
                    Some((id, _)) => create::from_reference(&req, id),
                    None => create::create(&req),
                };
                match result {
                    Ok(made) => {
                        app.adopt(&made.id);
                        app.created(&req, &made);
                        if let Some((_, text)) = draft {
                            app.save_reference(&made.id, &text);
                        } else {
                            launched = Some(made.id.clone());
                            app.attach = Some(made.id);
                        }
                    }
                    Err(e) => app.flash(&tr!("新建失败:{e}", "creating failed: {e}")),
                }
                // Keys held up while waiting weren't meant for the new session
                while input_ready()? {
                    let _ = event::read()?;
                }
                controls.refresh();
            }
            if let Some(t) = app.start.take() {
                app.flash(&tr!("正在启动「{}」…", "starting “{}”…", clip(&t.title, 16).trim_end()));
                frame(&mut terminal, &mut app, &controls.activity)?;
                let start_backend = app
                    .all
                    .iter()
                    .find(|s| s.sub.is_none() && s.deck_id == t.id)
                    .and_then(|s| s.last_backend)
                    .or_else(|| {
                        let def = crate::data::default_new_backend();
                        (def != aca_core::backend::current_kind()).then_some(def)
                    });
                match create::start_on(&t.id, start_backend) {
                    Ok(()) => {
                        launched = Some(t.id);
                        app.attach = Some(t.name);
                    }
                    Err(e) => app.flash(&tr!("启动失败:{e}", "start failed: {e}")),
                }
                while input_ready()? {
                    let _ = event::read()?;
                }
                controls.refresh();
            }
            if let Some((family, p)) = app.respawn.take() {
                match crate::park::respawn(&p) {
                    Ok(()) => {
                        app.focus = Some(p.id.clone());
                        app.attach = Some(family);
                    }
                    Err(e) => app.flash(&tr!("启动失败:{e}", "start failed: {e}")),
                }
                controls.refresh();
            }
            if let Some(ed) = app.edit_note.take() {
                suspend(&mut controls)?;
                let got = notes::edit_in_editor(&ed.text);
                app.note_editor_done(ed, got);
                resume(&mut terminal, &mut app, &mut controls)?;
            }
            // yazi in a tmux popup: it detects tmux and passes through to ask the outer terminal, the popup doesn't forward that, and every
            // exit waits 5 seconds for nothing (no images either) → instead run it in a zoomed split in the session; q quits and closes
            // that pane, leaving you in the session (the popup is for switching over anyway)
            if let Some(External::Yazi(sp)) =
                app.external.take_if(|x| matches!(x, External::Yazi(sp) if !sp.target.is_empty()) && crate::data::in_popup())
            {
                app.split = Some(sp);
            }
            if let Some(x) = app.external.take() {
                let was_config = matches!(x, External::Config { .. });
                suspend(&mut controls)?;
                let err = run_external(&x);
                let ok = err.is_none();
                app.external_done(err);
                if was_config && ok {
                    finish_external_config(&mut app, theme::refresh, i18n::reload, |a| {
                        sync_config_from_disk(a, &mut last_keys, false)
                    });
                }
                resume(&mut terminal, &mut app, &mut controls)?;
            }
            if let Some(p) = app.pick_group.take() {
                suspend(&mut controls)?;
                match ops::pick_group(&p.rows, &p.what(), &p.here, &p.under, &p.dirs) {
                    // Tab on a new name: its directory is asked before anything is created
                    Ok(Some((name, true))) => app.ask_move_home(p, &name),
                    got => app.group_picked(p, got.map(|g| g.map(|(g, _)| g))),
                }
                resume(&mut terminal, &mut app, &mut controls)?;
            }
            if let Some(p) = app.pick_parent.take() {
                suspend(&mut controls)?;
                let got = ops::pick_parent(&p.rows, &p.what(), &p.current, p.standalone_current);
                app.parent_picked(p, got);
                resume(&mut terminal, &mut app, &mut controls)?;
            }
            if let Some(r) = app.term_req.take() {
                let dir = aca_records::workdir::find(&r.w).dir;
                if std::path::Path::new(&dir).is_dir() {
                    // A group's terminal belongs to no session: no account
                    let env = if !r.env.is_empty() || r.family.is_empty() {
                        r.env.clone()
                    } else {
                        let head = app.all.iter().find(|s| s.sub.is_none() && s.name == r.family);
                        crate::data::account_env(head, r.w.pid, r.w.agent)
                    };
                    // Open at half screen first, then resize to the terminal area's exact size when drawing the first frame
                    let (rows, cols) = (app.screen.height / 2, app.screen.width);
                    let spawned = match &r.run {
                        Some(c) => crate::term::Term::spawn_cmd(c, &dir, &env, rows, cols),
                        None => crate::term::Term::spawn(&dir, &env, rows, cols),
                    };
                    match spawned {
                        Ok(mut t) => {
                            t.title = r.title;
                            t.link = r.link;
                            app.terms.insert(r.key.clone(), t);
                            app.term_on = Some(r.key);
                        }
                        Err(e) => app.flash(&tr!("无法打开终端:{e}", "can't open the terminal: {e}")),
                    }
                } else {
                    app.flash(&if dir.is_empty() {
                        t!("无法确定会话目录", "no idea which directory it's in").to_string()
                    } else {
                        tr!("目录已不存在:{dir}", "the directory is gone: {dir}")
                    });
                }
            }
            // Remove ones whose shell exited; if the one being viewed is gone, back to the list
            app.terms.retain(|_, t| !t.exited());
            app.catch_links();
            if app.term_on.as_ref().is_some_and(|k| !app.terms.contains_key(k)) {
                app.term_on = None;
                // The terminal area gone means it was closed: nothing more to say
            }
            if let Some(sp) = app.split.take() {
                let dir = aca_records::workdir::find(&sp.w).dir;
                let session = app.tmux_of(&sp.name);
                // A session row doesn't know the pane id: split its current pane
                let target = if sp.target.is_empty() { format!("{session}:") } else { sp.target.clone() };
                match sp.yazi.then(|| yazi_blocked(&dir)).flatten() {
                    Some(e) => app.flash(&e),
                    None => match if sp.yazi {
                        crate::data::split(&session, &target, &dir, sp.side, true, &sp.env)
                    } else {
                        crate::data::new_window(&session, &dir, &sp.env)
                    } {
                        Some(pane) => {
                            app.focus = Some(pane);
                            app.attach = Some(sp.name);
                        }
                        None => app.flash(if sp.yazi {
                            t!("无法分屏:会话可能刚结束", "can't split: the session may have just ended")
                        } else {
                            t!("无法打开窗口:会话可能刚结束", "can't open a window: the session may have just ended")
                        }),
                    },
                }
            }
            if let Some(name) = app.attach.take() {
                // name is the session's key; target is its backend session handle (session titles can change)
                let focus = app.focus.take();
                let fill = app.fill.take();
                // A just-started session can have a new pane. Only an existing
                // row should pin the old handles while navigation verifies it.
                let (reg_id, target, target_backend, row_pane, focus) = if let Some(id) = launched {
                    (Some(id), String::new(), None, None, None)
                } else {
                    (app.registered_id(&name), app.tmux_of(&name), app.backend_of(&name), app.pane_of_key(&name), focus)
                };
                let req = crate::host::OpenRequest {
                    name: &name,
                    target: &target,
                    reg_id: reg_id.as_deref(),
                    target_backend,
                    focus: focus.as_deref(),
                    row_pane: row_pane.as_deref(),
                    fill: fill.as_ref().map(|(k, t)| (k.as_str(), t.as_str())),
                };
                match crate::host::navigation::open(host, &req) {
                    crate::host::OpenOutcome::Stayed { effects, refresh } => {
                        apply_open_effects(&mut app, &name, effects);
                        if refresh {
                            controls.refresh();
                        }
                    }
                    crate::host::OpenOutcome::Exit { effects } => {
                        apply_open_effects(&mut app, &name, effects);
                        suspend(&mut controls)?;
                        return Ok(());
                    }
                    crate::host::OpenOutcome::Foreground { effects, entry, receipt } => {
                        apply_open_effects(&mut app, &name, effects);
                        suspend(&mut controls)?;
                        let left = crate::data::go_in(&entry);
                        let confirm_err = match receipt {
                            Some(Ok(rc)) => {
                                let out = rc.finish_foreground(&target, left.as_deref());
                                if let Some(id) = out.confirmed_id {
                                    app.note_confirmed(&id);
                                }
                                out.err
                            }
                            Some(Err(e)) => Some(e),
                            None => None,
                        };
                        if let Some(left_sid) = left.as_deref() {
                            app.came_back(&name, left_sid);
                            if let Some(e) = confirm_err {
                                app.flash(&tr!("已读状态保存失败:{e}", "failed to save read state: {e}"));
                            }
                        } else {
                            app.flash(t!("无法进入:会话可能刚结束", "can't go in: the session may have just ended"));
                        }
                        // Draw the first frame back with the list from before going in;
                        // the new one is read in the background (tens of ms) and swapped in
                        resume(&mut terminal, &mut app, &mut controls)?;
                        quiet_until = Instant::now() + BACK_QUIET;
                        if let Some(left) = left {
                            crate::data::remember_left(&entry, &left);
                        }
                    }
                }
            }
        }
    })();
    let _ = controls.req_tx.send(RefreshCmd::Stop);
    kbd(false);
    focus_events(false);
    if !told.0.is_empty() {
        tell_var("aca_dir", "");
    }
    if !told.1.is_empty() {
        tell_var("aca_sid", "");
    }
    crate::ime::english(false);
    let _ = execute!(stdout(), DisableMouseCapture);
    // Terminal gone (window closed, ssh dropped): it can't be given back and there's nowhere to say so: log to exit.log, don't print, don't
    // pass the error on. This used to use ratatui::restore(), which printed to the dead terminal when it couldn't restore, error on error,
    // and the program aborted (see exitlog.rs)
    let restored = ratatui::try_restore();
    let gone = restored.is_err() || crate::exitlog::gone();
    if gone {
        crate::exitlog::term_gone(res.as_ref().err(), restored.as_ref().err());
        // `Terminal::drop` calls `show_cursor()` and `eprintln!`s on error, which panics on a closed PTY.
        std::mem::forget(terminal);
        return Ok(());
    }
    if accounts.is_none() && app.relaunch && res.is_ok() {
        // A highlight that just moved may not be saved yet (saved once you stop): save it once more before switching
        if let Some(p) = &view_file {
            let _ = app.view_state().save(p);
        }
        let state = controls.relaunch_state(app.relaunch_state());
        let _ = tui_home.prepare_relaunch();
        return Err(relaunch(&state));
    }
    res
}

/// A group's preview also lists what's in the directory.
fn read_glance(name: &str, w: &Where, turn: Option<&str>, session: Option<&super::reader::GlanceSession>) -> Glance {
    let mut g = if is_group_key(name) { diff::glance_dir(w) } else { diff::glance(w) };
    g.turn = turn.map(diff::last_turn);
    if let Some(s) = session {
        g.model = aca_core::agent::session_model(&aca_core::config::load(), &s.id, s.router, s.stopped)
            .map(|(choice, differs)| diff::PreviewModel { choice, differs });
    }
    g
}

/// For debugging: render one frame of the given size in memory, feed the keys in keys in order, print it as text (CJK counted as two
/// cells). Draws a frame per key like the interface: some state (which steps of the record can unfold) is only computed while drawing
pub fn snapshot(w: u16, h: u16, keys: &str) -> anyhow::Result<String> {
    let store = aca_core::store::Store::open_scoped().map_err(anyhow::Error::msg)?;
    let mut notes = Notes::open(Notes::default_path()).detached();
    notes.retain_visible(&store).map_err(anyhow::Error::msg)?;
    // Shows the real pinned ones, but p only changes memory, doesn't write the file
    let mut app = App::new(String::new(), crate::data::collect_for(&store, true, store.is_owner()))
        .with_pins(Pins::open(Pins::default_path()).detached())
        .with_notes(notes)
        // The notebooks as they are, copied: writing a note here changes memory only
        .with_book(crate::book::Book::copy_from(&store))
        .with_marks(Reads::open(Reads::default_path()).detached(), Spaces::open(Spaces::default_path()).detached())
        .with_group_hints(crate::data::group_hints)
        .with_parent_facts(crate::data::parent_facts)
        .with_adopt(adopt_plan)
        .with_new_group_dir(crate::config::new_group_dir)
        // Read only: a scratch directory with no group yet doesn't get one made here
        .with_scratch(crate::config::scratch_dir, |_| Err(t!("快照不建分组", "a snapshot makes no group").into()))
        .with_tools(|| Ok(crate::tools::load()))
        .with_mcp(crate::mcp::load)
        .with_groups(crate::groups::load)
        .with_rehome(crate::rehome::quotas, crate::accounts::login, true)
        .with_plugin_menu(aca_core::plugin::menu);
    app.tree.auto = true;
    if store.is_owner() {
        app.visits = Reads::open(aca_records::paths::state_file("visits")).detached();
    }
    app.rebuild();
    app.observe_history(history::Stamp::read(&store).ok());
    let mut t = Terminal::new(TestBackend::new(w, h))?;
    // The top of the preview is read in the background in the interface; here on the spot, before each frame
    let glance = |app: &mut App| {
        if let Some((name, w, turn)) = app.glance_request(false) {
            let g = read_glance(&name, &w, turn.as_deref(), app.glance_session(&name).as_ref());
            app.set_glance(name, g);
        }
    };
    t.draw(|f| draw(f, &mut app))?;
    glance(&mut app);
    for c in keys.chars() {
        let code = match c {
            '↓' => KeyCode::Down,
            '↑' => KeyCode::Up,
            '→' => KeyCode::Right,
            '←' => KeyCode::Left,
            '⏎' => KeyCode::Enter,
            '⎋' => KeyCode::Esc,
            '⇥' => KeyCode::Tab,
            '⇤' => KeyCode::BackTab,
            '⌫' => KeyCode::Backspace,
            c => KeyCode::Char(c),
        };
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        if let Some(req) = app.history.pending.take() {
            let (req, data) = thread::spawn(move || {
                let data = req.run();
                (req, data)
            })
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e));
            app.history_done(req, data);
        }
        // Read in the background in the interface; here it's read on the spot, so the following keys (n / o / →) land on the record
        if let Some(s) = app.trace_request() {
            app.set_trace(&s.name, crate::trace::load(&s));
        }
        t.draw(|f| draw(f, &mut app))?;
        glance(&mut app);
    }
    // The frame handed out is drawn on a clean screen: the in-memory screen updates only diffs, so drawing several frames in a row leaves
    // half a wide char from the previous frame
    let mut t = Terminal::new(TestBackend::new(w, h))?;
    t.draw(|f| draw(f, &mut app))?;
    let buf = t.backend().buffer();
    let mut out = String::new();
    for y in 0..h {
        let mut x = 0;
        while x < w {
            let cell = &buf[(x, y)];
            out.push_str(&ansi::strip_osc8(cell.symbol()));
            x += cell.cell_width().max(1);
        }
        if (0..w).any(|x| buf[(x, y)].modifier.contains(Modifier::REVERSED)) {
            out.push_str(" ◀高亮");
        }
        out.push('\n');
    }
    if let Some(a) = app.attach {
        out.push_str(&format!("[attach → {a}]\n"));
    }
    if let Some(sp) = &app.split {
        let how = if !sp.yazi {
            "新窗口"
        } else if sp.side {
            "左右分"
        } else {
            "上下分"
        };
        out.push_str(&format!("[{how} → {}]\n", sp.name));
    }
    if let Some(j) = &app.job {
        out.push_str(&format!("[后台 → {}]\n", j.doing()));
    }
    if let Some(p) = &app.pick_group {
        let groups: Vec<&str> = p.rows.iter().map(|r| r.group.as_str()).collect();
        out.push_str(&format!("[挑分组 → {}]\n", groups.join(" ")));
    }
    if let Some(p) = &app.pick_parent {
        let ids: Vec<&str> = std::iter::once("-").chain(p.rows.iter().map(|r| r.id.as_str())).collect();
        out.push_str(&format!("[改挂上层 → {}]\n", ids.join(" ")));
    }
    // Print only, don't really create
    if let Some(r) = app.create {
        let mut flags = String::new();
        if !r.group.is_empty() {
            flags += &format!(" -g {}", r.group);
        }
        if let Some(kind) = r.backend {
            flags += &format!(" --backend {}", kind.as_str());
        }
        if r.create_dir {
            flags += " (先建目录)";
        }
        if r.router {
            flags += " (router)";
        }
        out.push_str(&format!("[新建 → aca new {} {}{flags}]\n", r.spec(), words::tilde(&r.dir)));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{FakePage, fixture, mk, sessions, target};

    #[test]
    fn idle_spares_unread_pinned_and_noted_sessions() {
        let mut reads = Reads::default();
        let mut pins = Pins::default();
        let mut notes = Notes::default();
        reads.mark_unread("unread", &|_| true).unwrap();
        pins.toggle("pin").unwrap();
        notes.set("draft", "unfinished").unwrap();
        for id in ["pin", "draft", "unread"] {
            assert!(spare(&reads, &pins, &notes, id));
        }
        assert!(!spare(&reads, &pins, &notes, "idle"));
    }

    #[test]
    fn healthy_observations_start_the_stop_clock_and_auto_history_skips_restarts() {
        if crate::host::isolated_history() {
            return;
        }
        use aca_core::{paths, runtime, store::Store};
        let store = Store::open().unwrap();
        let now = paths::now();
        let after = 7 * 86_400;
        for id in ["old", "restarted"] {
            store
                .insert(&aca_core::store::Session {
                    id: id.into(),
                    title: id.into(),
                    tool: "shell".into(),
                    dir: "/".into(),
                    created: now - 20 * 86_400,
                    ..Default::default()
                })
                .unwrap();
        }
        let offline = paths::home().join("offline");
        std::fs::write(&offline, "").unwrap();
        let snapshot = crate::data::collect_first();
        assert!(!snapshot.healthy);
        assert!(stop_times(&store, &snapshot, now).is_none());
        assert_eq!(runtime::load("old").stopped_at, 0);
        std::fs::remove_file(offline).unwrap();
        let snapshot = crate::data::collect_first();
        assert!(snapshot.healthy);
        let times = stop_times(&store, &snapshot, now).unwrap();
        assert_eq!(times["old"], (now, 0));
        assert_eq!(runtime::load("old").stopped_at, now);
        assert_eq!(stop_times(&store, &snapshot, now + 10).unwrap(), times);
        let mut app = App::new(String::new(), snapshot.sessions);
        app.healthy = true;
        app.sweep(after, now, &times);
        assert!(app.job.is_none());
        for id in ["old", "restarted"] {
            runtime::update(id, |run| run.stopped_at = now - after);
        }
        let times = stop_times(&store, &crate::data::collect_first(), now).unwrap();
        app.sweep(after, now, &times);
        let job = app.take_job().unwrap();
        assert!(matches!(&job, Job::AutoHistory { ts, .. } if ts.len() == 2));
        std::fs::write(paths::home().join("live"), "restarted\t1\t$1\tname\t%9\t0\tsh\t0\t0\t0\t0\t1\t0\t/\t0\t1\tname\t\ttitle\n")
            .unwrap();
        let out = ops::run(&job);
        assert!(matches!(&out, Outcome::Historied { moved, .. } if moved.len() == 1 && moved[0].0.id == "old"), "{out:?}");
        assert!(!paths::home().join("killed").exists());
        assert_eq!(store.get("restarted").unwrap().history, 0);
        assert!(store.get("old").unwrap().history > 0);
        app.job_done(&job, out, vec![]);
        app.undo_last();
        let job = app.take_job().unwrap();
        assert!(matches!(ops::run(&job), Outcome::Done(_)));
        assert_eq!(store.get("old").unwrap().history, 0);
        assert!(!paths::state_dir().join("ui/deleted").exists());
    }

    #[test]
    fn open_history_command_has_a_navigation_receipt_and_respects_busy_ui() {
        let (tx, _rx) = mpsc::channel();
        let mut c = Controls::new(tx);
        let mut app = fixture();
        let (reply, results) = mpsc::channel();
        let reply = Arc::new(reply);
        let event = || ControlEvent::OpenHistory { reply: reply.clone() };
        app.filtering = true;
        c.control(&mut app, event());
        assert_eq!(results.recv().unwrap(), Status::Busy);
        assert!(app.history.page.is_none());
        app.filtering = false;
        c.control(&mut app, event());
        assert_eq!(results.recv().unwrap(), Status::Applied);
        assert!(app.history.page.is_some() && app.history.loading);
    }

    fn focus(active: bool) -> ControlEvent {
        ControlEvent::Focus { seq: 1, active, origin: None, return_id: None }
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn scroll() -> Event {
        Event::Mouse(MouseEvent { kind: MouseEventKind::ScrollDown, column: 1, row: 1, modifiers: KeyModifiers::NONE })
    }

    #[test]
    fn activity_requires_both_focus_sources_and_the_terminal() {
        for host in [None, Some(false), Some(true)] {
            for terminal in [None, Some(false), Some(true)] {
                for suspended in [false, true] {
                    let mut a = Activity { host_focused: host, terminal_focused: terminal, suspended };
                    assert_eq!(a.is_active(), host.unwrap_or(true) && terminal.unwrap_or(true) && !suspended);
                    a.input();
                    assert_eq!(a.is_active(), !suspended);
                }
            }
        }
        let (tx, rx) = mpsc::channel();
        let mut c = Controls::new(tx);
        let mut app = fixture();
        c.control(&mut app, focus(false));
        c.input(&mut app, Event::FocusLost);
        c.control(&mut app, ControlEvent::HostDisconnected);
        assert_eq!(c.activity.host_focused, None);
        assert!(!c.activity.is_active());
        c.input(&mut app, Event::FocusGained);
        c.control(&mut app, focus(false));
        c.control(&mut app, ControlEvent::HostDisconnected);
        c.update(|a| a.suspended = true);
        c.input(&mut app, Event::FocusGained);
        c.update(|a| a.suspended = false);
        for event in [key(KeyCode::Down), scroll()] {
            c.control(&mut app, focus(false));
            c.input(&mut app, Event::FocusLost);
            c.input(&mut app, event);
            assert!(c.activity.is_active());
        }
        for _ in 0..5 {
            assert_eq!(rx.try_recv().unwrap(), RefreshCmd::Pause);
            assert_eq!(rx.try_recv().unwrap(), RefreshCmd::Resume);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn wakes_interrupt_a_blocked_poll_in_under_20ms() {
        let home = Wake::new().unwrap();
        let worker = Wake::new().unwrap();
        let tty = Wake::new().unwrap();
        for source in [&home, &worker, &tty] {
            thread::scope(|s| {
                let writer = s.spawn(|| {
                    thread::sleep(Duration::from_millis(5));
                    let sent = Instant::now();
                    source.wake();
                    sent
                });
                let input = poll_input(tty.as_raw_fd(), Some(home.as_raw_fd()), Some(worker.as_raw_fd()), Duration::from_secs(2)).unwrap();
                let returned = Instant::now();
                let sent = writer.join().unwrap();
                assert_eq!(input, std::ptr::eq(source, &tty));
                assert!(returned >= sent && returned - sent < Duration::from_millis(20), "{sent:?} -> {returned:?}");
                source.drain();
            });
        }
    }

    #[test]
    fn paused_refresh_blocks_without_stat_or_collection_then_resumes_once() {
        let (tx, rx) = mpsc::channel();
        let (stat, stamps) = mpsc::channel();
        let (collect, reads) = mpsc::channel();
        tx.send(RefreshCmd::Pause).unwrap();
        let worker = thread::spawn(move || {
            refresh_loop(
                rx,
                || {
                    stat.send(()).unwrap();
                    Instant::now()
                },
                || collect.send(()).is_ok(),
            );
        });
        stamps.recv_timeout(Duration::from_secs(1)).unwrap();
        tx.send(RefreshCmd::Refresh).unwrap();
        assert_eq!(stamps.recv_timeout(EVENT_GAP + EVENT_TICK * 2), Err(RecvTimeoutError::Timeout));
        assert!(reads.try_recv().is_err());
        tx.send(RefreshCmd::Resume).unwrap();
        reads.recv_timeout(EVENT_TICK).unwrap();
        tx.send(RefreshCmd::Pause).unwrap();
        tx.send(RefreshCmd::Stop).unwrap();
        worker.join().unwrap();
        assert_eq!(stamps.try_iter().count(), 1);
        assert_eq!(reads.try_iter().count(), 0);
    }

    #[test]
    fn navigation_only_targets_loaded_rows_and_respects_busy_ui() {
        let mut rows = sessions();
        rows.push(mk("old", "archive", State::Stopped, RECENT_WINDOW + 1));
        rows.push(crate::data::blank_row("empty", 5));
        let mut app = App::new("work".into(), rows);
        let origin = ReturnOrigin { kind: aca_core::backend::current_kind(), target: String::new() };
        assert_eq!(app.select_session_by_id("unknown"), NavigateResult::Missing);
        assert_eq!(app.select_session_by_id(""), NavigateResult::Missing);
        assert_eq!(app.select_group_by_name("unknown"), NavigateResult::Missing);
        assert_eq!(app.focus_origin(&origin), NavigateResult::Missing);
        app.filtering = true;
        assert_eq!(app.select_session_by_id("id-old"), NavigateResult::Busy);
        app.filtering = false;
        app.confirm = Some(Confirm::Stop { t: target("闲"), attached: false });
        assert_eq!(app.select_group_by_name("fun"), NavigateResult::Busy);
        app.confirm = None;
        app.open(Box::new(FakePage(0)));
        assert_eq!(app.focus_origin(&origin), NavigateResult::Busy);
        app.overlays.clear();
        assert_eq!(app.filter, "work");
        assert_eq!(app.select_group_by_name("empty"), NavigateResult::Applied);
        assert_eq!(app.group_row(), Some("empty"));
        assert_eq!(app.select_session_by_id("id-old"), NavigateResult::Applied);
        assert_eq!(app.here_sid(), "id-old");
    }

    #[test]
    fn replay_updates_focus_without_moving_the_cursor_and_manual_moves_cancel_a_pending_origin() {
        let (tx, _rx) = mpsc::channel();
        let mut c = Controls::new(tx);
        let mut app = fixture();
        let kind = aca_core::backend::current_kind();
        app.all[0].backend = Some(kind);
        app.all[0].pane = "42".into();
        let origin = ReturnOrigin { kind, target: "42".into() };
        let back = || ControlEvent::Focus { seq: 2, active: true, origin: Some(origin.clone()), return_id: Some("r1".into()) };
        c.control(&mut app, back());
        assert_eq!(app.here_sid(), "id-问");
        let (reply, results) = mpsc::channel();
        let reply = Arc::new(reply);
        c.control(&mut app, ControlEvent::SelectSession { session: "id-闲".into(), reply: reply.clone() });
        assert_eq!(results.try_recv().unwrap(), Status::Applied);
        c.control(&mut app, focus(false));
        c.control(&mut app, back());
        assert!(c.activity.is_active());
        assert_eq!(app.here_sid(), "id-闲");
        let state = c.relaunch_state("bill:1\taccount".into());
        let mut c = Controls::new(c.req_tx);
        assert_eq!(c.restore(&state), "bill:1\taccount");
        c.control(&mut app, back());
        assert_eq!(app.here_sid(), "id-闲");
        c.control(&mut app, ControlEvent::SelectGroup { group: "missing".into(), reply: reply.clone() });
        assert_eq!(results.try_recv().unwrap(), Status::Missing);
        app.filtering = true;
        c.control(&mut app, ControlEvent::SelectGroup { group: "work".into(), reply });
        assert_eq!(results.try_recv().unwrap(), Status::Busy);
        app.filtering = false;
        app.list_area = Rect::new(0, 0, 20, 10);
        for event in [key(KeyCode::Up), scroll()] {
            app.filtering = true;
            c.origin(&mut app, origin.clone());
            app.filtering = false;
            c.input(&mut app, Event::FocusGained);
            assert_eq!(c.pending_origin.as_ref(), Some(&origin));
            c.input(&mut app, event);
            assert_eq!(c.pending_origin, None);
        }
        app.select_head(0);
        c.pending_origin = Some(origin);
        c.input(&mut app, key(KeyCode::Down));
        assert_eq!(app.here_sid(), "id-问");
        assert!(c.pending_origin.is_none());
    }

    #[test]
    fn resident_windows_save_separate_views() {
        let key =
            |window: &str| crate::host::control::EndpointKey::new(aca_core::backend::current_kind(), None, Some(window.into())).hash();
        let first = view_file(Some(&key("one"))).unwrap();
        let second = view_file(Some(&key("two"))).unwrap();
        assert_ne!(first, second);
        assert_eq!(view_file(None), aca_records::paths::state_file("view"));
        assert_ne!(Some(first), view_file(None));
    }

    #[test]
    fn settings_entry_bottom_bar_shows_comma_on_desktop_and_drops_on_narrow() {
        use crate::ui::tests::reader_rows;
        i18n::with(i18n::Lang::Zh, || {
            let mut app = fixture();
            let wide = reader_rows(&mut app, 120, 30);
            assert!(wide.iter().any(|r| r.contains(",  设置") && r.contains("?  快捷键")), "{wide:#?}");
            let narrow = reader_rows(&mut app, 32, 20);
            assert!(!narrow.iter().any(|r| r.contains(",  设置")) && narrow.iter().any(|r| r.contains("?  快捷键")), "{narrow:#?}");
        });
        i18n::with(i18n::Lang::En, || {
            let mut app = fixture();
            let wide = reader_rows(&mut app, 120, 30);
            assert!(wide.iter().any(|r| r.contains(",  settings") && r.contains("?  keys")), "{wide:#?}");
        });
    }

    #[test]
    fn settings_entry_opens_from_main_list_rail_subagent_notes_and_tasks_with_comma_and_ctrl_s() {
        use crate::ui::tests::{ctrl, press, with_agents};
        // Main list
        for via_comma in [true, false] {
            let mut app = fixture();
            if via_comma { press(&mut app, KeyCode::Char(',')); } else { ctrl(&mut app, 's'); }
            assert!(app.settings.is_some(), "main list via_comma={via_comma}");
        }
        // Left rail
        for via_comma in [true, false] {
            let mut app = fixture();
            app.screen = Rect::new(0, 0, 120, 30);
            press(&mut app, KeyCode::Char('h'));
            assert!(app.on_rail());
            if via_comma { press(&mut app, KeyCode::Char(',')); } else { ctrl(&mut app, 's'); }
            assert!(app.settings.is_some(), "rail via_comma={via_comma}");
        }
        // Subagent row
        for via_comma in [true, false] {
            let mut app = App::new(String::new(), with_agents());
            let run_pos = app.view.iter().position(|&i| app.all[i].title == "跑").unwrap();
            app.select(Some(run_pos));
            press(&mut app, KeyCode::Char('l'));
            press(&mut app, KeyCode::Char('l'));
            assert!(app.current().is_some_and(|s| s.subagent.is_some()));
            if via_comma { press(&mut app, KeyCode::Char(',')); } else { ctrl(&mut app, 's'); }
            assert!(app.settings.is_some(), "subagent via_comma={via_comma}");
        }
        // Group notes page & tasks page
        for page in [Page::Notes, Page::Tasks] {
            for via_comma in [true, false] {
                let mut app = fixture();
                app.group = Some("work".into());
                app.show_page("work", page);
                app.rail = None;
                assert!(if page == Page::Notes { app.in_notes() } else { app.in_tasks() });
                if via_comma { press(&mut app, KeyCode::Char(',')); } else { ctrl(&mut app, 's'); }
                assert!(app.settings.is_some(), "{page:?} via_comma={via_comma}");
            }
        }
    }

    #[test]
    fn settings_entry_allows_comma_from_picking_jump_and_letters_modes() {
        use crate::ui::tests::press;
        // Multi-select (picking)
        let mut app = fixture();
        press(&mut app, KeyCode::Char('v'));
        assert!(app.picking());
        press(&mut app, KeyCode::Char(','));
        assert!(app.settings.is_some());
        // Space jump mode
        let mut app = fixture();
        press(&mut app, KeyCode::Char(' '));
        assert!(app.jump.is_some());
        press(&mut app, KeyCode::Char(','));
        assert!(app.settings.is_some() && app.jump.is_none());
        // Backtick group letters mode
        let mut app = fixture();
        app.screen = Rect::new(0, 0, 120, 30);
        press(&mut app, KeyCode::Char('`'));
        assert!(app.letters.is_some());
        press(&mut app, KeyCode::Char(','));
        assert!(app.settings.is_some() && app.letters.is_none());
    }

    #[test]
    fn settings_entry_blocks_modifiers_insert_to_filtering_history_hit_and_inline_typing() {
        use crate::settingspage::{Cat, Item};
        use crate::ui::tests::{ctrl, press};
        // Ctrl+, / Alt+, / Super+, must not open settings
        for mods in [KeyModifiers::CONTROL, KeyModifiers::ALT, KeyModifiers::SUPER] {
            let mut app = fixture();
            app.on_key(KeyEvent::new(KeyCode::Char(','), mods));
            assert!(app.settings.is_none(), "mods={mods:?}");
        }
        // insert_to (reference picker) is strictly read-only: blocks both `,` and `^S`
        let mut app = fixture();
        app.insert_to = Some("%9".into());
        press(&mut app, KeyCode::Char(','));
        ctrl(&mut app, 's');
        assert!(app.settings.is_none());
        // filtering: `,` types into filter instead of opening settings
        let mut app = fixture();
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Char(','));
        assert!(app.settings.is_none() && app.filtering && app.filter == ",");
        // history.hit: `,` is blocked
        let mut app = fixture();
        let entry = aca_records::history::Entry {
            card: aca_records::history::Card { id: "h1".into(), title: "prior".into(), ..Default::default() },
            ..Default::default()
        };
        app.history.hits.push(Arc::new(entry));
        app.history.selected = Some(0);
        assert!(app.history.hit().is_some());
        press(&mut app, KeyCode::Char(','));
        assert!(app.settings.is_none());
        // In-page inline typing: `,` inserts comma into the input buffer and does not close settings
        let mut app = fixture();
        press(&mut app, KeyCode::Char(','));
        app.settings.as_mut().unwrap().select_item(Cat::LoginContext, Item::ContextPresets);
        press(&mut app, KeyCode::Enter);
        assert!(app.typing());
        press(&mut app, KeyCode::Char(','));
        assert!(app.settings.is_some() && app.typing());
        assert!(app.settings.as_ref().unwrap().editing.as_ref().unwrap().text.ends_with(','));
    }

    #[test]
    fn settings_entry_open_non_typing_closes_on_comma_and_ctrl_s() {
        use crate::ui::tests::{ctrl, press};
        let mut app = fixture();
        press(&mut app, KeyCode::Char(','));
        assert!(app.settings.is_some());
        // Modifiers with comma do not close settings
        for mods in [KeyModifiers::CONTROL, KeyModifiers::ALT, KeyModifiers::SUPER] {
            app.on_key(KeyEvent::new(KeyCode::Char(','), mods));
            assert!(app.settings.is_some(), "mods={mods:?}");
        }
        press(&mut app, KeyCode::Char(','));
        assert!(app.settings.is_none());
        ctrl(&mut app, 's');
        assert!(app.settings.is_some());
        ctrl(&mut app, 's');
        assert!(app.settings.is_none());
    }

    #[test]
    fn settings_entry_help_sheet_keeps_ctrl_s_and_comma_passes_through_without_plugin_conflict() {
        use crate::ui::tests::{ctrl, press, reader_rows};
        i18n::with(i18n::Lang::Zh, || {
            let mut app = fixture();
            press(&mut app, KeyCode::Char('?'));
            // Multi-column wide sheet displays `^S` row with updated label (`设置 (也可 ,)`).
            let rows = reader_rows(&mut app, 180, 46);
            assert!(rows.iter().any(|r| r.contains("^S") && r.contains("设置 (也可 ,)")), "{rows:#?}");
            // Pressing `,` inside `?` with no plugin binding `,` passes through and opens settings
            press(&mut app, KeyCode::Char(','));
            assert!(app.sheet.is_none() && app.settings.is_some());
            // Pressing `^S` inside `?` opens settings
            press(&mut app, KeyCode::Char(','));
            press(&mut app, KeyCode::Char('?'));
            ctrl(&mut app, 's');
            assert!(app.sheet.is_none() && app.settings.is_some());
            // Filtering to `^S` and pressing Enter inside `?` opens settings
            press(&mut app, KeyCode::Char(','));
            press(&mut app, KeyCode::Char('?'));
            press(&mut app, KeyCode::Char('/'));
            for c in "设置 (也可 ,)".chars() {
                press(&mut app, KeyCode::Char(c));
            }
            press(&mut app, KeyCode::Enter);
            assert!(app.sheet.is_none() && app.settings.is_some());
        });
    }

    #[test]
    fn settings_entry_help_sheet_plugin_binding_comma_takes_precedence() {
        use aca_core::plugin::{ItemKind, MenuItem};
        use crate::ui::tests::{ctrl, press};
        let mut app = fixture().with_plugin_menu(|| {
            vec![MenuItem {
                plugin: "demo".into(),
                plugin_name: "Demo".into(),
                id: "comma_act".into(),
                kind: ItemKind::Command,
                title: "Comma plugin".into(),
                key: Some(','),
                contexts: vec!["session".into()],
                args: vec![],
                rows: false,
                acts: vec![],
            }]
        });
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Char(','));
        // Plugin takes `,` inside `?`; settings is NOT opened
        assert!(app.sheet.is_none() && app.settings.is_none());
        assert!(app.plugin_q.iter().any(|r| r.item.id == "comma_act"));
        // `^S` inside `?` still opens settings
        press(&mut app, KeyCode::Char('?'));
        ctrl(&mut app, 's');
        assert!(app.sheet.is_none() && app.settings.is_some());
    }

    #[test]
    fn settings_entry_ref_key_ctrl_s_intercepts_ctrl_s_and_sheet_enter_while_comma_still_opens() {
        use crate::ui::tests::{ctrl, press};
        i18n::with(i18n::Lang::Zh, || {
            let mut app = fixture();
            app.ref_keys = list_keys("C-s", "");
            // `^S` on main list is intercepted by `[keys] ref = "C-s"` -> enters reference picker
            ctrl(&mut app, 's');
            assert!(app.insert_to.is_some() && app.settings.is_none());
            app.end_insert();
            // Pressing Enter on `?`'s `^S` row dispatches `^S` into `on_key`, so `ref_keys` intercepts it too
            press(&mut app, KeyCode::Char('?'));
            press(&mut app, KeyCode::Char('/'));
            for c in "设置 (也可 ,)".chars() {
                press(&mut app, KeyCode::Char(c));
            }
            press(&mut app, KeyCode::Enter);
            assert!(app.sheet.is_none() && app.insert_to.is_some() && app.settings.is_none());
            app.end_insert();
            // `,` on main list bypasses `[keys] ref = "C-s"` and still opens settings so user can clear it
            press(&mut app, KeyCode::Char(','));
            assert!(app.settings.is_some() && app.insert_to.is_none());
        });
    }

    #[test]
    fn settings_entry_sync_runtime_recomputes_default_prefix_b_without_tmux() {
        let mut app = fixture();
        app.ref_got = 1;
        let mut last_keys = (None, Some("C-r".into()));
        let mut bind_calls = 0usize;
        let mut prefix_calls = 0usize;
        sync_config_runtime(
            &mut app,
            "",
            &mut last_keys,
            false,
            || {
                bind_calls += 1;
                vec![]
            },
            || {
                prefix_calls += 1;
                "C-a".into()
            },
        );
        assert_eq!(prefix_calls, 1, "default `prefix b` must query injected prefix_fn, never real tmux");
        assert_eq!(bind_calls, 1);
        assert_eq!(app.ref_keys, vec![(KeyCode::Char('a'), KeyModifiers::CONTROL), (KeyCode::Char('b'), KeyModifiers::NONE)]);
        assert_eq!(app.ref_got, 0);
        assert!(app.sync_failed.is_empty());
        assert_eq!(last_keys, (None, None));
    }

    #[test]
    fn settings_entry_sync_runtime_unbind_and_same_key_collision_clear_ref_keys_and_flash() {
        let mut app = fixture();
        app.ref_keys = list_keys("M-r", "");
        app.ref_got = 1;
        let mut last_keys = (None, Some("M-r".into()));
        let mut bind_calls = 0usize;
        // 1. Explicit unbind (`ref = ""`) clears ref_keys and zeros ref_got
        sync_config_runtime(
            &mut app,
            "[keys]\nref = \"\"\n",
            &mut last_keys,
            true,
            || {
                bind_calls += 1;
                vec![]
            },
            || panic!("prefix_fn must not be called when ref is unbound"),
        );
        assert_eq!(bind_calls, 1);
        assert!(app.ref_keys.is_empty() && app.ref_got == 0);
        assert_eq!(last_keys, (None, Some(String::new())));

        // 2. Same-key collision (`next == ref`) clears ref_keys, zeros ref_got, and flashes diagnostic
        app.ref_keys = list_keys("C-M-x", "");
        app.ref_got = 1;
        app.msg = None;
        sync_config_runtime(
            &mut app,
            "[keys]\nnext = \"C-M-x\"\nref = \"C-M-x\"\n",
            &mut last_keys,
            false,
            || {
                bind_calls += 1;
                vec![]
            },
            || panic!("prefix_fn must not be called on same-key collision"),
        );
        assert_eq!(bind_calls, 2);
        assert!(app.ref_keys.is_empty() && app.ref_got == 0);
        assert!(app.msg.as_ref().is_some_and(|(m, _)| m.contains("C-M-x")));
    }

    #[test]
    fn settings_entry_sync_runtime_updates_sync_failed_and_rebind_flag_behavior() {
        let mut app = fixture();
        let mut last_keys = (None, None);
        let mut bind_calls = 0usize;
        // 1. Malformed config populates sync_failed without spuriously rebinding when keys didn't change
        sync_config_runtime(
            &mut app,
            "[broken\n",
            &mut last_keys,
            false,
            || {
                bind_calls += 1;
                vec![]
            },
            || "C-b".into(),
        );
        assert_eq!(app.sync_failed.len(), 1);
        assert_eq!(bind_calls, 0);

        // 2. Fixing config clears sync_failed; rebind_flag forces bind_fn and flashes first conflict note
        app.msg = None;
        sync_config_runtime(
            &mut app,
            "[keys]\nref = \"M-k\"\n",
            &mut last_keys,
            true,
            || {
                bind_calls += 1;
                vec![("own".into(), "conflict: M-k already bound".into())]
            },
            || "C-b".into(),
        );
        assert!(app.sync_failed.is_empty());
        assert_eq!(bind_calls, 1);
        assert_eq!(app.ref_keys, list_keys("M-k", ""));
        assert_eq!(app.msg.as_ref().map(|(m, _)| m.as_str()), Some("conflict: M-k already bound"));
    }

    #[test]
    fn settings_entry_external_config_return_preserves_refresh_signal_for_ime_reconfigure() {
        let mut app = fixture();
        assert!(!app.ime_changed);
        // Simulate theme::refresh(): returns true once (updating stamp), then false on subsequent calls.
        let mut changed_once = true;
        let mut poll_refresh = || std::mem::take(&mut changed_once);
        let mut i18n_reloaded = false;
        let mut synced = false;
        finish_external_config(
            &mut app,
            &mut poll_refresh,
            || i18n_reloaded = true,
            |_| synced = true,
        );
        assert!(i18n_reloaded && synced);
        // Even though the next loop tick's refresh() returns false, app.ime_changed preserves the signal.
        let next_tick_cfg_changed = poll_refresh();
        assert!(!next_tick_cfg_changed);
        assert!(next_tick_cfg_changed || std::mem::take(&mut app.ime_changed));
        assert!(!app.ime_changed);
    }
}
