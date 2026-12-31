//! Collection: sessions aca registered (registry + state the hook writes) + the panes actually in tmux + each pane's screen,
//! merged into the list's rows.
//!
//! A registered session's state is decided by `aca_core::status::merge` (the screen wins; the hook adds what the screen can't
//! show: finished but not looked at, errored);
//! plain tmux sessions and extra windows opened inside a session go by the screen only:
//!   a select box / confirm box prompt at the bottom → Ask; "· verb… (9m 1s · …)" above the input box → Running.
//!
//! A session isn't identified by its tmux session name (that's the title, and it changes): `name` is the stable key
//! (the registered id / a plain session's name); tmux commands use `tmux` (session id `$3`) and `pane` (pane id `%12`).

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::{LazyLock, OnceLock};
use std::thread;
use std::time::Duration;

use aca_core::config::Config;
use aca_core::proc::{self, Kids};
use aca_core::runtime::Run;
use aca_core::store::{self, Store};
use aca_core::backend::{self, Client, Going, Here, Key, Open, Opened, Pane, Paste, PasteError, Place, Program, Shot, Target, Viewer, Visit, Want};
use aca_core::i18n::{self, Lang};
use aca_core::{answer, paths, status};
use aca_core::{t, tr};
use aca_records::agent::{Agent, agent_in, agent_of_tool, builtin, config_home, home_var, kind_of, registered};
use aca_records::subagent::Subagent;
use aca_records::words::agent_label;
use aca_records::workdir::Where;
use regex::Regex;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Unavailable,
    Ask,
    Running,
    Unread,
    Idle,
    Error,
    /// No longer produced (formerly: the Claude inside quit, leaving only a shell); kept because the UI still draws it
    Exited,
    /// Registered but not in tmux (computer rebooted, tmux server gone, brought back from the archive). ⏎ restarts and carries on
    Stopped,
    /// The program stopped, the pane stays with its last screen: stopped with `D`, or the agent exited on its own.
    /// ⏎ restarts it in place (a registered session carries on the original conversation)
    Dead,
    /// Same as Stopped, but the last turn ended in an error: drawn as ✕
    Crashed,
}

impl State {
    /// Session liveness is independent of whether a turn is currently running.
    pub(crate) fn is_open(self) -> bool {
        // A disconnected backend cannot confirm a stop. Keep the row out of history.
        matches!(self, State::Ask | State::Running | State::Unread | State::Idle | State::Error | State::Unavailable)
    }

    /// Not in tmux, still registered: ⏎ = `session::start` (recreates the tmux session)
    pub fn gone(self) -> bool {
        matches!(self, State::Stopped | State::Crashed)
    }
}

/// Already available at collection time. No transcript or runtime reads during navigation.
#[derive(Clone, Debug, Default)]
pub struct CardPreview {
    pub prompt: String,
    pub conv: String,
    pub last_input: u64,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub recall: CardPreview,
    /// The stable key: a registered session's id, a plain tmux session's name, a sub-pane's "session key \u{1} pane id".
    /// Pins, notes and read marks are all keyed by it
    pub name: String,
    /// tmux session id (`$3`), for attach and splits; empty for registered sessions not in tmux
    pub tmux: String,
    pub title: String,
    /// The title is locked (set by hand, Claude can't change it; renaming with `r` locks it)
    pub locked: bool,
    pub group: String,
    pub state: State,
    /// In the Ask state, what it's asking (empty if not found)
    pub question: String,
    /// In the Ask state, a registered session's question as answering reads it and the keys the list can answer it with (`s`);
    /// None otherwise, and for the unregistered ones (only their own screen answers them)
    pub asked: Option<Asked>,
    /// The first sentence of its last reply: the hook's copy (`Run::last`), shown under or beside the row (see `row_segments`). Empty
    /// without a hook (adopted, not restarted yet) or before a turn ends
    pub replied: String,
    pub idle_for: u64,
    /// When there was last activity (epoch seconds): for a registered agent that isn't running it's what the hook reported
    /// (see `Run::hook_at`), otherwise the last window output or, when unavailable, the last recorded activity.
    pub active_at: u64,
    /// Pure user/agent interaction timestamp (excludes waiting idle-reminder `r.ts` / `hook_at()`), used to preserve
    /// live activity across stop transitions without leaking reminder timestamps into `Recent` ordering.
    pub interaction_at: u64,
    /// In the Running state, how many seconds it has been running (read off the screen, 0 = unknown)
    pub ran: u64,
    /// A terminal elsewhere is attached (e.g. the desktop); control-mode clients don't count
    pub attached: bool,
    /// Screen content (trailing blank lines removed, with color / link escape sequences), for the preview
    pub screen: Vec<String>,
    /// True when this pane's screen was intentionally skipped during a lazy background refresh and should be fetched on demand
    /// when shown in the preview
    pub screen_stale: bool,
    /// Pinned. Always false when collected; the UI marks it from the pins file
    pub pinned: bool,
    /// Has a note (written with `e`, filled into the input box on Enter). Always false when collected; the UI marks it from the notes file
    pub noted: bool,
    /// Its group has a note (✎ on the group title and folded row). Always false when collected; the UI marks it from the notes file
    pub group_noted: bool,
    /// Its group is effectively private (directly marked private or under a private ancestor)
    pub group_private: bool,
    /// Which workspace it's in (see spaces.rs). Always 1 when collected; the UI marks it from the workspaces file
    pub space: char,
    /// Project directory (the registered one, else the pane's current directory); new sessions open here
    pub dir: String,
    /// `REGISTERED` for a registered session, empty = plain tmux session
    pub profile: String,
    /// Registered tool name (claude / codex / a custom name) and account, reused when creating a new one.
    /// Empty = use the default; a shell session's tool is also recorded as empty (a new one from it starts the default tool,
    /// not another shell)
    pub tool: String,
    pub account: String,
    /// Which vendor actually runs and with which account (see `identify`), for display; empty = unknown
    pub agent: Agent,
    pub who: String,
    /// The sandbox it runs in (`[sandbox.<name>]`), shown after its account (`team@work`); empty = on this Mac
    pub within: String,
    /// The running claude / codex process, 0 = not running / unknown (used to find the directory it actually works in, see `workdir`)
    pub pid: u32,
    /// Registered session id (every operation on it looks it up by this), empty = plain tmux session or extra window inside a session
    pub deck_id: String,
    /// What `B` copies: Path / Session
    pub info: String,
    /// The session is in a worktree. Removing the session keeps that directory.
    /// (no worktrees are made now, always false)
    pub worktree: bool,
    /// Registry order: (group's rank, sort_order within the group, creation time). Also breaks ties in activity.
    /// Plain tmux sessions' group ranks usize::MAX, sinking to the bottom
    pub slot: (usize, i64, i64),
    /// tmux pane id (%12): preview, full-screen reading, pasting notes, which pane you land in on entering. Stopped sessions have none
    pub pane: String,
    /// Extra window / split pane inside a session (listed under the session); None = the session itself
    pub sub: Option<Sub>,
    /// Whether it's a child session spawned by another session (its window follows its own session)
    pub up: Up,
    /// Whether it was forked from another session (marked only on the session's row)
    pub fork: Fork,
    /// Subagents it spawned itself (Claude's Agent tool, Codex's spawn_agent): running ones, plus those started in the last turn
    /// (see subagent.rs). Filled in on the session's row when collected; in the UI each gets its own row only when unfolded with `l`
    pub subagents: Vec<Subagent>,
    /// This row is an unfolded subagent (the UI builds it from the above; `sub` records the session it hangs under, pane is its index):
    /// no pane, ⏎ shows its transcript
    pub subagent: Option<Subagent>,
    /// Text plugins attach to the row (`aca meta set`, unexpired): name → value
    pub tokens: Vec<(String, String)>,
    /// Stopped on an error (registered sessions): the hook's message and category (transient / account / fatal,
    /// see `lifecycle::error_kind`); empty when no error
    pub error: String,
    pub error_kind: String,
    /// When aca stopped it for idling (`[idle] stop_after`, see `session::stop_idle`): drawn as ☾ and labelled auto-stopped,
    /// distinct from D's ■. 0 otherwise
    pub idle_stopped: u64,
    /// Things it scheduled for itself that aren't due yet (Claude's CronCreate, the next `/loop` run, see `aca_core::schedule`), and
    /// scheduled messages in its inbox (`aca msg --in`): ◷ and the next time after the title. One that has any of these isn't
    /// auto-stopped while idle. Claude's two live only in its process, so they exist only while the agent is still open; only
    /// registered sessions have them, and the UI's first screen doesn't read them
    pub due: Vec<aca_core::schedule::Due>,
    /// Its group names it as its router (see `Store::routers`): the group's row leads with @ in its state's color, and so does
    /// its own
    pub router: bool,
    /// The router of the scratch group: the desk, which dispatches for every group. Its @ leads the rail's row for all
    /// groups, not its own group's; its row leads that group's, and the group's sessions that hang under nothing are drawn
    /// under it — drawn only: it is not their parent. Set by the interface once it knows which group that is (see
    /// `App::apply_pins`)
    pub desk: bool,
    /// How many bytes of `group` are the scratch group's path: 0 = the group is neither it nor under it. For writing the
    /// group's name (see `kit::group_shown`). Set by the interface with `desk`
    pub scratch: usize,
    /// The task ticket it's doing, as its row says it ("#9"); with none, the one it finished last ("✓ #8"); empty = neither.
    /// Set by the interface from the tickets it read (see `App::apply_pins`)
    pub ticket: String,
    /// A router's thread, oldest first (see `aca_core::thread`): what was said to it, what it answered, sent out and pulled
    /// over. Empty on the UI's first screen
    pub thread: Vec<aca_core::thread::Entry>,
    /// Which host this session lives on ("local" for this machine; empty on synthetic rows)
    pub host: String,
    /// Live backend currently hosting this pane (Tern / Tmux / Rex); None when stopped or synthetic
    pub backend: Option<backend::Kind>,
    /// Last known backend recorded for a registered session (e.g. from Run.backend when stopped)
    pub last_backend: Option<backend::Kind>,
    /// This item isn't a session but an empty group in the registry (not even subgroups have sessions, see `blank_row`):
    /// the list draws only its title, and the highlight rests on the title
    pub blank: bool,
}

/// What a session waiting for you asks (see `aca_core::answer::asking`) and how it can be answered from the list
#[derive(Clone, Debug, PartialEq)]
pub struct Asked {
    pub what: answer::Asking,
    pub offer: answer::Offer,
}

/// Parent/child sessions (`aca new` run inside some session, or set with `--parent`).
/// Nested at any depth (one spawned by a child hangs under the child): hangs under the parent only if the parent is listed
/// and in the same group, otherwise flush left
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Up {
    /// Not a child session
    #[default]
    Top,
    /// Hangs under the parent: the parent's key and title
    Under(String, String),
    /// Parent still exists, but in another group / not listed: flush left
    Apart(String, String),
    /// Parent deleted (deleting a parent leaves its children alone)
    Gone,
}

impl Up {
    /// The parent's key (hanging under it or elsewhere both count)
    pub fn parent(&self) -> Option<&str> {
        match self {
            Up::Under(p, _) | Up::Apart(p, _) => Some(p),
            Up::Top | Up::Gone => None,
        }
    }
}

/// A forked session (`f` / `aca fork`, `fork_of` in the registry). It wasn't spawned by the original: it's a peer of the
/// original, not hung under it; only the row and preview say what it was forked from
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Fork {
    /// Not forked
    #[default]
    No,
    /// Forked from this session: its title
    Of(String),
    /// The original session was deleted
    Gone,
}

/// Extra window inside a session (prefix c) / split pane (prefix % / ")
#[derive(Clone, Debug, PartialEq)]
pub struct Sub {
    /// The containing session's key and title
    pub parent: String,
    pub parent_title: String,
    /// tmux window index and pane index within the window; listed as #2 / #2.1 (the .N only when split)
    pub win: u32,
    pub pane: u32,
    pub split: bool,
}

impl Sub {
    pub fn loc(&self) -> String {
        if self.split { format!("#{}.{}", self.win, self.pane) } else { format!("#{}", self.win) }
    }
}

/// Where to look for the directory this row's session really works in (see `workdir`)
pub fn where_of(s: &Session) -> Where {
    let id = s.info.lines().find_map(|l| l.strip_prefix("Session: ")).unwrap_or("").to_string();
    Where { dir: s.dir.clone(), pid: s.pid, agent: s.agent, id }
}

impl Session {
    pub fn stopped_placeholder(&self) -> bool {
        // A registered pane with its last screen still present renders core Exited as Dead.
        self.sub.is_none()
            && self.subagent.is_none()
            && !self.blank
            && self.profile == REGISTERED
            && !self.deck_id.is_empty()
            && (matches!(self.state, State::Stopped | State::Exited) || self.state == State::Dead && !self.pane.is_empty())
    }

    /// Key of the session it belongs to (a sub-pane's is the session it hangs under, a session's is itself):
    /// attach, pins and ordering go by it
    pub fn family(&self) -> &str {
        self.sub.as_ref().map_or(&self.name, |s| &s.parent)
    }

    /// Which session it hangs under (the parent's key): child sessions and their windows both count
    pub fn under(&self) -> Option<&str> {
        match &self.up {
            Up::Under(p, _) => Some(p),
            _ => None,
        }
    }

    /// The parents it hangs under at each level, nearest first (parent, grandparent…). `hangs` is the map from [`hangs`]
    pub fn ancestors<'a>(&'a self, hangs: &'a HashMap<String, String>) -> impl Iterator<Item = &'a str> {
        std::iter::successors(self.under(), move |p| hangs.get(*p).map(String::as_str)).take(DEEP)
    }

    /// "Claude·team" / "Codex·alt"; when the account is just the tool name (the fallback shown), only the vendor. One running in a
    /// sandbox says which after it: "Claude·team@work", and a shell inside just "@work"
    pub fn agent_label(&self) -> String {
        let label = agent_label(self.agent, &self.who);
        if self.within.is_empty() { label } else { format!("{label}@{}", self.within) }
    }

    /// Last column of the list: for running ones, how long it has run (latest activity is always 「刚刚」 ("just now"), which
    /// says nothing), otherwise how long it has been still
    pub fn when(&self) -> String {
        if self.state == State::Running && self.ran > 0 { age(self.ran) } else { age(self.idle_for) }
    }
}

static ASK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Enter to select|esc to cancel|Do you want to|Would you like to").unwrap());
static RUNNING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*\S\s+\S+…\s+\((?:(\d+)h\s*)?(?:(\d+)m\s*)?(?:(\d+)s)?").unwrap());
const SPINNER: &str = "⠁⠂⠄⡀⢀⠠⠐⠈⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";

static HOST: LazyLock<String> = LazyLock::new(|| sh(&["hostname", "-s"]).trim().to_string());

fn sh(args: &[&str]) -> String {
    Command::new(args[0]).args(&args[1..]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// Attach to the session; returns on detach (true = got in).
/// The UI does this in three steps (see [`prepare`], [`go_in`], [`remember_left`]), giving up and taking back the terminal in
/// between
pub fn attach(name: &str) -> bool {
    let e = prepare(name);
    let Some(left) = go_in(&e) else { return false };
    remember_left(&e, &left);
    true
}

/// What's prepared before entering a session: the way in, and the way back (see `Visit` in aca-core's backend)
pub struct Entry(Option<Box<dyn Visit>>);

/// Nothing that has to happen before entering a session needs the terminal: add the Ctrl+Q and hotkey bindings, find the one
/// just left. The UI calls it before giving up the terminal — the list is still on screen then, tmux draws right after,
/// and the shell underneath never shows. They're done at the same time.
/// Only for a terminal outside tmux (`Here::Outside`, which is how its callers choose it): inside, the same `go` would switch
/// the client there and then
pub fn prepare(name: &str) -> Entry {
    prepare_on(backend::current_kind(), name)
}

pub(crate) fn prepare_on(kind: backend::Kind, name: &str) -> Entry {
    let b = backend::of(kind);
    thread::scope(|s| {
        s.spawn(|| b.ensure_keys(&aca_core::plugin::hotkey_binds));
        let to = Target { session: name, pane: None };
        match b.go(&to, &Viewer { trail: true, ..Viewer::default() }) {
            Ok(Going::Foreground(v)) => Entry(Some(v)),
            _ => Entry(None),
        }
    })
}

/// Attach; on detach returns which session it ended in (session id; it may have switched inside, e.g. a clicked notification;
/// empty if tmux didn't say or it's gone).
/// None = didn't get in.
/// If there's one just left, it passes through it first (so ^` can go back once inside); passing through doesn't count as seen
pub fn go_in(e: &Entry) -> Option<String> {
    e.0.as_ref()?.run().ok()
}

/// Once back, record the sessions this terminal has been in, in order (one tmux command): called on the first frame the UI draws
/// after coming back. left is what [`go_in`] gave
pub fn remember_left(e: &Entry, left: &str) {
    if let Some(v) = &e.0 {
        v.back(left);
    }
}

/// Paste text into the session's input box on the given backend (bracketed paste, no Enter).
pub fn paste_into_on(kind: backend::Kind, target: &str, text: &str) -> Result<(), &'static str> {
    backend::of(kind).paste(target, Paste::Text(text)).map_err(|e| match e {
        PasteError::InMode => t!("窗格处于 tmux 模式中", "the pane is in a tmux mode"),
        PasteError::Failed(_) => t!("会话可能刚结束", "the session may have just ended"),
    })
}

/// Paste text into the session's input box: bracketed paste (if the program enabled that mode; Claude / Codex both do), no Enter,
/// so multiple lines aren't taken as sending.
/// When the pane sits in a mode like copy-mode (scrolled up with the wheel and never left), it's left first; if it still won't
/// leave, nothing is pasted.
/// target: a pane, or a session's current pane (`Backend::session_pane`)
pub fn paste_into(target: &str, text: &str) -> Result<(), &'static str> {
    paste_into_on(backend::current_kind(), target, text)
}

/// Send text into a pane on the given backend (paste, wait briefly for bracketed paste to settle, then Enter).
pub fn send_into_on(kind: backend::Kind, target: &str, text: &str) -> Result<(), &'static str> {
    let b = backend::of(kind);
    let Ok(p) = b.pane(target) else { return Err(t!("会话可能刚结束", "the session may have just ended")) };
    paste_into_on(kind, &p.pane, text)?;
    thread::sleep(Duration::from_millis(150));
    b.keys(&p.pane, &[Key::Enter]).map_err(|_| t!("会话可能刚结束", "the session may have just ended"))
}

/// Focus a pane on the given backend.
pub fn focus_pane_on(kind: backend::Kind, pane: &str) {
    backend::of(kind).focus(pane);
}

/// Before entering the session, switch to that pane (that window, that pane), so you land on it
pub fn focus_pane(pane: &str) {
    focus_pane_on(backend::current_kind(), pane);
}

/// `--client`: when the UI runs in a tmux popup, which client pressed the key. A bare switch-client in a popup switches the client
/// with the latest keypress, so with phone and desktop attached to the same session it would switch the other one away
static CLIENT: OnceLock<String> = OnceLock::new();

/// `--insert`: opened by `aca ui --ref` to pick a session, the pane its reference goes into (⏎ puts it there instead of going in)
static INSERT: OnceLock<String> = OnceLock::new();

pub fn set_insert(pane: String) {
    let _ = INSERT.set(pane);
}

pub fn insert_to() -> Option<&'static str> {
    INSERT.get().map(String::as_str)
}

/// The UI runs in a popup
pub fn in_popup() -> bool {
    backend::get().here() == Here::Popup
}

/// Default backend for creating new sessions in the UI (delegated to the active host surface).
pub fn default_new_backend() -> backend::Kind {
    crate::host::current().default_new_backend()
}

pub fn set_client(c: String) {
    let _ = CLIENT.set(c);
}

/// The --client given at startup (passed on unchanged on a ^L restart)
pub fn client() -> Option<&'static str> {
    CLIENT.get().map(String::as_str)
}

/// This client's terminal type (kitty's is xterm-kitty): in a popup it's the --client one, in a pane the one that last used this session
pub fn client_term() -> String {
    backend::get().client(client()).map(|c| c.term).unwrap_or_default()
}

/// Whether the screen is a terminal on this machine (kitty / Ghostty / WezTerm) rather than a phone over mosh or a session over
/// ssh: inside tmux, this client's terminal type (a phone over mosh is xterm-256color or the like); outside tmux, TERM
pub fn local_term() -> bool {
    let term = if backend::get().here() != Here::Outside {
        client_term()
    } else if std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return false;
    } else {
        std::env::var("TERM").unwrap_or_default()
    };
    ["kitty", "ghostty", "wezterm"].iter().any(|t| term.contains(t))
}

/// Already inside tmux: switch this client to `session` (and `pane` when given) without moving global focus beforehand.
pub fn switch_to_pane(session: &str, pane: Option<&str>) -> Result<(), String> {
    let to = Target { session, pane: pane.filter(|p| !p.is_empty()) };
    backend::get().go(&to, &Viewer { client: client(), quiet: true, ..Viewer::default() }).map(drop)
}

/// Already inside tmux: switch this client to that session (no nested attach). Callers add the Ctrl+Q binding first
/// (`Backend::ensure_keys`)
pub fn switch_to(name: &str) -> std::io::Result<()> {
    switch_to_pane(name, None).map_err(std::io::Error::other)
}

/// Follow (see follow.rs): take this client to that session's pane without quitting the UI — the popup belongs to the client and
/// stays when the session switches. Returns an error when the switch cannot be verified.
pub fn show(session: &str, pane: &str) -> Result<(), String> {
    let to = Target { session, pane: (!pane.is_empty()).then_some(pane) };
    backend::get().go(&to, &Viewer { client: client(), stay: true, ..Viewer::default() }).map(drop)
}

/// Which session and pane this client is in now (highlighted as soon as the popup opens)
pub fn client_at() -> Option<(String, String)> {
    let cl = CLIENT.get()?;
    backend::get().clients().into_iter().find(|c| !c.control && &c.name == cl).map(|c| (c.session, c.pane))
}

/// This client's previous session (the one tmux's `switch-client -l` goes back to); none right after connecting, before any switch
pub fn last_session() -> Option<String> {
    let name = backend::get().client(client()).map(|c| c.last_session).unwrap_or_default();
    Some(name).filter(|s| !s.is_empty()).and_then(|n| backend::get().sessions().into_iter().find(|s| s.name == n).map(|s| s.id))
}

/// Open a shell in a split beside this pane (yazi = zoomed to fill, running yazi), in dir (side = left/right split, else
/// top/bottom), returns the new pane's id.
/// Environment as in `open_in`
pub fn split(session: &str, target: &str, dir: &str, side: bool, yazi: bool, env: &[(String, String)]) -> Option<String> {
    // yazi: zoomed to fill; when yazi exits the pane closes and the zoom goes with it
    open_in(Place::Split { beside: target, side, share: None, zoom: yazi }, session, dir, yazi, env)
}

/// Open a new window in this session running a shell (like prefix c, placed last), in dir, returns the new pane's id.
/// Environment as in `open_in`
pub fn new_window(session: &str, dir: &str, env: &[(String, String)]) -> Option<String> {
    open_in(Place::Window { session, name: None }, session, dir, false, env)
}

/// The account a shell opened beside the session carries: the environment of the registered "tool:account" layer (the same
/// `aca run` carries), without the session's identity.
/// Sessions aca starts have an empty tmux environment (the account is carried only on the agent's pane), so it's worked out
/// from the config here; not for unregistered sessions or shell sessions
pub fn shell_env(s: &Session) -> Vec<(String, String)> {
    if s.deck_id.is_empty() || s.tool.is_empty() {
        return vec![];
    }
    aca_core::agent::account_env(&aca_core::config::load(), &crate::tools::spec(&s.tool, &s.account)).unwrap_or_default()
}

/// Second half of split / new window: open in dir, run a shell (or yazi), get the new pane's id. session is the tmux session id.
/// Account: env (see `shell_env`) goes to the new pane only, not into the session's environment. It's your own shell, not this
/// session's agent: the session's ids aren't carried (`Open::own`)
fn open_in(place: Place, session: &str, dir: &str, yazi: bool, env: &[(String, String)]) -> Option<String> {
    let dir = if std::path::Path::new(dir).is_dir() { dir } else { "" };
    let run = if yazi { Program::Line("yazi") } else { Program::Shell };
    match backend::get().open(&Open { place, dir, env, run, want: Want::Pane, own: Some(session) }) {
        Ok(Opened::Pane(p)) => Some(p),
        _ => None,
    }
}

/// Each vendor's session id (ACA_SESSION_ID, CLAUDE_SESSION_ID, the old AGENTDECK_*): not carried into a newly opened shell
pub use aca_core::backend::session_id_var;

/// The account a temporary terminal carries: each vendor's config dir (CLAUDE_CONFIG_DIR / CODEX_HOME / PI_CODING_AGENT_DIR)
/// from the registered account layer (`shell_env`); if the agent is running, what's in its process wins. s is the registered
/// session (an extra window inside a session uses its session), pid / agent are this row's own
pub fn account_env(s: Option<&Session>, pid: u32, agent: Agent) -> Vec<(String, String)> {
    let keep: Vec<&str> = aca_core::agent::kinds().filter_map(|k| aca_core::agent::builtin(k)?.home_var()).collect();
    let mut out: Vec<(String, String)> =
        s.map(shell_env).unwrap_or_default().into_iter().filter(|(k, _)| keep.contains(&k.as_str())).collect();
    if pid > 0
        && let Some(k) = home_var(agent)
        && let Some(d) = config_home(pid, agent)
    {
        out.retain(|(x, _)| x != k);
        out.push((k.into(), d));
    }
    out
}

/// The config dir this row's agent uses, where its conversations are kept (`B` copies it): the running process's, else the
/// registered account's, else the vendor's default (`~/.claude`); None where there's no such thing
fn agent_home(s: &Session) -> Option<String> {
    let var = home_var(s.agent)?;
    let set = account_env(Some(s), s.pid, s.agent).into_iter().find(|(k, _)| k == var).map(|(_, d)| d);
    let d = set.or_else(|| builtin(s.agent)?.default_home().map(String::from))?;
    Some(expand(&d).trim_end_matches('/').to_string())
}

/// Duration (short form, the list's last column, at most [`age_w`] cells wide): now / 40s / 12m / 2h / 3d, in Chinese
/// 刚刚 / 40秒 / 12分 / 2时 / 3天 (the units `aca ls` uses)
pub fn age(sec: u64) -> String {
    match sec {
        0 => t!("刚刚", "now").into(),
        1..=59 => tr!("{sec}秒", "{sec}s"),
        60..=3599 => tr!("{}分", "{}m", sec / 60),
        3600..=86399 => tr!("{}时", "{}h", sec / 3600),
        _ => tr!("{}天", "{}d", sec / 86400),
    }
}

/// How wide the list's time column is: a Chinese unit takes two cells
pub fn age_w() -> usize {
    match i18n::lang() {
        Lang::Zh => 4,
        Lang::En => 3,
    }
}

/// At most this many levels up when counting parents (same as `aca answer` counting parents in aca-core): finishes even if
/// the registry's parents form a cycle
pub const DEEP: usize = 32;

/// What each session hangs under: session key → parent key (only ones hanging, see [`Up::Under`]).
/// For walking up level by level (see [`Session::ancestors`])
pub fn hangs(v: &[Session]) -> HashMap<String, String> {
    v.iter().filter(|s| s.sub.is_none()).filter_map(|s| Some((s.name.clone(), s.under()?.to_string()))).collect()
}

/// Shared session ordering for the TUI list (see [`crate::nav::sort_sessions`]).
pub use crate::nav::sort_sessions;

/// Order of groups, as a tree: a parent group is followed right by its subgroups; siblings by the registry's sort_order,
/// then by name
pub(crate) fn group_ranks<'a>(groups: impl Iterator<Item = &'a str>, order: &HashMap<String, i64>) -> HashMap<String, usize> {
    let key = |g: &str| -> Vec<(i64, String)> {
        let parts: Vec<&str> = g.split('/').collect();
        (1..=parts.len()).map(|i| (order.get(&parts[..i].join("/")).copied().unwrap_or(0), parts[i - 1].to_string())).collect()
    };
    let mut gs: Vec<&str> = groups.collect();
    gs.sort_by_cached_key(|g| key(g));
    gs.dedup();
    gs.into_iter().enumerate().map(|(i, g)| (g.to_string(), i)).collect()
}

/// Read the bottom of the screen: whether it's waiting for you (with the question), whether it's running (with seconds run).
pub fn screen_state(lines: &[String]) -> (Option<State>, String, u64) {
    let nonempty: Vec<&str> = lines.iter().map(|l| l.as_str()).filter(|l| !l.trim().is_empty()).collect();
    let tail = &nonempty[nonempty.len().saturating_sub(25)..];
    if tail[tail.len().saturating_sub(12)..].iter().any(|l| ASK.is_match(l)) {
        let q = tail.iter().map(|l| l.trim()).find(|l| l.ends_with('?') || l.ends_with('？')).unwrap_or("").to_string();
        return (Some(State::Ask), q, 0);
    }
    for l in tail.iter().rev() {
        if let Some(c) = RUNNING.captures(l) {
            let n = |i: usize| c.get(i).and_then(|m| m.as_str().parse::<u64>().ok()).unwrap_or(0);
            return (Some(State::Running), String::new(), n(1) * 3600 + n(2) * 60 + n(3));
        }
    }
    (None, String::new(), 0)
}

/// Drop trailing blank lines ("blank" lines carrying only escape sequences count too)
fn trim_tail(out: String) -> Vec<String> {
    let mut lines: Vec<String> = out.lines().map(|l| l.trim_end().to_string()).collect();
    while lines.last().is_some_and(|l| crate::ansi::strip(l).trim().is_empty()) {
        lines.pop();
    }
    lines
}

/// Single-pane screen capture (with colors) on a specific backend, used for on-demand preview refreshes.
pub fn capture_screen_on(kind: backend::Kind, pane: &str) -> Vec<String> {
    trim_tail(backend::of(kind).capture(pane, Shot { ansi: true, ..Shot::default() }))
}

/// Full-screen history capture on a specific backend.
pub fn capture_history_on(kind: backend::Kind, target: &str) -> Vec<String> {
    const HISTORY: u32 = 3000;
    trim_tail(backend::of(kind).capture(target, Shot { ansi: true, join: true, back: HISTORY }))
}

/// The title the pane wrote itself: Claude's "✳ project title" minus the status symbol; never written (tmux defaults to
/// the hostname "myhost.local") counts as empty
fn own_title(title: &str) -> String {
    let mut cs = title.chars();
    let t: String = match (cs.next(), cs.next()) {
        (Some(c0), Some(' ')) if !c0.is_alphanumeric() => cs.collect(),
        _ => title.to_string(),
    };
    if t.split('.').next() == Some(HOST.as_str()) { String::new() } else { t }
}

/// All registered sessions sit under this one "profile" (aca has no profiles; the field only tells "registered" from
/// "plain tmux session")
pub const REGISTERED: &str = "default";

/// Sessions registered without a group are listed under this name.
/// Ungrouped sessions go into this section in the UI. An internal name (UI state is keyed by it), not translated;
/// ui.rs's group_label translates it for display
pub const UNGROUPED: &str = "未分组";

/// What "B copy" copies: the directory, plus Claude's / Codex's own conversation id
fn copy_info(path: &str, conv: &str) -> String {
    let mut v = vec![];
    if !path.is_empty() {
        v.push(format!("Path: {path}"));
    }
    if !conv.is_empty() {
        v.push(format!("Session: {conv}"));
    }
    v.join("\n")
}

/// One line, safe to paste in the middle of a sentence. Never resolve a transcript to make a reference.
pub fn reference(s: &Session) -> Option<String> {
    if s.profile != REGISTERED || s.deck_id.is_empty() || s.agent == Agent::None {
        return None;
    }
    Some(reference_text(&s.deck_id, &s.title, false))
}

/// A copy can land in any harness. Only an explicit --short omits the CLI hint.
pub(crate) fn reference_text(id: &str, title: &str, short: bool) -> String {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut title = title.replace(['[', ']'], " ").chars().filter(|c| !c.is_control()).take(60).collect::<String>();
    if !title.is_empty() {
        title.insert(0, ' ');
    }
    let mut text = format!("[aca:{id}{title}]");
    if !short {
        text.push_str(&format!(" (aca output {} --recent)", aca_core::agent::sh_quote(id)));
    }
    text
}

/// What `B` copies (and `C` picks from), worked out when pressed: `info` with `Path:` turned into the directory it's really
/// working in (see `workdir`), the one it started in following as `Started in:` when that's elsewhere (Claude files the
/// conversation record under it), and `Home:` the agent's config dir
pub fn copy_text(s: &Session) -> String {
    let work = aca_records::workdir::find(&where_of(s)).dir;
    with_work_home(&s.info, &work, agent_home(s).as_deref())
}

fn with_work_home(info: &str, work: &str, home: Option<&str>) -> String {
    let mut v = vec![];
    for l in info.lines() {
        match l.strip_prefix("Path: ") {
            Some(p) if !work.is_empty() && work != p => {
                v.push(format!("Path: {work}"));
                v.push(format!("Started in: {p}"));
            }
            _ => v.push(l.to_string()),
        }
    }
    v.extend(home.map(|h| format!("Home: {h}")));
    v.join("\n")
}

/// The sandbox a registered session runs in, empty = on this Mac
fn sandbox_of(cfg: &Config, s: &store::Session) -> String {
    if cfg.sandbox.is_empty() {
        return String::new();
    }
    aca_core::sandbox::of_session(cfg, s).map(|(n, _)| n.to_string()).unwrap_or_default()
}

/// An agent started by hand (in a shell session or a plain tmux session): `home` is the config dir in its process environment,
/// matched back to a registered account name, else the directory name
fn identify(tool: &str, home: Option<String>, cfg: &Config) -> (Agent, String) {
    let agent = kind_of(tool);
    let who = match home {
        Some(dir) => match cfg.accounts.get(tool).and_then(|m| m.iter().find(|(_, a)| a.home == dir)) {
            Some((name, _)) => name.clone(),
            None => dir.rsplit('/').next().unwrap_or(&dir).trim_start_matches('.').to_string(),
        },
        None => tool.to_string(),
    };
    (agent, who)
}

fn state_of(st: status::State) -> State {
    match st {
        status::State::Running => State::Running,
        status::State::Ask => State::Ask,
        status::State::Unread => State::Unread,
        status::State::Idle => State::Idle,
        status::State::Error | status::State::Unknown => State::Error,
        status::State::Exited => State::Dead,
        status::State::Stopped => State::Stopped,
    }
}

/// Match child sessions to their parent (`parent` in the registry). Nested at any depth: hangs under the parent if the parent is
/// listed and in the same group (whether or not the parent is itself a child), otherwise flush left.
/// One that hasn't reached the top after [`DEEP`] levels — parents forming a cycle (a's parent is b, b's parent is a), a parent
/// on a cycle, absurdly deep — is treated as not a child: so the ones hanging can't form a cycle, and walking up finishes
fn link_parents(v: &mut [Session], sessions: &[store::Session]) {
    let by_id: HashMap<&str, &store::Session> = sessions.iter().map(|s| (s.id.as_str(), s)).collect();
    let listed: HashMap<String, (String, String)> =
        v.iter().filter(|s| s.sub.is_none()).map(|s| (s.name.clone(), (s.group.clone(), s.title.clone()))).collect();
    // A session that is its own parent is the same as having no parent (counted that way below too)
    let parent_of = |m: &store::Session| by_id.get(m.parent.as_str()).filter(|_| m.parent != m.id).copied();
    let endless = |m: &store::Session| std::iter::successors(Some(m), |m| parent_of(m)).nth(DEEP).is_some();
    for s in v.iter_mut() {
        let Some(m) = by_id.get(s.family()).filter(|m| !m.parent.is_empty() && m.parent != m.id && !endless(m)) else { continue };
        s.up = match by_id.get(m.parent.as_str()) {
            None => Up::Gone,
            Some(pm) => match listed.get(&pm.id) {
                Some((g, t)) if *g == s.group => Up::Under(pm.id.clone(), t.clone()),
                Some((_, t)) => Up::Apart(pm.id.clone(), t.clone()),
                None => Up::Apart(pm.id.clone(), pm.title.clone()),
            },
        };
    }
}

/// Match forks to their original (`fork_of` in the registry): the title as shown in the list; also noted when the original
/// isn't listed (deleted)
fn link_forks(v: &mut [Session], sessions: &[store::Session]) {
    let from: HashMap<&str, &str> =
        sessions.iter().filter(|s| !s.fork_of.is_empty()).map(|s| (s.id.as_str(), s.fork_of.as_str())).collect();
    if from.is_empty() {
        return;
    }
    let titles: HashMap<String, String> = v.iter().filter(|s| s.sub.is_none()).map(|s| (s.name.clone(), s.title.clone())).collect();
    for s in v.iter_mut().filter(|s| s.sub.is_none()) {
        if let Some(of) = from.get(s.name.as_str()) {
            s.fork = titles.get(*of).map_or(Fork::Gone, |t| Fork::Of(t.clone()));
        }
    }
}

/// Group hints: for `N` / `n` to pick a group by path (see group_for in create.rs)
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GroupHints {
    /// (group path, default path)
    pub groups: Vec<(String, String)>,
}

pub fn group_hints() -> GroupHints {
    let groups = Store::open_scoped().and_then(|s| s.groups()).unwrap_or_default();
    // The default dir is normalized first, like `aca new -g .` (that's what store::group_by_dir compares)
    GroupHints { groups: groups.into_iter().map(|g| (g.path, paths::real(&g.default_path))).collect() }
}

/// Full-registry parent links and runtime notify rules used by `U` (reparent) and `^Z` undo.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParentFacts {
    /// Registered session id -> stored `parent` id (empty when standalone).
    pub parents: HashMap<String, String>,
    /// Registered session id -> raw stored `Run::notify` (empty = default, `"none"` = silent, or event set).
    pub notifies: HashMap<String, String>,
}

impl ParentFacts {
    /// All strict descendants of `roots` across the whole registry (including cross-group rows), cycle-safe.
    pub fn descendants(&self, roots: &[String]) -> HashSet<String> {
        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for (id, parent) in &self.parents {
            if !parent.is_empty() {
                children.entry(parent.as_str()).or_default().push(id.as_str());
            }
        }
        let mut seen: HashSet<&str> = roots.iter().map(String::as_str).collect();
        let mut queue: std::collections::VecDeque<&str> = roots.iter().map(String::as_str).collect();
        let mut out = HashSet::new();
        while let Some(cur) = queue.pop_front() {
            if let Some(kids) = children.get(cur) {
                for &kid in kids {
                    if seen.insert(kid) {
                        out.insert(kid.to_string());
                        queue.push_back(kid);
                    }
                }
            }
        }
        out
    }

    pub fn parent_of(&self, id: &str) -> &str {
        self.parents.get(id).map(String::as_str).unwrap_or("")
    }

    pub fn notify_of(&self, id: &str) -> &str {
        self.notifies.get(id).map(String::as_str).unwrap_or("")
    }
}

pub fn parent_facts_from(store: &Store) -> ParentFacts {
    let sessions = store.sessions(true).unwrap_or_default();
    let mut parents = HashMap::with_capacity(sessions.len());
    let mut notifies = HashMap::with_capacity(sessions.len());
    for s in sessions {
        let notify = aca_core::runtime::load(&s.id).notify;
        parents.insert(s.id.clone(), s.parent);
        notifies.insert(s.id, notify);
    }
    ParentFacts { parents, notifies }
}

pub fn parent_facts() -> ParentFacts {
    Store::open_scoped().map(|s| parent_facts_from(&s)).unwrap_or_default()
}

/// group's siblings (those under the same parent, itself included), in list order; None = no such group.
/// ⇧↑ ⇧↓ moving a group counts positions by this
pub fn group_siblings(group: &str) -> Option<Vec<String>> {
    let groups = Store::open_scoped().and_then(|s| s.groups()).ok()?;
    let rows: Vec<(String, i64)> = groups.into_iter().map(|g| (g.path, g.order)).collect();
    siblings(&rows, group)
}

/// group's siblings in rows (those under the same parent group, itself included), ordered among themselves as in the list:
/// by sort_order, then name; None = no group
fn siblings(rows: &[(String, i64)], group: &str) -> Option<Vec<String>> {
    let parent = |p: &str| p.rsplit_once('/').map(|x| x.0.to_string());
    rows.iter().any(|r| r.0 == group).then_some(())?;
    let mut v: Vec<(i64, &str, &str)> =
        rows.iter().filter(|r| parent(&r.0) == parent(group)).map(|(p, o)| (*o, p.rsplit('/').next().unwrap_or(p), p.as_str())).collect();
    v.sort();
    Some(v.into_iter().map(|x| x.2.to_string()).collect())
}

/// Paths recorded in the config / database may contain ~
fn expand(d: &str) -> String {
    paths::expand(d)
}

/// Registered project dirs (archived ones too), newest registered first (candidates when picking a dir in `N`)
pub fn project_dirs() -> Vec<String> {
    let Ok(store) = Store::open_scoped() else { return vec![] };
    let mut rows: Vec<(u64, String)> =
        store.sessions(true).unwrap_or_default().into_iter().filter(|s| !s.dir.is_empty()).map(|s| (s.created, s.dir)).collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    rows.into_iter().map(|r| r.1).collect()
}

/// Sessions someone is attached to in a terminal (by session id). Not `#{session_attached}`: it counts control-mode clients too.
pub(crate) fn humans(clients: &[Client]) -> HashSet<String> {
    clients.iter().filter(|c| !c.control).map(|c| c.session.clone()).collect()
}

fn kind_at(kinds: &[backend::Kind], i: usize) -> backend::Kind {
    kinds.get(i).copied().unwrap_or(crate::host::DEFAULT_PANE_KIND)
}

/// When there was last output (used both to compare with read marks and to compute idle time): the window's activity time;
/// the session's is when someone last touched it, which doesn't follow output
fn output_at(p: &Pane, fallback: u64) -> u64 {
    match (p.seen.output, p.seen.touched) {
        (0, 0) => fallback,
        (0, a) => a,
        (w, _) => w,
    }
}

/// Each session's main pane, keyed by `(backend, sid)`: for registered ones the agent's pane (`@aca_agent`), otherwise the
/// lowest-numbered pane.
/// The other windows / panes hang under it
fn main_panes<'a>(panes: &'a [Pane], kinds: &[backend::Kind], known: &dyn Fn(&str) -> bool) -> HashMap<(backend::Kind, &'a str), &'a Pane> {
    let mut m: HashMap<(backend::Kind, &str), &Pane> = HashMap::new();
    for (i, p) in panes.iter().enumerate() {
        let e = m.entry((kind_at(kinds, i), p.sid.as_str())).or_insert(p);
        let rank = |x: &Pane| (!(known(&x.id) && x.agent), x.window, x.index);
        if rank(p) < rank(e) {
            *e = p;
        }
    }
    m
}

/// What collection needs, read from outside
pub struct Inputs {
    pub now: u64,
    pub cfg: Config,
    pub sessions: Vec<store::Session>,
    pub groups: Vec<store::Group>,
    pub panes: Vec<Pane>,
    /// Backend that owns each pane in `panes` (parallel to `panes`; empty defaults every pane to Tmux)
    pub pane_kinds: Vec<backend::Kind>,
    /// One per pane in panes: each pane's screen (with colors)
    pub screens: Vec<Vec<String>>,
    /// Whether each entry in `screens` was actually captured (parallel to `panes`; empty means every pane was captured)
    pub captured: Vec<bool>,
    /// tmux session ids someone is attached to
    pub attached: HashSet<String>,
    pub kids: Kids,
}

#[derive(Default)]
pub struct Snapshot {
    pub sessions: Vec<Session>,
    pub healthy: bool,
    pub history: Option<crate::history::Stamp>,
}

#[cfg(test)]
pub fn collect() -> Vec<Session> {
    gather(true, true, None).sessions
}

/// Collect sessions, ensuring the currently previewed `(backend, pane)` is freshly captured even on lazy-capture backends.
pub fn collect_with_preview(preview: Option<&(backend::Kind, String)>) -> Snapshot {
    gather(true, true, preview)
}

/// The first screen when the UI opens: schedules aren't read (the first time every session's transcript is read, hundreds of MB
/// taking a few tenths of a second); the refresh two seconds later fills them in
pub fn collect_first() -> Snapshot {
    gather(false, true, None)
}

fn gather(schedules: bool, reconcile: bool, preview: Option<&(backend::Kind, String)>) -> Snapshot {
    let Ok(st) = Store::open_scoped() else { return Snapshot::default() };
    let mut snapshot = collect_for_preview(&st, schedules, reconcile, preview);
    snapshot.history = crate::history::Stamp::read(&st).ok();
    snapshot
}

pub fn collect_for(store: &Store, schedules: bool, reconcile: bool) -> Vec<Session> {
    collect_for_preview(store, schedules, reconcile, None).sessions
}

/// Decides whether `pane` on a lazy-capture backend (where each capture spawns a subprocess) needs a screen capture during a
/// background refresh. Always captures the currently previewed pane; skips dead panes, plain shells without a hand-started agent,
/// and registered sessions whose live state is already authoritatively reported by OSC 7501, hooks, or Agy's title stream
/// (except when waiting/blocked and needing screen text for approval dialogs, or running without an authoritative source).
fn needs_lazy_capture(
    cfg: &Config,
    pane: &Pane,
    reg: Option<&store::Session>,
    run: Option<&Run>,
    kids: &Kids,
    is_preview: bool,
) -> bool {
    if is_preview {
        return true;
    }
    if pane.dead {
        return false;
    }
    let Some(s) = reg else {
        return agent_in(kids, pane).is_some();
    };
    if agent_of_tool(cfg, &s.tool) == Agent::None {
        return agent_in(kids, pane).is_some();
    }
    let Some(r) = run else {
        return true;
    };
    let live_ps = r.ps.as_ref().filter(|ps| pane.pid != 0 && ps.pid == pane.pid && aca_core::relay::STATES.contains(&ps.state.as_str()));
    if let Some(ps) = live_ps {
        if ps.state == "blocked" {
            return true;
        }
        return r.status == "running" && ps.state != "working" && ps.codex_turn.is_none();
    }
    if let Some(agy) = r.agy.as_ref() {
        return r.status == "waiting" || agy.tool_confirmation_pending == Some(true) || agy.agent_state == "reviewing";
    }
    r.status.is_empty() || matches!(r.status.as_str(), "running" | "waiting")
}

fn was_captured(captured: &[bool], i: usize) -> bool {
    captured.get(i).copied().unwrap_or(true)
}

fn collect_for_preview(store: &Store, schedules: bool, reconcile: bool, preview: Option<&(backend::Kind, String)>) -> Snapshot {
    let now = paths::now();
    let cfg = aca_core::config::load();
    let Ok(sessions) = store.sessions(false) else { return Snapshot::default() };
    let groups = store.groups().unwrap_or_default();
    let routers = store.routers().unwrap_or_default();
    let hidden_filter: Option<crate::host::HiddenFilter<'_>> = (!store.is_owner()).then(|| {
        let visible = sessions.iter().map(|s| s.id.as_str()).collect();
        let raw = store.raw_session_ids(true).unwrap_or_default();
        crate::host::HiddenFilter { visible, raw }
    });
    let inventory = crate::host::inventory::Inventory::new(&sessions);
    let managed = inventory.backends();
    let (mut per_backend, kids) = thread::scope(|s| {
        let kids_handle = s.spawn(proc::fg_kids);
        let handles: Vec<_> = managed
            .iter()
            .copied()
            .map(|kind| {
                let hf = hidden_filter.as_ref();
                s.spawn(move || crate::host::adapter(kind).collect_panes(hf).map(|(panes, attached)| (kind, panes, attached)))
            })
            .collect();
        let per: Vec<_> = handles.into_iter().filter_map(|h| h.join().ok()?.ok()).collect();
        (per, kids_handle.join().unwrap_or_default())
    });
    let by_id: HashMap<&str, &store::Session> = sessions.iter().map(|s| (s.id.as_str(), s)).collect();
    let unavailable = inventory.reconcile(&mut per_backend);
    let healthy = per_backend.len() == managed.len() && unavailable.is_empty();
    let screens_per_backend: Vec<(Vec<Vec<String>>, Vec<bool>)> = thread::scope(|s| {
        let cap_handles: Vec<_> = per_backend
            .iter()
            .map(|(kind, panes, _)| {
                let kind = *kind;
                let lazy = crate::host::adapter(kind).lazy_screen_capture();
                let want: Vec<bool> = if !lazy {
                    vec![true; panes.len()]
                } else {
                    panes
                        .iter()
                        .map(|p| {
                            let is_preview = preview.is_some_and(|(pk, pp)| *pk == kind && pp == &p.pane);
                            let reg = by_id.get(p.id.as_str()).copied();
                            let run = reg.map(|rs| status::load(&rs.id));
                            needs_lazy_capture(&cfg, p, reg, run.as_ref(), &kids, is_preview)
                        })
                        .collect()
                };
                s.spawn(move || {
                    if !lazy {
                        let ids: Vec<&str> = panes.iter().map(|p| p.pane.as_str()).collect();
                        let got = backend::of(kind)
                            .capture_many(&ids, Shot { ansi: true, ..Shot::default() })
                            .into_iter()
                            .map(trim_tail)
                            .collect::<Vec<_>>();
                        return (got, want);
                    }
                    let ids: Vec<&str> = panes.iter().zip(&want).filter_map(|(p, &w)| w.then_some(p.pane.as_str())).collect();
                    let mut got = backend::of(kind)
                        .capture_many(&ids, Shot { ansi: true, ..Shot::default() })
                        .into_iter()
                        .map(trim_tail);
                    let mut out = Vec::with_capacity(panes.len());
                    for &w in &want {
                        out.push(if w { got.next().unwrap_or_default() } else { vec![] });
                    }
                    (out, want)
                })
            })
            .collect();
        cap_handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    let total: usize = per_backend.iter().map(|(_, p, _)| p.len()).sum();
    let mut panes = Vec::with_capacity(total);
    let mut pane_kinds = Vec::with_capacity(total);
    let mut screens = Vec::with_capacity(total);
    let mut captured = Vec::with_capacity(total);
    let mut attached = HashSet::new();
    for ((kind, b_panes, b_attached), (b_screens, b_cap)) in per_backend.into_iter().zip(screens_per_backend) {
        pane_kinds.extend(std::iter::repeat_n(kind, b_panes.len()));
        panes.extend(b_panes);
        screens.extend(b_screens);
        captured.extend(b_cap);
        attached.extend(b_attached);
    }
    // Record pane titles whose title changed first (so the state files read below are current); no need to relist when the
    // session name follows, since registered sessions aren't identified by session name
    if reconcile {
        status::follow_titles(&cfg, &sessions, &panes);
    }
    // Fill in turn ends it didn't report (Codex errors, an untrusted Stop hook) first: so the state files read below are current.
    // Only settle panes whose screen was actually captured (passing an uncaptured empty screen would look Quiet to Claude/Codex).
    if reconcile {
        let cap_panes: Vec<Pane> =
            panes.iter().enumerate().filter(|&(i, _)| was_captured(&captured, i)).map(|(_, p)| p.clone()).collect();
        status::settle(&cfg, &sessions, &cap_panes, &|p| {
            let at = panes.iter().position(|q| q.pane == p.pane && q.sid == p.sid);
            at.map(|i| screens[i].iter().map(|l| crate::ansi::strip(l)).collect()).unwrap_or_default()
        });
    }
    let homes = homes_of(&panes, &kids);
    let home_of = |pid: u32, a: Agent| homes.get(&(pid, a)).cloned().flatten();
    let mut out = build(Inputs { now, cfg, sessions, groups, panes, pane_kinds, screens, captured, attached, kids }, &status::load, &home_of);
    for row in out.iter_mut().filter(|row| unavailable.contains(&row.deck_id)) {
        row.state = State::Unavailable;
        row.screen_stale = true;
    }
    // Mark rows whose group is effectively private (directly or via a private ancestor)
    if let Ok(policy) = store.visibility_policy() {
        for s in &mut out {
            if !s.group.is_empty() && s.group != "-" && s.group != UNGROUPED {
                s.group_private = policy.effective_visibility(&s.group) == aca_core::acl::Visibility::Private;
            }
        }
    }
    // Subagents each vendor spawned: read their transcripts (see subagent.rs); a session with background ones still running
    // counts as running
    crate::subagent::attach(&mut out, &status::load);
    // Things scheduled and not due yet: only while the agent is still open (gone once the process exits). Transcripts already read
    // are read only for what's newly written. Scheduled messages in the inbox are there even while it's stopped (if it isn't up
    // when one is due, it's delivered once it is)
    if schedules {
        for s in out.iter_mut().filter(|s| s.sub.is_none() && !s.deck_id.is_empty()) {
            let mut due = if s.state.is_open() && s.state != State::Unavailable { aca_core::schedule::due(&status::load(&s.deck_id), now) } else { vec![] };
            due.extend(aca_core::inbox::scheduled_as_due(&s.deck_id));
            due.sort_by_key(|d| d.next.unwrap_or(u64::MAX));
            s.due = due;
        }
    }
    // The groups' routers, each with its thread. The threads are read off the event stream: all of it the first time (so not
    // for the first screen), then only what was appended
    let ids: Vec<String> = routers.into_iter().map(|(_, id)| id).collect();
    if !store.is_owner() {
        let mut threads = aca_core::thread::Threads::new();
        if schedules {
            threads.refresh(&ids);
        }
        for s in out.iter_mut().filter(|s| s.sub.is_none() && ids.contains(&s.deck_id)) {
            s.router = true;
            s.thread = aca_core::thread::filter_entries(store, store.actor(), threads.of(&s.deck_id).to_vec()).unwrap_or_default();
        }
    } else {
        let mut threads = THREADS.lock().unwrap_or_else(|e| e.into_inner());
        if schedules {
            threads.refresh(&ids);
        }
        for s in out.iter_mut().filter(|s| s.sub.is_none() && ids.contains(&s.deck_id)) {
            s.router = true;
            s.thread = threads.of(&s.deck_id).to_vec();
        }
    }
    Snapshot { sessions: out, healthy, history: None }
}

static THREADS: LazyLock<std::sync::Mutex<aca_core::thread::Threads>> = LazyLock::new(Default::default);

type Homes = HashMap<(u32, Agent), Option<String>>;

/// Config dirs used by the agents running in panes: (pid, vendor) → dir.
/// Needs the process environment (one `ps` per process, 2–3 ms); a process's environment doesn't change, so answers are cached;
/// those not yet asked are asked in parallel
fn homes_of(panes: &[Pane], kids: &Kids) -> Homes {
    static HOMES: LazyLock<std::sync::Mutex<Homes>> = LazyLock::new(Default::default);
    let want: HashSet<(u32, Agent)> =
        panes.iter().filter(|p| !p.dead).filter_map(|p| agent_in(kids, p)).map(|(tool, pid)| (pid, kind_of(tool))).collect();
    let mut known = HOMES.lock().unwrap_or_else(|e| e.into_inner());
    // Drop processes that are gone (the pid may be reused by another process later)
    known.retain(|k, _| want.contains(k));
    let missing: Vec<(u32, Agent)> = want.into_iter().filter(|k| !known.contains_key(k)).collect();
    let got: Vec<Option<String>> = thread::scope(|s| {
        let hs: Vec<_> = missing.iter().map(|&(pid, agent)| s.spawn(move || config_home(pid, agent))).collect();
        hs.into_iter().map(|h| h.join().unwrap_or(None)).collect()
    });
    known.extend(missing.into_iter().zip(got));
    known.clone()
}

/// What's seen on screen: if it can tell which vendor runs inside, use that vendor's own reader (the one in aca-core, shared
/// with registered sessions); otherwise read it the Claude way
fn seen_state(tool: Option<&str>, plain: &[String]) -> (Option<State>, String, u64) {
    use aca_core::screen::Seen;
    match tool.and_then(aca_core::agent::builtin) {
        Some(agent) => match agent.screen(plain) {
            Seen::Ask(q) => (Some(State::Ask), q, 0),
            Seen::Running(n) => (Some(State::Running), String::new(), n),
            Seen::Quiet | Seen::Moving | Seen::Unsure => (None, String::new(), 0),
        },
        None => screen_state(plain),
    }
}

/// Text on one line, runs of whitespace (newlines included) made one space
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether a turn's prompt is what you typed, not something that opened the turn for you: a background task finishing (Claude gets
/// `<task-notification>…`) or a message aca typed in from another session, a schedule or a delegated task (`[aca] …`, see
/// `aca_core::inbox`). The hook puts back what you said yourself once such a turn ends
pub fn by_you(prompt: &str) -> bool {
    let t = prompt.trim_start();
    let tag = t.strip_prefix('<').and_then(|r| r.split_once('>')).map(|(tag, _)| tag);
    let notice = tag.is_some_and(|tag| !tag.is_empty() && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    !notice && !t.starts_with("[aca] ")
}

/// The first sentence of a reply, for the list: its first line with text, without Markdown marks (heading, list, quote, bold,
/// code), cut after the first 。！？ or ". " "! " "? ". The list clips it further to fit
pub fn first_sentence(text: &str) -> String {
    let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("```") && !l.starts_with("---")) else {
        return String::new();
    };
    let line = line.trim_start_matches(['#', '>', '-', '*', '+', ' ']);
    // A numbered list item: "1. " / "2) "
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let line = match line[digits..].strip_prefix(['.', ')']) {
        Some(rest) if digits > 0 && rest.starts_with(' ') => rest,
        _ => line,
    };
    let line = one_line(&line.replace("**", "").replace('`', ""));
    let end = line.char_indices().find_map(|(i, c)| match c {
        '。' | '！' | '？' => Some(i + c.len_utf8()),
        '.' | '!' | '?' if line[i + 1..].starts_with(' ') => Some(i + 1),
        _ => None,
    });
    end.map_or(line.clone(), |e| line[..e].to_string())
}

/// Merge the registry, the panes actually in tmux, the state the hook writes and what's seen on screen into the list.
/// `run`: a session's runtime state (written by the hook); `home_of`: config dir in a process environment (to identify the
/// account of an agent started by hand)
pub fn build(inp: Inputs, run: &dyn Fn(&str) -> Run, home_of: &dyn Fn(u32, Agent) -> Option<String>) -> Vec<Session> {
    let Inputs { now, cfg, sessions, groups, panes, pane_kinds, screens, captured, attached, kids } = inp;
    let by_id: HashMap<&str, &store::Session> = sessions.iter().map(|s| (s.id.as_str(), s)).collect();
    let group_name = |g: &str| if g.is_empty() { UNGROUPED.to_string() } else { g.to_string() };
    let mut order: HashMap<String, i64> = groups.iter().map(|g| (g.path.clone(), g.order)).collect();
    // Ungrouped ones go after all groups
    order.insert(UNGROUPED.into(), i64::MAX);
    let names: Vec<String> = sessions.iter().map(|s| group_name(&s.group)).collect();
    // Empty groups get a position too (the list still shows their title)
    let ranks = group_ranks(names.iter().map(String::as_str).chain(groups.iter().map(|g| g.path.as_str())), &order);
    let mains = main_panes(&panes, &pane_kinds, &|id| by_id.contains_key(id));
    // Claude's process name is its version number (and so is the window name tmux sets automatically); write it as claude
    let pretty = |n: &str| aca_core::agent::by_comm(n).map_or_else(|| n.to_string(), String::from);
    // The same registered id recorded on two sessions (shouldn't happen): only the first one met counts, others are plain sessions
    let mut claimed: HashSet<&str> = HashSet::new();
    let mut out: Vec<Session> = vec![];
    let mut subs: Vec<(backend::Kind, &Pane, Vec<String>, bool)> = vec![];
    for ((i, p), screen) in panes.iter().enumerate().zip(screens) {
        let kind = kind_at(&pane_kinds, i);
        let cap = was_captured(&captured, i);
        if mains.get(&(kind, p.sid.as_str())).is_none_or(|m| m.pane != p.pane) {
            subs.push((kind, p, screen, cap));
            continue;
        }
        let plain: Vec<String> = if cap { screen.iter().map(|l| crate::ansi::strip(l)).collect() } else { vec![] };
        let running = agent_in(&kids, p).filter(|_| !p.dead);
        let (scr, scr_q, scr_ran) = if cap { seen_state(running.map(|r| r.0), &plain) } else { (None, String::new(), 0) };
        let spinning = p.title.chars().next().is_some_and(|c| SPINNER.contains(c));
        let reg = by_id.get(p.id.as_str()).copied().filter(|s| claimed.insert(s.id.as_str()));
        let Some(s) = reg else {
            let act = output_at(p, now);
            // Plain tmux session or unregistered Tern tab: whatever the screen says; if claude / codex was started inside by hand,
            // the vendor and account come from that process
            let state = match scr {
                _ if p.dead => State::Dead,
                Some(st) => st,
                None if spinning => State::Running,
                None => State::Idle,
            };
            let (agent, who) = match running {
                Some((tool, pid)) => identify(tool, home_of(pid, kind_of(tool)), &cfg),
                None => (Agent::None, String::new()),
            };
            let own = own_title(&p.title);
            let adapter = crate::host::adapter(kind);
            let (name, title) = adapter.unregistered_row_identity(p, &own);
            out.push(Session {
                name,
                tmux: p.sid.clone(),
                title,
                locked: false,
                group: "-".into(),
                state,
                question: scr_q,
                asked: None,
                recall: Default::default(),
                replied: String::new(),
                idle_for: now.saturating_sub(act),
                active_at: act,
                interaction_at: act,
                ran: scr_ran,
                attached: adapter.tracks_attached() && attached.contains(&p.sid),
                screen,
                screen_stale: !cap && !p.pane.is_empty(),
                pinned: false,
                noted: false,
                group_noted: false,
                group_private: false,
                space: crate::spaces::HOME,
                dir: p.path.clone(),
                profile: String::new(),
                tool: String::new(),
                account: String::new(),
                agent,
                who,
                within: String::new(),
                pid: running.map_or(0, |r| r.1),
                deck_id: String::new(),
                info: format!("Path: {}", p.path),
                worktree: false,
                slot: (usize::MAX, 0, 0),
                pane: p.pane.clone(),
                sub: None,
                up: Up::Top,
                fork: Fork::No,
                subagents: vec![],
                subagent: None,
                tokens: vec![],
                error: String::new(),
                error_kind: String::new(),
                idle_stopped: 0,
                due: vec![],
                router: false,
                desk: false,
                scratch: 0,
                ticket: String::new(),
                thread: vec![],
                host: "local".into(),
                backend: Some(kind),
                last_backend: Some(kind),
                blank: false,
            });
            continue;
        };
        let r = run(&s.id);
        let handle = aca_core::agent::of(&cfg, s).ok().map(|x| x.0);
        let seen = handle.as_ref().filter(|_| cap && !p.dead).map(|h| status::look(&s.id, &**h, &plain));
        let (st, question, ran) = status::merge(Some(p), &r, seen.as_ref(), now);
        let (mut state, mut question, mut ran) = (state_of(st), question, ran);
        let shell = agent_of_tool(&cfg, &s.tool) == Agent::None;
        // A session opened as a shell has no hook and no vendor reader: an agent started inside by hand that's asking / running goes
        // by the screen
        if shell && state == State::Idle {
            match scr {
                Some(x) => (state, question, ran) = (x, scr_q, scr_ran),
                None if spinning => state = State::Running,
                None => {}
            }
        }
        // An agent that isn't running but is still open counts idle time from what the hook reported (see `Run::hook_at`): otherwise
        // one unused for days would turn into minutes ago on a redraw
        let act = match r.hook_at() {
            _ if p.dead => r.activity_at(s.created),
            at if at > 0 && !shell && matches!(state, State::Idle | State::Unread | State::Ask | State::Error) => at,
            // Tern doesn't supply pane timestamps. A refresh alone shouldn't make every such session recent.
            _ => output_at(p, r.activity_at(s.created)),
        };
        let interaction_at = if p.dead {
            r.activity_at(s.created)
        } else {
            r.activity_at(s.created).max(p.seen.touched).max(p.seen.last_attached)
        };
        let (agent, who) = match running.filter(|_| shell) {
            Some((tool, pid)) => identify(tool, home_of(pid, kind_of(tool)), &cfg),
            None => registered(&cfg, s),
        };
        let conv = if r.conv.is_empty() { s.conv.clone() } else { r.conv.clone() };
        // Waiting for you: what it asks as answering reads it, and what the list can answer it with
        let asked = (state == State::Ask).then(|| {
            let what = answer::asking(&r, &plain).at(s, p);
            Asked { offer: answer::offer(handle.as_deref().filter(|_| p.agent), &what), what }
        });
        let group = group_name(&s.group);
        // A shell session's dir is wherever it cd'd to (the registered one is only where it opened)
        let dir = if shell && !p.path.is_empty() { p.path.clone() } else { s.dir.clone() };
        out.push(Session {
            name: s.id.clone(),
            tmux: p.sid.clone(),
            title: status::title(s, &r),
            locked: s.title_locked,
            slot: (ranks[&group], s.order, s.created as i64),
            group,
            state,
            question,
            asked,
            recall: CardPreview {
                prompt: r.prompt.chars().take(500).collect(),
                conv: conv.clone(),
                last_input: r.user_words.as_ref().map_or(0, |w| w.ts),
            },
            replied: first_sentence(&r.last),
            idle_for: now.saturating_sub(act),
            active_at: act,
            interaction_at,
            ran,
            attached: crate::host::adapter(kind).tracks_attached() && attached.contains(&p.sid),
            screen,
            screen_stale: !cap && !p.pane.is_empty(),
            pinned: false,
            noted: false,
            group_noted: false,
            group_private: false,
            space: crate::spaces::HOME,
            info: copy_info(&dir, &conv),
            dir,
            profile: REGISTERED.into(),
            tool: if shell { String::new() } else { s.tool.clone() },
            account: s.account.clone(),
            agent,
            who,
            within: sandbox_of(&cfg, s),
            pid: running.map_or(0, |r| r.1),
            deck_id: s.id.clone(),
            worktree: false,
            pane: p.pane.clone(),
            sub: None,
            up: Up::Top,
            fork: Fork::No,
            subagents: vec![],
            subagent: None,
            tokens: r.live_tokens(now).into_iter().collect(),
            error: if state == State::Error { r.error.clone() } else { String::new() },
            error_kind: if state == State::Error { r.error_kind.clone() } else { String::new() },
            idle_stopped: if p.dead { r.idle_stopped } else { 0 },
            due: vec![],
            router: false,
            desk: false,
            scratch: 0,
            ticket: String::new(),
            thread: vec![],
            host: "local".into(),
            backend: Some(kind),
            last_backend: Some(kind),
            blank: false,
        });
    }
    // Extra windows inside a session (prefix c) and split panes (prefix % / "): listed under the session, with their own state and
    // their own agent detection.
    // Can't be restarted / renamed; d closes and D stops this pane
    let by_sid: HashMap<(Option<backend::Kind>, String), Session> = out.iter().map(|s| ((s.backend, s.tmux.clone()), s.clone())).collect();
    for (kind, p, screen, cap) in subs {
        let Some(parent) = by_sid.get(&(Some(kind), p.sid.clone())) else { continue };
        let plain: Vec<String> = if cap { screen.iter().map(|l| crate::ansi::strip(l)).collect() } else { vec![] };
        let running = agent_in(&kids, p).filter(|_| !p.dead);
        let (scr, question, ran) = if cap { seen_state(running.map(|r| r.0), &plain) } else { (None, String::new(), 0) };
        let spinning = p.title.chars().next().is_some_and(|c| SPINNER.contains(c));
        let state = match scr {
            _ if p.dead => State::Dead,
            Some(s @ (State::Ask | State::Running)) => s,
            _ if spinning => State::Running,
            _ => State::Idle,
        };
        let (agent, who) = match running {
            Some((tool, pid)) => identify(tool, home_of(pid, kind_of(tool)), &cfg),
            None => (Agent::None, String::new()),
        };
        let own = own_title(&p.title);
        let split = p.win_panes > 1;
        let title = match () {
            _ if !own.is_empty() => own,
            // Unsplit window: the window name (the new name if renamed; otherwise tmux writes the foreground command); an unnamed new
            // window is called tmux, which doesn't count
            _ if !split && !p.win_name.is_empty() && p.win_name != "tmux" => pretty(&p.win_name),
            _ => pretty(&p.cmd),
        };
        let act = output_at(p, now);
        out.push(Session {
            name: format!("{}\u{1}{}", parent.name, p.pane),
            title,
            state,
            question,
            asked: None,
            recall: Default::default(),
            replied: String::new(),
            idle_for: now.saturating_sub(act),
            active_at: act,
            interaction_at: act,
            ran,
            attached: false,
            screen,
            screen_stale: !cap && !p.pane.is_empty(),
            pinned: false,
            noted: false,
            group_noted: false,
            space: crate::spaces::HOME,
            dir: p.path.clone(),
            deck_id: String::new(),
            info: format!("Path: {}", p.path),
            worktree: false,
            agent,
            who,
            within: String::new(),
            pid: running.map_or(0, |r| r.1),
            pane: p.pane.clone(),
            sub: Some(Sub { parent: parent.name.clone(), parent_title: parent.title.clone(), win: p.window, pane: p.index, split }),
            idle_stopped: 0,
            due: vec![],
            router: false,
            desk: false,
            scratch: 0,
            ticket: String::new(),
            thread: vec![],
            ..parent.clone()
        });
    }
    // Registered but not in tmux (computer rebooted after stopping, tmux server gone): listed anyway, ⏎ restarts and carries on
    let live: HashSet<String> = out.iter().map(|s| s.name.clone()).collect();
    for s in sessions.iter().filter(|s| !live.contains(&s.id)) {
        let r = run(&s.id);
        let (agent, who) = registered(&cfg, s);
        // Restoring counts as recent activity in the list. Only stopped_at controls History.
        let at = r.activity_at(s.created);
        let conv = if r.conv.is_empty() { s.conv.clone() } else { r.conv.clone() };
        let group = group_name(&s.group);
        out.push(Session {
            name: s.id.clone(),
            tmux: String::new(),
            title: status::title(s, &r),
            locked: s.title_locked,
            slot: (ranks[&group], s.order, s.created as i64),
            group,
            state: if r.status == "error" { State::Crashed } else { State::Stopped },
            question: String::new(),
            asked: None,
            recall: CardPreview {
                prompt: r.prompt.chars().take(500).collect(),
                conv: conv.clone(),
                last_input: r.user_words.as_ref().map_or(0, |w| w.ts),
            },
            replied: first_sentence(&r.last),
            idle_for: now.saturating_sub(at),
            active_at: at,
            interaction_at: at,
            ran: 0,
            attached: false,
            screen: vec![],
            screen_stale: false,
            pinned: false,
            noted: false,
            group_noted: false,
            group_private: false,
            space: crate::spaces::HOME,
            dir: s.dir.clone(),
            profile: REGISTERED.into(),
            tool: if agent == Agent::None { String::new() } else { s.tool.clone() },
            account: s.account.clone(),
            agent,
            who,
            within: sandbox_of(&cfg, s),
            pid: 0,
            deck_id: s.id.clone(),
            info: copy_info(&s.dir, &conv),
            worktree: false,
            pane: String::new(),
            sub: None,
            up: Up::Top,
            fork: Fork::No,
            subagents: vec![],
            subagent: None,
            tokens: vec![],
            error: String::new(),
            error_kind: String::new(),
            idle_stopped: r.idle_stopped,
            due: vec![],
            router: false,
            desk: false,
            scratch: 0,
            ticket: String::new(),
            thread: vec![],
            host: "local".into(),
            backend: None,
            last_backend: r.backend.as_ref().and_then(|b| backend::Kind::parse(&b.kind)),
            blank: false,
        });
    }
    // Groups with no session at all (subgroups included): one item each, the list still shows their title, and N with the
    // highlight on it opens in that group. All sink to the very bottom of the list
    let within = |g: &str, top: &str| g == top || g.strip_prefix(top).is_some_and(|r| r.starts_with('/'));
    for g in groups.iter().filter(|g| !sessions.iter().any(|s| within(&s.group, &g.path))) {
        out.push(blank_row(&g.path, ranks[&g.path]));
    }
    link_parents(&mut out, &sessions);
    link_forks(&mut out, &sessions);
    sort_sessions(&mut out);
    out
}

/// Key of an empty group's item: this char, then the group (never in a session key)
const BLANK: char = '\u{3}';

/// The item an empty group takes in the list (`Session::blank`): not a session, no pane, dir or registered id.
/// After all sessions (plain tmux sessions included); empty groups among themselves by group order (rank)
pub fn blank_row(group: &str, rank: usize) -> Session {
    Session {
        name: format!("{BLANK}{group}"),
        tmux: String::new(),
        title: String::new(),
        locked: false,
        group: group.to_string(),
        state: State::Idle,
        question: String::new(),
        asked: None,
        recall: Default::default(),
        replied: String::new(),
        idle_for: 0,
        active_at: 0,
        interaction_at: 0,
        ran: 0,
        attached: false,
        screen: vec![],
        screen_stale: false,
        pinned: false,
        noted: false,
        group_noted: false,
        group_private: false,
        space: crate::spaces::HOME,
        dir: String::new(),
        profile: REGISTERED.into(),
        tool: String::new(),
        account: String::new(),
        agent: Agent::None,
        who: String::new(),
        within: String::new(),
        pid: 0,
        deck_id: String::new(),
        info: String::new(),
        worktree: false,
        slot: (usize::MAX, 1, rank as i64),
        pane: String::new(),
        sub: None,
        up: Up::Top,
        fork: Fork::No,
        subagents: vec![],
        subagent: None,
        tokens: vec![],
        error: String::new(),
        error_kind: String::new(),
        idle_stopped: 0,
        due: vec![],
        router: false,
        desk: false,
        scratch: 0,
        ticket: String::new(),
        thread: vec![],
        host: String::new(),
        backend: None,
        last_backend: None,
        blank: true,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use aca_core::backend::Attention;
    use aca_records::agent::accounts;

    #[test]
    fn a_reply_gives_the_list_its_first_sentence_without_markdown() {
        assert_eq!(first_sentence("改好了。测试也过了。"), "改好了。");
        assert_eq!(first_sentence("\n\n## 结论\n\n后面"), "结论");
        assert_eq!(first_sentence("- **装好了**,`aca` 是新的\n- 第二条"), "装好了,aca 是新的");
        assert_eq!(first_sentence("1. 范围\n2. 任务"), "范围");
        assert_eq!(first_sentence("Done. Tests pass."), "Done.");
        assert_eq!(first_sentence("v0.1.2 is out"), "v0.1.2 is out");
        assert_eq!(first_sentence("```sh\nmake\n```"), "make");
        assert_eq!(first_sentence("  \n"), "");
    }

    #[test]
    fn a_notice_is_not_you() {
        assert!(by_you("先跑测试\n\n再提交"));
        assert!(!by_you("<task-notification>\n<task-id>b1</task-id>…"));
        assert!(by_you("a < b 时怎么办"));
        assert!(by_you("<这不是标签>"));
        assert!(!by_you("[aca] 来自会话 zz99「别的」claude:sub:\n补一下测试"));
        assert!(!by_you("[aca] 定时到点了(你 2 分钟前定的):\n回来看看 CI"));
    }

    fn v(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_terminal_clients_count_as_open_elsewhere() {
        // $1 has someone attached (plus a control-mode client); $2 has only a control-mode client, the person left long ago
        let c = |control: bool, session: &str| Client { control, session: session.into(), ..Default::default() };
        let got = humans(&[c(false, "$1"), c(true, "$1"), c(true, "$2"), c(false, "$3")]);
        let mut got: Vec<_> = got.into_iter().collect();
        got.sort();
        assert_eq!(got, ["$1", "$3"]);
        assert!(humans(&[]).is_empty());
    }

    #[test]
    fn detects_ask_with_question() {
        let s =
            v(&["● 我需要你拍板", "", "要用哪个方案?", "", "❯ 1. B", "  2. A", "", "Enter to select · ↑/↓ to navigate · Esc to cancel"]);
        assert_eq!(screen_state(&s), (Some(State::Ask), "要用哪个方案?".into(), 0));
    }

    #[test]
    fn detects_running_duration() {
        let bar = "─".repeat(40);
        let s = v(&[
            "⏺ Bash(ls)",
            "· Smooshing… (1h 9m 1s · ↓ 9.1k tokens · esc to interrupt)",
            &bar,
            "❯ ",
            &bar,
            "  ⏵⏵ bypass permissions on",
        ]);
        assert_eq!(screen_state(&s), (Some(State::Running), String::new(), 4141));
        let s = v(&["· Thinking… (45s · ↑ 1k tokens)", &bar, "❯ ", &bar]);
        assert_eq!(screen_state(&s).2, 45);
    }

    #[test]
    fn finished_is_not_running() {
        let bar = "─".repeat(40);
        let s = v(&["⏺ 完成了。", "✻ Sautéed for 1m 49s", &bar, "❯ ", &bar, "  ⏵⏵ bypass permissions on (shift+tab to cycle)"]);
        assert_eq!(screen_state(&s).0, None);
    }

    #[test]
    fn output_time_is_the_window_activity_not_the_last_attach() {
        // Entered and looked at 100, came back; Claude kept running and finished at 500. The session's activity stays at 100
        let p = Pane { seen: Attention { touched: 100, output: 500, ..Default::default() }, ..Default::default() };
        assert_eq!(output_at(&p, 7), 500);
        assert_eq!(output_at(&Pane { seen: Attention { touched: 100, ..Default::default() }, ..Default::default() }, 7), 100);
        assert_eq!(output_at(&Pane::default(), 7), 7); // unreadable counts as now
    }

    fn pane(sid: &str, id: &str, agent: bool, pane: &str, win: u32, idx: u32) -> Pane {
        Pane {
            sid: sid.into(),
            session: format!("名字{sid}"),
            id: id.into(),
            agent,
            pane: pane.into(),
            window: win,
            index: idx,
            win_panes: 1,
            ..Default::default()
        }
    }

    #[test]
    fn the_agent_pane_is_the_session_and_the_rest_hang_under_it() {
        let panes = [
            // Registered session: the agent is in window 2 (window 1 was opened later and moved to the front)
            pane("$1", "ab12", false, "%5", 1, 0),
            pane("$1", "ab12", true, "%3", 2, 0),
            // Plain tmux session: the lowest-numbered pane
            pane("$2", "", false, "%8", 1, 1),
            pane("$2", "", false, "%7", 1, 0),
            // Marked but missing from the registry (registration deleted): a plain session
            pane("$3", "gone", true, "%10", 2, 0),
            pane("$3", "gone", false, "%9", 1, 0),
        ];
        let mains = main_panes(&panes, &[], &|id| id == "ab12");
        assert_eq!(
            (
                mains[&(backend::Kind::Tmux, "$1")].pane.as_str(),
                mains[&(backend::Kind::Tmux, "$2")].pane.as_str(),
                mains[&(backend::Kind::Tmux, "$3")].pane.as_str(),
            ),
            ("%3", "%7", "%9")
        );
        assert_eq!(own_title("✳ 修登录"), "修登录");
        assert_eq!(own_title(&format!("{}.local", *HOST)), ""); // tmux's default hostname isn't a title
        let sub = |win, pane, split| Sub { parent: "a".into(), parent_title: String::new(), win, pane, split };
        assert_eq!((sub(2, 0, false).loc(), sub(1, 1, true).loc()), ("#2".to_string(), "#1.1".to_string()));
        // Ordering: sub-panes follow right after their session, by window and pane index
        let mk = |name: &str, s: Option<Sub>| Session { name: name.into(), sub: s, ..mk_session() };
        let mut v = vec![mk("b", None), mk("a\u{1}%5", Some(sub(2, 0, false))), mk("a\u{1}%3", Some(sub(1, 1, true))), mk("a", None)];
        sort_sessions(&mut v);
        assert_eq!(v.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["a", "a\u{1}%3", "a\u{1}%5", "b"]);
    }

    pub(crate) fn mk_session() -> Session {
        Session {
            name: String::new(),
            tmux: String::new(),
            title: String::new(),
            locked: false,
            group: "-".into(),
            state: State::Idle,
            question: String::new(),
            asked: None,
            recall: Default::default(),
            replied: String::new(),
            idle_for: 0,
            active_at: 0,
            interaction_at: 0,
            ran: 0,
            attached: false,
            screen: vec![],
            screen_stale: false,
            pinned: false,
            noted: false,
            group_noted: false,
            group_private: false,
            space: crate::spaces::HOME,
            dir: String::new(),
            profile: String::new(),
            tool: String::new(),
            account: String::new(),
            agent: Agent::None,
            who: String::new(),
            within: String::new(),
            pid: 0,
            deck_id: String::new(),
            info: String::new(),
            worktree: false,
            slot: (0, 0, 0),
            pane: String::new(),
            sub: None,
            up: Up::Top,
            fork: Fork::No,
            subagents: vec![],
            subagent: None,
            tokens: vec![],
            error: String::new(),
            error_kind: String::new(),
            idle_stopped: 0,
            due: vec![],
            router: false,
            desk: false,
            scratch: 0,
            ticket: String::new(),
            thread: vec![],
            host: String::new(),
            backend: None,
            last_backend: None,
            blank: false,
        }
    }

    #[test]
    fn recent_first_within_each_group_and_registry_order_for_ties() {
        let mk = |name: &str, title: &str, st: State, active_at: u64, slot: (usize, i64, i64)| Session {
            name: name.into(),
            title: title.into(),
            state: st,
            active_at,
            interaction_at: active_at,
            slot,
            ..mk_session()
        };
        let mut v = vec![
            mk("d", "甲", State::Ask, 99999, (usize::MAX, 0, 0)), // plain tmux session, last even when waiting for you
            mk("c", "乙", State::Dead, 100, (1, 0, 0)),
            mk("b", "丙", State::Idle, 50, (0, 2, 0)),
            mk("a", "丁", State::Running, 10, (0, 1, 7)),
            mk("e", "戊", State::Idle, 10, (0, 1, 3)), // same sort_order goes by creation time
        ];
        sort_sessions(&mut v);
        let order: Vec<&str> = v.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(order, ["b", "e", "a", "c", "d"]);
    }

    fn reg(id: &str, tool: &str, group: &str, order: i64, created: u64) -> store::Session {
        store::Session {
            id: id.into(),
            title: id.into(),
            tool: tool.into(),
            group: group.into(),
            order,
            dir: "/p".into(),
            created,
            ..Default::default()
        }
    }

    #[test]
    fn children_hang_under_their_parent_at_every_level() {
        let kid = |id: &str, group: &str, parent: &str| store::Session { parent: parent.into(), ..reg(id, "claude", group, 0, 1) };
        let sessions = vec![
            store::Session { title: "父".into(), ..reg("p", "claude", "g", 0, 1) },
            reg("q", "claude", "g", 0, 1),
            kid("c1", "g", "p"),
            kid("c2", "h", "p"),    // in another group
            kid("c3", "g", "GONE"), // parent deleted
            kid("gc", "g", "c1"),   // parent is itself a child: hangs under it
            kid("gg", "g", "gc"),   // one level further down
            kid("c2k", "h", "c2"),  // parent is flush left (its own parent is in another group); this one still hangs under it
            store::Session { title: "没列出来的".into(), ..reg("a", "claude", "g", 0, 1) },
            kid("ac", "g", "a"), // parent registered but not listed
        ];
        let mk = |name: &str, group: &str, slot: (usize, i64, i64)| Session {
            name: name.into(),
            title: name.into(),
            group: group.into(),
            slot,
            ..mk_session()
        };
        let win = |of: &Session| Session {
            name: format!("{}\u{1}%9", of.name),
            sub: Some(Sub { parent: of.name.clone(), parent_title: of.title.clone(), win: 2, pane: 0, split: false }),
            ..of.clone()
        };
        let p = Session { title: "父(屏幕)".into(), ..mk("p", "g", (0, 5, 100)) };
        let c1 = mk("c1", "g", (0, 0, 10)); // first in the group, still follows its parent
        let gc = mk("gc", "g", (0, 8, 0));
        let mut v = vec![
            mk("c3", "g", (0, 9, 0)),
            mk("gg", "g", (0, -3, 0)),
            win(&c1),
            c1,
            win(&gc),
            gc,
            mk("ac", "g", (0, 7, 0)),
            mk("c2k", "h", (1, -1, 0)),
            mk("c2", "h", (1, 0, 0)),
            win(&p),
            p,
            mk("q", "g", (0, 1, 50)),
        ];
        link_parents(&mut v, &sessions);
        sort_sessions(&mut v);
        let order: Vec<String> = v.iter().map(|s| s.name.replace('\u{1}', "#")).collect();
        // After a session comes its whole family: its own windows, child sessions (their windows, what they spawned)…
        // only then other sessions
        assert_eq!(order, ["q", "p", "p#%9", "c1", "c1#%9", "gc", "gc#%9", "gg", "ac", "c3", "c2", "c2k"]);
        let up = |n: &str| v.iter().find(|s| s.name == n).unwrap().up.clone();
        let under = Up::Under("p".into(), "父(屏幕)".into()); // the title as shown in the list
        assert_eq!(up("c1"), under);
        assert_eq!(up("c1\u{1}%9"), under); // the window follows its own session
        assert_eq!(up("c2"), Up::Apart("p".into(), "父(屏幕)".into()));
        assert_eq!(up("c3"), Up::Gone);
        assert_eq!(up("gc"), Up::Under("c1".into(), "c1".into()));
        assert_eq!(up("gc\u{1}%9"), Up::Under("c1".into(), "c1".into()));
        assert_eq!(up("gg"), Up::Under("gc".into(), "gc".into()));
        assert_eq!(up("c2k"), Up::Under("c2".into(), "c2".into()));
        assert_eq!(up("ac"), Up::Apart("a".into(), "没列出来的".into()));
        assert_eq!((up("p"), up("q")), (Up::Top, Up::Top));
        // Walking up: nearest first, up to the flush-left one
        let hangs = hangs(&v);
        let chain = |n: &str| v.iter().find(|s| s.name == n).unwrap().ancestors(&hangs).collect::<Vec<_>>().join(" ");
        assert_eq!(
            (chain("gg"), chain("gc\u{1}%9"), chain("c2k"), chain("p")),
            ("gc c1 p".into(), "c1 p".into(), "c2".into(), String::new())
        );
    }

    #[test]
    fn siblings_keep_their_own_order_at_every_level() {
        let mk = |name: &str, up: &str, order: i64| Session {
            name: name.into(),
            title: name.into(),
            group: "g".into(),
            slot: (0, order, 0),
            up: if up.is_empty() { Up::Top } else { Up::Under(up.into(), up.into()) },
            ..mk_session()
        };
        let win = |of: &Session, win: u32| Session {
            name: format!("{}#{win}", of.name),
            sub: Some(Sub { parent: of.name.clone(), parent_title: of.title.clone(), win, pane: 0, split: false }),
            ..of.clone()
        };
        let (a1, a1y) = (mk("a1", "a", 2), mk("a1y", "a1", 1));
        // Order within a group compares only with its own siblings at each level: a2 comes before a1, and a1's whole family
        // (grandchild's windows included) stays together
        let mut v = vec![
            mk("b", "", 2),
            win(&a1y, 2),
            mk("a1x", "a1", 9),
            a1y,
            win(&a1, 3),
            win(&a1, 2),
            a1,
            mk("a2", "a", 1),
            mk("b1", "b", -5),
            mk("a", "", 1),
        ];
        sort_sessions(&mut v);
        let order: Vec<&str> = v.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(order, ["a", "a2", "a1", "a1#2", "a1#3", "a1y", "a1y#2", "a1x", "b", "b1"]);
    }

    #[test]
    fn a_router_leads_its_group_and_subgroup_whatever_its_order_and_its_family_follows_it() {
        let mk = |name: &str, group: &str, slot: (usize, i64, i64), up: &str| Session {
            name: name.into(),
            title: name.into(),
            group: group.into(),
            slot,
            up: if up.is_empty() { Up::Top } else { Up::Under(up.into(), up.into()) },
            ..mk_session()
        };
        let router = |s: Session| Session { router: true, ..s };
        let win = |of: &Session| Session {
            name: format!("{}#2", of.name),
            sub: Some(Sub { parent: of.name.clone(), parent_title: of.title.clone(), win: 2, pane: 0, split: false }),
            router: false,
            ..of.clone()
        };
        // Each router is ordered last by hand and was made last; the worker it sent out is ordered before everything
        let r = router(mk("r", "g", (0, 9, 99), ""));
        let w = mk("w", "g", (0, -5, 98), "r");
        let mut v = vec![
            mk("a", "g", (0, 0, 1), ""),
            win(&w),
            mk("b", "g", (0, 1, 2), ""),
            win(&r),
            w,
            r,
            mk("s1", "g/sub", (1, 0, 1), ""),
            router(mk("r2", "g/sub", (1, 3, 50), "")),
            mk("s2", "g/sub", (1, 1, 2), ""),
            router(mk("hr", "h", (2, 1, 9), "")),
            mk("x", "h", (2, 0, 1), ""),
        ];
        sort_sessions(&mut v);
        let order: Vec<&str> = v.iter().map(|s| s.name.as_str()).collect();
        // The router first in its group, then its windows and the worker hanging under it; a subgroup's router leads that
        // subgroup's rows; the rest keep their order
        assert_eq!(order, ["r", "r#2", "w", "w#2", "a", "b", "r2", "s1", "s2", "hr", "x"]);
    }

    /// Forks don't hang under the original: flush left, they only remember what they forked from (the title as shown in the
    /// list); original not listed = deleted
    #[test]
    fn forks_stay_top_level_and_remember_who_they_came_from() {
        let fork = |id: &str, of: &str| store::Session { fork_of: of.into(), ..reg(id, "claude", "g", 0, 1) };
        let sessions = vec![reg("o", "claude", "g", 0, 1), fork("f", "o"), fork("lost", "gone")];
        let mut v: Vec<Session> = sessions.iter().map(|m| Session { name: m.id.clone(), group: m.group.clone(), ..mk_session() }).collect();
        v[0].title = "原来的(屏幕)".into();
        // An extra window inside f: not marked
        v.push(Session {
            name: "f\u{1}%9".into(),
            sub: Some(Sub { parent: "f".into(), parent_title: String::new(), win: 2, pane: 0, split: false }),
            ..v[1].clone()
        });
        link_parents(&mut v, &sessions);
        link_forks(&mut v, &sessions);
        let got: Vec<(&str, &Up, &Fork)> = v.iter().map(|s| (s.name.as_str(), &s.up, &s.fork)).collect();
        assert_eq!(
            got,
            [
                ("o", &Up::Top, &Fork::No),
                ("f", &Up::Top, &Fork::Of("原来的(屏幕)".into())),
                ("lost", &Up::Top, &Fork::Gone),
                ("f\u{1}%9", &Up::Top, &Fork::No),
            ]
        );
    }

    #[test]
    fn a_loop_of_parents_falls_back_to_top_level() {
        let kid = |id: &str, parent: &str| store::Session { parent: parent.into(), ..reg(id, "claude", "g", 0, 1) };
        let mut sessions = vec![
            kid("a", "b"), // a and b are each other's parent
            kid("b", "a"),
            kid("ak", "a"),  // parent on a cycle: walking up never ends either
            kid("me", "me"), // parent is itself: same as none
            kid("mek", "me"),
            kid("x", "y"), // three in a loop
            kid("y", "z"),
            kid("z", "x"),
        ];
        // A long chain: d0 flush left, d1 under d0 … those whose walk up ends hang as usual, those not at the top after DEEP levels
        // are all flush left
        sessions.push(reg("d0", "claude", "g", 0, 1));
        sessions.extend((1..=DEEP + 1).map(|i| kid(&format!("d{i}"), &format!("d{}", i - 1))));
        let mut v: Vec<Session> =
            sessions.iter().map(|m| Session { name: m.id.clone(), title: m.id.clone(), group: "g".into(), ..mk_session() }).collect();
        link_parents(&mut v, &sessions);
        let up = |v: &[Session], n: &str| v.iter().find(|s| s.name == n).unwrap().up.clone();
        let deep = |i: usize| format!("d{i}");
        for n in ["a", "b", "ak", "me", "x", "y", "z", &deep(DEEP), &deep(DEEP + 1)] {
            assert_eq!(up(&v, n), Up::Top, "{n}");
        }
        assert_eq!(up(&v, "mek"), Up::Under("me".into(), "me".into()));
        assert_eq!(up(&v, &deep(DEEP - 1)), Up::Under(deep(DEEP - 2), deep(DEEP - 2)));
        // Ordering and walking up both finish, nothing lost
        let n = v.len();
        sort_sessions(&mut v);
        assert_eq!(v.len(), n);
        let hangs = hangs(&v);
        assert!(v.iter().all(|s| s.ancestors(&hangs).count() < DEEP));
        // A hand-built cycle (never in the registry, link_parents breaks it) also finishes
        let mut ring = vec![
            Session { name: "r1".into(), up: Up::Under("r2".into(), "r2".into()), ..mk_session() },
            Session { name: "r2".into(), up: Up::Under("r1".into(), "r1".into()), ..mk_session() },
        ];
        sort_sessions(&mut ring);
        assert_eq!(ring[0].ancestors(&super::hangs(&ring)).count(), DEEP);
    }

    const CONFIG: &str = "\
[accounts.claude]
main = \"/h/.claude-main\"
team = { home = \"/h/.claude-team\", args = [\"--model\", \"opus\"] }
bed = { env = { CLAUDE_CODE_USE_BEDROCK = \"1\" } }
[accounts.codex]
alt = \"/h/.cx-alt\"
[tools.claude]
account = \"main\"
[tools.mycx]
kind = \"codex\"
account = \"alt\"
[tools.odd]
";

    #[test]
    fn a_registered_session_shows_the_account_it_was_registered_with() {
        let cfg = aca_core::config::parse(CONFIG);
        let who = |tool: &str, account: &str| {
            registered(&cfg, &store::Session { tool: tool.into(), account: account.into(), ..Default::default() })
        };
        assert_eq!(who("claude", "team"), (Agent::Claude, "team".into()));
        // No account → the tool name; given as a directory → the directory name
        assert_eq!(who("claude", ""), (Agent::Claude, "claude".into()));
        assert_eq!(who("codex", "/h/.newcodex"), (Agent::Codex, "newcodex".into()));
        // A custom-named tool goes by kind; declared tools count as others; one opened as a shell has none
        assert_eq!(who("mycx", "alt"), (Agent::Codex, "alt".into()));
        assert_eq!(who("odd", ""), (Agent::Other, "odd".into()));
        assert_eq!(who("shell", ""), (Agent::None, String::new()));
        // Only accounts with a config dir of their own, Claude first, then Codex
        let names: Vec<(Agent, String)> = accounts(&cfg).into_iter().map(|a| (a.0, a.1)).collect();
        assert_eq!(names, [(Agent::Claude, "main".into()), (Agent::Claude, "team".into()), (Agent::Codex, "alt".into())]);
        // One bound to a sandbox: the dir it uses there, in the sandbox's workspace; none without a workspace
        let boxed = format!(
            "{CONFIG}[accounts.codex.biz]\nsandbox = \"office\"\n[accounts.codex.lost]\nsandbox = \"bare\"\n\
             [sandbox.office]\nworkspace = \"/c/office\"\n[sandbox.bare]\nenv = {{ TZ = \"UTC\" }}\n"
        );
        let got = accounts(&aca_core::config::parse(&boxed));
        assert!(got.contains(&(Agent::Codex, "biz".into(), "/c/office/codex".into())), "{got:?}");
        assert!(!got.iter().any(|a| a.1 == "lost"), "{got:?}");
    }

    #[test]
    fn a_hand_started_agent_is_matched_back_to_its_account_by_its_config_dir() {
        let cfg = aca_core::config::parse(CONFIG);
        let id = |tool: &str, home: Option<&str>| identify(tool, home.map(String::from), &cfg);
        assert_eq!(id("claude", Some("/h/.claude-main")), (Agent::Claude, "main".into()));
        assert_eq!(id("claude", Some("/h/.claude-team")), (Agent::Claude, "team".into()));
        assert_eq!(id("codex", Some("/h/.cx-alt")), (Agent::Codex, "alt".into()));
        // Unregistered dir: the directory name; no config dir set: which vendor it is
        assert_eq!(id("claude", Some("/h/.claude-other")), (Agent::Claude, "claude-other".into()));
        assert_eq!(id("codex", None), (Agent::Codex, "codex".into()));
        // A dir registered under another vendor doesn't count
        assert_eq!(id("codex", Some("/h/.claude-main")), (Agent::Codex, "claude-main".into()));
    }

    #[test]
    fn agent_label_names_the_vendor_and_the_account() {
        let mut s = mk_session();
        assert_eq!(s.agent_label(), "");
        (s.agent, s.who) = (Agent::Claude, "team".into());
        assert_eq!(s.agent_label(), "Claude·team");
        (s.agent, s.who) = (Agent::Codex, "codex".into());
        assert_eq!(s.agent_label(), "Codex");
        (s.agent, s.who) = (Agent::Other, "odd".into());
        assert_eq!(s.agent_label(), "odd");
        // In a sandbox: which one after it; a shell inside has only that
        (s.agent, s.who, s.within) = (Agent::Claude, "team".into(), "work".into());
        assert_eq!(s.agent_label(), "Claude·team@work");
        (s.agent, s.who) = (Agent::None, String::new());
        assert_eq!(s.agent_label(), "@work");
    }

    #[test]
    fn a_session_knows_the_sandbox_it_runs_in() {
        let cfg =
            aca_core::config::parse("[sandbox.work]\nssh = \"work\"\n[accounts.claude]\nteam = { sandbox = \"work\" }\nsub = \"~/.c\"\n");
        let of = |tool: &str, account: &str| {
            sandbox_of(&cfg, &store::Session { tool: tool.into(), account: account.into(), ..Default::default() })
        };
        assert_eq!(
            [of("claude", "team"), of("shell", "work"), of("claude", "sub"), of("shell", ""), of("shell", "nope")],
            ["work", "work", "", "", ""]
        );
        assert_eq!(
            sandbox_of(&Config::default(), &store::Session { tool: "shell".into(), account: "work".into(), ..Default::default() }),
            ""
        );
    }

    #[test]
    fn groups_follow_the_tree_parents_before_children() {
        let order: HashMap<String, i64> =
            [("b", 0), ("b/y", 2), ("b/x", 5), ("a", 1), ("c", -1)].iter().map(|(k, v)| (k.to_string(), *v)).collect();
        let r = group_ranks(["a", "b/x", "b", "c", "b/y", "a"].into_iter(), &order);
        let mut gs: Vec<(&usize, &str)> = r.iter().map(|(g, i)| (i, g.as_str())).collect();
        gs.sort();
        let gs: Vec<&str> = gs.into_iter().map(|(_, g)| g).collect();
        assert_eq!(gs, ["c", "b", "b/y", "b/x", "a"]);
    }

    #[test]
    fn siblings_share_the_parent_and_sort_like_the_list() {
        let rows: Vec<(String, i64)> = [("b", 0), ("b/y", 2), ("b/x", 5), ("a", 1), ("c", -1), ("Z", 1), ("b/y/1", 0)]
            .iter()
            .map(|(k, v)| (k.to_string(), *v))
            .collect();
        assert_eq!(siblings(&rows, "a").unwrap(), ["c", "b", "Z", "a"]); // ties at rank 1 go by name
        assert_eq!(siblings(&rows, "b/x").unwrap(), ["b/y", "b/x"]);
        assert_eq!(siblings(&rows, "b/y/1").unwrap(), ["b/y/1"]);
        assert_eq!(siblings(&rows, "d"), None);
    }

    #[test]
    fn copy_info_is_the_dir_and_the_conversation() {
        assert_eq!(copy_info("/p", "abc"), "Path: /p\nSession: abc");
        assert_eq!(copy_info("/p", ""), "Path: /p");
        assert_eq!(copy_info("", ""), "");
    }

    #[test]
    fn b_copies_where_it_really_works_and_its_config_dir() {
        let info = "Path: /w\nSession: abc";
        assert_eq!(with_work_home(info, "/w", Some("/h/.claude-x")), "Path: /w\nSession: abc\nHome: /h/.claude-x");
        // cd'd into /w/app: that's the path; where it started stays (its record is filed under it)
        assert_eq!(with_work_home(info, "/w/app", None), "Path: /w/app\nStarted in: /w\nSession: abc");
        assert_eq!(with_work_home("", "", None), "");
    }

    #[test]
    fn references_are_single_line_and_short_omits_only_the_cli_hint() {
        assert_eq!(reference_text("abc", "修登录", true), "[aca:abc 修登录]");
        assert_eq!(reference_text("abc", "修\n登录", false), "[aca:abc 修 登录] (aca output 'abc' --recent)");
        assert_eq!(reference_text("abc", "", true), "[aca:abc]");
        let untrusted = reference_text("abc", "tab\t] [aca:other\u{1b}\n", false);
        assert_eq!(untrusted.matches('[').count(), 1);
        assert!(!untrusted.chars().any(char::is_control));
    }

    #[test]
    fn a_hand_started_agent_is_read_the_way_its_own_kind_draws_the_screen() {
        // Codex draws "• Working (1m 05s • esc to interrupt)" while running: reading it the Claude way doesn't recognize it
        let codex = v(&["› 写一篇长文", "", "• Working (1m 05s • esc to interrupt)", "", "› Ask Codex to do anything"]);
        assert_eq!(screen_state(&codex).0, None);
        assert_eq!(seen_state(Some("codex"), &codex), (Some(State::Running), String::new(), 65));
        let gate = v(&["  Hooks need review", "› 1. Review hooks", "  2. Trust all and continue", "  enter confirm · esc skip"]);
        assert_eq!(seen_state(Some("codex"), &gate), (Some(State::Ask), "Hooks need review".into(), 0));
        // Claude's, and ones whose vendor can't be told: the original reader
        let claude = v(&["· Thinking… (45s · ↑ 1k tokens)", "❯ "]);
        assert_eq!((seen_state(Some("claude"), &claude).0, seen_state(None, &claude).0), (Some(State::Running), Some(State::Running)));
        assert_eq!(seen_state(Some("codex"), &[]), (None, String::new(), 0));
    }

    #[test]
    fn empty_screen() {
        assert_eq!(screen_state(&[]).0, None);
    }

    /// A scene with everything: a registered Claude session (running, with an extra window), one opened as a shell (codex started
    /// by hand inside), one registered but not in tmux (exited on an error last time), a plain tmux session
    fn scene() -> Vec<Session> {
        let cfg = aca_core::config::parse(CONFIG);
        let sessions = vec![
            store::Session {
                title: "修登录".into(),
                account: "team".into(),
                conv: "c-0".into(),
                dir: "/p/api".into(),
                ..reg("aa11", "claude", "work", 1, 10)
            },
            store::Session { dir: "/q".into(), ..reg("bb22", "shell", "", 1, 20) },
            store::Session { title: "停着的".into(), ..reg("cc33", "codex", "work", 2, 30) },
        ];
        let groups = vec![store::Group { path: "work".into(), order: 1, ..Default::default() }];
        let panes = vec![
            Pane {
                pid: 100,
                cmd: "2.1.290".into(),
                path: "/p/api/src".into(),
                title: "⠐ 修登录".into(),
                seen: Attention { output: 990, ..Default::default() },
                ..pane("$1", "aa11", true, "%1", 1, 0)
            },
            Pane {
                pid: 110,
                cmd: "zsh".into(),
                path: "/p/api".into(),
                win_name: "zsh".into(),
                seen: Attention { output: 800, ..Default::default() },
                ..pane("$1", "aa11", false, "%2", 2, 0)
            },
            Pane { pid: 200, cmd: "zsh".into(), path: "/q/web".into(), seen: Attention { output: 700, ..Default::default() }, ..pane("$2", "bb22", true, "%3", 1, 0) },
            Pane {
                pid: 300,
                cmd: "zsh".into(),
                path: "/tmp".into(),
                session: "scratch".into(),
                seen: Attention { touched: 600, ..Default::default() },
                ..pane("$3", "", false, "%4", 0, 0)
            },
        ];
        let screens = vec![v(&["一屏字"]), vec![], vec![], vec![]];
        let kids: Kids = [(200, vec![(201, "codex".to_string())])].into_iter().collect();
        let run = |id: &str| match id {
            "aa11" => Run { status: "running".into(), turn: 935, conv: "c-1".into(), ..Default::default() },
            "cc33" => Run { status: "error".into(), ts: 500, last_active: 500, ..Default::default() },
            _ => Run::default(),
        };
        let home_of = |pid: u32, a: Agent| (pid == 201 && a == Agent::Codex).then(|| "/h/.dd".to_string());
        let inp = Inputs { now: 1000, cfg, sessions, groups, panes, pane_kinds: vec![], screens, captured: vec![], attached: ["$1".to_string()].into(), kids };
        build(inp, &run, &home_of)
    }

    #[test]
    fn groups_without_sessions_get_a_blank_in_their_place() {
        let cfg = aca_core::config::parse(CONFIG);
        let g = |path: &str, order: i64| store::Group { path: path.into(), order, ..Default::default() };
        // The empty group empty comes before work; fun itself has no sessions but subgroup fun/app does: not empty;
        // fun/lab with no session at all is
        let groups = vec![g("empty", 1), g("work", 2), g("fun", 3), g("fun/app", 1), g("fun/lab", 2)];
        let sessions = vec![reg("aa11", "claude", "work", 1, 10), reg("bb22", "claude", "fun/app", 1, 20)];
        let panes =
            vec![Pane { pid: 300, cmd: "zsh".into(), path: "/tmp".into(), session: "scratch".into(), ..pane("$3", "", false, "%4", 0, 0) }];
        let inp = Inputs { now: 1000, cfg, sessions, groups, panes, pane_kinds: vec![], screens: vec![vec![]], captured: vec![], attached: HashSet::new(), kids: Kids::new() };
        let out = build(inp, &|_| Run::default(), &|_, _| None);
        let rows: Vec<(&str, bool)> = out.iter().map(|s| (s.group.as_str(), s.blank)).collect();
        // Empty groups sink to the very bottom (even plain tmux sessions are above them), among themselves by group order
        assert_eq!(rows, [("work", false), ("fun/app", false), ("-", false), ("empty", true), ("fun/lab", true)]);
        let b = out.iter().find(|s| s.blank).unwrap();
        assert_eq!((b.profile.as_str(), b.deck_id.as_str(), b.dir.as_str(), b.sub.is_none()), (REGISTERED, "", "", true));
        // Keys don't collide with sessions', one per group
        assert_ne!(out[3].name, out[4].name);
        assert!(!out.iter().filter(|s| s.blank).any(|s| s.name == s.group));
    }

    #[test]
    fn the_list_merges_the_registry_tmux_and_what_the_hooks_said() {
        let out = scene();
        let names: Vec<String> = out.iter().map(|s| s.name.replace('\u{1}', "#")).collect();
        // Groups in registry order, ungrouped after all groups, plain tmux sessions sink to the end; extra windows follow their session
        assert_eq!(names, ["aa11", "aa11#%2", "cc33", "bb22", "scratch"]);
        let s = |n: &str| out.iter().find(|s| s.name.replace('\u{1}', "#") == n).unwrap();

        // Registered and running: the key is the registered id, found in tmux by session id; the account is the registered one;
        // the conversation id the hook reports wins
        let a = s("aa11");
        assert_eq!((a.tmux.as_str(), a.pane.as_str(), a.deck_id.as_str(), a.profile.as_str()), ("$1", "%1", "aa11", REGISTERED));
        assert_eq!((a.title.as_str(), a.group.as_str(), a.state, a.ran), ("修登录", "work", State::Running, 65));
        assert_eq!((a.agent, a.who.as_str(), a.tool.as_str(), a.account.as_str(), a.pid), (Agent::Claude, "team", "claude", "team", 100));
        assert_eq!((a.dir.as_str(), a.info.as_str(), a.attached, a.idle_for), ("/p/api", "Path: /p/api\nSession: c-1", true, 10));
        assert_eq!(a.screen, ["一屏字"]);

        // The extra window inside it: its own row, not the registered pane (can't be restarted / renamed)
        let w = s("aa11#%2");
        assert_eq!(
            (w.title.as_str(), w.state, w.deck_id.as_str(), w.pane.as_str(), w.dir.as_str()),
            ("zsh", State::Idle, "", "%2", "/p/api")
        );
        assert_eq!(w.sub.as_ref().map(|x| (x.parent.as_str(), x.loc())), Some(("aa11", "#2".to_string())));
        assert_eq!(w.family(), "aa11");

        // Registered, not in tmux: listed, drawn as ✕ since it exited on an error last time
        let c = s("cc33");
        assert_eq!((c.state, c.tmux.as_str(), c.pane.as_str(), c.title.as_str()), (State::Crashed, "", "", "停着的"));
        assert_eq!((c.agent, c.who.as_str(), c.idle_for), (Agent::Codex, "codex", 500));

        // Opened as a shell: the dir follows cd; the codex started inside by hand is identified by its process's config dir
        // (unregistered → the directory name)
        let b = s("bb22");
        assert_eq!((b.group.as_str(), b.dir.as_str(), b.tool.as_str(), b.state), (UNGROUPED, "/q/web", "", State::Idle));
        assert_eq!((b.agent, b.who.as_str(), b.pid), (Agent::Codex, "dd", 201));

        // Plain tmux session: the key is the session name, no profile
        let p = s("scratch");
        assert_eq!((p.tmux.as_str(), p.group.as_str(), p.profile.as_str(), p.deck_id.as_str(), p.idle_for), ("$3", "-", "", "", 400));
        assert_eq!((p.title.as_str(), p.slot.0), ("scratch", usize::MAX));
    }

    #[test]
    fn a_stopped_one_counts_from_when_it_was_brought_back() {
        // Both stopped, not in tmux; the second was just restored from History
        let cfg = aca_core::config::parse(CONFIG);
        let sessions = vec![reg("aa11", "claude", "", 1, 10), reg("bb22", "claude", "", 2, 20)];
        let run = |id: &str| match id {
            "aa11" => Run { status: "ended".into(), ts: 300, last_active: 300, ..Default::default() },
            _ => Run { status: "ended".into(), ts: 300, restored: 990, ..Default::default() },
        };
        let inp = Inputs { now: 1000, cfg, sessions, groups: vec![], panes: vec![], pane_kinds: vec![], screens: vec![], captured: vec![], attached: HashSet::new(), kids: Kids::new() };
        let out = build(inp, &run, &|_, _| None);
        let got: Vec<(&str, State, u64)> = out.iter().map(|s| (s.name.as_str(), s.state, s.active_at)).collect();
        assert_eq!(got, [("bb22", State::Stopped, 990), ("aa11", State::Stopped, 300)]);
    }

    #[test]
    fn an_idle_agent_counts_from_its_last_turn_not_from_a_redraw() {
        // All four were redrawn at 995 (settings changed, window resized); the hook reported long before
        let cfg = aca_core::config::parse(CONFIG);
        let sessions = vec![
            reg("aa11", "claude", "", 1, 10),
            reg("bb22", "claude", "", 2, 20),
            reg("cc33", "shell", "", 3, 30),
            reg("dd44", "claude", "", 4, 40),
        ];
        let at = |sid: &str, id: &str| Pane { pid: 0, cmd: "2.1.300".into(), seen: Attention { output: 995, ..Default::default() }, ..pane(sid, id, true, sid, 1, 0) };
        let panes = vec![at("$1", "aa11"), at("$2", "bb22"), Pane { cmd: "zsh".into(), ..at("$3", "cc33") }, at("$4", "dd44")];
        let run = |id: &str| match id {
            // Started at 800, finished at 900, the one at 960 is the idle-for-a-minute reminder, not activity
            "aa11" => {
                Run { status: "done".into(), event: "Notification".into(), ts: 960, turn: 800, done: 900, seen: 950, ..Default::default() }
            }
            // Started asking you at 940
            "bb22" => Run { status: "waiting".into(), ts: 940, turn: 930, ..Default::default() },
            // A shell session has no hook, only the window to go by
            "cc33" => Run { started: 100, ..Default::default() },
            // Running: the window keeps printing, go by the window
            _ => Run { status: "running".into(), ts: 700, turn: 700, ..Default::default() },
        };
        let ask = v(&[" Do you want to proceed?", " ❯ 1. Yes", "   2. No", "", " Esc to cancel · Tab to amend"]);
        let screens = vec![vec![], ask, vec![], v(&["✻ Pondering… (5m 0s · esc to interrupt)"])];
        let inp = Inputs { now: 1000, cfg, sessions, groups: vec![], panes, pane_kinds: vec![], screens, captured: vec![], attached: HashSet::new(), kids: Kids::new() };
        let out = build(inp, &run, &|_, _| None);
        let got: Vec<(&str, State, u64, u64)> = out.iter().map(|s| (s.name.as_str(), s.state, s.idle_for, s.active_at)).collect();
        assert_eq!(
            got,
            [
                ("cc33", State::Idle, 5, 995),
                ("dd44", State::Running, 5, 995),
                ("bb22", State::Ask, 60, 940),
                ("aa11", State::Idle, 100, 900)
            ]
        );
    }

    #[test]
    fn mixed_tern_and_tmux_build_sets_host_backend_and_unique_unregistered_tern_keys() {
        let cfg = aca_core::config::parse(CONFIG);
        let sessions = vec![
            reg("t1", "claude", "work", 1, 10),
            reg("m1", "codex", "work", 2, 20),
            reg("s1", "claude", "work", 3, 30),
        ];
        // Live Tern registered session, live tmux registered session, and two unregistered Tern tabs (one untitled, one sharing a title)
        let panes = vec![
            Pane { id: "t1".into(), sid: "tab:10".into(), session: "Tern Tab".into(), pane: "101".into(), title: "Tern Tab".into(), agent: true, ..Default::default() },
            Pane { id: "m1".into(), sid: "$1".into(), session: "Tmux Sess".into(), pane: "%1".into(), title: "Tmux Sess".into(), agent: true, ..Default::default() },
            Pane { id: String::new(), sid: "tab:20".into(), session: "shell".into(), pane: "201".into(), title: "shell".into(), cmd: "zsh".into(), ..Default::default() },
            Pane { id: String::new(), sid: "tab:21".into(), session: String::new(), pane: "202".into(), title: String::new(), cmd: "zsh".into(), ..Default::default() },
        ];
        let pane_kinds = vec![
            aca_core::backend::Kind::Tern,
            aca_core::backend::Kind::Tmux,
            aca_core::backend::Kind::Tern,
            aca_core::backend::Kind::Tern,
        ];
        let inp = Inputs {
            now: 1000,
            cfg,
            sessions,
            groups: vec![],
            panes,
            pane_kinds,
            screens: vec![vec![], vec![], vec![], vec![]],
            captured: vec![false, true, true, true], // Tern's running pane wasn't previewed this tick
            attached: HashSet::new(),
            kids: Kids::new(),
        };
        let run = |id: &str| match id {
            "t1" => Run { status: "running".into(), turn: 100, ts: 120, ..Default::default() },
            _ => Run::default(),
        };
        let out = build(inp, &run, &|_, _| None);
        let by = |name: &str| out.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("missing {name} in {:?}", out.iter().map(|s| &s.name).collect::<Vec<_>>()));

        let t1 = by("t1");
        // No pane timestamps: use the runtime or creation time, never this refresh's timestamp.
        assert_eq!((t1.active_at, by("m1").active_at), (100, 20));
        assert_eq!(out[..3].iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["t1", "s1", "m1"]);
        assert_eq!((t1.host.as_str(), t1.backend), ("local", Some(aca_core::backend::Kind::Tern)));
        let m1 = by("m1");
        assert_eq!((m1.host.as_str(), m1.backend), ("local", Some(aca_core::backend::Kind::Tmux)));
        let s1 = by("s1");
        assert_eq!((s1.host.as_str(), s1.backend, s1.state), ("local", None, State::Stopped));

        let u1 = by("tern:201");
        assert_eq!((u1.group.as_str(), u1.backend, u1.title.as_str(), u1.pane.as_str()), ("-", Some(aca_core::backend::Kind::Tern), "shell", "201"));
        let u2 = by("tern:202");
        assert_eq!((u2.group.as_str(), u2.backend, u2.pane.as_str()), ("-", Some(aca_core::backend::Kind::Tern), "202"));
        assert!(!u2.title.is_empty(), "unregistered Tern tab with empty title should receive a fallback title");
    }

    #[test]
    fn lazy_capture_skips_authoritative_and_idle_panes_but_keeps_preview_and_asking() {
        let cfg = aca_core::config::parse(CONFIG);
        let claude = reg("c1", "claude", "work", 1, 10);
        let agy = reg("a1", "agy", "work", 2, 20);
        let shell = reg("sh", "shell", "work", 3, 30);
        let live_pane = Pane { id: "c1".into(), pid: 42, pane: "101".into(), agent: true, ..Default::default() };
        let dead_pane = Pane { dead: true, ..live_pane.clone() };
        let kids_empty = Kids::new();
        let kids_with_codex: Kids = [(42, vec![(43, "codex".to_string())])].into_iter().collect();

        // Previewed pane is always captured, even when dead or idle
        assert!(needs_lazy_capture(&cfg, &dead_pane, Some(&claude), Some(&Run::default()), &kids_empty, true));
        // Dead non-previewed pane is skipped
        assert!(!needs_lazy_capture(&cfg, &dead_pane, Some(&claude), Some(&Run::default()), &kids_empty, false));
        // Unregistered plain shell is skipped; hand-started agent inside it is captured
        assert!(!needs_lazy_capture(&cfg, &live_pane, None, None, &kids_empty, false));
        assert!(needs_lazy_capture(&cfg, &live_pane, None, None, &kids_with_codex, false));
        // Registered shell session follows the same rule
        assert!(!needs_lazy_capture(&cfg, &live_pane, Some(&shell), Some(&Run::default()), &kids_empty, false));
        assert!(needs_lazy_capture(&cfg, &live_pane, Some(&shell), Some(&Run::default()), &kids_with_codex, false));

        // Live OSC 7501 working/done skips capture; blocked captures for dialog parsing
        let ps_working = Run {
            status: "running".into(),
            ps: Some(aca_core::runtime::Program { pid: 42, state: "working".into(), ..Default::default() }),
            ..Default::default()
        };
        assert!(!needs_lazy_capture(&cfg, &live_pane, Some(&claude), Some(&ps_working), &kids_empty, false));
        let ps_blocked = Run {
            status: "waiting".into(),
            ps: Some(aca_core::runtime::Program { pid: 42, state: "blocked".into(), ..Default::default() }),
            ..Default::default()
        };
        assert!(needs_lazy_capture(&cfg, &live_pane, Some(&claude), Some(&ps_blocked), &kids_empty, false));

        // Live Agy title stream skips normal working/idle; captures pending confirmation or reviewing
        let agy_working = Run {
            status: "running".into(),
            agy: Some(aca_core::runtime::AgyTitle { agent_state: "working".into(), ..Default::default() }),
            ..Default::default()
        };
        assert!(!needs_lazy_capture(&cfg, &live_pane, Some(&agy), Some(&agy_working), &kids_empty, false));
        let agy_confirm = Run {
            status: "waiting".into(),
            agy: Some(aca_core::runtime::AgyTitle {
                agent_state: "working".into(),
                tool_confirmation_pending: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(needs_lazy_capture(&cfg, &live_pane, Some(&agy), Some(&agy_confirm), &kids_empty, false));

        // Hook-only agent (no live 7501/Agy): idle/done skips; running/waiting/adopted captures
        assert!(!needs_lazy_capture(&cfg, &live_pane, Some(&claude), Some(&Run { status: "done".into(), ..Default::default() }), &kids_empty, false));
        assert!(!needs_lazy_capture(&cfg, &live_pane, Some(&claude), Some(&Run { status: "idle".into(), ..Default::default() }), &kids_empty, false));
        assert!(needs_lazy_capture(&cfg, &live_pane, Some(&claude), Some(&Run { status: "running".into(), ..Default::default() }), &kids_empty, false));
        assert!(needs_lazy_capture(&cfg, &live_pane, Some(&claude), Some(&Run { status: "waiting".into(), ..Default::default() }), &kids_empty, false));
        assert!(needs_lazy_capture(&cfg, &live_pane, Some(&claude), Some(&Run::default()), &kids_empty, false));
    }

    #[test]
    fn uncaptured_panes_keep_hook_state_and_mark_screen_stale() {
        let cfg = aca_core::config::parse(CONFIG);
        let sessions = vec![reg("aa11", "claude", "work", 1, 10)];
        let panes = vec![Pane { id: "aa11".into(), sid: "tab:1".into(), pane: "101".into(), agent: true, ..Default::default() }];
        let inp = Inputs {
            now: 1000,
            cfg,
            sessions,
            groups: vec![],
            panes,
            pane_kinds: vec![aca_core::backend::Kind::Tern],
            screens: vec![vec![]],
            captured: vec![false],
            attached: HashSet::new(),
            kids: Kids::new(),
        };
        // Even with turn older than 3s and an empty uncaptured screen, hook status "running" stays Running (not Quiet)
        let run = |_: &str| Run { status: "running".into(), turn: 900, ..Default::default() };
        let out = build(inp, &run, &|_, _| None);
        assert_eq!((out[0].state, out[0].screen_stale), (State::Running, true));
    }

    #[test]
    fn dormant_default_view_dead_and_missing_pane_ignore_waiting_r_ts() {
        let cfg = aca_core::config::parse(CONFIG);
        let sessions = vec![
            reg("live-wait", "claude", "work", 1, 10),
            reg("dead-wait", "claude", "work", 2, 10),
            reg("gone-wait", "claude", "work", 3, 10),
        ];
        let panes = vec![
            Pane {
                id: "live-wait".into(),
                sid: "$1".into(),
                pane: "%1".into(),
                agent: true,
                seen: Attention { touched: 80, last_attached: 90, output: 950, ..Default::default() },
                ..Default::default()
            },
            Pane {
                id: "dead-wait".into(),
                sid: "$2".into(),
                pane: "%2".into(),
                agent: true,
                dead: true,
                seen: Attention { touched: 980, last_attached: 970, output: 990, ..Default::default() },
                ..Default::default()
            },
        ];
        let run = |_: &str| Run {
            status: "waiting".into(),
            event: "Notification".into(),
            ts: 900,
            done: 100,
            idle_stopped: 950,
            stopped_at: 960,
            ..Default::default()
        };
        let inp = Inputs {
            now: 1000,
            cfg,
            sessions,
            groups: vec![],
            panes,
            pane_kinds: vec![],
            screens: vec![vec![], vec![]],
            captured: vec![false, false],
            attached: HashSet::new(),
            kids: Kids::new(),
        };
        let out = build(inp, &run, &|_, _| None);
        let by = |id: &str| out.iter().find(|s| s.name == id).unwrap();
        // Live waiting row keeps hook_at (900) for active_at, while interaction_at stays pure at 100 (excluding r.ts).
        assert_eq!((by("live-wait").active_at, by("live-wait").interaction_at), (900, 100));
        // Dead pane and missing pane both ignore r.ts (900), idle_stopped, stopped_at, and dead pane timestamps.
        assert_eq!((by("dead-wait").state, by("dead-wait").active_at, by("dead-wait").interaction_at), (State::Dead, 100, 100));
        assert_eq!((by("gone-wait").state, by("gone-wait").active_at, by("gone-wait").interaction_at), (State::Stopped, 100, 100));
    }
}
