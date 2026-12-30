//! Merge registrations, verified panes, hook state, agent reports (OSC 7501,
//! see [`crate::relay`]) and screen observations into one row per session.
//!
//! Host views work from their own pane inventory. CLI listings share a single
//! location view per refresh and batch screen capture by owning backend.
//! `--no-screen` skips capture but still checks ownership.

use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex};

use serde::Serialize;

use crate::agent::{self, Agent, Handle};
use crate::backend::{self, Kind, Pane, Shot};
use crate::config::Config;
use crate::import;
use crate::paths::{self, Res};
use crate::runtime::{self, Program, Run};
use crate::screen::{self, Seen};
use crate::store::{Session, Store};
use crate::{event, hook, relay};

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// A local listing could not establish ownership. Never eligible for restart or cleanup.
    Unknown,
    /// Running
    Running,
    /// Needs you (a choice prompt / confirmation prompt)
    Ask,
    /// Finished and not read yet
    Unread,
    Idle,
    Error,
    /// The agent exited but the pane is still there (`aca start` resumes the conversation in place)
    Exited,
    /// Registered but not in tmux (stopped, or the computer restarted): `aca start` creates it again
    Stopped,
}

/// What a state is called
pub fn state_name(s: State) -> &'static str {
    match s {
        State::Unknown => crate::t!("位置未知", "unknown"),
        State::Running => crate::t!("运行中", "running"),
        State::Ask => crate::t!("等待回应", "needs you"),
        State::Unread => crate::t!("未读", "unread"),
        State::Idle => crate::t!("空闲", "idle"),
        State::Error => crate::t!("出错", "error"),
        State::Exited | State::Stopped => crate::t!("已停止", "stopped"),
    }
}

impl State {
    pub fn glyph(self) -> &'static str {
        match self {
            State::Unknown => "?",
            State::Running => "●",
            State::Ask => "◆",
            State::Unread => "◐",
            State::Idle => "○",
            State::Error => "✕",
            State::Exited | State::Stopped => "■",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Row {
    pub id: String,
    pub title: String,
    pub state: State,
    pub tool: String,
    pub account: String,
    pub group: String,
    pub dir: String,
    pub parent: String,
    /// Forked: which session it was forked from (not `parent`: nobody delegated it)
    pub fork_of: String,
    /// The tmux session name (= the title) and the agent's pane; empty when not running
    pub tmux: String,
    pub pane: String,
    pub attached: u32,
    pub conv: String,
    /// The question it asks when it needs you
    pub ask: String,
    /// How many seconds it has been running, when running
    pub ran: u64,
    /// The last time anything happened: when a registered agent isn't running, what the hook reported (see [`Run::hook_at`]);
    /// otherwise the last time the window had output
    pub active: u64,
    pub bg: u32,
    pub locked: bool,
    pub created: u64,
    pub order: i64,
    /// Short snippets of text plugins attach
    pub tokens: BTreeMap<String, String>,
    /// When aca stopped it for sitting idle (see [`crate::session::stop_idle`]); 0 otherwise (running, stopped by a person)
    pub idle_stopped: u64,
    /// When the session stopped (for exited/stopped rows); 0 otherwise
    pub stopped_at: u64,
    /// How full its context is (Claude, Codex): only filled in by [`with_context`], for what's read by people and routers
    /// (`aca ls` / `show`, a router's view of its project and the desk's handoff); None otherwise
    pub context: Option<crate::agent::context::Usage>,
}

impl Row {
    /// The state icon: ☾ if aca stopped it for sitting idle, otherwise by state
    pub fn glyph(&self) -> &'static str {
        if self.idle_stopped > 0 { IDLE_STOPPED } else { self.state.glyph() }
    }
}

/// The icon for sessions aca stopped for sitting idle (stopped by a person or exited by the agent itself is ■)
pub const IDLE_STOPPED: &str = "☾";

/// The title shown: a person's rename wins, otherwise the agent's own title, and until there is one, the title from
/// registration
pub fn title(s: &Session, r: &Run) -> String {
    if s.title_locked || r.auto_title.is_empty() { s.title.clone() } else { r.auto_title.clone() }
}

/// When the title in the pane title differs from the recorded one: record it and rename the tmux session to match (the same
/// thing the hook does). Returns true if anything was renamed. Checked on every list refresh, without reading files or
/// asking tmux again: for sessions without hooks (adopted, not restarted yet) this is the only way titles follow, and
/// sessions with hooks don't have to wait for the turn to finish
pub fn follow_titles(cfg: &Config, sessions: &[Session], panes: &[Pane]) -> bool {
    let mut renamed = false;
    for s in sessions {
        let Some(p) = backend::agent_pane(panes, &s.id).filter(|p| !p.dead) else { continue };
        let Some(agent) = agent_of(cfg, s) else { continue };
        let r = runtime::load(&s.id);
        if agent.live_title(&r, &p.title).is_none_or(|t| t == r.auto_title) {
            continue;
        }
        // Only now take the lock and ask again: the hook may be changing it at the same moment
        let (_, events) = hook::retitle(&s.id, |r| agent.live_title(r, &p.title));
        for (name, data) in events {
            event::emit(name, &s.id, data);
            renamed = true;
        }
    }
    renamed
}

/// Lightweight check for whether a visible main-list registration (`s.history == 0`) is currently stopped
/// based on its runtime state (without shelling out to backend list commands).
pub fn is_stopped_main(s: &Session) -> bool {
    if s.history != 0 || s.archived != 0 {
        return false;
    }
    let Ok(r) = runtime::try_load(&s.id) else { return false };
    let backend_alive = r
        .backend
        .as_ref()
        .is_some_and(|b| b.runner_pid.or(b.agent_pid).is_some_and(crate::proc::alive));
    if backend_alive {
        return false;
    }
    let confirmed_stop = r.stopped_at > 0 && r.stopped_at >= r.started.max(r.restored);
    confirmed_stop || matches!(r.status.as_str(), "ended" | "exited")
}

/// The runtime state the list reads: the one aca's hooks write ([`runtime::load`]). An adopted process not restarted yet
/// doesn't carry aca's hooks, so that one is empty; those agent-deck started still carry its hooks and keep reporting, so
/// borrow the last thing they recorded: "running" and "unread" don't have to wait for a restart
pub fn load(id: &str) -> Run {
    let mut r = runtime::load(id);
    if r.status.is_empty()
        && let Some((event, ts)) = import::agent_deck_hook(id)
    {
        borrow(&mut r, &event, ts);
    }
    r
}

/// An event recorded by agent-deck's hooks → aca's state. It records finished, just started and waiting for your approval
/// all as waiting, which can't be told apart, so look at the event name
fn borrow(r: &mut Run, event: &str, ts: u64) {
    let status = match event {
        "UserPromptSubmit" => {
            r.turn = ts;
            "running"
        }
        "Stop" => {
            r.done = ts;
            "done"
        }
        "PermissionRequest" | "Notification" => "waiting",
        "SessionStart" => "idle",
        _ => return,
    };
    (r.status, r.event, r.ts) = (status.into(), event.into(), ts);
}

/// What the agent in this pane reported itself ([`crate::relay`]): only from the process running there now, and only a known
/// state
fn reported<'a>(p: &Pane, r: &'a Run) -> Option<&'a Program> {
    r.ps.as_ref().filter(|ps| p.pid != 0 && ps.pid == p.pid && relay::STATES.contains(&ps.state.as_str()))
}

/// Finished and not read yet: nobody attached, and it finished after it was last looked at (marked by hand / attached), and
/// no key was pressed inside after it finished. A key press in the same second as finishing doesn't count: the order can't be
/// told, and tmux also records "someone touched it" when a session is created
fn unread(p: &Pane, r: &Run, done: u64) -> bool {
    p.seen.attached == 0 && done > r.seen.max(p.seen.last_attached) && done >= p.seen.touched
}

/// Confirmed legacy tmux revisit after an `@aca_pass` pass-through was superseded by a strictly later return and leave.
///
/// Never triggers while attached (`p.seen.attached > 0`), never overrides manual marks (`manual_unread` / `mark_rev > 0`),
/// never swallows same-second or newer completions (`p.seen.revisited > done`), and never mutates `seen_seq`.
fn confirmed_revisit(p: &Pane, r: &Run, done: u64) -> bool {
    !r.manual_unread && r.mark_rev == 0 && done > 0 && p.seen.attached == 0 && p.seen.revisited > done
}

/// Unread/idle decision for migrated runtime state (`r.is_migrated()`):
/// - honors `manual_unread` even on idle/interrupted sessions;
/// - keeps an interrupted turn (`status == "idle" && event == "Interrupt"`) idle without forging `seen_seq`, while
///   restarts (`SessionStart` / preserved delta) still surface `event_seq > seen_seq`;
/// - tolerates legacy external `status == "done"` writes that never set sequence or manual-mark fields;
/// - honors a confirmed post-pass-through tmux revisit strictly later than `done` after leaving.
fn migrated_state(p: &Pane, r: &Run, done: u64, is_done: bool) -> State {
    if r.manual_unread {
        return State::Unread;
    }
    if r.event_seq > r.seen_seq {
        if r.status == "idle" && r.event == "Interrupt" {
            return State::Idle;
        }
        if is_done && confirmed_revisit(p, r, done) {
            return State::Idle;
        }
        return State::Unread;
    }
    if is_done && r.event_seq == 0 && r.seen_seq == 0 && r.mark_rev == 0 && unread(p, r, done) {
        return State::Unread;
    }
    State::Idle
}

/// The state, the question when it needs you, and seconds run. What the agent reports itself decides when there is a report
/// ([`crate::relay`]); otherwise the screen decides (when it was read), and hooks fill in what the screen can't show
pub fn merge(pane: Option<&Pane>, r: &Run, seen: Option<&Seen>, now: u64) -> (State, String, u64) {
    let Some(p) = pane else { return (State::Stopped, String::new(), 0) };
    if p.dead {
        return (State::Exited, String::new(), 0);
    }
    let since_turn = if r.status == "running" && r.turn > 0 { now.saturating_sub(r.turn) } else { 0 };
    if let Some(ps) = reported(p, r) {
        let done = match ps.codex_turn {
            Some(runtime::CodexTurn::Done) => r.done,
            Some(_) => 0,
            None => ps.at,
        };
        return match ps.state.as_str() {
            // After approving a prompt the turn the hook started goes on: count from there
            "working" => (State::Running, String::new(), now.saturating_sub(if r.turn > 0 && r.turn <= ps.at { r.turn } else { ps.at })),
            // The hook's question names the tool and carries the options; when the hook didn't report this one, the agent's own
            // line; when it gave none (Codex), what the screen asks
            "blocked" => {
                let q = match seen {
                    _ if r.status == "waiting" && !r.ask.is_empty() => r.ask.clone(),
                    _ if !ps.msg.is_empty() => ps.msg.clone(),
                    Some(Seen::Ask(q)) => q.clone(),
                    _ => String::new(),
                };
                (State::Ask, q, 0)
            }
            "error" => (State::Error, String::new(), 0),
            // A failure the hook reported (with its kind, used for retrying) outlasts the agent's done / idle, until the next turn
            _ if r.status == "error" => (State::Error, String::new(), 0),
            _ if r.is_migrated() => (migrated_state(p, r, done, ps.state == "done" && done > 0), String::new(), 0),
            "done" if unread(p, r, done) => (State::Unread, String::new(), 0),
            _ => (State::Idle, String::new(), 0),
        };
    }
    // Tools whose screen can't tell: treat as if the screen wasn't read, and go by whatever the hook says
    let seen = seen.filter(|s| **s != Seen::Unsure);
    match seen {
        // The question: the hook's report can name the tool and the command, which is more useful than the screen's "Do you want
        // to proceed?"
        Some(Seen::Ask(q)) => {
            return (State::Ask, if q.is_empty() || (r.status == "waiting" && !r.ask.is_empty()) { r.ask.clone() } else { q.clone() }, 0);
        }
        // In the first seconds of a turn there's no timer on the screen yet: use the turn start the hook recorded
        Some(Seen::Running(n)) => return (State::Running, String::new(), if *n > 0 { *n } else { since_turn }),
        _ => {}
    }
    if screen::spinning(&p.title) {
        return (State::Running, String::new(), since_turn);
    }
    let state = match r.status.as_str() {
        // The screen was read but shows no prompt: either the prompt isn't drawn yet (just reported), or it was already
        // interrupted with Esc (interrupting sends no event)
        "waiting" if seen.is_none() || now.saturating_sub(r.ts) < 5 => State::Ask,
        // A turn just reported as started but the screen isn't spinning yet: the reread an event triggers often runs ahead of the
        // screen, and not trusting the hook would mean waiting for the next 2-second reread. If the screen is still quiet after
        // these few seconds, take it as interrupted with Esc. Text still streaming out (only those lines changing on screen)
        // doesn't count as quiet
        "running" if seen.is_none() || now.saturating_sub(r.turn) < 3 || seen == Some(&Seen::Moving) => State::Running,
        "error" => State::Error,
        _ if r.is_migrated() => migrated_state(p, r, r.done, r.status == "done" && r.done > 0),
        // Read: marked by hand / someone attached the moment it finished (recorded by the hook), attached after it finished, or
        // pressed a key inside after it finished (stayed attached watching it finish, then switched away)
        "done" if unread(p, r, r.done) => State::Unread,
        _ => State::Idle,
    };
    match state {
        State::Ask => (state, r.ask.clone(), 0),
        State::Running => (state, String::new(), since_turn),
        _ => (state, String::new(), 0),
    }
}

/// Pure read-only snapshot of one session row: no file writes, no locks, no backfill of unreported turn ends.
pub fn snapshot(s: &Session, pane: Option<&Pane>, seen: Option<&Seen>) -> Row {
    row(s, pane, &load(&s.id), seen, paths::now())
}

fn row(s: &Session, pane: Option<&Pane>, r: &Run, seen: Option<&Seen>, now: u64) -> Row {
    let (state, ask, ran) = merge(pane, r, seen, now);
    Row {
        id: s.id.clone(),
        title: title(s, r),
        state,
        tool: s.tool.clone(),
        account: s.account.clone(),
        group: s.group.clone(),
        dir: s.dir.clone(),
        parent: s.parent.clone(),
        fork_of: s.fork_of.clone(),
        tmux: pane.map(|p| p.session.clone()).unwrap_or_default(),
        pane: pane.map(|p| p.pane.clone()).unwrap_or_default(),
        attached: pane.map_or(0, |p| p.seen.attached),
        conv: if r.conv.is_empty() { s.conv.clone() } else { r.conv.clone() },
        ask,
        ran,
        active: match r.hook_at() {
            // An agent that isn't running but is still open goes by what the hook reported (see [`Run::hook_at`]): an idle one
            // redrawing would make the window's activity time "just now"
            at if at > 0 && matches!(state, State::Idle | State::Unread | State::Ask | State::Error) => at,
            _ => pane.filter(|p| !p.dead).map_or(0, |p| p.seen.touched).max(r.activity_at(s.created)),
        },
        bg: r.bg,
        locked: s.title_locked,
        created: s.created,
        order: s.order,
        tokens: r.live_tokens(now),
        idle_stopped: if matches!(state, State::Exited | State::Stopped) { r.idle_stopped } else { 0 },
        stopped_at: if matches!(state, State::Exited | State::Stopped) { r.stopped_at } else { 0 },
        context: None,
    }
}

/// Fills in how full each row's context is ([`Row::context`]), from the end of its conversation record. Not done for every
/// list: the interface refreshing every two seconds and the tmux status bar don't show it, so they don't read the records
pub fn with_context(cfg: &Config, rows: &mut [Row]) {
    for row in rows {
        row.context = crate::agent::context::of(cfg, &row.tool, &row.account, &runtime::load(&row.id));
    }
}

/// What the tail of the text (see [`Agent::body`]) looked like last time and when it last changed (ms): session id →
/// (fingerprint, time). Only kept in this process: the interface and `aca wait`, which keep watching, remember it;
/// `aca ls` looks only once, has nothing to compare, and takes it as not moving
static BODIES: LazyLock<Mutex<HashMap<String, (u64, u64)>>> = LazyLock::new(Default::default);
/// For this long (ms) after the text last changed, it still counts as moving. After an Esc interrupt, ● stays this much
/// longer
const MOVING_MS: u64 = 3000;

/// Reading the screen: this tool's reader; if that reads as quiet, check whether the text is still moving
/// ([`Seen::Moving`]). Every look records what the text looks like
pub fn look(id: &str, agent: &dyn Agent, lines: &[String]) -> Seen {
    let seen = agent.screen(lines);
    let Some(fp) = agent.body(lines) else { return seen };
    let mut bodies = BODIES.lock().unwrap_or_else(|e| e.into_inner());
    let (next, moving) = moved(bodies.get(id).copied(), fp, paths::now_ms());
    bodies.insert(id.to_string(), next);
    if seen == Seen::Quiet && moving { Seen::Moving } else { seen }
}

/// Compares the fingerprint `fp` seen now with the last recorded one (fingerprint, time of last change): returns what to
/// record and whether it counts as moving right now. The first look (no previous one) doesn't count as moving
fn moved(last: Option<(u64, u64)>, fp: u64, now: u64) -> ((u64, u64), bool) {
    let at = match last {
        Some((was, at)) if was == fp => at,
        Some(_) => now,
        None => 0,
    };
    ((fp, at), at > 0 && now.saturating_sub(at) < MOVING_MS)
}

/// Which tool this session is (it decides how to read the screen); a tool deleted from the config can't be recognized,
/// so the screen isn't read
fn agent_of(cfg: &Config, s: &Session) -> Option<Handle> {
    agent::of(cfg, s).ok().map(|x| x.0)
}

/// All registered sessions, in group order, then their order within the group
pub fn collect(store: &Store, cfg: &Config, read_screen: bool) -> Res<Vec<Row>> {
    collect_placed(store, cfg, read_screen).map(|(rows, _)| rows)
}

/// [`collect`], with the panes the rows were read from (where each runs: `aca ls --json`)
pub fn collect_placed(store: &Store, cfg: &Config, read_screen: bool) -> Res<(Vec<Row>, Vec<Pane>)> {
    let sessions = store.sessions(false)?;
    let mut panes = backend::get().panes();
    // If session names changed, list again (the rows carry the session name)
    if follow_titles(cfg, &sessions, &panes) {
        panes = backend::get().panes();
    }
    let current = backend::current_kind();
    let targets = sessions.iter().map(|s| Some((current, backend::agent_pane(&panes, &s.id)))).collect::<Vec<_>>();
    let rows = render_rows(store, cfg, &sessions, &targets, read_screen)?;
    if !store.is_owner() {
        let visible: std::collections::HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        let raw = store.raw_session_ids(true)?;
        let hidden_sids: std::collections::HashSet<String> = panes
            .iter()
            .filter(|p| !p.id.is_empty() && raw.contains(&p.id) && !visible.contains(p.id.as_str()))
            .map(|p| p.sid.clone())
            .collect();
        panes.retain(|p| !hidden_sids.contains(&p.sid) && (p.id.is_empty() || !raw.contains(&p.id) || visible.contains(p.id.as_str())));
    }
    Ok((rows, panes))
}

/// Verified locations for CLI listings. A host-specific UI keeps its own pane
/// inventory: a different backend's panes must never become jump or restore targets.
#[derive(Default)]
pub struct Locations(HashMap<String, (Kind, Option<Pane>)>);

impl Locations {
    pub fn get(&self, id: &str) -> Option<(Kind, Option<&Pane>)> {
        self.0.get(id).map(|(kind, p)| (*kind, p.as_ref()))
    }

    pub fn panes_on(&self, kind: Kind) -> Vec<Pane> {
        self.0.values().filter(|(k, _)| *k == kind).filter_map(|(_, p)| p.clone()).collect()
    }
}

pub fn collect_local(store: &Store, cfg: &Config, read_screen: bool) -> Res<(Vec<Row>, Locations)> {
    let sessions = store.sessions(false)?;
    let current = backend::current_kind();
    let collect = || {
        let view = crate::session::location::View::default();
        let mut places = Locations::default();
        for s in &sessions {
            if let Ok(run) = runtime::try_load(&s.id) {
                let preferred = crate::session::location::preferred(&run, current);
                if let Ok(slot) = view.resolve(&s.id, preferred, &run) {
                    places.0.insert(s.id.clone(), slot.on(preferred));
                }
            }
        }
        places
    };
    let mut places = collect();
    if follow_titles(cfg, &sessions, &places.panes_on(current)) {
        places = collect();
    }
    let targets = sessions.iter().map(|s| places.get(&s.id)).collect::<Vec<_>>();
    let rows = render_rows(store, cfg, &sessions, &targets, read_screen)?;
    Ok((rows, places))
}

/// Capture at most one batch per backend, keeping rows in registry order.
fn render_rows(
    store: &Store,
    cfg: &Config,
    sessions: &[Session],
    targets: &[Option<(Kind, Option<&Pane>)>],
    read_screen: bool,
) -> Res<Vec<Row>> {
    let now = paths::now();
    let agents: Vec<Option<Handle>> = sessions.iter().map(|s| if read_screen { agent_of(cfg, s) } else { None }).collect();
    let mut batches: HashMap<Kind, Vec<(usize, &str)>> = HashMap::new();
    for (i, target) in targets.iter().enumerate() {
        if let Some((kind, Some(p))) = target
            && !p.dead
            && agents[i].is_some()
        {
            batches.entry(*kind).or_default().push((i, &p.pane));
        }
    }
    let mut seen: Vec<Option<Seen>> = (0..sessions.len()).map(|_| None).collect();
    for (kind, batch) in batches {
        let ids: Vec<_> = batch.iter().map(|(_, pane)| *pane).collect();
        let screens = backend::of(kind).capture_many(&ids, Shot::default());
        for ((i, _), screen) in batch.into_iter().zip(screens) {
            seen[i] = agents[i].as_deref().map(|a| look(&sessions[i].id, a, &backend::plain_lines(&screen)));
        }
    }
    let rank: HashMap<String, i64> = store.groups()?.into_iter().map(|g| (g.path, g.order)).collect();
    let mut rows: Vec<Row> = sessions
        .iter()
        .zip(targets)
        .zip(&seen)
        .zip(&agents)
        .map(|(((s, target), sn), a)| {
            let Some((_, p)) = target else {
                // An unavailable server is not evidence of exit. Don't backfill a stopped turn.
                let mut r = snapshot(s, None, None);
                r.state = State::Unknown;
                r.idle_stopped = 0;
                return r;
            };
            row(s, *p, &reconcile(cfg, s, *p, a.as_deref(), sn.as_ref()), sn.as_ref(), now)
        })
        .collect();
    rows.sort_by(|a, b| {
        let key = |r: &Row| (rank.get(&r.group).copied().unwrap_or(i64::MAX), r.group.clone(), r.order, r.created);
        key(a).cmp(&key(b))
    });
    Ok(rows)
}

/// The rows of the sessions with a live pane among `panes`, another backend's (tmux's, [`backend::tmux_agents`], seen from
/// Tern): from the backend in use they have none and [`collect_placed`] lists them as stopped, though a turn may be on
/// there. Pure read-only snapshot without screens or backfill.
pub fn placed_in(store: &Store, panes: &[Pane]) -> Res<Vec<Row>> {
    let sessions = store.sessions(false)?;
    let placed = sessions.iter().filter_map(|s| backend::agent_pane(panes, &s.id).filter(|p| !p.dead).map(|p| (s, p)));
    Ok(placed.map(|(s, p)| snapshot(s, Some(p), None)).collect())
}

/// A read-only look at all sessions: no screens, no filling in unreported turn ends, no following renames. For callers that
/// keep asking, like the tmux status bar (`aca tmux-status`), which shouldn't change anything each time they ask
pub fn peek(store: &Store) -> Res<Vec<Row>> {
    let panes = backend::get().panes();
    Ok(store.sessions(false)?.iter().map(|s| snapshot(s, backend::agent_pane(&panes, &s.id), None)).collect())
}

/// A session as it is now (`show`, waiting for it to go idle before sending a message)
pub fn one(cfg: &Config, s: &Session, read_screen: bool) -> Row {
    let (pane, r, seen) = observe(cfg, s, read_screen);
    row(s, pane.as_ref(), &r, seen.as_ref(), paths::now())
}

/// Single-target callers surface lookup failures instead of inventing a stopped state.
pub fn one_local(cfg: &Config, s: &Session, read_screen: bool) -> Res<Row> {
    let (pane, r, seen) = observe_local(cfg, s, read_screen)?;
    Ok(row(s, pane.as_ref(), &r, seen.as_ref(), paths::now()))
}

pub(crate) fn observe_local(cfg: &Config, s: &Session, read_screen: bool) -> Res<(Option<Pane>, Run, Option<Seen>)> {
    let (kind, pane) = crate::session::location::owned(&s.id)?;
    let (r, seen) = observe_in(cfg, s, backend::of(kind), pane.as_ref(), read_screen);
    Ok((pane, r, seen))
}

/// Judge readiness from the frame the sender compared, even if a gate closes during the check.
pub(crate) fn state_on_screen(cfg: &Config, s: &Session, pane: &Pane, screen: &[String]) -> State {
    let agent = agent_of(cfg, s);
    let seen = agent.as_deref().map(|a| look(&s.id, a, screen));
    let r = reconcile(cfg, s, Some(pane), agent.as_deref(), seen.as_ref());
    merge(Some(pane), &r, seen.as_ref(), paths::now()).0
}

/// A session observed on an explicit backend and verified pane without consulting [`backend::get`].
pub(crate) fn one_in(cfg: &Config, s: &Session, back: &dyn backend::Backend, pane: Option<&Pane>, read_screen: bool) -> Row {
    let (r, seen) = observe_in(cfg, s, back, pane, read_screen);
    row(s, pane, &r, seen.as_ref(), paths::now())
}

pub(crate) fn observe(cfg: &Config, s: &Session, read_screen: bool) -> (Option<Pane>, Run, Option<Seen>) {
    let pane = backend::find(&s.id);
    let (r, seen) = observe_in(cfg, s, backend::get(), pane.as_ref(), read_screen);
    (pane, r, seen)
}

fn observe_in(cfg: &Config, s: &Session, back: &dyn backend::Backend, pane: Option<&Pane>, read_screen: bool) -> (Run, Option<Seen>) {
    let agent = agent_of(cfg, s);
    let seen = pane
        .filter(|p| read_screen && !p.dead)
        .and_then(|p| Some(look(&s.id, agent.as_deref()?, &backend::plain_lines(&back.capture(&p.pane, Shot::default())))));
    let r = reconcile(cfg, s, pane, agent.as_deref(), seen.as_ref());
    (r, seen)
}

/// Explicit backfill of a turn end the agent didn't report: if the hook says running but the screen has stopped, ask this
/// tool whether the turn already ended without a hook (a Codex error, an untrusted Stop hook; see [`Agent::unreported_end`]).
/// If so, fill in that event for it under the runtime lock, verifying `run_gen`, `turn`, `conv`, and `prompt_id` so
/// concurrent hooks, restarts, or repeated calls never emit duplicates. Separated from pure reads ([`snapshot`]).
fn reconcile(cfg: &Config, s: &Session, pane: Option<&Pane>, agent: Option<&dyn Agent>, seen: Option<&Seen>) -> Run {
    let r = load(&s.id);
    let open = |r: &Run| r.status == "running" && pane.and_then(|p| reported(p, r)).and_then(|p| p.codex_turn).is_none();
    let Some(agent) = agent.filter(|_| seen == Some(&Seen::Quiet) && open(&r)) else {
        return r;
    };
    let Some(end) = agent.unreported_end(&r) else { return r };
    hook::feed_if(cfg, &s.id, agent, |current| {
        (open(current)
            && current.run_gen == r.run_gen
            && current.event_seq == r.event_seq
            && current.turn == r.turn
            && current.conv == r.conv
            && current.prompt_id == r.prompt_id)
            .then_some(end)
    })
}

/// [`reconcile`] for the side that reads screens and builds the list itself (the interface): asks each session the hook says
/// is running, and anything filled in shows up in the state file it reads next. `screen` = this pane's current screen
/// (text without colors)
pub fn settle(cfg: &Config, sessions: &[Session], panes: &[Pane], screen: &dyn Fn(&Pane) -> Vec<String>) {
    for s in sessions {
        if runtime::load(&s.id).status != "running" {
            continue;
        }
        let Some(p) = backend::agent_pane(panes, &s.id).filter(|p| !p.dead) else { continue };
        let Some(agent) = agent_of(cfg, s) else { continue };
        reconcile(cfg, s, Some(p), Some(&*agent), Some(&look(&s.id, &*agent, &screen(p))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Attention;

    /// The outer layer of `aca ls --json` / `aca show --json` is plugin interface: every field is written up in "The contract"
    /// in docs/plugins.md (English) and its section in plugins.zh-CN.md. Adding a field to Row fails here — add it, then
    /// write a line in the docs
    #[test]
    fn every_field_of_a_listed_session_is_in_the_plugin_contract() {
        let r = Row {
            id: String::new(),
            title: String::new(),
            state: State::Idle,
            tool: String::new(),
            account: String::new(),
            group: String::new(),
            dir: String::new(),
            parent: String::new(),
            fork_of: String::new(),
            tmux: String::new(),
            pane: String::new(),
            attached: 0,
            conv: String::new(),
            ask: String::new(),
            ran: 0,
            active: 0,
            bg: 0,
            locked: false,
            created: 0,
            order: 0,
            tokens: BTreeMap::new(),
            idle_stopped: 0,
            stopped_at: 0,
            context: None,
        };
        for (file, docs, from, to) in [
            ("plugins.md", include_str!("../../../docs/plugins.md"), "**JSON that aca prints**", "**Names**"),
            ("plugins.zh-CN.md", include_str!("../../../docs/plugins.zh-CN.md"), "**aca 输出的 JSON**", "**命名**"),
        ] {
            let at = docs.find(from).unwrap_or_else(|| panic!("{file} 里没有 {from}"));
            let part = &docs[at..at + docs[at..].find(to).unwrap()];
            for k in serde_json::to_value(&r).unwrap().as_object().unwrap().keys() {
                assert!(part.contains(&format!("`{k}`")), "{file} 没写 aca ls --json 的 {k}");
            }
        }
    }

    fn pane() -> Pane {
        Pane { id: "ab12".into(), agent: true, pane: "%1".into(), ..Default::default() }
    }

    fn run(status: &str) -> Run {
        Run { status: status.into(), ..Default::default() }
    }

    #[test]
    fn the_screen_decides_and_hooks_fill_in_what_it_cannot_show() {
        let p = pane();
        let st = |r: &Run, seen: Option<Seen>| merge(Some(&p), r, seen.as_ref(), 100).0;
        // A prompt on the screen / spinning: go by the screen, whatever the hook says
        assert_eq!(merge(Some(&p), &run("done"), Some(&Seen::Ask("要删吗?".into())), 100), (State::Ask, "要删吗?".into(), 0));
        let asked = Run { ask: "Bash:rm -rf build".into(), ..run("waiting") };
        assert_eq!(merge(Some(&p), &asked, Some(&Seen::Ask("Do you want to proceed?".into())), 100).1, "Bash:rm -rf build");
        assert_eq!(merge(Some(&p), &run("idle"), Some(&Seen::Running(72)), 100), (State::Running, String::new(), 72));
        // Running on screen but no timer yet (a turn just started): time run counts from the turn start the hook recorded
        assert_eq!(merge(Some(&p), &Run { turn: 91, ..run("running") }, Some(&Seen::Running(0)), 100).2, 9);
        // An Esc interrupt sends no event: the hook still says running, but the screen is already quiet
        assert_eq!(st(&run("running"), Some(Seen::Quiet)), State::Idle);
        // A turn just reported as started and the screen isn't spinning yet: trust the hook first; only quiet after a few
        // seconds counts as interrupted
        assert_eq!(merge(Some(&p), &Run { turn: 99, ..run("running") }, Some(&Seen::Quiet), 100), (State::Running, String::new(), 1));
        assert_eq!(st(&Run { turn: 97, ..run("running") }, Some(Seen::Quiet)), State::Idle);
        // Screen not read: trust the hook
        assert_eq!(merge(Some(&p), &Run { turn: 40, ..run("running") }, None, 100), (State::Running, String::new(), 60));
        assert_eq!(merge(Some(&p), &Run { ask: "Bash:ls".into(), ..run("waiting") }, None, 100), (State::Ask, "Bash:ls".into(), 0));
        // Just reported as needing you, and the prompt isn't drawn yet
        assert_eq!(st(&Run { ts: 98, ..run("waiting") }, Some(Seen::Quiet)), State::Ask);
        assert_eq!(st(&Run { ts: 10, ..run("waiting") }, Some(Seen::Quiet)), State::Idle);
        assert_eq!(st(&run("error"), Some(Seen::Quiet)), State::Error);
        // Tools whose screen can't tell (a declared tool without busy): running if the hook says running, waiting if it says
        // waiting
        assert_eq!(st(&run("running"), Some(Seen::Unsure)), State::Running);
        assert_eq!(st(&Run { ts: 10, ..run("waiting") }, Some(Seen::Unsure)), State::Ask);
        assert_eq!(st(&run("idle"), Some(Seen::Unsure)), State::Idle);
        // A spinner in the pane title also counts as running
        assert_eq!(merge(Some(&Pane { title: "⠋ 修登录".into(), ..pane() }), &run("idle"), Some(&Seen::Quiet), 100).0, State::Running);
        // Text still streaming out (only those lines changing on screen): running if the hook says running. The last lines are
        // also redrawn right when a turn finishes, so once the hook says finished it doesn't count
        assert_eq!(merge(Some(&p), &Run { turn: 40, ..run("running") }, Some(&Seen::Moving), 100), (State::Running, String::new(), 60));
        assert_eq!(st(&Run { done: 99, ..run("done") }, Some(Seen::Moving)), State::Unread);
        assert_eq!(st(&run("idle"), Some(Seen::Moving)), State::Idle);
    }

    #[test]
    fn the_body_counts_as_moving_for_a_few_seconds_after_it_last_changed() {
        // First look: nothing to compare
        assert_eq!(moved(None, 7, 10_000), ((7, 0), false));
        assert_eq!(moved(Some((7, 0)), 7, 12_000), ((7, 0), false));
        // Changed: count from this moment
        assert_eq!(moved(Some((7, 0)), 8, 14_000), ((8, 14_000), true));
        // No change since (done streaming, interrupted with Esc): still counts within 3 seconds, not after
        assert_eq!(moved(Some((8, 14_000)), 8, 16_999), ((8, 14_000), true));
        assert_eq!(moved(Some((8, 14_000)), 8, 17_000), ((8, 14_000), false));
    }

    #[test]
    fn looking_again_tells_text_still_coming_out_from_a_quiet_screen() {
        let claude = agent::builtin("claude").unwrap();
        let bar = "─".repeat(40);
        let frame = |text: &str| -> Vec<String> {
            format!("⏺ 两条路的差别在于:\n{text}\n{bar}\n❯ \n{bar}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)")
                .lines()
                .map(String::from)
                .collect()
        };
        let (a, b) = (frame("  - 第一条"), frame("  - 第一条\n  - 第二条"));
        // The first look is quiet; the next one sees the text grew, which counts as moving, and an unchanged look right after
        // still counts
        assert_eq!(look("look-1", claude, &a), Seen::Quiet);
        assert_eq!(look("look-1", claude, &b), Seen::Moving);
        assert_eq!(look("look-1", claude, &b), Seen::Moving);
        // Each session is tracked separately
        assert_eq!(look("look-2", claude, &b), Seen::Quiet);
        // What the screen itself recognizes stands
        assert_eq!(look("look-1", claude, &frame("✻ Pondering… (12s)")), Seen::Running(12));
    }

    #[test]
    fn done_is_unread_until_someone_has_looked() {
        let done = Run { done: 50, ..run("done") };
        let st = |p: &Pane, r: &Run| merge(Some(p), r, None, 100).0;
        assert_eq!(st(&pane(), &done), State::Unread);
        // Attached after it finished
        assert_eq!(st(&Pane { seen: Attention { last_attached: 60, ..Default::default() }, ..pane() }, &done), State::Idle);
        // Attached right now
        assert_eq!(st(&Pane { seen: Attention { attached: 1, ..Default::default() }, ..pane() }, &done), State::Idle);
        // Someone was attached the moment it finished (recorded by the hook), or it was marked read by hand
        assert_eq!(st(&pane(), &Run { seen: 50, ..done.clone() }), State::Idle);
        // Stayed attached watching it finish (attached before it finished), and pressed a key inside before switching away
        assert_eq!(st(&Pane { seen: Attention { last_attached: 40, touched: 55, ..Default::default() }, ..pane() }, &done), State::Idle);
        // Key press before it finished (sent a prompt and switched away), or in the same second it finished: not read
        assert_eq!(st(&Pane { seen: Attention { last_attached: 40, touched: 45, ..Default::default() }, ..pane() }, &done), State::Unread);
        assert_eq!(st(&Pane { seen: Attention { touched: 50, ..Default::default() }, ..pane() }, &done), State::Unread);
        // Finished another turn after being read
        assert_eq!(st(&Pane { seen: Attention { last_attached: 60, ..Default::default() }, ..pane() }, &Run { done: 70, ..done }), State::Unread);
    }

    #[test]
    fn a_session_without_acas_hook_borrows_what_agent_decks_hook_last_said() {
        let at = |event: &str| {
            let mut r = Run { conv: "c-1".into(), seen: 7, ..Default::default() };
            borrow(&mut r, event, 50);
            r
        };
        let st = |r: &Run| merge(Some(&pane()), r, None, 100).0;
        assert_eq!((at("Stop").status.as_str(), at("Stop").done, st(&at("Stop"))), ("done", 50, State::Unread));
        // A manual "read" mark (`aca seen`, u in the interface) is recorded in aca's own copy and counts all the same
        assert_eq!(st(&Run { seen: 60, ..at("Stop") }), State::Idle);
        assert_eq!(merge(Some(&pane()), &at("UserPromptSubmit"), None, 100), (State::Running, String::new(), 50));
        assert_eq!((st(&at("PermissionRequest")), st(&at("SessionStart"))), (State::Ask, State::Idle));
        // Unrecognized events (SessionEnd, ones added later) change nothing: still go by the screen only; the recorded
        // conversation id and the like aren't lost
        assert_eq!((at("SessionEnd").status.as_str(), at("Stop").conv.as_str(), at("Stop").seen), ("", "c-1", 7));
    }

    #[test]
    fn what_the_agent_reports_itself_decides_over_screen_and_hooks() {
        let p = Pane { pid: 42, ..pane() };
        let said = |state: &str, at: u64| Some(Program { pid: 42, state: state.into(), at, ..Default::default() });
        let m = |r: &Run, seen: Option<Seen>| merge(Some(&p), r, seen.as_ref(), 100);
        // Esc interrupted the turn: the hook still says running and the screen still spins, the agent says idle
        let interrupted = Run { turn: 90, ps: said("idle", 95), ..run("running") };
        assert_eq!(m(&interrupted, Some(Seen::Running(5))).0, State::Idle);
        // Approved a permission prompt: the hook still says waiting, the agent says working; the turn the hook started goes on
        let approved = Run { turn: 80, ask: "Bash: ls".into(), ps: said("working", 95), ..run("waiting") };
        assert_eq!(m(&approved, Some(Seen::Ask("Do you want to proceed?".into()))), (State::Running, String::new(), 20));
        assert_eq!(m(&Run { ps: said("working", 95), ..run("idle") }, None), (State::Running, String::new(), 5));
        // Needs you: the hook's question when it reported this one, else the agent's own line
        let blocked = Program { msg: "approve Bash: touch a".into(), ..said("blocked", 95).unwrap() };
        assert_eq!(m(&Run { ps: Some(blocked.clone()), ..run("running") }, None), (State::Ask, "approve Bash: touch a".into(), 0));
        assert_eq!(m(&Run { ask: "Bash: touch a".into(), ps: Some(blocked), ..run("waiting") }, None).1, "Bash: touch a");
        // No line of its own and no hook (Codex with untrusted hooks): what the screen asks
        assert_eq!(m(&Run { ps: said("blocked", 95), ..run("") }, Some(Seen::Ask("Run touch?".into()))).1, "Run touch?");
        // Done: unread until looked at, the same way as the hook's done
        assert_eq!(m(&Run { ps: said("done", 95), ..run("running") }, None).0, State::Unread);
        assert_eq!(merge(Some(&Pane { seen: Attention { attached: 1, ..p.seen }, ..p.clone() }), &Run { ps: said("done", 95), ..run("done") }, None, 100).0, State::Idle);
        // A failure the hook reported stays until the next turn
        assert_eq!(m(&Run { ps: said("done", 95), ..run("error") }, None).0, State::Error);
        assert_eq!(m(&Run { ps: said("working", 99), ..run("error") }, None).0, State::Running);
        // From an earlier start (another process in the pane now), or cleared: screen + hooks as before
        let old = Run { ps: Some(Program { pid: 7, ..said("idle", 95).unwrap() }), ..run("running") };
        assert_eq!(m(&old, Some(Seen::Running(5))).0, State::Running);
        assert_eq!(m(&Run { ps: said("", 95), ..run("waiting") }, Some(Seen::Ask("q".into()))).0, State::Ask);
        // An unknown pane process (0) never matches
        let unknown = Run { ps: Some(Program { pid: 0, ..said("idle", 95).unwrap() }), ..run("running") };
        assert_eq!(merge(Some(&pane()), &unknown, None, 100).0, State::Running);
    }

    #[test]
    fn no_pane_is_stopped_and_a_dead_pane_is_exited() {
        assert_eq!(merge(None, &run("running"), None, 1).0, State::Stopped);
        assert_eq!(merge(Some(&Pane { dead: true, ..pane() }), &run("running"), None, 1).0, State::Exited);
    }

    #[test]
    fn a_renamed_session_keeps_the_name_a_person_gave_it() {
        let s = Session { title: "aca".into(), ..Default::default() };
        let r = Run { auto_title: "修登录 bug".into(), ..Default::default() };
        assert_eq!(title(&s, &r), "修登录 bug");
        assert_eq!(title(&s, &Run::default()), "aca");
        assert_eq!(title(&Session { title_locked: true, ..s }, &r), "aca");
    }

    #[test]
    fn dormant_activity_status_row_exposes_stopped_at_and_uses_activity_at() {
        let s = Session { id: "s1".into(), title: "demo".into(), created: 10, ..Default::default() };
        let r = Run {
            status: "waiting".into(),
            ts: 900,
            done: 200,
            last_active: 300,
            idle_stopped: 800,
            stopped_at: 850,
            ..Default::default()
        };
        let stopped = row(&s, None, &r, None, 1_000);
        assert_eq!(stopped.state, State::Stopped);
        assert_eq!(stopped.active, 300);
        assert_eq!(stopped.stopped_at, 850);
        assert_eq!(stopped.idle_stopped, 800);
        assert_eq!(serde_json::to_value(&stopped).unwrap()["stopped_at"], 850);

        // Dead pane must not contribute p.seen.touched or r.ts to active.
        let dead = Pane { dead: true, seen: Attention { touched: 999, ..Default::default() }, ..pane() };
        let exited = row(&s, Some(&dead), &r, None, 1_000);
        assert_eq!(exited.state, State::Exited);
        assert_eq!(exited.active, 300);
        assert_eq!(exited.stopped_at, 850);

        // Live row keeps stopped_at == 0 and preserves hook_at behavior.
        let live = row(&s, Some(&pane()), &Run { status: "idle".into(), ..r }, None, 1_000);
        assert_eq!(live.state, State::Idle);
        assert_eq!(live.stopped_at, 0);
        assert_eq!(live.idle_stopped, 0);
        assert_eq!(live.active, 200);
    }
}
