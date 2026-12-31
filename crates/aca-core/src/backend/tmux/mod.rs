//! The tmux layer: tmux holds the sessions, and aca only keeps records on top.
//!
//! Sessions aren't recognized by name: on creation the tmux session gets `@aca_id`, and the agent's pane gets `@aca_agent`.
//! So **the session name can simply be the title** and change freely (it's what clients like Moshi show in their list),
//! and commands always use tmux's own `$<session>` / `%<pane>` ids, so no character in a name can cause trouble.
//!
//! `ACA_TMUX_SOCKET` switches to another tmux server (`tmux -L`): tests only connect to the one with fake sessions and
//! can't touch the real ones.

mod keys;
mod open;
mod visit;

use std::path::PathBuf;
use std::process::{Command, Stdio};

pub use keys::{PREFIX_KEY, hotkey_ok};
pub use open::session_id_var;
pub use visit::switch_origin;

use super::{
    Backend, Client, Going, GuardedPasteError, Here, Hotkey, Key, New, Open, Opened, Paste, PasteError, SessionInfo,
    Shot, Spawn, Target, Unmark, Viewer,
};
use super::{Attention, Pane, agent_pane};
use crate::paths::{self, Res};
use crate::tr;

/// The tmux backend: every call goes to the server `ACA_TMUX_SOCKET` names (the default one without it), read at call time
pub struct Tmux;

impl Backend for Tmux {
    fn kind(&self) -> &'static str {
        "tmux"
    }

    fn panes(&self) -> Vec<Pane> {
        panes()
    }

    fn reachable(&self) -> Res<()> {
        try_panes().map(drop)
    }

    fn server(&self) -> Option<String> {
        let out = run(&["display-message", "-p", "#{pid}:#{start_time}"]).ok()?;
        Some(out.trim().to_string()).filter(|s| !s.is_empty() && s != ":")
    }

    fn pane(&self, at: &str) -> Res<Pane> {
        let out = run(&["display-message", "-p", "-t", at, FMT])?;
        parse_panes(&out).into_iter().next().ok_or_else(|| tr!("找不到窗格 {at}", "pane {at} not found"))
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        run(&["list-sessions", "-F", SESSION_FMT]).map(|o| parse_sessions(&o)).unwrap_or_default()
    }

    fn clients(&self) -> Vec<Client> {
        run(&["list-clients", "-F", CLIENT_FMT]).map(|o| parse_clients(&o)).unwrap_or_default()
    }

    fn client(&self, name: Option<&str>) -> Option<Client> {
        let mut a = vec!["display-message", "-p"];
        if let Some(c) = name {
            a.extend(["-c", c]);
        }
        a.push(CLIENT_FMT);
        run(&a).ok().and_then(|o| parse_clients(&o).into_iter().next())
    }

    fn capture(&self, pane: &str, how: Shot) -> String {
        let mut args = vec!["capture-pane".to_string(), "-p".into()];
        args.extend(shot_flags(how));
        args.extend(["-t".into(), pane.into()]);
        run(&args).unwrap_or_default()
    }

    fn capture_many(&self, panes: &[&str], how: Shot) -> Vec<String> {
        capture_shots(panes, how)
    }

    fn create(&self, new: &New) -> Res<String> {
        let mut taken: Vec<String> = try_panes()?.into_iter().map(|p| p.session).collect();
        taken.dedup();
        let name = unique_name(&safe_name(new.title), &taken);
        let target = format!("={name}:");
        // The session is created without -e (so its environment is clean), first running a placeholder, and at the end of the
        // same command the pane is replaced with the agent (see `respawn_args`). The placeholder exits by itself: if that last
        // step doesn't run, the pane is left "not running", same as an agent that exits right away, and it can be started
        // again in place
        let mut a: Vec<String> =
            ["new-session", "-d", "-P", "-F", "#{pane_id}", "-s", &name, "-n", &name, "-c", new.run.dir, "/usr/bin/env", "sleep", "5"]
                .iter()
                .map(|x| x.to_string())
                .collect();
        // Set in the same command: if the agent exits right after starting (bad arguments), the pane is already kept, so the
        // error can be seen
        for opt in [
            vec!["set-option", "-t", &target, "@aca_id", new.id],
            vec!["set-option", "-p", "-t", &target, "@aca_agent", "1"],
            vec!["set-option", "-w", "-t", &target, "remain-on-exit", "on"],
            vec!["set-option", "-w", "-t", &target, "automatic-rename", "off"],
        ] {
            a.push(";".into());
            a.extend(opt.iter().map(|x| x.to_string()));
        }
        a.push(";".into());
        a.extend(respawn_args(&target, &new.run));
        let pane = run(&a)?;
        if !pane.trim().starts_with('%') {
            return Err(tr!("tmux 未返回目标窗格", "tmux returned no target pane"));
        }
        Ok(name)
    }

    fn respawn(&self, pane: &str, with: Option<&Spawn>) -> Res<()> {
        match with {
            Some(sp) => run(&respawn_args(pane, sp)).map(drop),
            None => run(&["respawn-pane", "-k", "-t", pane]).map(drop),
        }
    }

    fn keep_on_exit(&self, pane: &str) -> Res<()> {
        run(&["set-option", "-p", "-t", pane, "remain-on-exit", "on"]).map(drop)
    }

    fn kill_pane(&self, pane: &str) -> Res<()> {
        run(&["kill-pane", "-t", pane]).map(drop)
    }

    fn kill_session(&self, session: &str) -> Res<()> {
        run(&["kill-session", "-t", session]).map(drop)
    }

    fn rename(&self, id: &str, title: &str) -> Option<String> {
        sync_name(id, title)
    }

    fn mark(&self, session: &str, pane: &str, id: &str, _agent: u32) -> Res<()> {
        let mut a: Vec<String> = vec![];
        for opt in [
            vec!["set-option", "-t", session, "@aca_id", id],
            vec!["set-option", "-p", "-t", pane, "@aca_agent", "1"],
            vec!["set-option", "-w", "-t", pane, "remain-on-exit", "on"],
            vec!["set-option", "-w", "-t", pane, "automatic-rename", "off"],
        ] {
            if !a.is_empty() {
                a.push(";".into());
            }
            a.extend(opt.iter().map(|x| x.to_string()));
        }
        run(&a).map(drop)
    }

    fn unmark(&self, session: &str, pane: &str, how: Unmark) -> Res<()> {
        match how {
            Unmark::Undo => {
                let _ = run(&["set-option", "-u", "-t", session, "@aca_id"]);
                let _ = run(&["set-option", "-p", "-u", "-t", pane, "@aca_agent"]);
                Ok(())
            }
            // remain-on-exit was turned on by aca: take it back, or the pane would stay around forever after it exits
            Unmark::Release => run(&[
                "set-option",
                "-u",
                "-t",
                session,
                "@aca_id",
                ";",
                "set-option",
                "-p",
                "-u",
                "-t",
                pane,
                "@aca_agent",
                ";",
                "set-option",
                "-w",
                "-u",
                "-t",
                pane,
                "remain-on-exit",
            ])
            .map(drop),
        }
    }

    /// Bracketed paste, so multiple lines aren't taken as sending. If the pane is in copy-mode, leave it first: text pasted
    /// then would be typed key by key to tmux
    fn paste(&self, pane: &str, what: Paste) -> Result<(), PasteError> {
        self.paste_with_guard(pane, what, &mut || Ok(())).map_err(|e| match e {
            GuardedPasteError::InMode => PasteError::InMode,
            GuardedPasteError::Aborted(s) | GuardedPasteError::Failed(s) => PasteError::Failed(s),
        })
    }

    /// Runs mode exit and buffer staging FIRST (still 0 B written to the pane), invokes `before_emit` right before
    /// `paste-buffer`, scrubs the staged buffer if `before_emit` aborts, and otherwise emits `paste-buffer` immediately.
    fn paste_with_guard(
        &self,
        pane: &str,
        what: Paste,
        before_emit: &mut dyn FnMut() -> Res<()>,
    ) -> Result<(), GuardedPasteError> {
        let in_mode = || run(&["display-message", "-p", "-t", pane, "#{pane_in_mode}"]).is_ok_and(|o| o.trim() == "1");
        if in_mode() {
            let _ = run(&["copy-mode", "-q", "-t", pane]);
            if in_mode() {
                return Err(GuardedPasteError::InMode);
            }
        }
        // tmux 3.6b exits 0 on `load-buffer -` with 0 bytes without creating the named buffer, which would make
        // the following `paste-buffer -b <buf>` fail with "no buffer". Skip buffer staging/paste on empty text
        // while still honoring `before_emit`.
        if let Paste::Text(text) = what
            && text.is_empty()
        {
            before_emit().map_err(GuardedPasteError::Aborted)?;
            return Ok(());
        }
        let buf = match what {
            Paste::Text(_) => format!("aca-{}", std::process::id()),
            Paste::File(_) => format!("aca-handoff-{pane}"),
        };
        match what {
            // Stream text via stdin (`load-buffer -`) so large payloads (>16 KB) never hit tmux's command-length limit.
            Paste::Text(text) => run_stdin(&["load-buffer", "-b", &buf, "-"], text.as_bytes()),
            // Handoffs can exceed the tmux command size limit. The buffer takes the same literal bytes from a file.
            Paste::File(file) => run(&["load-buffer", "-b", &buf, "--", &file.to_string_lossy()]),
        }
        .map_err(GuardedPasteError::Failed)?;
        if let Err(e) = before_emit() {
            let _ = run(&["delete-buffer", "-b", &buf]);
            return Err(GuardedPasteError::Aborted(e));
        }
        run(&["paste-buffer", "-p", "-d", "-b", &buf, "-t", pane])
            .map(drop)
            .map_err(GuardedPasteError::Failed)
    }

    fn keys(&self, pane: &str, keys: &[Key]) -> Res<()> {
        let mut a = vec!["send-keys".to_string(), "-t".into(), pane.into()];
        a.extend(keys.iter().map(|k| key_name(*k)));
        run(&a).map(drop)
    }

    /// tmux sets `TMUX` in everything running inside it, and `TMUX_PANE` in a pane's processes but not a popup's
    fn here(&self) -> Here {
        if std::env::var_os("TMUX").is_none() {
            return Here::Outside;
        }
        match std::env::var_os("TMUX_PANE") {
            Some(p) => Here::Pane(p.to_string_lossy().into_owned()),
            None => Here::Popup,
        }
    }

    fn self_pane(&self) -> Option<String> {
        std::env::var("TMUX_PANE").ok().filter(|p| !p.is_empty())
    }

    /// `$3:`: a session target with an empty window part means its current window and pane
    fn session_pane(&self, session: &str) -> String {
        format!("{session}:")
    }

    /// `=name`: an exact match, not a prefix
    fn session_named(&self, name: &str) -> String {
        format!("={name}")
    }

    fn focus(&self, pane: &str) {
        let _ = run(&["select-window", "-t", pane, ";", "select-pane", "-t", pane]);
    }

    fn go(&self, to: &Target, from: &Viewer) -> Res<Going> {
        visit::go(to, from)
    }

    fn open(&self, o: &Open) -> Res<Opened> {
        open::open(o)
    }

    fn notify(&self, client: Option<&str>, text: &str) {
        let mut a = vec!["display-message"];
        if let Some(c) = client {
            a.extend(["-c", c]);
        }
        a.push(text);
        let _ = run(&a);
    }

    fn look_command(&self, pane: &str) -> String {
        look(std::env::var("ACA_TMUX_SOCKET").ok().as_deref(), pane)
    }

    fn ensure_keys(&self, hotkeys: &dyn Fn() -> Option<Vec<Hotkey>>) {
        keys::bind_detach(hotkeys)
    }

    fn sync_hotkeys(&self, want: &[Hotkey]) -> Vec<String> {
        keys::bind_hotkeys(want)
    }

    fn hotkey_ok(&self, k: &str) -> Res<()> {
        hotkey_ok(k)
    }
}

/// The command that prints a pane's screen, on the server `socket` names (none or empty = the default one)
fn look(socket: Option<&str>, pane: &str) -> String {
    let sock = socket.filter(|s| !s.is_empty()).map(|s| format!("-L {s} ")).unwrap_or_default();
    format!("tmux {sock}capture-pane -p -t {pane}")
}

/// A key's name in `send-keys`
fn key_name(k: Key) -> String {
    match k {
        Key::Char(c) => c.to_string(),
        Key::Enter => "Enter".into(),
        Key::Escape => "Escape".into(),
        Key::Up => "Up".into(),
        Key::Down => "Down".into(),
    }
}

/// Starts the agent in the target pane. The account's environment goes only to this one process via `respawn-pane -e`, not
/// into the tmux session's environment: `new-session -e` writes the session's environment, which every window opened in
/// the session later inherits, and switching accounts only overrides the variables it writes itself, so things like keys
/// from env_file still leak through (tested on tmux 3.7c)
fn respawn_args(target: &str, sp: &Spawn) -> Vec<String> {
    let mut a: Vec<String> = ["respawn-pane", "-k", "-t", target, "-c", sp.dir].iter().map(|x| x.to_string()).collect();
    a.extend(sp.env.iter().flat_map(|(k, v)| ["-e".to_string(), format!("{k}={v}")]));
    a.extend(sp.argv.iter().map(|x| arg(x)));
    a
}

/// The name goes last: one a person gave may hold a tab
const SESSION_FMT: &str = "#{session_id}\t#{@aca_id}\t#{pane_current_command}\t#{pane_current_path}\t#{session_name}";

fn parse_sessions(out: &str) -> Vec<SessionInfo> {
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(5, '\t').collect();
            (f.len() == 5).then(|| SessionInfo { id: f[0].into(), tag: f[1].into(), cmd: f[2].into(), path: f[3].into(), name: f[4].into() })
        })
        .collect()
}

const CLIENT_FMT: &str =
    "#{client_name}\t#{session_id}\t#{pane_id}\t#{client_activity}\t#{client_control_mode}\t#{client_termname}\t#{client_width}\t#{client_last_session}";

fn parse_clients(out: &str) -> Vec<Client> {
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(8, '\t').collect();
            (f.len() == 8).then(|| Client {
                name: f[0].into(),
                session: f[1].into(),
                pane: f[2].into(),
                activity: f[3].parse().unwrap_or(0),
                control: f[4] == "1",
                term: f[5].into(),
                width: f[6].parse().unwrap_or(0),
                last_session: f[7].into(),
            })
        })
        .collect()
}

/// Strict parser for `list-clients -F CLIENT_FMT`: rejects malformed rows instead of silently dropping them.
fn parse_clients_strict(out: &str) -> Res<Vec<Client>> {
    let mut clients = Vec::new();
    for l in out.lines() {
        let f: Vec<&str> = l.splitn(8, '\t').collect();
        let valid = f.len() == 8
            && !f[0].trim().is_empty()
            && matches!(f[4], "0" | "1")
            && (f[4] == "1" || (!f[1].trim().is_empty() && !f[2].trim().is_empty()))
            && (f[3].is_empty() || f[3].parse::<u64>().is_ok())
            && (f[6].is_empty() || f[6].parse::<u32>().is_ok());
        if !valid {
            return Err(tr!("tmux 返回了无效的客户端数据", "tmux returned invalid client data"));
        }
        clients.push(Client {
            name: f[0].into(),
            session: f[1].into(),
            pane: f[2].into(),
            activity: f[3].parse().unwrap_or(0),
            control: f[4] == "1",
            term: f[5].into(),
            width: f[6].parse().unwrap_or(0),
            last_session: f[7].into(),
        });
    }
    Ok(clients)
}

/// Strict parser for `display-message -p "#{pid}:#{start_time}"`.
fn parse_server_strict(out: &str) -> Res<String> {
    let s = out.trim();
    match s.split_once(':') {
        Some((pid, start))
            if !pid.is_empty()
                && !start.is_empty()
                && pid.chars().all(|c| c.is_ascii_digit())
                && start.chars().all(|c| c.is_ascii_digit()) =>
        {
            Ok(s.to_string())
        }
        _ => Err(tr!("tmux 返回了无效的服务标识", "tmux returned an invalid server identity")),
    }
}

/// `capture-pane` flags for a [`Shot`], after `-p`
fn shot_flags(how: Shot) -> Vec<String> {
    let mut f = vec![];
    if how.ansi {
        f.push("-e".to_string());
    }
    if how.join {
        f.push("-J".into());
    }
    if how.back > 0 {
        f.extend(["-S".into(), format!("-{}", how.back)]);
    }
    f
}

/// Where every tmux client aca starts runs from: home (`/` without one). The client that starts the server leaves the
/// server in its own directory, and once that directory is deleted (a plugin's, swapped out by an upgrade), tmux 3.8 on
/// macOS starts every new pane there instead of in its `-c` directory (`run-shell -c` still works)
fn steady_dir() -> PathBuf {
    let home = paths::home();
    if home.is_absolute() && home.is_dir() { home } else { PathBuf::from("/") }
}

/// The tmux to run: the one on `PATH`, else one in the places it is usually installed to. An aca started by a program
/// that was itself started from the Dock (a terminal's plugin) can have a `PATH` without them, and a tmux that isn't found
/// reads the same as one with no sessions: another backend would then start what already runs here
fn bin() -> &'static std::path::Path {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let usual = [paths::home().join(".local/bin"), "/opt/homebrew/bin".into(), "/usr/local/bin".into(), "/opt/local/bin".into()];
        found(std::env::var_os("PATH").as_deref(), &usual).unwrap_or_else(|| "tmux".into())
    })
}

/// `tmux` as [`bin`] runs it: the bare name when a directory of `path` has it, else its full path in the first of `usual`
/// that has it. None = in neither
fn found(path: Option<&std::ffi::OsStr>, usual: &[PathBuf]) -> Option<PathBuf> {
    let has = |dir: &PathBuf| dir.join("tmux").is_file();
    if path.is_some_and(|p| std::env::split_paths(p).any(|d| has(&d))) {
        return Some("tmux".into());
    }
    usual.iter().find(|d| has(d)).map(|d| d.join("tmux"))
}

fn cmd() -> Command {
    let mut c = Command::new(bin());
    c.current_dir(steady_dir());
    // Without a UTF-8 locale, tmux 3.8 replaces the tab separators in -F output with underscores.
    c.arg("-u");
    // A new server inherits its first client's environment. Session identity belongs only to the target pane.
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if ["ACA_SETTING_", "ACA_PLUGIN_", "ACA_ARG_", "ACA_SESSION_", "ACA_ROUTER_"].iter().any(|p| name.starts_with(p))
            || matches!(
                name.as_ref(),
                "ACA_INPUT_FILE"
                    | "ACA_INVOKED_BY"
                    | "ACA_ENV"
                    | "ACA_TOOL"
                    | "ACA_BIN"
                    | "ACA_RUN_GEN"
                    | "ACA_INSTANCE_TOKEN"
                    | "ACA_ATTEMPT_ID"
            )
        {
            c.env_remove(key);
        }
    }
    if let Some(s) = std::env::var("ACA_TMUX_SOCKET").ok().filter(|s| !s.is_empty()) {
        c.arg(format!("-L{s}"));
    }
    c.stdin(Stdio::null());
    c
}

/// A tmux command on the default server whatever `ACA_TMUX_SOCKET` says: for reading what other tools keep there
/// (agent-deck's sessions)
pub fn default_server() -> Command {
    let mut c = Command::new(bin());
    c.current_dir(steady_dir());
    c.arg("-u");
    c
}

/// A tmux command on the server this process runs in (`$TMUX`), whatever `ACA_TMUX_SOCKET` says: the tmux you're looking at
pub fn yours() -> Command {
    let mut c = Command::new(bin());
    c.current_dir(steady_dir());
    c
}

/// tmux's prefix key (`C-b`); empty when tmux isn't running
pub fn prefix() -> String {
    run(&["show-options", "-gv", "prefix"]).unwrap_or_default()
}

/// The terminals attached to aca's tmux server and their processes, (pid, client name as `switch-client -c` takes it):
/// not the control-mode clients other programs keep on it (Tern's daemon watches a session it draws the status line of
/// through one), which show nothing. None when the server isn't running
pub fn client_pids() -> Vec<(u32, String)> {
    parse_client_pids(&run(&["list-clients", "-F", "#{client_pid}\t#{client_name}\t#{client_control_mode}"]).unwrap_or_default())
}

fn parse_client_pids(out: &str) -> Vec<(u32, String)> {
    let client = |l: &str| match l.split('\t').collect::<Vec<_>>()[..] {
        [pid, name, control] if control != "1" && !name.is_empty() => Some((pid.parse().ok()?, name.to_string())),
        _ => None,
    };
    out.lines().filter_map(client).collect()
}

/// The words that attach a terminal to `target` on aca's tmux server (a pane: its window and pane become the session's
/// current ones), for another program's terminal to run: aca's Tern plugin shows a session that runs in tmux in a Tern tab
/// this way. Prefers the absolute path of tmux found via [`bin`] and `PATH` (another shell may not share aca's `PATH`),
/// on the server `ACA_TMUX_SOCKET` names
pub fn attach_words(target: &str) -> Vec<String> {
    let tmux = attach_bin(bin(), std::env::var_os("PATH").as_deref());
    attach_words_on(&tmux.to_string_lossy(), std::env::var("ACA_TMUX_SOCKET").ok().as_deref(), target)
}

/// Resolves [`bin`] to an absolute path for handing off to another shell: keeps an already-absolute path, else looks up
/// the first absolute `tmux` on `path` in `PATH` order, falling back to `resolved`
fn attach_bin(resolved: &std::path::Path, path: Option<&std::ffi::OsStr>) -> PathBuf {
    if resolved.is_absolute() {
        return resolved.to_path_buf();
    }
    let Some(path) = path else {
        return resolved.to_path_buf();
    };
    let dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    found(None, &dirs).filter(|p| p.is_absolute()).unwrap_or_else(|| resolved.to_path_buf())
}

fn attach_words_on(bin: &str, socket: Option<&str>, target: &str) -> Vec<String> {
    let mut w = vec![bin.to_string(), "-u".into()];
    if let Some(s) = socket.filter(|s| !s.is_empty()) {
        w.push(format!("-L{s}"));
    }
    w.extend(["attach-session".into(), "-t".into(), target.into()]);
    w
}

/// Runs one command: stdout on success, tmux's message on failure
pub fn run<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Res<String> {
    let o = cmd().args(args).output().map_err(|e| tr!("无法启动 tmux:{e}", "can't run tmux: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

/// Runs one tmux command with `input` piped into its stdin: stdout on success, tmux's stderr on failure.
fn run_stdin<S: AsRef<std::ffi::OsStr>>(args: &[S], input: &[u8]) -> Res<String> {
    let mut c = cmd();
    c.args(args);
    run_cmd_stdin(c, input)
}

/// Spawns `c` with piped stdin/stdout/stderr, concurrently streaming `input` into stdin while reaping the child
/// via `wait_with_output()` so >64 KB payloads never deadlock on pipe buffers and early exit (`BrokenPipe`) still
/// surfaces the child's exit status and stderr without leaving zombies.
fn run_cmd_stdin(mut c: Command, input: &[u8]) -> Res<String> {
    use std::io::Write;
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| tr!("无法启动 tmux:{e}", "can't run tmux: {e}"))?;
    let stdin = child.stdin.take();
    let (write_err, output) = std::thread::scope(|s| {
        let writer = s.spawn(move || -> std::io::Result<()> {
            if let Some(mut pipe) = stdin {
                match pipe.write_all(input) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
                    Err(e) => return Err(e),
                }
                drop(pipe);
            }
            Ok(())
        });
        let out = child.wait_with_output();
        let w = writer.join().unwrap_or(Ok(()));
        (w, out)
    });
    let o = output.map_err(|e| tr!("无法等待 tmux:{e}", "can't wait on tmux: {e}"))?;
    if o.status.success() {
        write_err.map_err(|e| tr!("无法写入 tmux 标准输入:{e}", "can't write to tmux stdin: {e}"))?;
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
        if err.is_empty() {
            Err(match write_err {
                Err(e) => tr!("无法写入 tmux 标准输入:{e}", "can't write to tmux stdin: {e}"),
                Ok(()) => tr!("tmux 退出失败", "tmux exited with error"),
            })
        } else {
            Err(err)
        }
    }
}

/// tmux treats a lone `;` and a trailing `;` as command separators; escape them in arguments passed to it
fn arg(a: &str) -> String {
    match a.strip_suffix(';') {
        Some(head) => format!("{head}\\;"),
        None => a.to_string(),
    }
}

const FMT: &str = "#{@aca_id}\t#{@aca_agent}\t#{session_id}\t#{session_name}\t#{pane_id}\t#{pane_pid}\t#{pane_current_command}\t#{pane_dead}\t#{session_attached}\t#{session_last_attached}\t#{session_activity}\t#{window_index}\t#{pane_index}\t#{pane_current_path}\t#{window_activity}\t#{window_panes}\t#{window_name}\t#{@aca_pass}\t#{pane_title}";

fn parse_pane_fields(f: &[&str], now: u64) -> Option<Pane> {
    if f.len() != 19 {
        return None;
    }
    let time = |s: &str| paths::not_future(s.parse().unwrap_or(0), now);
    let raw_attached = time(f[9]);
    let (last_attached, touched) = unpass(raw_attached, time(f[10]), f[17]);
    let revisited = revisited_after_pass(raw_attached, f[17]);
    Some(Pane {
        id: f[0].into(),
        agent: f[1] == "1",
        sid: f[2].into(),
        space: String::new(),
        session: f[3].into(),
        pane: f[4].into(),
        pid: f[5].parse().unwrap_or(0),
        cmd: f[6].into(),
        dead: f[7] == "1",
        window: f[11].parse().unwrap_or(0),
        index: f[12].parse().unwrap_or(0),
        path: f[13].into(),
        win_panes: f[15].parse().unwrap_or(1),
        win_name: f[16].into(),
        title: f[18].into(),
        seen: Attention { attached: f[8].parse().unwrap_or(0), last_attached, touched, output: time(f[14]), revisited },
    })
}

fn parse_panes(out: &str) -> Vec<Pane> {
    // tmux keeps whatever its clock said: a time from a clock glitch would read as "just now" for decades
    let now = paths::now();
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(19, '\t').collect();
            parse_pane_fields(&f, now)
        })
        .collect()
}

/// Strict parser for `list-panes -a -F FMT`: rejects malformed rows instead of silently dropping them.
fn parse_panes_strict(out: &str) -> Res<Vec<Pane>> {
    let now = paths::now();
    let mut panes = Vec::new();
    for l in out.lines() {
        let f: Vec<&str> = l.splitn(19, '\t').collect();
        let valid = f.len() == 19
            && !f[2].trim().is_empty()
            && !f[4].trim().is_empty()
            && (f[5].is_empty() || f[5].parse::<u32>().is_ok())
            && matches!(f[7], "0" | "1")
            && f[8].parse::<u32>().is_ok()
            && (f[9].is_empty() || f[9].parse::<u64>().is_ok())
            && (f[10].is_empty() || f[10].parse::<u64>().is_ok())
            && f[11].parse::<u32>().is_ok()
            && f[12].parse::<u32>().is_ok()
            && (f[14].is_empty() || f[14].parse::<u64>().is_ok())
            && f[15].parse::<u32>().is_ok();
        if !valid {
            return Err(tr!("tmux 返回了无效的窗格数据", "tmux returned invalid pane data"));
        }
        let Some(pane) = parse_pane_fields(&f, now) else {
            return Err(tr!("tmux 返回了无效的窗格数据", "tmux returned invalid pane data"));
        };
        panes.push(pane);
    }
    Ok(panes)
}

/// Whether a listing failed because no tmux server is running yet (first start or cold recovery).
fn is_no_server(err: &str) -> bool {
    let msg = err.trim().to_ascii_lowercase();
    !msg.contains('\n')
        && (msg.starts_with("no server running")
            || ((msg.starts_with("error connecting to ") || msg.starts_with("failed to connect to server"))
                && msg.contains("no such file or directory")))
}

/// tmux 3.8 can keep a server running with zero sessions (exit-empty off). Both list-panes -a and list-clients then
/// fail with "no current target". Confirm with a target-free query on the same socket before treating it as empty.
fn list_all(args: &[&str]) -> Res<String> {
    match run(args) {
        Err(err) if is_no_server(&err) => Ok(String::new()),
        Err(err) if err == "no current target" && run(&["list-sessions", "-F", "#{session_id}"]).is_ok_and(|s| s.is_empty()) => {
            Ok(String::new())
        }
        result => result,
    }
}

/// Attach to `to` from outside, passing through `via` first (the one this terminal just left): that's how tmux remembers
/// `via` as this client's previous session, so `switch-client -l` (your ^` binding) gets back to it after going in. But
/// tmux records passing through as attached and touched too, so "unread" (◐) would be lost and the auto-stop clock would
/// restart. So the same command records on `via`'s `@aca_pass` the two times from before passing through plus the moment
/// of passing (`attached/touched/passed`); when panes are read, if the last attach is this pass, the times from before it
/// are used (see [`unpass`])
pub fn attach_via(via: &str, to: &str) -> Vec<String> {
    let before = ["set-option", "-F", "-t", via, "@aca_pass", "#{session_last_attached}/#{session_activity}"];
    let after = ["set-option", "-aF", "-t", via, "@aca_pass", "/#{session_last_attached}"];
    [&before[..], &[";", "attach-session", "-t", via, ";"], &after, &[";", "switch-client", "-t", to]]
        .concat()
        .into_iter()
        .map(String::from)
        .collect()
}

/// The session has a pass recorded (`@aca_pass`) and nobody attached since: swap the attached and touched times back to
/// those from before the pass. If only the first half was recorded (attaching to `via` failed), or someone attached since,
/// go by what tmux says
fn unpass(last_attached: u64, activity: u64, pass: &str) -> (u64, u64) {
    let f: Vec<u64> = pass.split('/').map(|x| x.parse().unwrap_or(0)).collect();
    match f[..] {
        [attached, active, at] if at > 0 && at == last_attached && activity <= at => (attached, active),
        _ => (last_attached, activity),
    }
}

/// Returns `last_attached` only when `@aca_pass` recorded a pass-through (`at > 0`) and tmux later observed a strictly
/// newer attach (`last_attached > at`).
fn revisited_after_pass(last_attached: u64, pass: &str) -> u64 {
    let f: Vec<u64> = pass.split('/').map(|x| x.parse().unwrap_or(0)).collect();
    match f[..] {
        [_, _, at] if at > 0 && last_attached > at => last_attached,
        _ => 0,
    }
}

/// All panes; tmux server not running = empty
fn panes() -> Vec<Pane> {
    run(&["list-panes", "-a", "-F", FMT]).map(|o| parse_panes(&o)).unwrap_or_default()
}

/// Strict `list-panes`: normal no-server yields empty, while permission, communication, or malformed-output errors fail.
pub fn try_panes() -> Res<Vec<Pane>> {
    match list_all(&["list-panes", "-a", "-F", FMT]) {
        Ok(out) => parse_panes_strict(&out),
        Err(err) if err.is_empty() => Err(tr!("无法读取 tmux 窗格", "can't read tmux panes")),
        Err(err) => Err(tr!("无法读取 tmux 窗格:{err}", "can't read tmux panes: {err}")),
    }
}

/// Test pane_dead on the server so a concurrent respawn cannot turn cleanup into a live kill.
pub(crate) fn close_dead(pane: &str) -> Res<()> {
    let n = pane.strip_prefix('%').and_then(|s| s.parse::<u32>().ok()).ok_or_else(|| tr!("无效的窗格 {pane}", "invalid pane {pane}"))?;
    run(&["if-shell", "-F", "-t", pane, "#{pane_dead}", &format!("kill-pane -t %{n}")]).map(drop)
}

/// A live interactive (non-control) tmux client with its PID and currently displayed session and pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveClient {
    pub pid: u32,
    pub name: String,
    pub session: String,
    pub pane: String,
}

const LIVE_CLIENT_FMT: &str = "#{client_pid}\t#{client_name}\t#{session_id}\t#{pane_id}\t#{client_control_mode}";

/// Strict parser for `list-clients -F LIVE_CLIENT_FMT`: skips control clients and rejects malformed rows.
fn parse_live_clients_strict(out: &str) -> Res<Vec<LiveClient>> {
    let mut clients = Vec::new();
    for l in out.lines() {
        let f: Vec<&str> = l.split('\t').collect();
        match f.as_slice() {
            &[pid, name, session, pane, control] if matches!(control, "0" | "1") && !name.trim().is_empty() => {
                let pid: u32 = pid.parse().map_err(|_| tr!("tmux 返回了无效的客户端数据", "tmux returned invalid client data"))?;
                if control == "0" {
                    if pid == 0 || session.trim().is_empty() || pane.trim().is_empty() {
                        return Err(tr!("tmux 返回了无效的客户端数据", "tmux returned invalid client data"));
                    }
                    clients.push(LiveClient { pid, name: name.to_string(), session: session.to_string(), pane: pane.to_string() });
                }
            }
            _ => return Err(tr!("tmux 返回了无效的客户端数据", "tmux returned invalid client data")),
        }
    }
    Ok(clients)
}

/// Strict `list-clients`: normal no-server yields empty, while permission, communication, or malformed-output errors fail.
pub fn try_clients() -> Res<Vec<Client>> {
    match list_all(&["list-clients", "-F", CLIENT_FMT]) {
        Ok(out) => parse_clients_strict(&out),
        Err(err) if err.is_empty() => Err(tr!("无法读取 tmux 客户端", "can't read tmux clients")),
        Err(err) => Err(tr!("无法读取 tmux 客户端:{err}", "can't read tmux clients: {err}")),
    }
}

/// Strict `list-clients` returning live interactive clients with PID, client name, session, and pane.
pub fn try_live_clients() -> Res<Vec<LiveClient>> {
    match list_all(&["list-clients", "-F", LIVE_CLIENT_FMT]) {
        Ok(out) => parse_live_clients_strict(&out),
        Err(err) if err.is_empty() => Err(tr!("无法读取 tmux 客户端", "can't read tmux clients")),
        Err(err) => Err(tr!("无法读取 tmux 客户端:{err}", "can't read tmux clients: {err}")),
    }
}

/// Strict tmux server identity (`#{pid}:#{start_time}`).
pub fn try_server() -> Res<String> {
    let out = run(&["display-message", "-p", "#{pid}:#{start_time}"]).map_err(|err| {
        if err.is_empty() {
            tr!("无法确认 tmux 服务", "can't verify tmux server")
        } else {
            tr!("无法确认 tmux 服务:{err}", "can't verify tmux server: {err}")
        }
    })?;
    parse_server_strict(&out)
}

/// Strict single-pane lookup (`display-message -p -t at FMT`).
pub(super) fn try_pane(at: &str) -> Res<Pane> {
    let out = run(&["display-message", "-p", "-t", at, FMT])
        .map_err(|err| if err.is_empty() { tr!("找不到窗格 {at}", "pane {at} not found") } else { err })?;
    let [pane]: [Pane; 1] = parse_panes_strict(&out)?.try_into().map_err(|_| tr!("找不到窗格 {at}", "pane {at} not found"))?;
    Ok(pane)
}

/// Title → tmux session name: `.` and `:` mean something in tmux targets (`session:window.pane`), so replace them;
/// collapse whitespace into one; truncate if too long
fn safe_name(title: &str) -> String {
    let t: String = title
        .chars()
        .map(|c| match c {
            '.' | ':' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    let t: String = t.chars().take(48).collect();
    if t.is_empty() { "aca".into() } else { t }
}

/// Duplicates get ` (2)`, ` (3)` …
fn unique_name(want: &str, taken: &[String]) -> String {
    let mut name = want.to_string();
    let mut n = 2;
    while taken.contains(&name) {
        name = format!("{want} ({n})");
        n += 1;
    }
    name
}

/// Makes the session name follow the title (the agent window's name too): Moshi lists session names at the first level
/// and window names at the second
fn sync_name(id: &str, title: &str) -> Option<String> {
    let all = panes();
    let p = agent_pane(&all, id)?;
    let mut taken: Vec<String> = all.iter().filter(|x| x.sid != p.sid).map(|x| x.session.clone()).collect();
    taken.dedup();
    let name = unique_name(&safe_name(title), &taken);
    if name != p.session {
        run(&["rename-session", "-t", &p.sid, &name]).ok()?;
    }
    let _ = run(&["rename-window", "-t", &p.pane, &name]);
    Some(name)
}

/// Captures several panes' screens with one tmux command (`how`: the same flags as capturing one): same order as
/// `panes`, one chunk per pane, exactly the text capturing it alone would print; a pane that can't be captured is empty.
/// One tmux per pane would be thirty-odd processes per list refresh (measured 2026-10-14: 37 panes, 143 ms CPU; merged
/// into one, 3.6 ms)
fn capture_shots(panes: &[&str], how: Shot) -> Vec<String> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    // The mark is made up fresh every time: even if a line on the screen happens to match (this source file open), the split
    // stays right
    let mark = format!("aca-cut-{:x}-{:x}-{:x}", std::process::id(), nanos, N.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    capture_with(panes, how, &mark, |args| {
        cmd().args(args).stderr(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
    })
}

/// After each pane's capture, a `display-message -p` prints a mark line, used to split the output back up. The mark can't
/// contain `#` or `%` (display-message expands them as formats) or a trailing `;`
fn capture_args(panes: &[&str], how: Shot, mark: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![];
    for p in panes {
        if !args.is_empty() {
            args.push(";".into());
        }
        args.extend(["capture-pane", "-p"].map(String::from));
        args.extend(shot_flags(how));
        args.extend(["-t", p, ";", "display-message", "-p", "-t", p, mark].map(String::from));
    }
    args
}

/// Splits the long output at the mark lines; a last half-chunk that never got its mark doesn't count
fn split_marked(out: &str, mark: &str) -> Vec<String> {
    let (mut segs, mut cur) = (vec![], String::new());
    for l in out.split_inclusive('\n') {
        if l.trim_end_matches(['\n', '\r']) == mark {
            segs.push(std::mem::take(&mut cur));
        } else {
            cur.push_str(l);
        }
    }
    segs
}

/// If one pane can't be captured (just closed), tmux stops there and doesn't run the rest: record that pane as empty and
/// carry on from the next. Each round moves at least one pane forward, so even if none can be captured it's one process
/// per pane (same as before)
fn capture_with(panes: &[&str], how: Shot, mark: &str, mut run: impl FnMut(&[String]) -> String) -> Vec<String> {
    let mut got: Vec<String> = Vec::with_capacity(panes.len());
    while got.len() < panes.len() {
        let rest = &panes[got.len()..];
        let segs = split_marked(&run(&capture_args(rest, how, mark)), mark);
        let whole = segs.len() >= rest.len();
        got.extend(segs.into_iter().take(rest.len()));
        if !whole {
            got.push(String::new());
        }
    }
    got
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::plain_lines;

    #[test]
    fn tmux_is_found_outside_path_and_run_by_name_when_on_it() {
        let dir = std::env::temp_dir().join(format!("aca-tmux-bin-{}", std::process::id()));
        let (on_path, usual, empty) = (dir.join("a"), dir.join("b"), dir.join("c"));
        for d in [&on_path, &usual, &empty] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(usual.join("tmux"), "").unwrap();
        let path = |dirs: &[&PathBuf]| std::env::join_paths(dirs.iter().map(|d| d.as_path())).unwrap();
        // A Dock program's PATH has no tmux: the one where it is usually installed, by its full path
        assert_eq!(found(Some(&path(&[&empty])), &[empty.clone(), usual.clone()]), Some(usual.join("tmux")));
        assert_eq!(found(None, std::slice::from_ref(&usual)), Some(usual.join("tmux")));
        // On PATH: by name, as before
        std::fs::write(on_path.join("tmux"), "").unwrap();
        assert_eq!(found(Some(&path(&[&empty, &on_path])), std::slice::from_ref(&usual)), Some(PathBuf::from("tmux")));
        // Nowhere
        assert_eq!(found(Some(&path(&[&empty])), std::slice::from_ref(&empty)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clients_are_the_terminals_not_the_control_mode_ones_a_program_keeps() {
        let out = "4101\t/dev/ttys003\t0\n4202\t/dev/ttys009\t1\nbad line\n4303\t\t0\n";
        assert_eq!(parse_client_pids(out), vec![(4101, "/dev/ttys003".to_string())]);
        assert!(parse_client_pids("").is_empty());
    }

    #[test]
    fn attaching_from_another_terminal_goes_to_the_pane_on_aca_s_server() {
        assert_eq!(attach_words_on("tmux", None, "%12"), ["tmux", "-u", "attach-session", "-t", "%12"]);
        assert_eq!(attach_words_on("/opt/homebrew/bin/tmux", Some(""), "%3"), ["/opt/homebrew/bin/tmux", "-u", "attach-session", "-t", "%3"]);
        assert_eq!(attach_words_on("tmux", Some("lab"), "%3"), ["tmux", "-u", "-Llab", "attach-session", "-t", "%3"]);
    }

    #[test]
    fn attaching_from_another_terminal_prefers_absolute_tmux_from_path_in_order() {
        let dir = std::env::temp_dir().join(format!("aca-tmux-attach-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (first, second, usual, empty) = (dir.join("first"), dir.join("second"), dir.join("usual"), dir.join("empty"));
        for d in [&first, &second, &usual, &empty] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(first.join("tmux"), "").unwrap();
        std::fs::write(second.join("tmux"), "").unwrap();
        std::fs::write(usual.join("tmux"), "").unwrap();
        let path = |dirs: &[&PathBuf]| std::env::join_paths(dirs.iter().map(|d| d.as_path())).unwrap();

        // On PATH: bin()/found() keeps bare "tmux", while attach handoff resolves the first PATH hit's absolute path
        let on_path = path(&[&empty, &first, &second]);
        let resolved = found(Some(&on_path), std::slice::from_ref(&usual)).unwrap_or_else(|| "tmux".into());
        assert_eq!(resolved, PathBuf::from("tmux"));
        let tmux = attach_bin(&resolved, Some(&on_path));
        assert_eq!(tmux, first.join("tmux"));
        let want = first.join("tmux").to_string_lossy().into_owned();
        assert_eq!(
            attach_words_on(&tmux.to_string_lossy(), Some("lab"), "%7"),
            [want.as_str(), "-u", "-Llab", "attach-session", "-t", "%7"]
        );
        let reversed = path(&[&second, &first]);
        assert_eq!(attach_bin(&resolved, Some(&reversed)), second.join("tmux"));

        // Missing from PATH: keeps the absolute fallback from usual
        let off_path = path(&[&empty]);
        let from_usual = found(Some(&off_path), std::slice::from_ref(&usual)).unwrap_or_else(|| "tmux".into());
        assert_eq!(attach_bin(&from_usual, Some(&off_path)), usual.join("tmux"));

        // Nowhere: falls back to bare "tmux"
        let missing = found(Some(&off_path), std::slice::from_ref(&empty)).unwrap_or_else(|| "tmux".into());
        assert_eq!(attach_bin(&missing, Some(&off_path)), PathBuf::from("tmux"));
        assert_eq!(attach_bin(&missing, None), PathBuf::from("tmux"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_follow_titles_but_stay_addressable() {
        assert_eq!(safe_name("修登录 bug"), "修登录 bug");
        assert_eq!(safe_name("  fix v1.2:  auth\t\n"), "fix v1_2_ auth");
        assert_eq!(safe_name(""), "aca");
        assert_eq!(safe_name(&"长".repeat(80)).chars().count(), 48);
        let taken = vec!["a".to_string(), "a (2)".to_string()];
        assert_eq!(unique_name("a", &taken), "a (3)");
        assert_eq!(unique_name("b", &taken), "b");
    }

    #[test]
    fn a_pane_title_may_contain_tabs_and_the_agent_pane_wins() {
        let out = "ab12\t\t$1\t标题\t%3\t100\tzsh\t0\t0\t\t5\t1\t0\t/p\t6\t2\tzsh\t\tshell\n\
                   ab12\t1\t$1\t标题\t%2\t99\tnode\t0\t1\t7\t5\t0\t0\t/p\t6\t2\tzsh\t\t✳ 带\t制表符\n\
                   \t\t$2\t别的\t%9\t1\tzsh\t1\t0\t\t5\t0\t0\t/\t\t1\tzsh\t\t\n";
        let v = parse_panes(out);
        assert_eq!(v.len(), 3);
        let a = agent_pane(&v, "ab12").unwrap();
        assert_eq!((a.pane.as_str(), a.title.as_str(), a.seen.attached, a.seen.last_attached), ("%2", "✳ 带\t制表符", 1, 7));
        assert!(v[2].dead && v[2].id.is_empty());
        // None marked @aca_agent: the pane with the lowest index
        let mut w = v.clone();
        w[1].agent = false;
        assert_eq!(agent_pane(&w, "ab12").unwrap().pane, "%2");
        assert!(agent_pane(&v, "nope").is_none());
    }

    #[test]
    fn pane_times_from_a_clock_glitch_read_as_unknown() {
        // tmux recorded window_activity 2099-11-24 while the clock flickered; the other two are ordinary
        let v = parse_panes("ab12\t1\t$1\t标题\t%2\t99\tnode\t0\t0\t1795424930\t1795424930\t0\t0\t/p\t4099134904\t1\tzsh\t\t✳ 标题\n");
        assert_eq!((v[0].seen.output, v[0].seen.touched, v[0].seen.last_attached), (0, 1795424930, 1795424930));
    }

    #[test]
    fn a_pass_on_the_way_to_another_session_is_not_an_attach() {
        let row = |last: u64, active: u64, pass: &str| {
            let v = parse_panes(&format!("ab12\t1\t$1\t标题\t%2\t99\tnode\t0\t0\t{last}\t{active}\t0\t0\t/p\t6\t1\tzsh\t{pass}\t✳ 标题\n"));
            (v[0].seen.last_attached, v[0].seen.touched)
        };
        // Before the pass: attached at 40, touched at 45; passed at 50 and nobody came since: still 40, 45
        assert_eq!(row(50, 50, "40/45/50"), (40, 45));
        // Never attached (tmux gives empty)
        assert_eq!(row(50, 50, "/45/50"), (0, 45));
        // Attached again after the pass (60): go by what tmux says
        assert_eq!(row(60, 61, "40/45/50"), (60, 61));
        // Attaching to via failed, only the first half recorded; nothing recorded
        assert_eq!(row(50, 50, "40/45"), (50, 50));
        assert_eq!(row(50, 50, ""), (50, 50));
        // Pass through one, then the one to go into, in the same command
        let a = attach_via("$3", "$7").join(" ");
        assert!(a.contains("attach-session -t $3 ;") && a.ends_with("switch-client -t $7"), "{a}");
    }

    #[test]
    fn each_way_of_capturing_keeps_its_tmux_flags() {
        let f = |ansi, join, back| shot_flags(Shot { ansi, join, back }).join(" ");
        // The screen as text; with colors; a plugin's text (joined, with scrollback); full-screen reading (all three)
        assert_eq!((f(false, false, 0), f(true, false, 0)), (String::new(), "-e".to_string()));
        assert_eq!((f(false, true, 10000), f(true, true, 3000)), ("-J -S -10000".to_string(), "-e -J -S -3000".to_string()));
    }

    #[test]
    fn clients_and_keys_read_and_written_the_tmux_way() {
        let out = "/dev/ttys003\t$1\t%2\t1700\t0\txterm-kitty\t180\t修\t登录\n/dev/ttys004\t$2\t%5\t\t1\t\t\t\nbroken\n";
        let v = parse_clients(out);
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].name.as_str(), v[0].pane.as_str(), v[0].activity, v[0].width), ("/dev/ttys003", "%2", 1700, 180));
        // The last session's name may hold a tab; a control client is marked
        assert_eq!((v[0].last_session.as_str(), v[0].control, v[1].control, v[1].activity), ("修\t登录", false, true, 0));
        let names: Vec<String> = [Key::Char('2'), Key::Char('y'), Key::Enter, Key::Escape, Key::Up, Key::Down].map(key_name).into();
        assert_eq!(names, ["2", "y", "Enter", "Escape", "Up", "Down"]);
    }

    #[test]
    fn another_agent_is_told_how_to_look_at_a_pane_on_the_same_server() {
        assert_eq!(look(None, "%7"), "tmux capture-pane -p -t %7");
        assert_eq!(look(Some(""), "%7"), "tmux capture-pane -p -t %7");
        assert_eq!(look(Some("aca-e2e-1"), "%7"), "tmux -L aca-e2e-1 capture-pane -p -t %7");
    }

    #[test]
    fn a_trailing_semicolon_is_not_a_tmux_separator() {
        assert_eq!(arg(";"), "\\;");
        assert_eq!(arg("echo hi;"), "echo hi\\;");
        assert_eq!(arg("a;b"), "a;b");
    }

    #[test]
    fn many_panes_are_captured_by_one_tmux_and_a_pane_that_is_gone_costs_one_more() {
        let words = |a: &[String]| a.join(" ");
        assert_eq!(
            words(&capture_args(&["%1", "%2"], Shot { ansi: true, ..Shot::default() }, "CUT")),
            "capture-pane -p -e -t %1 ; display-message -p -t %1 CUT ; capture-pane -p -e -t %2 ; display-message -p -t %2 CUT"
        );
        assert_eq!(words(&capture_args(&["%1"], Shot::default(), "CUT")), "capture-pane -p -t %1 ; display-message -p -t %1 CUT");
        // A chunk is exactly what capturing that pane alone prints; an empty screen is a chunk too; a last half-chunk that never
        // got its mark doesn't count; other marks are just a line of text on the screen
        assert_eq!(split_marked("a\n  b  \n\nCUT\n\nCUT\nCUT-old\nCUT\n半段\n", "CUT"), ["a\n  b  \n\n", "\n", "CUT-old\n"]);
        assert_eq!(plain_lines("a  \n\n b\n\n\n"), ["a", "", " b"]);

        // A fake tmux: runs commands one by one and stops at a pane it can't capture, skipping the rest
        let screen = |p: &str| match p {
            "%1" => Some("一\n"),
            "%3" => Some("\n"),
            "%4" => Some("四\n"),
            _ => None,
        };
        let fake = |calls: &mut Vec<usize>, args: &[String]| {
            calls.push(args.iter().filter(|a| *a == "capture-pane").count());
            let mut out = String::new();
            for c in args.split(|a| a == ";") {
                match (c[0].as_str(), c.last().unwrap().as_str()) {
                    ("capture-pane", p) => match screen(p) {
                        Some(s) => out.push_str(s),
                        None => break,
                    },
                    (_, mark) => out.push_str(&format!("{mark}\n")),
                }
            }
            out
        };
        let mut calls = vec![];
        assert_eq!(capture_with(&["%1", "%2", "%3", "%4"], Shot::default(), "CUT", |a| fake(&mut calls, a)), ["一\n", "", "\n", "四\n"]);
        // All there: one process; %2 gone: the second half of the call before it was wasted, so go again from %3
        assert_eq!(calls, [4, 2]);
        let mut calls = vec![];
        assert_eq!(capture_with(&["%1", "%3", "%4"], Shot::default(), "CUT", |a| fake(&mut calls, a)).len(), 3);
        assert_eq!(calls, [3]);
        // No pane can be captured (tmux gone): one call per pane, so it can't loop forever; no panes, no tmux
        let mut calls = vec![];
        assert_eq!(capture_with(&["%8", "%9"], Shot::default(), "CUT", |a| fake(&mut calls, a)), ["", ""]);
        assert_eq!(calls, [2, 1]);
        assert!(capture_with(&[], Shot::default(), "CUT", |_| panic!("起了 tmux")).is_empty());
    }

    #[test]
    fn strict_client_and_server_parsers_reject_malformed_rows() {
        let valid = "/dev/ttys003\t$1\t%2\t1700\t0\txterm-kitty\t180\tprev\n/dev/ttys004\t\t\t\t1\t\t\t\n";
        let clients = parse_clients_strict(valid).unwrap();
        assert_eq!(clients.len(), 2);
        assert_eq!((clients[0].name.as_str(), clients[0].session.as_str(), clients[0].pane.as_str()), ("/dev/ttys003", "$1", "%2"));
        assert!(clients[1].control);
        assert!(parse_clients_strict("").unwrap().is_empty());
        assert!(parse_clients_strict("broken\n").is_err());
        assert!(parse_clients_strict("/dev/ttys003\t\t%2\t1700\t0\txterm\t80\t\n").is_err());
        assert!(parse_clients_strict("/dev/ttys003\t$1\t%2\t1700\t2\txterm\t80\t\n").is_err());
        assert_eq!(parse_server_strict("1234:1700000000\n").unwrap(), "1234:1700000000");
        assert!(parse_server_strict(":").is_err());
        assert!(parse_server_strict("abc:1700000000").is_err());
    }

    #[test]
    fn strict_live_client_parser_skips_control_and_rejects_malformed_rows() {
        let valid = "4242\t/dev/ttys003\t$1\t%2\t0\n5555\t/dev/ttys004\t\t\t1\n";
        let live = parse_live_clients_strict(valid).unwrap();
        assert_eq!(live, [LiveClient { pid: 4242, name: "/dev/ttys003".into(), session: "$1".into(), pane: "%2".into() }]);
        assert!(parse_live_clients_strict("").unwrap().is_empty());
        assert!(parse_live_clients_strict("0\t/dev/ttys003\t$1\t%2\t0\n").is_err());
        assert!(parse_live_clients_strict("4242\t/dev/ttys003\t\t%2\t0\n").is_err());
        assert!(parse_live_clients_strict("4242\t/dev/ttys003\t$1\t\t0\n").is_err());
        assert!(parse_live_clients_strict("4242\t/dev/ttys003\t$1\t%2\t2\n").is_err());
        assert!(parse_live_clients_strict("broken\n").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn run_cmd_stdin_streams_over_64kb_without_deadlock_and_surfaces_early_exit_stderr() {
        let big = "A".repeat(128 * 1024);
        let mut cat = Command::new("/bin/cat");
        cat.env_clear();
        let echoed = run_cmd_stdin(cat, big.as_bytes()).unwrap();
        assert_eq!(echoed.len(), big.len());
        assert_eq!(echoed, big);

        // Early non-zero exit while writing >64 KB triggers BrokenPipe on the writer thread;
        // `run_cmd_stdin` must reap the child and return the child's stderr rather than hanging or masking it.
        let mut fail = Command::new("/bin/sh");
        fail.args(["-c", "echo 'simulated buffer limit exceeded' >&2; exit 1"]);
        let err = run_cmd_stdin(fail, big.as_bytes()).unwrap_err();
        assert!(err.contains("simulated buffer limit exceeded"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn paste_with_guard_handles_empty_text_without_no_buffer_and_streams_large_payload() {
        let name = "backend::tmux::tests::paste_with_guard_handles_empty_text_without_no_buffer_and_streams_large_payload";
        if std::env::var_os("ACA_UNIT_TMUX_PASTE_GUARD").is_none() {
            if Command::new(bin()).arg("-V").output().is_err() {
                return;
            }
            let sock = format!("aca-unit-pg-{}", paths::short_id());
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("ACA_UNIT_TMUX_PASTE_GUARD", "1")
                .env("ACA_TMUX_SOCKET", &sock)
                .output()
                .unwrap();
            let _ = Command::new(bin()).args(["-L", &sock, "kill-server"]).output();
            assert!(
                out.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let dir = std::env::temp_dir().join(format!("aca-unit-pg-dir-{}", paths::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let typed = dir.join("typed.txt");
        let pane = run(&[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "/bin/sh",
            "-c",
            &format!("stty raw -echo; exec /bin/cat > '{}'", typed.display()),
        ])
        .unwrap()
        .trim()
        .to_string();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !typed.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));

        // 0-byte text: must invoke `before_emit` and succeed without triggering tmux `no buffer` error.
        let mut called = false;
        Tmux.paste_with_guard(&pane, Paste::Text(""), &mut || {
            called = true;
            Ok(())
        })
        .unwrap();
        assert!(called, "before_emit must still run on 0-byte Paste::Text");
        let abort_err = Tmux
            .paste_with_guard(&pane, Paste::Text(""), &mut || Err("acl_aborted".into()))
            .unwrap_err();
        assert_eq!(abort_err, GuardedPasteError::Aborted("acl_aborted".into()));

        // Large payload (>64 KB) streamed through `load-buffer -`: arrives intact with zero truncation.
        let payload = format!("START-{}-END", "Z".repeat(65 * 1024));
        let mut promoted = false;
        Tmux.paste_with_guard(&pane, Paste::Text(&payload), &mut || {
            promoted = true;
            Ok(())
        })
        .unwrap();
        assert!(promoted);
        let wait_end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < wait_end {
            if std::fs::read(&typed).is_ok_and(|b| b.len() >= payload.len()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let got = std::fs::read_to_string(&typed).unwrap_or_default();
        assert!(got.contains("START-") && got.contains("-END") && got.len() >= payload.len(), "got {} bytes", got.len());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
