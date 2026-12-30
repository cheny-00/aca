//! The boot table (开机恢复表): which sessions were running, so they can be brought back after the computer restarts.
//!
//! Like pm2's save / resurrect and tmux-continuum: aca notes which sessions are running whenever it lists them (`aca ls`,
//! `aca restore`, and the interface every 5 minutes). When the tmux server it finds isn't the one of the last notes (the
//! machine restarted, or tmux was killed), those notes become the table from before, and `aca restore` works from it: the
//! ones that have to carry on unattended (a turn running, background tasks, a schedule of their own, a scheduled inbox
//! message, dispatched sessions still open) are started right away; the rest wait for you, listed to start when needed.
//! One stopped since the last note (by you or for idling: its state says `ended`) isn't brought back.
//!
//! Under the Rex backend none of this starts anything: Rex brings its tabs back itself after it restarts, each runner having
//! told it how (OSC 7577, see [`crate::rex_run`]); starting them here too would run each one twice. The same under the Tern
//! backend ([`crate::tern_run`]).

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::paths::{self, Res};
use crate::status::{Row, State};
use crate::store::Store;
use crate::{backend, inbox, runtime, schedule, session, tr};

/// Between two starts: twenty agents loading their tools at once would stall the machine
const PAUSE: std::time::Duration = std::time::Duration::from_secs(2);

/// Notes are rewritten when what's running changed, or at most this long after the last write
const REFRESH: u64 = 600;

/// One running session as noted
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Entry {
    pub id: String,
    pub title: String,
    /// Why it has to carry on by itself; empty = it was waiting for you, start it when needed
    pub busy: String,
}

/// The running sessions on one tmux server
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Notes {
    /// That server: `pid:start time`; empty when none was running
    pub server: String,
    pub at: u64,
    pub sessions: Vec<Entry>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Table {
    /// The current server's, as last noted
    pub now: Notes,
    /// The last notes from the server before: what `aca restore` brings back. Replaced at the next restart only if something
    /// was running then, so restarting twice before restoring keeps it
    pub before: Notes,
}

fn file() -> std::path::PathBuf {
    paths::state_dir().join("boot.json")
}

pub fn load() -> Table {
    std::fs::read_to_string(file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// The table after noting `running` on `server` at `now`
fn advance(mut t: Table, server: &str, now: u64, running: Vec<Entry>) -> Table {
    if t.now.server != server && !t.now.sessions.is_empty() {
        t.before = std::mem::take(&mut t.now);
    }
    t.now = Notes { server: server.into(), at: now, sessions: running };
    t
}

/// Why this running session has to carry on by itself, in words; empty if it's only waiting for you
fn busy(r: &Row, rows: &[Row], now: u64) -> String {
    let run = runtime::load(&r.id);
    let mut why = vec![];
    if r.state == State::Running {
        why.push(tr!("正在跑一轮", "running a turn"));
    }
    if r.bg > 0 {
        why.push(tr!("有后台任务", "background tasks"));
    }
    if schedule::pending(&run, now) {
        why.push(tr!("自己设了定时", "a schedule of its own"));
    }
    if !inbox::scheduled(&r.id).is_empty() {
        why.push(tr!("收件箱里有定时消息", "a scheduled inbox message"));
    }
    if rows.iter().any(|c| c.parent == r.id && running(c)) {
        why.push(tr!("派出去的会话还开着", "dispatched sessions still open"));
    }
    why.join(", ")
}

fn running(r: &Row) -> bool {
    !matches!(r.state, State::Exited | State::Stopped)
}

/// Rex and Tern bring the sessions back after they restart: aca doesn't keep notes for that or start any
fn rex_restores() -> bool {
    matches!(backend::get().kind(), "rex" | "tern")
}

/// Note what's running now (`rows`: every session, as `status::collect` gives them). Written only when it changed or
/// [`REFRESH`] has passed. Not under Rex
pub fn note(rows: &[Row]) {
    if rex_restores() {
        return;
    }
    let now = paths::now();
    let server = backend::get().server().unwrap_or_default();
    let running: Vec<Entry> =
        rows.iter().filter(|r| running(r)).map(|r| Entry { id: r.id.clone(), title: r.title.clone(), busy: busy(r, rows, now) }).collect();
    let old = load();
    if old.now.server == server && old.now.sessions == running && now.saturating_sub(old.now.at) < REFRESH {
        return;
    }
    let t = advance(old, &server, now, running);
    let _ = std::fs::create_dir_all(paths::state_dir());
    let _ = paths::write_atomic(&file(), &serde_json::to_string(&t).unwrap_or_default());
}

/// Session `id` is no longer this backend's to bring back (another backend took it, [`session::hand_over`]): out of the
/// notes and of the table from before. Called before the next [`note`]: the last one to leave a tmux server ends that
/// server, and with it still in the notes that would read as a restart while it ran, replacing the table from before
pub fn forget(id: &str) {
    let old = load();
    let t = without(old.clone(), id);
    if t != old {
        let _ = paths::write_atomic(&file(), &serde_json::to_string(&t).unwrap_or_default());
    }
}

/// The table with session `id` in neither part
fn without(mut t: Table, id: &str) -> Table {
    t.now.sessions.retain(|e| e.id != id);
    t.before.sessions.retain(|e| e.id != id);
    t
}

/// What `aca restore` does with the table from before: `start` now, `later` when needed. Leaves out ones running now,
/// gone from the list (removed, archived), or stopped since the notes were taken
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Plan {
    pub at: u64,
    pub start: Vec<Entry>,
    pub later: Vec<Entry>,
}

fn plan_of(before: &Notes, rows: &[Row], ended: &dyn Fn(&str) -> bool) -> Plan {
    let mut p = Plan { at: before.at, ..Plan::default() };
    for e in &before.sessions {
        let Some(r) = rows.iter().find(|r| r.id == e.id) else { continue };
        if running(r) || ended(&e.id) {
            continue;
        }
        let e = Entry { title: r.title.clone(), ..e.clone() };
        if e.busy.is_empty() { p.later.push(e) } else { p.start.push(e) }
    }
    p
}

/// What's left to bring back from before the last restart (`rows`: every session now). Nothing under Rex (it brings its
/// own back)
pub fn plan(rows: &[Row]) -> Plan {
    if rex_restores() {
        return Plan::default();
    }
    note(rows);
    plan_of(&load().before, rows, &|id| runtime::load(id).status == "ended")
}

/// Like [`plan`], without overwriting the shared boot snapshot (for restricted callers).
pub fn plan_readonly(rows: &[Row]) -> Plan {
    if rex_restores() {
        return Plan::default();
    }
    plan_of(&load().before, rows, &|id| runtime::load(id).status == "ended")
}

/// Start these, one by one with a pause in between; `each` hears about every one as it goes (what `aca start` said, or
/// why it failed)
pub fn start(store: &Store, cfg: &Config, ids: &[String], each: &mut dyn FnMut(&str, Res<&'static str>)) {
    for (i, id) in ids.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(PAUSE);
        }
        each(id, session::start(store, cfg, id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(id: &str, busy: &str) -> Entry {
        Entry { id: id.into(), title: id.into(), busy: busy.into() }
    }

    #[test]
    fn a_new_tmux_server_turns_the_last_notes_into_the_table_from_before() {
        let t = advance(Table::default(), "1:100", 200, vec![e("a", ""), e("b", "running a turn")]);
        assert!(t.before.sessions.is_empty());
        // Same server, fewer running: only the current notes change
        let t = advance(t, "1:100", 300, vec![e("a", "")]);
        assert_eq!((t.now.sessions.len(), t.before.sessions.len()), (1, 0));
        // Restarted: nothing running on the new server yet, the last notes are kept as from before
        let t = advance(t, "7:900", 1000, vec![]);
        assert_eq!((t.before.server.as_str(), t.before.at, t.before.sessions.clone()), ("1:100", 300, vec![e("a", "")]));
        assert!(t.now.sessions.is_empty());
        // Restarted again before anything ran: the table from before stays
        let t = advance(t, "9:950", 1100, vec![]);
        assert_eq!(t.before.server, "1:100");
        // No tmux at all (before the first start after a restart) counts as a new server too
        let t = advance(advance(Table::default(), "1:100", 10, vec![e("x", "")]), "", 20, vec![]);
        assert_eq!(t.before.sessions, vec![e("x", "")]);
    }

    #[test]
    fn one_taken_by_another_backend_leaves_the_table_and_its_server_ending_then_is_no_restart() {
        // Two were waiting from before; the last one on this server is handed over, and the server ends with it
        let before = Notes { server: "1:1".into(), at: 5, sessions: vec![e("old", ""), e("moved", "")] };
        let t = Table { now: Notes { server: "2:2".into(), at: 9, sessions: vec![e("moved", "")] }, before };
        let t = advance(without(t, "moved"), "", 10, vec![]);
        // Nothing ran when the server ended: what was waiting from before still is, without the one that left
        assert_eq!(t.before.sessions, [e("old", "")]);
        assert!(t.now.sessions.is_empty());
    }

    #[test]
    fn only_busy_ones_start_at_once_and_running_gone_or_stopped_ones_are_left_out() {
        let row = |id: &str, state: State| Row {
            id: id.into(),
            title: format!("{id} now"),
            state,
            tool: "claude".into(),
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
            tokens: Default::default(),
            idle_stopped: 0,
            stopped_at: 0,
            context: None,
        };
        let before = Notes {
            server: "1:100".into(),
            at: 50,
            sessions: vec![e("patrol", "a schedule of its own"), e("waits", ""), e("up", ""), e("gone", ""), e("stopped", "")],
        };
        let rows = [row("patrol", State::Stopped), row("waits", State::Stopped), row("up", State::Idle), row("stopped", State::Stopped)];
        let p = plan_of(&before, &rows, &|id| id == "stopped");
        assert_eq!(p.at, 50);
        assert_eq!(p.start, vec![Entry { title: "patrol now".into(), ..e("patrol", "a schedule of its own") }]);
        assert_eq!(p.later, vec![Entry { title: "waits now".into(), ..e("waits", "") }]);
    }
}
