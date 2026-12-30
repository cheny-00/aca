//! `aca tmux-status`: one segment of the tmux status bar: how many sessions need you, which plugin has errors (`⚠ bark`,
//! see `gateway::all_health_problems`).
//! `aca next`: go into the next one that needs you (the ones those two numbers count). Bound to a key the same way as Ctrl+Q
//! (config.toml's `[keys] next`, see `plugin::bind_hotkeys`): see the number, press the key, you're there.
//!
//! The status bar is caught out of the corner of your eye, so it shows only kinds and counts, with color for urgency, and no
//! names: a name cut to a dozen-odd cells can't be recognized, and seeing it you still can't click it.
//! Who it is and what it's asking, the list spells out in full.
//!
//! tmux runs the status bar every `status-interval` seconds, so it only reads: the registry, one `tmux list-panes`, one small
//! status file per session, the seen marks the interface keeps.
//! It doesn't read screens, doesn't fill in events for a turn whose hook didn't report, doesn't follow renames (those are left
//! to the list refresh), so now and then it's a beat behind the list
//! (e.g. a turn where Codex missed the Stop hook is filled in only when the list refreshes).
//! `aca next` runs once per press: it reads screens like the list, so it also reaches ones only the screen shows need you
//! (Codex without trusted hooks, a confirmation prompt at startup).
//!
//! `aca tmux install` hooks it up for you (see tmuxconf.rs); by hand:
//! `set -ag status-right "#($HOME/.local/bin/aca tmux-status #{@aca_id})"`.
//! The argument at the end is the session you're looking at, which isn't counted; with nothing needing you and every plugin
//! fine, it prints nothing and the segment is gone.

use aca_core::backend::{self, Going, Here, Target, Unvisited, Viewer};
use aca_core::plugin::health::Problem;
use aca_core::status::{self, Row, State};
use aca_core::{t, tr};
use unicode_width::UnicodeWidthChar;

use crate::reads::Reads;

/// How many names of failing plugins to list; the rest as +N
const NAMES: usize = 2;
/// Max width of one name, in cells
const NAME_W: usize = 14;
/// The two kinds that need you: wants you to confirm / choose; finished and not seen yet
const ASK: u8 = 0;
const DONE: u8 = 1;

pub fn run(args: &[String]) -> i32 {
    let here = args.first().map(String::as_str).unwrap_or("");
    // Whatever goes wrong, this segment just isn't there: no errors on the status bar
    let Ok(store) = aca_core::store::Store::open_scoped() else { return 0 };
    let Ok(rows) = status::peek(&store) else { return 0 };
    let alert = if store.is_owner() { alerts(&aca_core::gateway::all_health_problems()) } else { String::new() };
    let parts = [text(&rows, &Reads::open(Reads::default_path()), here), alert];
    let line = parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("  ");
    if !line.is_empty() {
        println!("{line}");
    }
    0
}

/// `⚠ bark remote`: plugins with errors (aca's own without `aca.`), at most two listed, the rest as +N.
/// Details on the plugins page, `aca plugin ls`
fn alerts(problems: &[Problem]) -> String {
    let mut names: Vec<&str> = vec![];
    for p in problems {
        let n = p.plugin.strip_prefix("aca.").unwrap_or(&p.plugin);
        if !names.contains(&n) {
            names.push(n);
        }
    }
    if names.is_empty() {
        return String::new();
    }
    let mut out = format!("⚠ {}", names.iter().take(NAMES).map(|n| clip(n)).collect::<Vec<_>>().join(" "));
    if names.len() > NAMES {
        out.push_str(&format!(" +{}", names.len() - NAMES));
    }
    // tmux reads anything starting with # as a format: double any # in names
    out.replace('#', "##")
}

/// The ones that need you: those wanting your confirmation first, within a kind the most recently active first. `!` wants you
/// to confirm / choose (delegated workers count too), `●` finished and not seen yet (only ones you started yourself: a finished
/// worker is collected by the one that delegated it). The one you're looking at doesn't count
fn waiting<'a>(rows: &'a [Row], reads: &Reads, here: &str) -> Vec<(u8, &'a Row)> {
    // Layer on legacy interface marks for unmigrated sessions; migrated sessions use their authoritative core state.
    let state = |r: &Row| crate::reads::core_state(r.state, &r.id, reads, r.active);
    let mut waiting: Vec<(u8, &Row)> = rows
        .iter()
        .filter(|r| r.id != here)
        .filter_map(|r| match state(r) {
            State::Ask => Some((ASK, r)),
            State::Unread if r.parent.is_empty() => Some((DONE, r)),
            _ => None,
        })
        .collect();
    waiting.sort_by_key(|(kind, r)| (*kind, std::cmp::Reverse(r.active)));
    waiting
}

/// ` ◆ 2  ◐ 3`: how many of each, symbols as in the list. `◆` needs your answer: the agent is stopped waiting for you, a red block;
/// `◐` unread: nothing's lost if left, secondary text color. A kind with none isn't shown.
/// Colors are named from the terminal palette: the background is set by your tmux theme, so they follow it
fn text(rows: &[Row], reads: &Reads, here: &str) -> String {
    let w = waiting(rows, reads, here);
    let asks = w.iter().filter(|(kind, _)| *kind == ASK).count();
    let done = w.len() - asks;
    let mut parts = vec![];
    if asks > 0 {
        parts.push(format!("#[fg=red reverse bold] ◆ {asks} #[default]"));
    }
    if done > 0 {
        parts.push(format!("#[fg=brightblack]◐ {done}#[default]"));
    }
    parts.join(" ")
}

/// Which one to go into next: unseen ones first (order as in [`waiting`]); once all are seen and some still wait for your
/// confirmation, the one longest unvisited, round and round.
/// Seen = gone into, with no new activity since (same as `i` in the interface). Ones not running can't be gone into, so don't count
fn pick<'a>(rows: &'a [Row], reads: &Reads, here: &str) -> Option<&'a Row> {
    let w: Vec<(u8, &Row)> = waiting(rows, reads, here).into_iter().filter(|(_, r)| !r.pane.is_empty()).collect();
    let fresh = |kind: u8, r: &Row| crate::reads::is_fresh(&r.id, &r.id, kind == DONE, reads, r.active);
    w.iter()
        .find(|(kind, r)| fresh(*kind, r))
        .or_else(|| w.iter().min_by_key(|(_, r)| crate::reads::visited_at(&r.id, &r.id, reads)))
        .map(|(_, r)| *r)
}

/// `aca next [--session <the one you're in>] [--client <tmux client>]`: go into the next one that needs you. It's what the key runs
/// (`--session '#{@aca_id}' --client '#{client_name}'`, tmux fills in the session and terminal the key was pressed in); typing it
/// yourself, neither is needed.
/// Both the one left and the one entered count as seen, so pressing again goes to the next one
pub fn next(args: &[String]) -> i32 {
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).filter(|v| !v.is_empty()).cloned();
    let client = opt("--client");
    let b = backend::get();
    let in_tmux = client.is_some() || b.here() != Here::Outside;
    // The key was pressed in tmux, with no terminal to print to: messages go on the status bar
    let say = |m: &str| match (&client, in_tmux) {
        (Some(c), _) => b.notify(Some(c), m),
        (None, true) => b.notify(None, m),
        (None, false) => println!("{m}"),
    };
    // Read screens (as the list does): with peek alone, ones the list shows as ◐ but whose hook didn't report couldn't be reached
    let cfg = aca_core::config::load();
    let rows = match aca_core::store::Store::open_scoped().and_then(|s| Ok((status::collect(&s, &cfg, true)?, s))) {
        Ok(v) => v,
        Err(e) => {
            say(&e);
            return 1;
        }
    };
    let (rows, store) = rows;
    let is_tmux = b.kind() == "tmux";
    let origin = if is_tmux && in_tmux {
        match backend::tmux::switch_origin(client.as_deref()) {
            Ok(origin) => Some(origin),
            Err(e) => {
                say(&e);
                return 1;
            }
        }
    } else {
        None
    };
    let here = opt("--session")
        .or_else(|| origin.as_ref().and_then(|(_, c)| b.pane(&c.pane).ok()).map(|p| p.id))
        .or_else(|| (!is_tmux && in_tmux).then(|| b.client(None).and_then(|c| b.pane(&c.pane).ok()).map(|p| p.id).unwrap_or_default()))
        .unwrap_or_default();
    let mut reads = Reads::open(Reads::default_path());
    let now = aca_core::paths::now();
    if !here.is_empty()
        && (store.is_owner() || store.get(&here).is_ok())
        && aca_core::runtime::try_load(&here).is_ok_and(|run| !run.is_migrated())
    {
        let _ = reads.mark_read(&here, now, &|_| true);
    }
    let Some(r) = pick(&rows, &reads, &here) else {
        say(t!("暂无待处理会话", "nothing waits for you"));
        return 0;
    };
    // The Ctrl+Q and hotkey bindings are gone after a server restart: redo them before going into a session (as `aca attach` does)
    b.ensure_keys(&aca_core::plugin::hotkey_binds);
    let sid = if !in_tmux { backend::find(&r.id).map(|p| p.sid).unwrap_or_default() } else { String::new() };
    let foreground_matches = || {
        !sid.is_empty()
            && b.pane(&b.session_pane(&sid)).is_ok_and(|p| !p.dead && p.agent && p.id == r.id && p.sid == sid && p.pane == r.pane)
    };
    let server = if let Some((server, _)) = &origin {
        Some(server.clone())
    } else if is_tmux {
        b.server()
    } else {
        None
    };
    let mut view = backend::route::Viewport::new(origin.as_ref().map_or("tmux", |(_, c)| &c.name));
    let receipt = if is_tmux && (in_tmux || foreground_matches()) {
        let loc = backend::route::Location {
            session: backend::route::SessionRef { host: "local", id: &r.id },
            kind: backend::Kind::Tmux,
            server: server.as_deref(),
            pane: &r.pane,
        };
        Some(aca_core::marks::request(&mut view, loc))
    } else {
        None
    };
    let went = if in_tmux {
        let to = Target { session: &r.tmux, pane: Some(&r.pane) };
        b.go(&to, &Viewer { client: client.as_deref(), ..Viewer::default() }).map(|_| None)
    } else {
        // Not in tmux: attach, and come back only on detach (`trail: true` on tmux reports the detached sid)
        let viewer = Viewer { trail: is_tmux, ..Viewer::default() };
        match b.go(&Target { session: &sid, pane: None }, &viewer) {
            Ok(Going::Foreground(v)) => match v.run() {
                Ok(left) => Ok(Some(left)),
                Err(Unvisited::Refused) => Err(tr!("无法进入「{}」", "couldn't go into “{}”", r.title)),
                Err(Unvisited::Failed(e)) => Err(tr!("无法启动 tmux:{e}", "couldn't run tmux: {e}")),
            },
            Ok(Going::Shown) => Ok(None),
            Err(e) => Err(e),
        }
    };
    match went {
        Ok(left) => {
            if is_tmux {
                let shown = if in_tmux {
                    b.clients().iter().any(|c| !c.control && c.name == view.client() && c.pane == r.pane)
                        && b.pane(&r.pane).is_ok_and(|p| p.id == r.id)
                } else {
                    left.as_deref() == Some(sid.as_str()) && foreground_matches()
                };
                if shown {
                    let Some(receipt) = receipt else { return 0 };
                    let confirm_tmux = |view: &mut backend::route::Viewport,
                                        rc: aca_core::paths::Res<aca_core::marks::Receipt>|
                     -> aca_core::paths::Res<()> {
                        let rc = rc?;
                        let observed_server = b.server();
                        let observed = backend::route::Location {
                            session: backend::route::SessionRef { host: "local", id: &r.id },
                            kind: backend::Kind::Tmux,
                            server: observed_server.as_deref(),
                            pane: &r.pane,
                        };
                        aca_core::marks::confirm(view, &rc, observed).map(drop)
                    };
                    let target_run = match aca_core::runtime::try_load(&r.id) {
                        Ok(run) => run,
                        Err(e) => {
                            say(&e);
                            return 1;
                        }
                    };
                    if target_run.is_migrated() {
                        if let Err(e) = confirm_tmux(&mut view, receipt) {
                            say(&e);
                            return 1;
                        }
                    } else {
                        let after = match aca_core::runtime::try_update(&r.id, |run| {
                            if !run.is_migrated() {
                                run.seen = run.seen.max(now);
                            }
                        }) {
                            Ok((_, after)) => after,
                            Err(e) => {
                                say(&e);
                                return 1;
                            }
                        };
                        if after.is_migrated() {
                            if let Err(e) = confirm_tmux(&mut view, receipt) {
                                say(&e);
                                return 1;
                            }
                        } else if let Err(e) = reads.mark_read(&r.id, now, &|_| true) {
                            say(&e.to_string());
                            return 1;
                        }
                    }
                }
            } else {
                let _ = reads.mark_read(&r.id, now, &|_| true);
                let _ = aca_core::session::seen(&store, &r.id);
            }
            0
        }
        Err(e) => {
            say(&e);
            1
        }
    }
}

/// Cut to NAME_W cells wide (a Chinese character is two cells); a cut one ends with …
fn clip(s: &str) -> String {
    let w = |c: char| c.width().unwrap_or(0);
    if s.chars().map(w).sum::<usize>() <= NAME_W {
        return s.to_string();
    }
    let (mut out, mut used) = (String::new(), 0);
    for c in s.chars().take_while(|c| {
        used += w(*c);
        used < NAME_W
    }) {
        out.push(c);
    }
    out + "…"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn row(id: &str, title: &str, state: State, parent: &str, active: u64) -> Row {
        Row {
            id: id.into(),
            title: title.into(),
            state,
            tool: String::new(),
            account: String::new(),
            group: String::new(),
            dir: String::new(),
            parent: parent.into(),
            fork_of: String::new(),
            tmux: String::new(),
            pane: format!("%{id}"),
            attached: 0,
            conv: String::new(),
            ask: String::new(),
            ran: 0,
            active,
            bg: 0,
            locked: false,
            created: 0,
            order: 0,
            tokens: BTreeMap::new(),
            idle_stopped: 0,
            stopped_at: 0,
            context: None,
        }
    }

    const ASKS: &str = "#[fg=red reverse bold] ◆ ";
    const DONES: &str = "#[fg=brightblack]◐ ";

    #[test]
    fn the_bar_counts_what_waits_asks_loud_finished_quiet_and_not_the_one_you_are_in() {
        let reads = Reads::open(None);
        let rows = [
            row("a", "写文档", State::Unread, "", 10),
            row("b", "修登录", State::Ask, "", 5),
            row("c", "worker 跑完", State::Unread, "a", 20),
            row("d", "worker 问权限", State::Ask, "a", 30),
            row("e", "在跑", State::Running, "", 40),
            row("f", "我正看着", State::Ask, "", 50),
        ];
        // A finished worker doesn't count (the one that delegated it collects it), an asking worker does; names stay off the status bar
        assert_eq!(text(&rows, &reads, "f"), format!("{ASKS}2 #[default] {DONES}1#[default]"));
        assert_eq!(text(&rows, &reads, ""), format!("{ASKS}3 #[default] {DONES}1#[default]"));
        assert_eq!(text(&rows[..1], &reads, ""), format!("{DONES}1#[default]"));
        assert_eq!(text(&rows[1..2], &reads, ""), format!("{ASKS}1 #[default]"));
        assert_eq!(text(&rows[4..5], &reads, ""), "");
        assert_eq!(text(&rows[..1], &reads, "a"), "");
    }

    #[test]
    fn marks_from_the_list_count_in_the_bar() {
        let mut reads = Reads::open(None);
        reads.mark_read("a", 100, &|_| true).unwrap();
        reads.mark_unread("b", &|_| true).unwrap();
        let rows = [row("a", "看过了", State::Unread, "", 100), row("b", "标成未读", State::Idle, "", 1)];
        assert_eq!(text(&rows, &reads, ""), format!("{DONES}1#[default]"));
        assert_eq!(waiting(&rows, &reads, "")[0].1.id, "b");
    }

    #[test]
    fn next_goes_to_asks_first_then_finished_and_once_all_are_seen_cycles_through_the_asks() {
        let mut reads = Reads::open(None);
        let id = |r: Option<&Row>| r.map(|r| r.id.clone());
        let mut rows = vec![
            row("done-old", "", State::Unread, "", 10),
            row("done-new", "", State::Unread, "", 20),
            row("ask-old", "", State::Ask, "", 5),
            row("ask-new", "", State::Ask, "", 8),
            row("busy", "", State::Running, "", 99),
        ];
        // Ones wanting your confirmation first, most recently active first; the one you're in is skipped
        assert_eq!(id(pick(&rows, &reads, "")), Some("ask-new".into()));
        assert_eq!(id(pick(&rows, &reads, "ask-new")), Some("ask-old".into()));
        // Ones gone into and quiet since move back: both asking ones seen, so it's the finished unseen one's turn
        reads.mark_read("ask-new", 100, &|_| true).unwrap();
        reads.mark_read("ask-old", 101, &|_| true).unwrap();
        assert_eq!(id(pick(&rows, &reads, "ask-old")), Some("done-new".into()));
        // A finished one, once seen, no longer needs you; two still asking remain: press from one, go to the other, back and forth
        reads.mark_read("done-new", 102, &|_| true).unwrap();
        reads.mark_read("done-old", 103, &|_| true).unwrap();
        assert_eq!(id(pick(&rows, &reads, "done-old")), Some("ask-new".into()));
        reads.mark_read("ask-new", 104, &|_| true).unwrap();
        assert_eq!(id(pick(&rows, &reads, "ask-new")), Some("ask-old".into()));
        // One active again after being seen (a new question): back to the front
        rows[3].active = 200;
        assert_eq!(id(pick(&rows, &reads, "")), Some("ask-new".into()));
        // Ones not running can't be gone into; none waiting at all = None
        rows[2].pane.clear();
        rows[3].pane.clear();
        assert_eq!(id(pick(&rows, &reads, "")), None);
        assert_eq!(id(pick(&rows[4..], &reads, "")), None);
    }

    #[test]
    fn broken_plugins_are_named_once_each_at_most_two_and_long_or_odd_names_are_made_safe() {
        let p = |plugin: &str, what: &str| Problem { plugin: plugin.into(), what: what.into(), detail: String::new(), at: 0 };
        assert_eq!(alerts(&[]), "");
        assert_eq!(alerts(&[p("aca.bark", "钩子 turn.done"), p("aca.bark", "钩子 agent.waiting")]), "⚠ bark");
        assert_eq!(alerts(&[p("aca.bark", "a"), p("me.todo#1", "b"), p("aca.remote", "c")]), "⚠ bark me.todo##1 +1");
        assert_eq!(clip("一个特别特别长的会话名字"), "一个特别特别…");
        assert_eq!(clip("short"), "short");
    }
}
