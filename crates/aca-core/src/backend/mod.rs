//! The session backend: what holds the sessions and their panes, behind one interface. aca only keeps records on top.
//!
//! tmux is the default (`backend/tmux`); Rex is the other one (`backend/rex`). Handles (session and pane ids) are opaque and
//! only ever handed back to the backend that gave them out, and how aca's marks are kept on a session is the backend's
//! business.
//!
//! Callers ask [`get`] for the backend in use: `ACA_BACKEND`, else `[backend] kind` in config.toml (`"auto"` or unset
//! detects the enclosing terminal via `$TMUX`, `$TERN_PANE`, `$REX_BLOCK`), else tmux ([`chosen_with`]).
//! This module is in the same layer as `config`, which already uses it: it reads that one key itself, through `paths`.

pub mod again;
pub mod rex;
pub mod route;
pub mod tern;
pub mod tmux;

use std::path::Path;

pub use crate::key::Key;
pub use tmux::session_id_var;
use crate::paths::Res;
use crate::t;

/// A pane as aca sees it, plus a few things about its session and window. Filled in by the backend: who it belongs to
/// (`id`, `agent`) comes from wherever that backend keeps aca's marks
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pane {
    /// The aca session it belongs to: empty = not created or adopted by aca
    pub id: String,
    /// The pane the agent is in
    pub agent: bool,
    /// Handle of its session, for commands (tmux: `$3`; Rex: the tab, `window:…`)
    pub sid: String,
    /// Handle of what holds its session, for a backend that nests them (Rex: the Rex session the tab is in, `session:…`); empty
    /// for tmux, where a session stands on its own
    pub space: String,
    /// Its session's name (the title)
    pub session: String,
    /// Handle of the pane itself, for commands (tmux: `%12`)
    pub pane: String,
    pub pid: u32,
    pub cmd: String,
    /// The program exited and the pane stays with its last screen
    pub dead: bool,
    /// Where it sits: window number and pane number in the window
    pub window: u32,
    pub index: u32,
    pub path: String,
    /// How many panes this window has (>1 = split) and the window name
    pub win_panes: u32,
    pub win_name: String,
    /// The pane title the program writes itself (Claude puts a spinner at the front while working)
    pub title: String,
    pub seen: Attention,
}

/// What the backend knows about people looking at a pane's session: unread marks and stopping idle sessions go by these.
/// A time of 0 = not known
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Attention {
    /// How many terminals are attached to the session now
    pub attached: u32,
    /// When it was last attached and last touched (just passing through on the way to another doesn't count)
    pub last_attached: u64,
    pub touched: u64,
    /// When this pane's window last had output (`touched` is when someone last touched the session, not output)
    pub output: u64,
    /// Confirmed revisit timestamp after a tmux `@aca_pass` pass-through was superseded by a strictly later attach (`0` = none)
    pub revisited: u64,
}

/// How to capture a pane's screen
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Shot {
    /// With colors and other escape sequences
    pub ansi: bool,
    /// Lines the backend wrapped itself joined back into one
    pub join: bool,
    /// How many lines of history above the screen to include (0 = the screen only)
    pub back: u32,
}

/// A terminal looking at a session (tmux: a client)
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Client {
    /// Its name, for commands (tmux: `/dev/ttys003`)
    pub name: String,
    /// Handles of the session and pane it shows
    pub session: String,
    pub pane: String,
    /// When a key was last pressed in it (aca's own typing and pasting don't count)
    pub activity: u64,
    /// A control client (another program driving the backend), not a person
    pub control: bool,
    /// Its terminal type (`xterm-kitty`) and width in columns
    pub term: String,
    pub width: u32,
    /// The session it showed before this one (by name)
    pub last_session: String,
}

/// One row per session
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionInfo {
    /// Handle, for commands
    pub id: String,
    pub name: String,
    /// The aca session it is (empty = not aca's)
    pub tag: String,
    /// What runs in its current pane, and where
    pub cmd: String,
    pub path: String,
}

/// The session (and in it the pane) someone goes into
pub struct Target<'a> {
    pub session: &'a str,
    pub pane: Option<&'a str>,
}

/// Who goes in, and how. Each flag keeps one way of going in as it was
#[derive(Clone, Copy, Debug, Default)]
pub struct Viewer<'a> {
    /// Which terminal (None = the one this process runs in)
    pub client: Option<&'a str>,
    /// Remember the way back (the list in a plain terminal): going back from the session lands on the one left before
    pub trail: bool,
    /// The caller keeps running and only moves `client` along (the side panel following the highlight)
    pub stay: bool,
    /// The caller would rather hand its process over than wait (`aca attach` typed in a terminal)
    pub exec: bool,
    /// A failed move isn't the caller's error: it carries on either way (the list quits right after)
    pub quiet: bool,
}

pub enum Going {
    /// That terminal shows it now
    Shown,
    /// This terminal has to be handed over: run it once the screen is given up
    Foreground(Box<dyn Visit>),
}

/// Going into a session in this very terminal, and coming back
pub trait Visit {
    /// Goes in; returns once back, with the handle of the session it ended in (empty when not known)
    fn run(&self) -> Result<String, Unvisited>;
    /// Hands this process over to going in; returns only when that couldn't start
    fn exec(&self) -> std::io::Error;
    /// Once the caller has its screen again: records the way back (`left` is what [`Visit::run`] gave)
    fn back(&self, left: &str);
}

#[derive(Debug, PartialEq)]
pub enum Unvisited {
    /// It started but didn't get in (the session is gone)
    Refused,
    /// It couldn't start at all
    Failed(String),
}

/// What a new session runs in its agent pane
pub struct New<'a> {
    /// Its title: the session is named after it
    pub title: &'a str,
    /// The aca session it is: marked on it, so it's found again whatever its name becomes
    pub id: &'a str,
    /// The group it's registered in (empty: none), for a backend that opens a group's sessions together and finds where by
    /// the group's name (Tern)
    pub group: &'a str,
    pub run: Spawn<'a>,
}

/// A program started in a pane: in this directory, with these variables for it alone (not for the session around it)
pub struct Spawn<'a> {
    pub dir: &'a str,
    pub env: &'a [(String, String)],
    pub argv: &'a [String],
}

/// Which of aca's marks [`Backend::unmark`] takes off
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unmark {
    /// Taking it over failed half way: just the marks [`Backend::mark`] put on
    Undo,
    /// Letting go of it: also keeping its pane after its program exits
    Release,
}

/// What to paste
#[derive(Clone, Copy)]
pub enum Paste<'a> {
    Text(&'a str),
    /// The bytes of a file, for text too long to pass as an argument
    File(&'a Path),
}

/// Why [`Backend::paste`] didn't paste
#[derive(Debug, PartialEq)]
pub enum PasteError {
    /// The pane is in a mode of the backend's own (scrolling back) and won't leave it
    InMode,
    Failed(String),
}

/// Why [`Backend::paste_with_guard`] didn't paste
#[derive(Debug, PartialEq)]
pub enum GuardedPasteError {
    /// The pane is in a mode of the backend's own (scrolling back) and won't leave it
    InMode,
    /// The caller's `before_emit` guard aborted the paste before any bytes reached the pane.
    Aborted(String),
    Failed(String),
}

/// Where this process is being looked at from
#[derive(Clone, Debug, PartialEq)]
pub enum Here {
    /// A plain terminal, outside the backend
    Outside,
    /// A pane of the backend
    Pane(String),
    /// A popup over a pane
    Popup,
}

/// What [`Backend::open`] opens, where, and what runs in it
pub struct Open<'a> {
    pub place: Place<'a>,
    /// Empty = the backend's default
    pub dir: &'a str,
    pub env: &'a [(String, String)],
    pub run: Program<'a>,
    /// What the caller wants back
    pub want: Want,
    /// A shell of the person's own beside this session: it doesn't carry the session's identity (its agent's session ids)
    pub own: Option<&'a str>,
}

pub enum Place<'a> {
    /// A new backend session with a first terminal. This does not register an ACA agent.
    Session { name: &'a str },
    /// Covers the screen of terminal `client` (None = the current one); closing it brings you back
    Popup { client: Option<&'a str>, title: Option<&'a str>, size: Size<'a> },
    /// Beside a pane: `side` = left / right, else above / below; `share` = how much of the space it takes; `zoom` = fills the
    /// window until it closes
    Split { beside: &'a str, side: bool, share: Option<&'a str>, zoom: bool },
    /// A new window in a session
    Window { session: &'a str, name: Option<&'a str> },
}

pub enum Size<'a> {
    Full,
    /// This many columns on the right, full height
    Right(u16),
    /// Width and height as the backend takes them (`80%`)
    Of(&'a str, &'a str),
}

pub enum Program<'a> {
    /// The person's shell
    Shell,
    Argv(&'a [String]),
    /// One shell command line
    Line(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Want {
    /// Run it in this terminal's foreground and give back the exit status
    Code,
    /// The new pane's handle
    Pane,
    /// Just open it; a failure comes back as the backend's message
    Done,
}

#[derive(Debug, PartialEq)]
pub enum Opened {
    Code(i32),
    Pane(String),
    Done,
}

/// A key aca wants bound, and what pressing it runs
#[derive(Clone, Debug, PartialEq)]
pub struct Hotkey {
    /// As written in config.toml and plugin manifests (for now tmux key names: `C-]`, `prefix b`)
    pub key: String,
    /// The shell command, words already quoted
    pub run: String,
    /// What the backend appends about where the key was pressed, in this order
    pub fill: Vec<Fill>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fill {
    /// `--session <the aca session>`
    Session,
    /// `--client <the terminal>`
    Client,
    /// `--pane <the pane>`
    Pane,
}

/// Every hotkey command carries it: "aca bound this" is recognized by it. An `aca plugin pane …` you bound by hand doesn't
/// have it, so it won't be taken for aca's and unbound
pub const HOTKEY_MARK: &str = "--hotkey";

/// Checks that a pane root and its foreground job still lead to the expected agent.
pub type VerifyAgent = fn(root: u32, foreground: Option<u32>, agent: u32) -> bool;

pub trait Backend: Send + Sync {
    /// Which backend this is: "tmux" / "rex" / "tern"
    fn kind(&self) -> &'static str;

    // Reading
    /// Every pane, with what aca marked on it; no server running = empty
    fn panes(&self) -> Vec<Pane>;
    /// The pid of `pane`'s program when [`Backend::panes`] gives none (0): Tern lists none for a block no aca session runs in,
    /// and asks for each on its own. For what goes by the processes in such panes (`aca adopt`). Default: the pane's
    fn pid_of(&self, pane: &Pane) -> u32 {
        pane.pid
    }
    /// Whether a session could be started here now, else why not (its server doesn't answer). Asked before a session is
    /// stopped somewhere else to be brought here ([`crate::session::take`]): `panes` reads the same as "nothing runs"
    fn reachable(&self) -> Res<()> {
        Ok(())
    }
    /// Which server holds the sessions, the same until it's restarted (the machine restarting, tmux killed): None when none is
    /// running, or the backend can't tell
    fn server(&self) -> Option<String> {
        None
    }
    /// One pane: a pane handle, or the handle for a session's current pane ([`Backend::session_pane`]); the backend's message
    /// when it can't be read
    fn pane(&self, at: &str) -> Res<Pane>;
    /// One row per session
    fn sessions(&self) -> Vec<SessionInfo>;
    /// Every terminal looking at a session. Default: none known
    fn clients(&self) -> Vec<Client> {
        vec![]
    }
    /// One of them; None = the one this process is in. Default: none known
    fn client(&self, _name: Option<&str>) -> Option<Client> {
        None
    }
    /// The text on one pane's screen as the backend prints it; empty when it can't be captured
    fn capture(&self, pane: &str, how: Shot) -> String;
    /// Several panes' screens in one round trip: same order as `panes`, one chunk per pane, each exactly what capturing it
    /// alone prints; a pane that can't be captured is empty
    fn capture_many(&self, panes: &[&str], how: Shot) -> Vec<String>;

    // Starting and stopping
    /// Creates a session named after the title, marked as aca's `id`, with the agent running in it: all or nothing, so a
    /// session never exists half set up. Returns its name
    fn create(&self, new: &New) -> Res<String>;
    /// Starts a session's agent again where its pane is: in place ([`Backend::respawn`]). A backend that can't start a
    /// program in a pane that's there (Tern: the session gets a new tab, the old one goes) has the title and the group to
    /// open it by
    fn respawn_as(&self, pane: &str, new: &New) -> Res<()> {
        self.respawn(pane, Some(&new.run))
    }
    /// Starts a program in this pane in place of what's there; None = its own command again. Default: can't
    fn respawn(&self, _pane: &str, _run: Option<&Spawn>) -> Res<()> {
        Err(unsupported(self.kind()))
    }
    /// The pane stays with its last screen once its program exits. Default: nothing to do (the backend keeps it already, or
    /// can't)
    fn keep_on_exit(&self, _pane: &str) -> Res<()> {
        Ok(())
    }
    fn kill_pane(&self, pane: &str) -> Res<()>;
    fn kill_session(&self, session: &str) -> Res<()>;
    /// Whether an aca-opened session owns its whole container/tab (e.g. Tern), so releasing it should still sweep
    /// sibling split blocks even if the agent block auto-closed on exit. Default: false.
    fn owns_whole_tab(&self) -> bool {
        false
    }
    /// Whether removing/archiving a live session must confirm the process stopped first and release via
    /// [`Backend::release_session_pane`] instead of killing the whole backend session blindly. Default: false.
    fn releases_on_kill(&self) -> bool {
        false
    }
    /// Called right after `session::stop` / `session::stop_idle` halts the session's process. Default: keep pane open.
    fn close_after_stop(&self, _id: &str, _sid: &str, _pane: &str, _was_dead: bool) -> Res<()> {
        Ok(())
    }
    /// Releases the backend surface owned by session `id` (`sid` + `pane`) during handover or history retirement.
    /// Default: closes `pane` only.
    fn release_session_pane(&self, _id: &str, _sid: &str, pane: &str) -> Res<()> {
        self.kill_pane(pane)
    }
    /// The session's name (and its agent window's) follows the title; None when it isn't running. Returns the name.
    /// Default: never renamed (None)
    fn rename(&self, _id: &str, _title: &str) -> Option<String> {
        None
    }
    /// Renames a pane/tab directly by its pane handle (used for unregistered tabs when supported). Default: unsupported.
    fn rename_pane(&self, _pane: &str, _title: &str) -> Res<()> {
        Err(unsupported(self.kind()))
    }
    /// Marks a session aca didn't start as aca's `id`, with its agent in `pane`. `agent` is the agent's own process (the pane's
    /// when it wasn't recognized): a backend that keeps no marks on its panes (Tern) goes by it to tell while it runs.
    /// Default: can't
    fn mark(&self, _session: &str, _pane: &str, _id: &str, _agent: u32) -> Res<()> {
        Err(unsupported(self.kind()))
    }
    /// Backends that report both PIDs can recheck the agent just before writing its claim.
    fn mark_checked(&self, session: &str, pane: &str, id: &str, agent: u32, _verify: VerifyAgent) -> Res<()> {
        self.mark(session, pane, id, agent)
    }
    /// Default: can't
    fn unmark(&self, _session: &str, _pane: &str, _how: Unmark) -> Res<()> {
        Err(unsupported(self.kind()))
    }

    // Typing
    /// Pastes into the pane's input box as one paste (several lines aren't taken as sending), without pressing Enter
    fn paste(&self, pane: &str, what: Paste) -> Result<(), PasteError>;
    /// Pastes into the pane's input box, running `before_emit` right at the output boundary before any bytes reach the
    /// pane (after backend mode checks and buffer staging). If `before_emit` returns `Err(e)`, any staged buffer is
    /// discarded and `Err(GuardedPasteError::Aborted(e))` is returned with zero bytes written to the pane.
    fn paste_with_guard(
        &self,
        pane: &str,
        what: Paste,
        before_emit: &mut dyn FnMut() -> Res<()>,
    ) -> Result<(), GuardedPasteError> {
        before_emit().map_err(GuardedPasteError::Aborted)?;
        self.paste(pane, what).map_err(|e| match e {
            PasteError::InMode => GuardedPasteError::InMode,
            PasteError::Failed(s) => GuardedPasteError::Failed(s),
        })
    }
    fn keys(&self, pane: &str, keys: &[Key]) -> Res<()>;
    /// Pastes into the pane's input box and presses Enter. Default: [`Backend::paste`], 150ms, then Enter as a key: Claude
    /// swallows an Enter right after a bracketed paste as part of the paste
    fn paste_and_enter(&self, pane: &str, what: Paste) -> Res<()> {
        self.paste(pane, what).map_err(said)?;
        std::thread::sleep(std::time::Duration::from_millis(150));
        self.keys(pane, &[Key::Enter])
    }
    /// Whether you're typing in this pane right now, within the last `secs` seconds. Default: a terminal is looking at it, and
    /// that terminal's last key press was within `secs` seconds ([`Backend::clients`]). The last key press only changes with
    /// real key presses in the terminal; aca's own keys and pastes don't change it (tested with tmux 2026-10-08)
    fn typing(&self, pane: &str, secs: u64) -> bool {
        let now = crate::paths::now();
        self.clients().iter().any(|c| c.pane == pane && now.saturating_sub(c.activity) < secs)
    }

    // The person and their screen
    /// Where this process is being looked at from
    fn here(&self) -> Here;
    /// The pane this process was started in, if it was started in one (an agent's hooks, its status line)
    fn self_pane(&self) -> Option<String>;
    /// The handle for "whichever pane is current in this session"
    fn session_pane(&self, session: &str) -> String;
    /// The handle for the session with exactly this name (a session aca didn't start is known by its name)
    fn session_named(&self, name: &str) -> String;
    /// Makes this pane the current one in its session (that's where going in lands). Default: does nothing
    fn focus(&self, _pane: &str) {}
    /// Like [`Backend::focus`], returning any backend error instead of swallowing it. Default delegates to [`Backend::focus`].
    fn try_focus(&self, pane: &str) -> Res<()> {
        self.focus(pane);
        Ok(())
    }
    /// Shows a session to someone. Never blocks: when this very terminal has to be handed over, that's returned to run.
    /// Default: can't
    fn go(&self, _to: &Target, _from: &Viewer) -> Res<Going> {
        Err(unsupported(self.kind()))
    }
    /// Default: can't
    fn open(&self, _o: &Open) -> Res<Opened> {
        Err(unsupported(self.kind()))
    }
    /// A short message on terminal `client` (None = the current one), for when there's no terminal to print to (a key was
    /// pressed). Default: not shown
    fn notify(&self, _client: Option<&str>, _text: &str) {}
    /// A shell command line another agent can run to see this pane's screen
    fn look_command(&self, pane: &str) -> String;
    /// Makes sure going back (Ctrl+Q) and the hotkeys work in aca's sessions; `hotkeys` is only asked when they can be bound.
    /// Default: does nothing (the backend binds no keys)
    fn ensure_keys(&self, _hotkeys: &dyn Fn() -> Option<Vec<Hotkey>>) {}
    /// Binds the hotkeys wanted and unbinds those aca bound before that nobody wants now. Returns the keys someone else holds.
    /// Default: binds nothing, nothing held
    fn sync_hotkeys(&self, _want: &[Hotkey]) -> Vec<String> {
        vec![]
    }
    /// Whether this key can be bound as a hotkey (`[keys]` in config.toml, plugin manifests); the reason when it can't.
    /// Default: any key (the backend binds none, so nothing is refused)
    fn hotkey_ok(&self, _k: &str) -> Res<()> {
        Ok(())
    }

    // Groups, and starting again in place: for a backend with sessions of its own that hold an aca group's tabs (Rex). Which
    // of its sessions holds which group is recorded in the registry by the session layer (`session::held_for`); here only
    // the backend's side. A backend without them (tmux: the group is aca's alone) does nothing, and nothing is recorded
    /// The backend has sessions of its own that hold an aca group's tabs. Default: no
    fn holds_groups(&self) -> bool {
        false
    }
    /// [`Backend::create`], in the backend's own session `held` (the one holding its group); None = where new ones go.
    /// Default: create as usual
    fn create_in(&self, new: &New, _held: Option<&str>) -> Res<String> {
        self.create(new)
    }
    /// The backend's own session holding group `group`: `recorded` while the backend still has it, else a new one named after
    /// the group (with a shell in `dir` when given). Default: can't
    fn hold_group(&self, _group: &str, _recorded: &str, _dir: &str) -> Res<String> {
        Err(unsupported(self.kind()))
    }
    /// The backend's own session holding the terminal this process runs in (Rex: the one with `$REX_BLOCK`). Default: none
    fn held_here(&self) -> Option<String> {
        None
    }
    /// Session `id`'s tab goes to the backend's own session `to` (None: where tabs of no group go), still running. Default:
    /// nothing to move
    fn regroup(&self, _id: &str, _to: Option<&str>) -> Res<()> {
        Ok(())
    }
    /// The backend's own session `held` takes the name `path` (its group was renamed). Default: nothing to rename
    fn rename_held(&self, _held: &str, _path: &str) -> Res<()> {
        Ok(())
    }
    /// The groups' letters for jumping are written where the backend shows its own sessions, as things are now (Rex: before
    /// the names of the groups' Rex sessions, see `rex::keys`). Default: there are none
    fn show_letters(&self) -> Res<()> {
        Ok(())
    }
    /// The agent's pane shows something before the agent starts (Rex: the tab's shell, and the runner's command typed into
    /// it), so a screen that stopped changing doesn't yet mean the agent has drawn. Default: no (tmux: the pane starts with
    /// the agent)
    fn screen_before_agent(&self) -> bool {
        false
    }
    /// Stops the agent in this pane but keeps the pane waiting for the next one, which [`Backend::respawn`] then starts in
    /// place (the same pane, nothing reopened). false = the backend can't here; stop it the usual way. Default: can't
    fn pause(&self, _pane: &str) -> Res<bool> {
        Ok(false)
    }
}

/// What a backend that can't do something says
pub(crate) fn unsupported(kind: &str) -> String {
    crate::tr!("{kind} 后端不支持这个操作", "the {kind} backend can't do this")
}

/// The backends there are
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Tmux,
    Rex,
    Tern,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Tmux => "tmux",
            Kind::Rex => "rex",
            Kind::Tern => "tern",
        }
    }

    /// Parses a persisted or user-supplied backend name (case-insensitive).
    pub fn parse(s: &str) -> Option<Kind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tmux" => Some(Kind::Tmux),
            "rex" => Some(Kind::Rex),
            "tern" => Some(Kind::Tern),
            _ => None,
        }
    }
}

/// Returns the process-wide default backend [`Kind`].
pub fn current_kind() -> Kind {
    Kind::parse(get().kind()).unwrap_or(Kind::Tmux)
}

/// Returns the static backend implementation for `kind` without reading or mutating process state.
pub fn of(kind: Kind) -> &'static dyn Backend {
    match kind {
        Kind::Tmux => &tmux::Tmux,
        Kind::Rex => &rex::Rex,
        Kind::Tern => &tern::Tern,
    }
}

/// Detects the enclosing multiplexer/terminal from environment variables.
/// `$TMUX` wins over `$TERN_PANE` and `$REX_BLOCK` so a tmux pane or popup nested inside Tern or Rex targets tmux.
pub fn detect_in(var: impl Fn(&str) -> Option<String>) -> Option<Kind> {
    let has = |k: &str| var(k).is_some_and(|v| !v.trim().is_empty());
    if has("TMUX") {
        Some(Kind::Tmux)
    } else if has("TERN_PANE") {
        Some(Kind::Tern)
    } else if has("REX_BLOCK") {
        Some(Kind::Rex)
    } else {
        None
    }
}

/// Detects the enclosing multiplexer/terminal from this process's environment ([`detect_in`]).
pub fn detect() -> Option<Kind> {
    detect_in(|k| std::env::var(k).ok())
}

/// Which backend: `env` (`ACA_BACKEND`) if set, else `[backend] kind` in the config file's `text`, else `detected`
/// (also used when `"auto"` or blank), else tmux. A value that names no backend is an error with that value in it
/// (case and spaces around don't matter).
pub fn chosen_with(env: Option<&str>, text: Option<&str>, detected: Option<Kind>) -> Result<Kind, String> {
    let from_file = || {
        let v: toml::Value = toml::from_str(text?).ok()?;
        v.get("backend")?.get("kind")?.as_str().map(String::from)
    };
    let set = env.map(str::trim).filter(|v| !v.is_empty()).map(String::from).or_else(from_file);
    match set.as_deref().map(|v| v.trim().to_ascii_lowercase()) {
        None => Ok(detected.unwrap_or(Kind::Tmux)),
        Some(v) if v.is_empty() || v == "auto" => Ok(detected.unwrap_or(Kind::Tmux)),
        Some(v) if v == "tmux" => Ok(Kind::Tmux),
        Some(v) if v == "rex" => Ok(Kind::Rex),
        Some(v) if v == "tern" => Ok(Kind::Tern),
        Some(_) => Err(set.unwrap_or_default()),
    }
}

/// Like [`chosen_with`] without an enclosing-terminal hint (falls back to tmux).
pub fn chosen(env: Option<&str>, text: Option<&str>) -> Result<Kind, String> {
    chosen_with(env, text, None)
}

/// The backend in use, picked once per process ([`chosen_with`]). A value that names no backend is taken as tmux, said once on
/// stderr when that's a terminal (a hook's stderr can end up in front of the agent)
pub fn get() -> &'static dyn Backend {
    static PICKED: std::sync::OnceLock<Kind> = std::sync::OnceLock::new();
    let kind = *PICKED.get_or_init(|| {
        let env = std::env::var("ACA_BACKEND").ok().filter(|v| !v.trim().is_empty());
        // The config file only when the variable doesn't say
        let text = match env {
            Some(_) => None,
            None => std::fs::read_to_string(crate::paths::config_dir().join("config.toml")).ok(),
        };
        chosen_with(env.as_deref(), text.as_deref(), detect()).unwrap_or_else(|v| {
            if unsafe { libc::isatty(2) } == 1 {
                eprintln!(
                    "{}",
                    crate::tr!(
                        "没有后端「{v}」(可选 auto / tmux / rex / tern),按 tmux 处理",
                        "no backend \"{v}\" (auto / tmux / rex / tern); using tmux"
                    )
                );
            }
            Kind::Tmux
        })
    });
    of(kind)
}

/// Where session `id` runs when that isn't `target` (its kind), None when nowhere else.
pub fn elsewhere_for(id: &str, target: Kind) -> Option<String> {
    let kind = target.as_str();
    let recorded = crate::runtime::load(id).backend.filter(|b| {
        b.runner_pid.or(b.agent_pid).is_some_and(rex::alive)
            && (b.kind != kind
                || (target == Kind::Rex
                    && rex::resident::endpoint().is_some_and(|socket| !rex::resident::local_runner(b, Some(&socket)))))
    });
    if let Some(b) = recorded {
        return Some(b.kind);
    }
    (target != Kind::Tmux && tmux_agents_all().iter().any(|p| p.id == id)).then(|| tmux::Tmux.kind().to_string())
}

/// Where session `id` runs when that isn't the backend in use (its kind), None when nowhere else. The registry is shared by
/// every backend, and a session running under one looks stopped from another: starting it there too would put two agents
/// on one conversation. Two things say so: a runner another backend recorded for it that's still alive (`Run.backend`; or the
/// agent itself, for one adopted where it ran), and,
/// from a backend that isn't tmux, tmux having a live agent pane marked as it
pub fn elsewhere(id: &str) -> Option<String> {
    elsewhere_for(id, current_kind())
}

/// All live registered agent panes currently running in tmux, regardless of the process default backend.
pub fn tmux_agents_all() -> Vec<Pane> {
    tmux::Tmux.panes().into_iter().filter(|p| p.agent && !p.dead && !p.id.is_empty()).collect()
}

/// The sessions with a live agent pane in tmux, as seen from a backend that isn't tmux (under tmux itself: none, they are
/// simply its own). What [`elsewhere`] goes by for one session, for a list of them in one call to tmux
pub fn in_tmux() -> std::collections::HashSet<String> {
    tmux_agents().into_iter().map(|p| p.id).collect()
}

/// The live agent panes in tmux that [`in_tmux`] goes by, for a caller that also wants how those sessions are doing there
/// (`aca tern jump` shows a turn on in tmux as running, not stopped). Under tmux itself: none
pub fn tmux_agents() -> Vec<Pane> {
    if get().kind() == tmux::Tmux.kind() {
        return Vec::new();
    }
    tmux_agents_all()
}

/// When the command running now has to be done by (`aca restart --wait`): the backend's waits for an agent to stop and for
/// its runner to take the tab back end there too, as they do on their own limits, so the command says so itself before
/// something outside cuts it off (Rex ends a palette action, and what it runs, after 30 seconds). Set once per process
static DONE_BY: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

pub fn done_by(t: std::time::Instant) {
    let _ = DONE_BY.set(t);
}

/// Past [`done_by`]
pub fn out_of_time() -> bool {
    DONE_BY.get().is_some_and(|t| std::time::Instant::now() >= *t)
}

/// A session's agent pane: the one marked as the agent's; if there is none (old session, someone closed it), the one with
/// the lowest index
pub fn agent_pane<'a>(panes: &'a [Pane], id: &str) -> Option<&'a Pane> {
    let mine = || panes.iter().filter(|p| p.id == id);
    mine().find(|p| p.agent).or_else(|| mine().min_by_key(|p| (p.window, p.index)))
}

pub fn find(id: &str) -> Option<Pane> {
    find_in(current_kind(), id)
}

/// Finds `id`'s agent pane in a specific backend.
pub fn find_in(kind: Kind, id: &str) -> Option<Pane> {
    agent_pane(&of(kind).panes(), id).cloned()
}

/// The text on screen now (no colors) in a specific backend.
pub fn capture_in(kind: Kind, pane: &str) -> Vec<String> {
    plain_lines(&of(kind).capture(pane, Shot::default()))
}

/// The text on screen now (no colors): for telling the state
pub fn capture(pane: &str) -> Vec<String> {
    capture_in(current_kind(), pane)
}

/// Captured text → lines of text: no trailing whitespace on lines, no trailing empty lines
pub fn plain_lines(out: &str) -> Vec<String> {
    let mut lines: Vec<String> = out.lines().map(|l| l.trim_end().to_string()).collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

/// Text for plugins (`input = "screen" / "scrollback"`): wrapped lines joined back into one (URLs don't break), `back` =
/// including scrollback (at most this many lines)
pub fn text(pane: &str, back: bool) -> String {
    let out = get().capture(pane, Shot { join: true, back: if back { 10000 } else { 0 }, ..Shot::default() });
    let lines: Vec<&str> = out.lines().map(str::trim_end).collect();
    let end = lines.iter().rposition(|l| !l.is_empty()).map_or(0, |i| i + 1);
    lines[..end].iter().map(|l| format!("{l}\n")).collect()
}

/// The screen with colors in a specific backend.
pub fn capture_ansi_in(kind: Kind, pane: &str) -> Vec<String> {
    of(kind).capture(pane, Shot { ansi: true, ..Shot::default() }).lines().map(String::from).collect()
}

/// The screen with colors: telling which text in the input box is gray (a hint) and which a person typed takes the colors
pub fn capture_ansi(pane: &str) -> Vec<String> {
    capture_ansi_in(current_kind(), pane)
}

/// Whether you're typing in this pane right now ([`Backend::typing`])
pub fn typing(pane: &str, secs: u64) -> bool {
    get().typing(pane, secs)
}

/// [`Backend::paste`], with the reason it didn't paste in words
pub fn paste(pane: &str, what: Paste) -> Res<()> {
    get().paste(pane, what).map_err(said)
}

/// Why it didn't paste, in words
fn said(e: PasteError) -> String {
    match e {
        PasteError::InMode => t!("窗格处于 tmux 模式", "the pane is in a tmux mode").into(),
        PasteError::Failed(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backend_comes_from_the_variable_then_the_config_file_then_tmux() {
        let file = Some("[backend]\nkind = \"rex\"\n");
        // Nothing set: tmux, as before there was a choice
        assert_eq!(chosen(None, None), Ok(Kind::Tmux));
        assert_eq!(chosen(None, Some("[keys]\nnext = \"C-]\"\n")), Ok(Kind::Tmux));
        assert_eq!(chosen(Some(""), None), Ok(Kind::Tmux));
        // The config file
        assert_eq!(chosen(None, file), Ok(Kind::Rex));
        assert_eq!(chosen(None, Some("[backend]\nkind = \" Rex \"")), Ok(Kind::Rex));
        // The variable wins over the file
        assert_eq!(chosen(Some("tmux"), file), Ok(Kind::Tmux));
        assert_eq!(chosen(Some("rex"), None), Ok(Kind::Rex));
        assert_eq!(chosen(Some(" Tern "), file), Ok(Kind::Tern));
        assert_eq!(chosen(None, Some("[backend]\nkind = \"tern\"")), Ok(Kind::Tern));
        // A name of no backend says what it was; a file that doesn't parse is as good as none
        assert_eq!(chosen(Some("zellij"), file), Err("zellij".to_string()));
        assert_eq!(chosen(None, Some("[backend]\nkind = \"kitty\"")), Err("kitty".to_string()));
        assert_eq!(chosen(None, Some("[backend\nkind = ")), Ok(Kind::Tmux));
        // Auto-detection applies when unset or set to "auto"; explicit values still win.
        assert_eq!(chosen_with(None, None, Some(Kind::Tern)), Ok(Kind::Tern));
        assert_eq!(chosen_with(None, Some("[backend]\nkind = \"auto\""), Some(Kind::Rex)), Ok(Kind::Rex));
        assert_eq!(chosen_with(Some("auto"), file, Some(Kind::Tern)), Ok(Kind::Tern));
        assert_eq!(chosen_with(Some(""), Some("[backend]\nkind = \"\""), Some(Kind::Tern)), Ok(Kind::Tern));
        assert_eq!(chosen_with(None, file, Some(Kind::Tern)), Ok(Kind::Rex));
        assert_eq!(chosen_with(Some("tmux"), None, Some(Kind::Tern)), Ok(Kind::Tmux));
        assert_eq!(chosen_with(Some("auto"), None, None), Ok(Kind::Tmux));
    }

    #[test]
    fn host_detection_prefers_nested_tmux_over_outer_terminals() {
        let of = |pairs: &'static [(&'static str, &'static str)]| {
            detect_in(move |k| pairs.iter().find(|(pk, _)| *pk == k).map(|(_, v)| (*v).to_string()))
        };
        assert_eq!(of(&[]), None);
        assert_eq!(of(&[("TMUX", ""), ("TERN_PANE", "  ")]), None);
        assert_eq!(of(&[("TERN_PANE", "42")]), Some(Kind::Tern));
        assert_eq!(of(&[("REX_BLOCK", "block:1")]), Some(Kind::Rex));
        assert_eq!(of(&[("TERN_PANE", "42"), ("TMUX", "/tmp/tmux-1/default,1,0")]), Some(Kind::Tmux));
        assert_eq!(of(&[("REX_BLOCK", "block:1"), ("TMUX", "/tmp/tmux-1/default,1,0")]), Some(Kind::Tmux));
    }

    #[test]
    fn each_backend_says_which_it_is() {
        assert_eq!((tmux::Tmux.kind(), rex::Rex.kind(), tern::Tern.kind()), ("tmux", "rex", "tern"));
        // A backend that binds no keys refuses none
        assert_eq!(rex::Rex.hotkey_ok("C-q"), Ok(()));
        assert!(tmux::Tmux.hotkey_ok("C-q").is_err());
    }

    #[test]
    fn a_guard_that_aborts_writes_nothing_on_a_backend_without_staging() {
        #[derive(Default)]
        struct DirectBackend {
            written: std::sync::Mutex<Vec<String>>,
            next_err: std::sync::Mutex<Option<PasteError>>,
        }

        impl Backend for DirectBackend {
            fn kind(&self) -> &'static str {
                "direct"
            }
            fn panes(&self) -> Vec<Pane> {
                vec![]
            }
            fn pane(&self, at: &str) -> Res<Pane> {
                Err(format!("no pane {at}"))
            }
            fn sessions(&self) -> Vec<SessionInfo> {
                vec![]
            }
            fn capture(&self, _pane: &str, _how: Shot) -> String {
                String::new()
            }
            fn capture_many(&self, panes: &[&str], _how: Shot) -> Vec<String> {
                vec![String::new(); panes.len()]
            }
            fn create(&self, _new: &New) -> Res<String> {
                Err("unsupported".into())
            }
            fn kill_pane(&self, _pane: &str) -> Res<()> {
                Ok(())
            }
            fn kill_session(&self, _session: &str) -> Res<()> {
                Ok(())
            }
            fn paste(&self, _pane: &str, what: Paste) -> Result<(), PasteError> {
                if let Some(err) = self.next_err.lock().unwrap().take() {
                    return Err(err);
                }
                let text = match what {
                    Paste::Text(s) => s.to_string(),
                    Paste::File(p) => std::fs::read_to_string(p).unwrap_or_default(),
                };
                self.written.lock().unwrap().push(text);
                Ok(())
            }
            fn keys(&self, _pane: &str, _keys: &[Key]) -> Res<()> {
                Ok(())
            }
            fn here(&self) -> Here {
                Here::Outside
            }
            fn self_pane(&self) -> Option<String> {
                None
            }
            fn session_pane(&self, session: &str) -> String {
                session.to_string()
            }
            fn session_named(&self, name: &str) -> String {
                name.to_string()
            }
            fn look_command(&self, pane: &str) -> String {
                pane.to_string()
            }
        }

        let backend = DirectBackend::default();
        let aborted = backend.paste_with_guard("%1", Paste::Text("SECRET-NEVER-WRITTEN"), &mut || Err("acl_revoked".into()));
        assert_eq!(aborted, Err(GuardedPasteError::Aborted("acl_revoked".into())));
        assert!(backend.written.lock().unwrap().is_empty(), "aborted guard must write 0 bytes");

        assert_eq!(backend.paste_with_guard("%1", Paste::Text("ALLOWED-PAYLOAD"), &mut || Ok(())), Ok(()));
        assert_eq!(backend.written.lock().unwrap().as_slice(), ["ALLOWED-PAYLOAD"]);

        *backend.next_err.lock().unwrap() = Some(PasteError::InMode);
        assert_eq!(backend.paste_with_guard("%1", Paste::Text("BLOCKED"), &mut || Ok(())), Err(GuardedPasteError::InMode));

        *backend.next_err.lock().unwrap() = Some(PasteError::Failed("io failure".into()));
        assert_eq!(
            backend.paste_with_guard("%1", Paste::Text("FAILED"), &mut || Ok(())),
            Err(GuardedPasteError::Failed("io failure".into()))
        );
        assert_eq!(backend.written.lock().unwrap().as_slice(), ["ALLOWED-PAYLOAD"]);
    }
}
