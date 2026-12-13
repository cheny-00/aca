//! Going to a session from outside the list: Rex's overview and "next" actions (rex-aca's aca.lua) read `aca ls --json
//! --attention`, then go with `aca attach <id> --json` / `aca next --json`, and show the place themselves. Shared with the list:
//! the state shown is the core's with the interface's seen / unread marks layered on ([`Reads`], as the status bar does), and
//! going in through these counts as seen, the one left as well as the one entered.
//!
//! Order by attention: needs your answer (◆), failed (✕), finished and not seen (◐), running (●), idle (○), not running (■ / ☾);
//! within each, the most recently active first

use aca_core::backend::{self, Pane};
use aca_core::runtime;
use aca_core::status::{Row, State};
use serde_json::{Value, json};

use crate::reads::Reads;
use crate::view::SEEN_SLACK;

/// How much a session wants you, most first
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Attention {
    Ask,
    Error,
    Unread,
    Running,
    Idle,
    Stopped,
}

impl Attention {
    pub fn name(self) -> &'static str {
        match self {
            Attention::Ask => "ask",
            Attention::Error => "error",
            Attention::Unread => "unread",
            Attention::Running => "running",
            Attention::Idle => "idle",
            Attention::Stopped => "stopped",
        }
    }
}

/// The state with the interface's marks on: seen after it last did anything → not unread; marked unread → unread
fn state(r: &Row, reads: &Reads) -> State {
    match r.state {
        State::Unread if reads.read_at(&r.id).is_some_and(|t| r.active <= t + SEEN_SLACK) => State::Idle,
        State::Idle if reads.unread(&r.id) => State::Unread,
        st => st,
    }
}

pub fn attention(r: &Row, reads: &Reads) -> Attention {
    match state(r, reads) {
        State::Ask => Attention::Ask,
        State::Error => Attention::Error,
        State::Unread => Attention::Unread,
        State::Running => Attention::Running,
        State::Idle => Attention::Idle,
        State::Exited | State::Stopped => Attention::Stopped,
    }
}

/// Sorts by [`Attention`], the most recently active first within each kind; ties keep the list's order
pub fn by_attention(rows: &mut [Row], reads: &Reads) {
    rows.sort_by_key(|r| (attention(r, reads), std::cmp::Reverse(r.active)));
}

/// The next one that needs you: asks, failures, then finished and not seen (a worker that finished isn't one: the session that
/// delegated it collects it, as on the status bar), never `here` (the one you're in), only running ones. Unvisited first, in
/// that order; once you've been to each and some still wait, the one you went to longest ago, round and round
pub fn next<'a>(rows: &'a [Row], reads: &Reads, here: &str) -> Option<&'a Row> {
    let mut waiting: Vec<&Row> = rows
        .iter()
        .filter(|r| r.id != here && !r.pane.is_empty())
        .filter(|r| match attention(r, reads) {
            Attention::Ask | Attention::Error => true,
            Attention::Unread => r.parent.is_empty(),
            _ => false,
        })
        .collect();
    waiting.sort_by_key(|r| (attention(r, reads), std::cmp::Reverse(r.active)));
    let fresh = |r: &Row| reads.read_at(&r.id).is_none_or(|t| r.active > t + SEEN_SLACK);
    waiting.iter().find(|r| fresh(r)).or_else(|| waiting.iter().min_by_key(|r| reads.read_at(&r.id))).copied()
}

/// How long the `last` line gets, in characters
const LAST: usize = 100;

/// The last line of its last reply with words in it, cut to [`LAST`]
pub fn last_line(reply: &str) -> String {
    let line = reply.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or_default();
    runtime::clip(line, LAST)
}

/// A row as `aca ls --json` prints it, with where it runs, whatever the backend: `backend` (tmux / rex), `session` (what holds its
/// tab: the tmux session `$3`, the Rex session `session:…`), `window` (its tab: the window index in that tmux session, the Rex
/// window `window:…`), next to the `pane` the row has; empty when it isn't running. And `attention` ([`Attention::name`]), and
/// `last` ([`last_line`] of its last reply)
pub fn listed(row: &Row, pane: Option<&Pane>, reads: &Reads, kind: &str, reply: &str) -> Value {
    let mut v = serde_json::to_value(row).unwrap_or_else(|_| json!({}));
    let (session, window) = match pane {
        Some(p) if !p.space.is_empty() => (p.space.clone(), p.sid.clone()),
        Some(p) => (p.sid.clone(), p.window.to_string()),
        None => (String::new(), String::new()),
    };
    v["backend"] = json!(kind);
    v["session"] = json!(session);
    v["window"] = json!(window);
    v["attention"] = json!(attention(row, reads).name());
    v["last"] = json!(last_line(reply));
    v
}

/// Every row [`listed`], each found among `panes`
pub fn list(rows: &[Row], panes: &[Pane], reads: &Reads) -> Vec<Value> {
    let kind = backend::get().kind();
    rows.iter().map(|r| listed(r, backend::agent_pane(panes, &r.id), reads, kind, &runtime::load(&r.id).last)).collect()
}

/// The seen / unread marks the interface keeps
pub fn reads() -> Reads {
    Reads::open(Reads::default_path())
}

/// `aca attach <id> --json`: brings it up in its backend ([`aca_core::backend::Backend::focus`]: tmux selects its window and pane,
/// Rex focuses its block, which makes its tab the one its Rex session shows), counts it as seen, and gives it [`listed`]; no
/// terminal or app is switched
pub fn attach_json(store: &aca_core::store::Store, cfg: &aca_core::config::Config, s: &aca_core::store::Session, p: &Pane) -> Value {
    let b = backend::get();
    b.focus(&p.pane);
    seen(store, &s.id);
    let row = aca_core::status::one(cfg, s, false);
    listed(&row, Some(p), &reads(), b.kind(), &runtime::load(&s.id).last)
}

/// Going in through here counts as seen, both on the core's copy (`aca seen`) and in the interface's marks
pub fn seen(store: &aca_core::store::Store, id: &str) {
    let mut reads = Reads::open(Reads::default_path());
    let _ = reads.mark_read(id, aca_core::paths::now(), &|_| true);
    let _ = aca_core::session::seen(store, id);
}

/// `aca next --json [--session <id>]`: the next one that needs you ([`next`]), not counting the one you're in (`--session`; in a
/// Rex terminal, the session in it), brought up in its backend ([`aca_core::backend::Backend::focus`]) and counted as seen with the
/// one left; printed as [`listed`], or `null` when none is waiting. Switching the terminal / app to it is the caller's: Rex's
/// actions do it for the app that pressed the key
pub fn next_json(args: &[String]) -> i32 {
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).filter(|v| !v.is_empty()).cloned();
    let b = backend::get();
    let cfg = aca_core::config::load();
    let got = aca_core::store::Store::open().and_then(|s| Ok((aca_core::status::collect_placed(&s, &cfg, true)?, s)));
    let ((rows, panes), store) = match got {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let here = opt("--session").or_else(|| b.self_pane().and_then(|p| b.pane(&p).ok()).map(|p| p.id)).unwrap_or_default();
    let mut reads = Reads::open(Reads::default_path());
    if !here.is_empty() {
        let _ = reads.mark_read(&here, aca_core::paths::now(), &|_| true);
    }
    let Some(r) = next(&rows, &reads, &here) else {
        println!("null");
        return 0;
    };
    let pane = backend::agent_pane(&panes, &r.id);
    if let Some(p) = pane {
        b.focus(&p.pane);
    }
    seen(&store, &r.id);
    println!("{}", listed(r, pane, &reads, b.kind(), &runtime::load(&r.id).last));
    0
}

// Letters for jumping in Rex (rex-aca's jump mode, see `aca_core::backend::rex::keys`)

/// The rows of `aca ls --json` with each session's letter (`key`, "" for none) under Rex; the groups' Rex sessions get their
/// letters written in as well (the overview is where they're seen to). Other backends: as they are
pub fn with_keys(rows: &mut [Value], panes: &[Pane]) {
    use aca_core::backend::rex::{self, keys};
    if backend::get().kind() != rex::KIND {
        return;
    }
    let held = keys::sessions_in(panes);
    for v in rows.iter_mut() {
        let id = v["id"].as_str().unwrap_or_default().to_string();
        v["key"] = json!(held.get(&id).map(|c| c.to_string()).unwrap_or_default());
    }
    if let Some(w) = rex::last_world() {
        let _ = keys::relabel(&w);
    }
}

/// `aca attach --key <letter> --json`: who has this letter, and goes there as [`attach_json`] does. A lowercase one is a
/// session's: brought up and counted as seen, given as [`listed`] with its `key`. A capital is a group's: given as its Rex
/// session (`group`, `session`, `window` empty), the groups' names written again with their letters first. Null when no one
/// has it (or not under Rex, or no jump mode configured there)
pub fn key_json(store: &aca_core::store::Store, cfg: &aca_core::config::Config, key: &str) -> Value {
    use aca_core::backend::rex::{self, keys};
    let mut cs = key.chars();
    let (Some(c), None) = (cs.next(), cs.next()) else { return Value::Null };
    if backend::get().kind() != rex::KIND {
        return Value::Null;
    }
    let world = rex::world();
    if c.is_ascii_lowercase() {
        let Some(id) = keys::sessions(&world).into_iter().find(|(_, k)| *k == c).map(|(id, _)| id) else { return Value::Null };
        let Ok(s) = store.get(&id) else { return Value::Null };
        let panes = rex::panes_in(&world, &rex::marks(), &rex::alive);
        let Some(p) = backend::agent_pane(&panes, &id) else { return Value::Null };
        let mut v = attach_json(store, cfg, &s, p);
        v["key"] = json!(c.to_string());
        return v;
    }
    if !c.is_ascii_uppercase() {
        return Value::Null;
    }
    let groups = keys::relabel(&world).unwrap_or_else(|_| keys::groups(&world));
    match keys::group_of(&world, &groups, c) {
        Some((group, held)) => json!({ "key": c.to_string(), "group": group, "session": held, "window": "" }),
        None => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aca_core::backend::Attention as Seen;

    fn row(id: &str, state: State, active: u64) -> Row {
        Row { id: id.into(), title: id.into(), state, pane: format!("%{id}"), active, ..blank() }
    }

    fn blank() -> Row {
        Row {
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
            tokens: Default::default(),
            idle_stopped: 0,
            context: None,
        }
    }

    fn stopped(id: &str, active: u64) -> Row {
        Row { pane: String::new(), ..row(id, State::Stopped, active) }
    }

    fn ids(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.id.as_str()).collect()
    }

    #[test]
    fn the_overview_puts_asks_failures_unseen_running_idle_stopped_newest_first_in_each() {
        let reads = Reads::open(None);
        let mut rows = vec![
            stopped("stop-old", 10),
            row("idle-new", State::Idle, 90),
            row("run-old", State::Running, 20),
            row("ask-old", State::Ask, 30),
            row("unread-new", State::Unread, 80),
            Row { pane: "%x".into(), ..row("exited", State::Exited, 70) },
            row("err", State::Error, 40),
            row("ask-new", State::Ask, 60),
            row("idle-old", State::Idle, 5),
            row("unread-old", State::Unread, 15),
            row("run-new", State::Running, 50),
            stopped("stop-new", 100),
        ];
        by_attention(&mut rows, &reads);
        assert_eq!(
            ids(&rows),
            [
                "ask-new",
                "ask-old",
                "err",
                "unread-new",
                "unread-old",
                "run-new",
                "run-old",
                "idle-new",
                "idle-old",
                "stop-new",
                "exited",
                "stop-old"
            ]
        );
        let names: Vec<&str> = rows.iter().map(|r| attention(r, &reads).name()).collect();
        assert_eq!(names[..6], ["ask", "ask", "error", "unread", "unread", "running"]);
        assert_eq!(names[9..], ["stopped", "stopped", "stopped"]);
    }

    #[test]
    fn the_overview_shows_the_lists_seen_and_unread_marks() {
        let mut reads = Reads::open(None);
        let all = |_: &str| true;
        // Seen in the list after it finished: idle; marked unread with u: unread
        reads.mark_read("done-seen", 50, &all).unwrap();
        reads.mark_unread("marked", &all).unwrap();
        let mut rows = vec![row("done-seen", State::Unread, 50), row("marked", State::Idle, 1), row("plain", State::Idle, 9)];
        by_attention(&mut rows, &reads);
        // done-seen is idle now, and newer than plain
        assert_eq!(ids(&rows), ["marked", "done-seen", "plain"]);
        assert_eq!(attention(&rows[1], &reads), Attention::Idle);
        // Something new after it was seen: unread again
        reads.mark_read("done-seen", 10, &all).unwrap();
        assert_eq!(attention(&row("done-seen", State::Unread, 50), &reads), Attention::Unread);
    }

    #[test]
    fn next_goes_ask_then_failure_then_unseen_never_the_one_you_are_in() {
        let mut reads = Reads::open(None);
        let all = |_: &str| true;
        let rows = vec![
            row("run", State::Running, 99),
            row("unread", State::Unread, 70),
            row("err", State::Error, 60),
            row("ask", State::Ask, 10),
            row("here", State::Ask, 100),
            Row { parent: "boss".into(), ..row("worker-done", State::Unread, 95) },
            stopped("stopped", 200),
        ];
        let go = |reads: &Reads, here: &str| next(&rows, reads, here).map(|r| r.id.clone());
        // The one you're in is skipped even though it asks, and it's newer
        assert_eq!(go(&reads, "here").as_deref(), Some("ask"));
        // Each, once gone into, is seen: next goes on to the next kind (as aca next marks the one it enters)
        reads.mark_read("ask", 10, &all).unwrap();
        assert_eq!(go(&reads, "here").as_deref(), Some("err"));
        reads.mark_read("err", 60, &all).unwrap();
        assert_eq!(go(&reads, "here").as_deref(), Some("unread"));
        // A seen unread is idle now; the ask and failure still wait: round again from the one visited longest ago
        reads.mark_read("unread", 70, &all).unwrap();
        assert_eq!(go(&reads, "here").as_deref(), Some("ask"));
        // A finished worker, a running one, a stopped one are never next
        let rest = [rows[0].clone(), rows[5].clone(), rows[6].clone()];
        assert!(next(&rest, &Reads::open(None), "").is_none());
    }

    #[test]
    fn next_with_nothing_waiting_is_none() {
        let reads = Reads::open(None);
        assert!(next(&[], &reads, "").is_none());
        // Only the one you're in waits
        let rows = [row("here", State::Ask, 1), row("idle", State::Idle, 2)];
        assert!(next(&rows, &reads, "here").is_none());
    }

    #[test]
    fn a_listed_row_says_where_it_runs_under_tmux_and_rex() {
        let reads = Reads::open(None);
        let r = Row { tool: "claude".into(), account: "ding".into(), ..row("ab12", State::Ask, 5) };
        let tmux = Pane { id: "ab12".into(), sid: "$3".into(), pane: "%7".into(), window: 2, seen: Seen::default(), ..Pane::default() };
        let v = listed(&Row { pane: "%7".into(), ..r.clone() }, Some(&tmux), &reads, "tmux", "第一行\n\n最后一行  \n\n");
        assert_eq!(
            (&v["backend"], &v["session"], &v["window"], &v["pane"], &v["attention"], &v["last"]),
            (&json!("tmux"), &json!("$3"), &json!("2"), &json!("%7"), &json!("ask"), &json!("最后一行"))
        );
        // Every field of the row is still there
        assert_eq!((&v["id"], &v["tool"], &v["account"]), (&json!("ab12"), &json!("claude"), &json!("ding")));
        let rex =
            Pane { id: "ab12".into(), sid: "window:w2".into(), space: "session:lab".into(), pane: "block:b2".into(), ..Pane::default() };
        let v = listed(&Row { pane: "block:b2".into(), ..r.clone() }, Some(&rex), &reads, "rex", "");
        assert_eq!(
            (&v["backend"], &v["session"], &v["window"], &v["pane"], &v["last"]),
            (&json!("rex"), &json!("session:lab"), &json!("window:w2"), &json!("block:b2"), &json!(""))
        );
        // Not running: no place
        let v = listed(&stopped("ab12", 5), None, &reads, "rex", "x");
        assert_eq!((&v["session"], &v["window"], &v["pane"], &v["attention"]), (&json!(""), &json!(""), &json!(""), &json!("stopped")));
        // A long last line is cut
        assert_eq!(last_line(&"字".repeat(300)).chars().count(), LAST + 1);
    }
}
