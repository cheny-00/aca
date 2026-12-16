//! What aca's Tern plugin (`tern-aca`, kept outside this repository as rex-aca is) asks aca for, as `aca tern <verb>`. The plugin draws and takes keys; which
//! sessions there are, their letters, what's pinned and where a new one goes are worked out here, printed as JSON.
//!
//! - `aca tern bridge`: stream this window's focus and return requests to its resident TUI over the control socket.
//! - `aca tern tui [--from PANE]`: show the resident TUI, creating its tab if needed.
//! - `aca tern jump [--visit PANE] [--from PANE]`: the jump page ([`page`]). Pinned sessions first (always there, running or
//!   not), then the ones you went to most recently among those running, each with a letter that stays its own while it's
//!   on the page ([`letters`]); then every other session without a letter, for searching. `--visit` first counts the
//!   session in that Tern block as seen now (the plugin passes the block that took focus): going there is what makes one
//!   recent. `here`: the session in the block `--from` (the block the page is opened over) or `--here` (the one the
//!   sidebar is beside) names, else in the one visited; a block whose tmux client shows a session in tmux is that
//!   session's ([`session_at`]). `--from`, when an agent aca didn't start runs there: what adopting it would make of it
//!   ([`offered`]).
//! - `aca tern info <id>` and `diff <id>`: the inspector and working tree. `reply <id> <token> <number>` answers a
//!   displayed offer, `reply <id>` reads ordinary text from stdin. Run on the row's backend, as for `output`.
//! - `aca tern trash`: legacy page listing. New operations return their own undo tokens.
//! - `aca tern next [--from PANE]`: visit the next waiting session across both backends.
//! - `aca tern go <id> [--from PANE]`: starts it when it isn't running, has Tern show it, and counts it as seen. One that
//!   runs in tmux is shown as it runs there, nothing restarted: the block that runs a tmux client (`--from`, the one you
//!   are in, first) switches to it, else a new tab attaches ([`show_tmux`]).
//! - `aca tern hop <id>`: where it runs, the other way round. One in tmux is brought over ([`session::take`]: let go of
//!   there when nothing is lost by stopping it, resumed here) and shown; one here goes to tmux the same way; one stopped
//!   starts in tmux.
//! - `aca tern take <id>… | --all [--from PANE]`: brings sessions over from tmux without going to them, one after the
//!   other; `--all`, every one that runs there. Says which came and which stayed and why; one that stays doesn't stop the
//!   rest. `--from`: the block to show again at the end (each new tab takes the view).
//! - `aca tern menu [--from PANE]`: what a new session can be (every tool and its accounts), and the directory and group
//!   it would get, taken from that block ([`origin`], [`joins`]).
//! - `aca tern new <TOOL[:ACCOUNT]> [--from PANE] [--dir DIR]`: creates it there and has Tern show it: in its group's Tern
//!   session, or with no group in the one of that block.
//! - `aca tern pin --from PANE`: pins or unpins the session in that block.
//! - `aca tern adopt --from PANE`: adopts the agent running in that block that aca didn't start ([`adopt::offer`]), as
//!   `aca adopt` does; nothing when none is recognized there (a plain shell isn't made a session).
//!
//! What the interface does to the session in a block (`--from PANE`), or to the one `--id ID` names (the row picked on
//! the jump page), for the jump page's capital letters:
//!
//! - `aca tern ref --from PANE`: its reference, the two lines `c` → `b` copies ([`crate::reference_of`]).
//! - `aca tern cite <id> --into PANE`: what the reference key does: the reference of session `<id>` pasted into that block,
//!   no Enter.
//! - `aca tern handoff --from PANE [--to TOOL[:ACCOUNT]]`: `H`. Without `--to`, what it can be handed to (the `n` menu
//!   without terminals); with it, a new session takes the work over (`aca handoff`), in the same directory and group.
//! - `aca tern switch --from PANE [--to TOOL:ACCOUNT]`: `X`. Without `--to`, the accounts of the same tool it can move to,
//!   each saying its login and quota ([`switch_choices`]); with it, it moves there and carries on in the same tab
//!   ([`session::rehome`]).

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::Duration;

use aca_core::backend::rex::keys::LOWER;
use aca_core::backend::{self, Backend, Pane, tern, tmux};
use aca_core::config::Config;
use aca_core::paths::{self, Res};
use aca_core::status::{self, Row};
use aca_core::store::Store;
use aca_core::{adopt, session, t, tr};
use serde_json::{Value, json};

use super::bridge;
use crate::host::control::{ControlClient, EndpointKey, Role};
use crate::jump::{self, Attention};
use crate::pins::Pins;
use crate::reads::Reads;

/// How many sessions that aren't pinned get a letter: the ones gone to most recently
pub const RECENT: usize = 8;

/// One session on the jump page, as much as picking where to go takes
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: String,
    /// Its place among the pinned, None when it isn't
    pub pin: Option<usize>,
    /// It has a pane with its agent running
    pub running: bool,
    /// When you last went to it (0: never)
    pub seen: u64,
}

/// Which sessions the page shows with a letter, in the page's order: the pinned in their order, then the [`RECENT`] running
/// ones gone to last (the latest first)
pub fn shown(all: &[Entry]) -> Vec<&Entry> {
    let mut pinned: Vec<&Entry> = all.iter().filter(|e| e.pin.is_some()).collect();
    pinned.sort_by_key(|e| e.pin);
    let mut recent: Vec<&Entry> = all.iter().filter(|e| e.pin.is_none() && e.running).collect();
    recent.sort_by_key(|e| std::cmp::Reverse(e.seen));
    recent.truncate(RECENT);
    pinned.into_iter().chain(recent).collect()
}

/// The letters after this page is shown, from the ones `kept` so far. A session on the page keeps its letter; one that has
/// none takes the first one in aca's order ([`LOWER`]) that nobody holds; when every letter is held, the first one whose
/// holder isn't on the page, who loses it. So a session that left the page usually has the same letter when it comes
/// back. Sessions that are gone (`all` doesn't have them) are dropped. More sessions on the page than letters: the last
/// ones go without
pub fn letters(kept: &BTreeMap<String, char>, all: &[Entry]) -> BTreeMap<String, char> {
    let mut out: BTreeMap<String, char> =
        kept.iter().filter(|(id, _)| all.iter().any(|e| &e.id == *id)).map(|(i, c)| (i.clone(), *c)).collect();
    let page: Vec<&str> = shown(all).into_iter().map(|e| e.id.as_str()).collect();
    // Two on the page can't hold the same letter (a file written by hand): the later one asks again
    let mut held: Vec<char> = vec![];
    for id in &page {
        match out.get(*id) {
            Some(c) if !held.contains(c) => held.push(*c),
            Some(_) => drop(out.remove(*id)),
            None => {}
        }
    }
    for id in &page {
        if out.contains_key(*id) {
            continue;
        }
        let unheld = LOWER.chars().find(|c| !out.values().any(|v| v == c));
        let Some(c) = unheld.or_else(|| LOWER.chars().find(|c| !held.contains(c))) else { break };
        out.retain(|_, v| *v != c);
        out.insert(id.to_string(), c);
        held.push(c);
    }
    out
}

fn letters_file() -> Option<PathBuf> {
    aca_records::paths::state_file("tern-letters.json")
}

fn load_letters() -> BTreeMap<String, char> {
    let text = letters_file().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_letters(l: &BTreeMap<String, char>) {
    if let Some(p) = letters_file() {
        let _ = aca_records::paths::write_atomic(&p, &serde_json::to_string(l).unwrap_or_default());
    }
}

/// The page as the plugin gets it: `rows` in the page's order (pinned, recent, then the rest by attention), each with `id`,
/// `title`, `key` (its letter, empty for the rest), `part` (`pin` / `recent` / `rest`), `state` ([`Attention::name`]),
/// `pane` (its Tern block, empty when it isn't running), `at` (`tmux` for one that runs there, `away`; going to it brings
/// it over), `tool`, `account`, `group`; `here`, the session in the block asked from; and `away`, how many run in tmux.
/// Among the rest, the ones in tmux come before the stopped ones: they are what you were using.
/// For the sidebar, each row also has `pin` (pinned or not, wherever it is on the page), `since` (the last time anything
/// happened, Unix seconds; 0: never), `ask` (the question it asks when it waits for you), `err` (why its turn failed, for
/// one in error), `dir` and `order` (its place in its group)
pub fn page(
    rows: &[Row],
    panes: &[Pane],
    pins: &Pins,
    reads: &Reads,
    keys: &BTreeMap<String, char>,
    here: &str,
    away: &HashSet<String>,
) -> Value {
    let entries = entries(rows, panes, pins, reads, away);
    let on_page: Vec<&str> = shown(&entries).into_iter().map(|e| e.id.as_str()).collect();
    let mut rest: Vec<&Row> = rows.iter().filter(|r| !on_page.contains(&r.id.as_str())).collect();
    rest.sort_by_key(|r| (jump::attention(r, reads), !away.contains(&r.id), std::cmp::Reverse(r.active)));
    let row = |r: &Row, part: &str| {
        let pane = live_pane(panes, &r.id).map(|p| p.pane.clone()).unwrap_or_default();
        let backend = if away.contains(&r.id) {
            "tmux"
        } else if !pane.is_empty() {
            "tern"
        } else {
            "stopped"
        };
        json!({
            "id": r.id, "title": r.title, "part": part,
            "key": keys.get(&r.id).filter(|_| part != "rest").map(|c| c.to_string()).unwrap_or_default(),
            "state": state_of(r, panes, reads, away).name(), "pane": pane,
            "at": if away.contains(&r.id) { "tmux" } else { "" },
            "host": "local", "backend": backend,
            "tool": r.tool, "account": r.account, "group": r.group,
            "pin": pins.rank(&r.id).is_some(), "since": r.active, "ask": r.ask, "err": error_of(r), "dir": r.dir,
            "order": r.order,
        })
    };
    let find = |id: &str| rows.iter().find(|r| r.id == id);
    let mut out: Vec<Value> = vec![];
    for id in &on_page {
        let pinned = pins.rank(id).is_some();
        out.extend(find(id).map(|r| row(r, if pinned { "pin" } else { "recent" })));
    }
    out.extend(rest.into_iter().map(|r| row(r, "rest")));
    json!({ "rows": out, "here": here, "away": rows.iter().filter(|r| away.contains(&r.id)).count() })
}

/// Why a session's last turn failed, for one in error (empty otherwise): read only then, as it is a file per session
fn error_of(r: &Row) -> String {
    if r.state != status::State::Error {
        return String::new();
    }
    aca_core::runtime::load(&r.id).error.lines().next().unwrap_or_default().chars().take(200).collect()
}

/// Every group in its order, with its default directory and visibility policy, for the sidebar and overview.
fn groups_json(store: &Store) -> Value {
    let groups = store.groups().unwrap_or_default();
    let policy = store.visibility_policy().unwrap_or_default();
    Value::Array(
        groups
            .into_iter()
            .map(|g| {
                let direct = policy.direct_visibility(&g.path);
                let effective = policy.effective_visibility(&g.path);
                let inherited_private = policy.private_ancestor(&g.path).is_some();
                json!({
                    "path": g.path,
                    "order": g.order,
                    "dir": g.default_path,
                    "visibility": direct.as_str(),
                    "effective_visibility": effective.as_str(),
                    "inherited_private": inherited_private,
                })
            })
            .collect(),
    )
}

fn live_pane<'a>(panes: &'a [Pane], id: &str) -> Option<&'a Pane> {
    backend::agent_pane(panes, id).filter(|p| !p.dead)
}

/// The rows with what tmux says for the sessions running there (and those sessions' ids): from Tern they have no block
/// and read as stopped, though a turn may be on there or waiting for you
fn with_tmux(w: &World) -> (Vec<Row>, HashSet<String>) {
    let there = status::placed_in(&w.store, &backend::tmux_agents()).unwrap_or_default();
    let mut rows = w.rows.clone();
    for r in &mut rows {
        if let Some(t) = there.iter().find(|t| t.id == r.id) {
            *r = t.clone();
        }
    }
    (rows, there.into_iter().map(|t| t.id).collect())
}

/// A session running neither in a Tern block nor in tmux (`away`) is stopped whatever its last state says; one running
/// in either has its own (a turn on in tmux is running, not stopped)
fn state_of(r: &Row, panes: &[Pane], reads: &Reads, away: &HashSet<String>) -> Attention {
    if live_pane(panes, &r.id).is_none() && !away.contains(&r.id) { Attention::Stopped } else { jump::attention(r, reads) }
}

fn entries(rows: &[Row], panes: &[Pane], pins: &Pins, reads: &Reads, away: &HashSet<String>) -> Vec<Entry> {
    rows.iter()
        .map(|r| {
            let seen = crate::reads::visited_at(&r.id, &r.id, reads);
            Entry {
                id: r.id.clone(),
                pin: pins.rank(&r.id),
                running: live_pane(panes, &r.id).is_some() || (away.contains(&r.id) && seen.is_some()),
                seen: seen.unwrap_or(0),
            }
        })
        .collect()
}

/// Where a new session asked for from a Tern block starts
#[derive(Clone, Debug, PartialEq)]
pub struct Origin {
    pub dir: String,
    /// The group it joins while it stays in `dir`; None: the directory decides ([`joins`])
    pub group: Option<String>,
}

/// Where a new session asked for from Tern block `from` starts. In a block with an aca session: that session's directory
/// and group. In another block: the directory of the program in its foreground, and its group: one you have that the
/// directory names as `aca new -g .` finds it is left to the directory ([`joins`]); short of one, the group its Tern
/// session is named after (one group, one Tern session), else the one whose own directory it is in (the deepest such,
/// [`within`]), else none yet (the directory makes one). With neither, your home directory
pub fn origin(store: &Store, panes: &[Pane], from: &str) -> Origin {
    let home = || paths::home().display().to_string();
    let Some(p) = panes.iter().find(|p| p.pane == from && !from.is_empty()) else { return Origin { dir: home(), group: None } };
    if let Ok(s) = store.get(&p.id)
        && !p.id.is_empty()
    {
        return Origin { dir: s.dir, group: Some(s.group) };
    }
    let dir = tern::cwd_of(from).filter(|d| !d.is_empty()).or_else(|| Some(p.path.clone()).filter(|d| !d.is_empty()));
    let dir = dir.unwrap_or_else(home);
    if store.dir_group(&dir).is_ok_and(|(_, made)| !made) {
        return Origin { dir, group: None };
    }
    let groups = store.groups().unwrap_or_default();
    let named = tern::session_name(&tern::world(), &p.space).and_then(|n| groups.iter().find(|g| g.path == n.trim_matches('/')));
    let owner = || groups.iter().filter(|g| within(&dir, &g.default_path)).max_by_key(|g| paths::real(&g.default_path).len());
    let group = named.or_else(owner).map(|g| g.path.clone());
    Origin { dir, group }
}

/// Whether `dir` is in a group's default directory `own` (or is it); never for a group with none
pub fn within(dir: &str, own: &str) -> bool {
    if own.is_empty() {
        return false;
    }
    let (dir, own) = (paths::real(dir), paths::real(own));
    dir == own || dir.starts_with(&format!("{}/", own.trim_end_matches('/')))
}

/// The group a new session in `dir` joins, as aca's own new-session form decides it: while it stays in the origin's
/// directory, the origin's group; otherwise the one the directory decides (`by_dir`, as `aca new -g .` does: made if
/// missing, with this as its default directory), except your home directory, which decides none. Returns the group's name
/// ("" = none) and what to pass as `-g` (None: nothing)
pub fn joins(origin: &Origin, dir: &str, by_dir: impl Fn(&str) -> Option<String>) -> (String, Option<String>) {
    let same = |a: &str, b: &str| paths::real(a) == paths::real(b);
    if let Some(g) = &origin.group
        && same(&origin.dir, dir)
    {
        return (g.clone(), Some(g.clone()).filter(|g| !g.is_empty()));
    }
    if dir.is_empty() || same(dir, &paths::home().display().to_string()) {
        return (String::new(), None);
    }
    match by_dir(dir) {
        Some(g) if !g.is_empty() => (g, Some(session::BY_DIR.to_string())),
        _ => (String::new(), None),
    }
}

/// What a new session can be: the rows of the `n` menu as `aca names --json` writes them (`menu`: your order from
/// `[ui] menu`, without what `[ui] hide` hides, an account's row saying its login and quota), except the terminals, which
/// Tern opens itself. `tool` is the row's family when it has one, for the icon
pub fn choices(menu: &[Value]) -> Vec<Value> {
    menu.iter()
        .filter(|r| r["tool"] != "shell")
        .map(|r| {
            let family = r["agent"].as_str().filter(|a| !a.is_empty()).or(r["tool"].as_str()).unwrap_or_default();
            json!({ "label": r["name"], "detail": r["text"], "arg": r["id"], "tool": family })
        })
        .collect()
}

/// The accounts a session can move to with `X`, from the `n` menu's rows as `aca names --json` writes them: the other
/// accounts of its family (`agent`), the one it is on (`current`, "tool:account") left out, and those of a closed sandbox
/// (`within`: its conversations don't move in or out). Each says whether it can be picked (`ok`) and if not, why: the
/// row's problem, or not logged in
pub fn switch_choices(menu: &[Value], agent: &str, current: &str) -> Vec<Value> {
    menu.iter()
        .filter(|r| r["agent"] == agent && r["id"] != current && r["within"].as_str().unwrap_or_default().is_empty())
        .map(|r| {
            let why = match (r["problem"].as_str(), r["login"].as_str()) {
                (Some(p), _) => p.to_string(),
                (None, Some("out")) => tr!("{} 未登录", "{} isn't logged in", r["name"].as_str().unwrap_or_default()),
                (None, Some("unusable")) => r["login_text"].as_str().unwrap_or_default().to_string(),
                _ => String::new(),
            };
            json!({ "label": r["name"], "detail": r["text"], "arg": r["id"], "tool": agent, "ok": why.is_empty(), "why": why })
        })
        .collect()
}

struct World {
    store: Store,
    cfg: Config,
    rows: Vec<Row>,
    panes: Vec<Pane>,
}

fn load() -> Res<World> {
    let cfg = aca_core::config::load();
    let store = Store::open_scoped()?;
    let (rows, panes) = status::collect_placed(&store, &cfg, false)?;
    Ok(World { store, cfg, rows, panes })
}

fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).filter(|v| !v.is_empty()).cloned()
}

/// The aca session in Tern block `pane` (empty: none): the one whose agent runs there, else the one in tmux that a tmux
/// client run by that block shows ([`seen_through`]). A session in tmux gone to from Tern is looked at that way, and the
/// block is then that session's for every verb asked `--from` it
fn session_at(panes: &[Pane], pane: &str) -> String {
    if pane.is_empty() {
        return String::new();
    }
    let id = panes.iter().find(|p| p.pane == pane).map(|p| p.id.clone()).unwrap_or_default();
    if !id.is_empty() {
        return id;
    }
    let clients = viewings();
    if clients.is_empty() {
        return String::new();
    }
    // Each client with the session it is on, from list-clients: `display-message -c` outside tmux formats with the most
    // recent client's session, whichever client it is told
    let on = tmux::Tmux.clients();
    let showing = |tty: &str| on.iter().find(|c| c.name == tty).map(|c| c.session.clone());
    seen_through(&clients, pane, tern::server().as_deref(), showing, &backend::tmux_agents())
}

/// The session in tmux that the tmux client of Tern block `block` shows (empty: none). `clients`: the tmux clients Tern
/// blocks run ([`viewings`]), only one of the daemon in use (`ours`) counting, as each daemon numbers its blocks itself;
/// `showing`: the tmux session a client (by its terminal) is on; `agents`: the live agent panes in tmux
fn seen_through(
    clients: &[Viewing],
    block: &str,
    ours: Option<&str>,
    showing: impl Fn(&str) -> Option<String>,
    agents: &[Pane],
) -> String {
    let Some(v) = clients.iter().find(|c| c.block == block && c.server.as_deref() == ours) else { return String::new() };
    let Some(sid) = showing(&v.tty) else { return String::new() };
    agents.iter().find(|p| p.sid == sid && !p.id.is_empty()).map(|p| p.id.clone()).unwrap_or_default()
}

/// Where a new session asked for from block `from` starts: [`origin`], and for a block that looks at a session in tmux
/// ([`seen_through`]) that session's directory and group, as for one running in the block
fn origin_at(w: &World, from: &str) -> Origin {
    let id = session_at(&w.panes, from);
    match w.store.get(&id) {
        Ok(s) if !id.is_empty() => Origin { dir: s.dir, group: Some(s.group) },
        _ => origin(&w.store, &w.panes, from),
    }
}

/// Confirms a passive focus visit on `block` only after verifying it is live and in front in this window and owns
/// either a native Tern session or a live tmux client showing a live agent pane. Returns the verified session id
/// (empty on any verification or visibility failure) so stale visits still render the jump page without mutating state.
fn visit_block(store: &Store, block: &str) -> String {
    let visible = |id: &str| !id.is_empty() && (store.is_owner() || store.get(id).is_ok());
    let marks = tern::marks();
    let claimed: Vec<&str> = marks.iter().filter(|(_, m)| m.pane == block).map(|(id, _)| id.as_str()).collect();
    if let &[id] = claimed.as_slice() {
        if !visible(id) {
            return String::new();
        }
        let Ok((observed, run)) = session::verify_tern(id, true) else {
            return String::new();
        };
        let client = tern::viewport_key(observed.server.as_deref(), tern::window().as_deref());
        let mut view = backend::route::Viewport::new(&client);
        let ok = observed
            .location(id)
            .and_then(|loc| {
                let receipt = aca_core::marks::request_from(&mut view, loc, &run)?;
                confirm_tern_visit(id, &mut view, &receipt, loc, &run, &run)
            })
            .is_ok();
        return if ok { id.to_string() } else { String::new() };
    }
    if !claimed.is_empty() {
        return String::new();
    }
    let Ok((id, observed, run)) = session::verify_tern_tmux_block(block) else {
        return String::new();
    };
    if !visible(&id) {
        return String::new();
    }
    let client = tern::viewport_key(tern::server().as_deref(), tern::window().as_deref());
    let mut view = backend::route::Viewport::new(&client);
    let ok = observed
        .location(&id)
        .and_then(|loc| {
            let receipt = aca_core::marks::request_from(&mut view, loc, &run)?;
            confirm_tern_visit(&id, &mut view, &receipt, loc, &run, &run)
        })
        .is_ok();
    if ok { id } else { String::new() }
}

#[derive(Default)]
pub(super) struct Visited {
    pub seen: String,
    pub id: Option<String>,
    pub title: Option<String>,
}

pub(super) fn visit_pane(block: &str) -> Res<Visited> {
    if block.is_empty() || !block.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Visited::default());
    }
    let store = Store::open_scoped()?;
    let seen = visit_block(&store, block);
    if seen.is_empty() {
        return Ok(Visited::default());
    }
    // Report native Tern session identity so the plugin can remember `in_block` for ⌥⌘T reopen without `aca tern jump`.
    let native = tern::marks().iter().any(|(id, m)| id == &seen && m.pane == block);
    let (id, title) = if native && let Ok(s) = store.get(&seen) {
        (Some(s.id), Some(s.title))
    } else {
        (None, None)
    };
    Ok(Visited { seen, id, title })
}

fn visit_cmd(args: &[String]) -> Res<Value> {
    let block = args.first().map(String::as_str).unwrap_or("");
    let v = visit_pane(block)?;
    Ok(match (v.id, v.title) {
        (Some(id), Some(title)) => json!({ "seen": v.seen, "pane": block, "id": id, "title": title }),
        _ => json!({ "seen": v.seen }),
    })
}

fn jump_json(args: &[String]) -> Res<Value> {
    let store = Store::open_scoped()?;
    let visit = opt(args, "--visit").unwrap_or_default();
    let seen = if visit.is_empty() { String::new() } else { visit_block(&store, &visit) };
    let cfg = aca_core::config::load();
    let (rows, panes) = status::collect_placed(&store, &cfg, false)?;
    let w = World { store, cfg, rows, panes };
    let reads = Reads::open(Reads::default_path());
    // `here`: the session in the block the page is opened over (`--from`) or the sidebar beside (`--here`), else the one
    // just gone to
    let from = opt(args, "--from");
    let raw_here = match from.clone().or_else(|| opt(args, "--here")) {
        Some(block) => session_at(&w.panes, &block),
        None => seen,
    };
    let here = if raw_here.is_empty() || w.store.is_owner() || w.store.get(&raw_here).is_ok() { raw_here } else { String::new() };
    let pins = Pins::open(Pins::default_path());
    let before = load_letters();
    let (rows, away) = with_tmux(&w);
    let keys = letters(&before, &entries(&rows, &w.panes, &pins, &reads, &away));
    if w.store.is_owner() && keys != before {
        save_letters(&keys);
    }
    let mut out = page(&rows, &w.panes, &pins, &reads, &keys, &here, &away);
    out["groups"] = groups_json(&w.store);
    out["is_owner"] = json!(w.store.is_owner());
    if let Some(from) = from.filter(|_| here.is_empty()) {
        out["adopt"] = adopt::offer(&w.store, &w.cfg, &from).map_or(Value::Null, |p| offered(&p));
    }
    Ok(out)
}

fn next(args: &[String]) -> Res<Value> {
    let w = load()?;
    let from = opt(args, "--from").unwrap_or_default();
    let (rows, _) = with_tmux(&w);
    match jump::next(&rows, &jump::reads(), &session_at(&w.panes, &from)) {
        Some(r) => go(&r.id, &from),
        None => Ok(Value::Null),
    }
}

/// The choice is only a selection until the user confirms. Bind it to this exact prompt, including its generation.
fn prompt(a: &aca_core::answer::Asking, offer: aca_core::answer::Offer, ts: u64) -> Value {
    use aca_core::answer::Offer;
    use std::hash::{DefaultHasher, Hash, Hasher};
    let opts = match offer {
        Offer::Number(n) => a.opts.iter().take(n).cloned().collect::<Vec<_>>(),
        Offer::YesNo => vec![t!("允许一次", "Allow once").to_string(), t!("拒绝", "Deny").to_string()],
        Offer::Nothing => vec![],
    };
    let mut h = DefaultHasher::new();
    (ts, format!("{a:?}")).hash(&mut h);
    json!({"question":a.ask, "options":opts, "token":format!("{:016x}", h.finish())})
}

/// The plugin asks only for the selected row, on the backend that owns its pane.
fn inspect(verb: &str, args: &[String]) -> Res<Value> {
    use aca_core::{agent, answer, runtime};
    use aca_records::workdir;
    let store = Store::open_scoped()?;
    let cfg = aca_core::config::load();
    let id = args.first().ok_or(t!("需要会话 id", "needs a session id"))?;
    let s = store.get(id)?;
    let pane = if verb == "diff" { None } else { backend::find(&s.id).filter(|p| !p.dead) };
    if verb == "reply" && pane.is_none() {
        return Err(t!("会话已停止或已移走", "session stopped or moved").into());
    }
    if verb == "reply" && args.len() == 1 {
        use std::io::Read;
        if agent::of(&cfg, &s)?.0.delivery() == agent::Delivery::Keep {
            return Err(t!("不能向终端发送回复", "cannot send a reply into a shell").into());
        }
        let mut text = String::new();
        std::io::stdin().take(65537).read_to_string(&mut text).map_err(|e| e.to_string())?;
        if text.trim().is_empty() || text.len() > 65536 || text.contains('\0') {
            return Err(t!("回复为空或过长", "empty or oversized reply").into());
        }
        session::say(&store, &cfg, &s.id, &text).map_err(|err| match err {
            session::Unsent::Asking => crate::ops::asking_msg(),
            session::Unsent::Stopped => t!("会话已停止", "session stopped").into(),
            session::Unsent::Failed(e) => e,
        })?;
        return Ok(json!({"msg":t!("已发送", "Sent")}));
    }
    let dir = workdir::work_dir(&cfg, &s);
    if verb == "diff" {
        let diff = crate::diff::load(&workdir::Where { dir, ..Default::default() }, crate::diff::Mode::Uncommitted);
        // Bound the plugin's working set even on generated files.
        let mut lines = Vec::new();
        let mut bytes = 0;
        for line in &diff.lines {
            let text = crate::ansi::plain(line);
            bytes += text.len();
            if bytes > 512 * 1024 {
                lines.push(t!("… 改动过长，只显示开头", "… large diff, showing the beginning only").to_string());
                break;
            }
            lines.push(text);
        }
        return Ok(json!({"lines":lines}));
    }
    let row = status::one(&cfg, &s, true);
    let run = runtime::load(&s.id);
    let mut out = json!({
        "dir":aca_records::words::tilde(&dir), "branch":aca_records::statusline::branch_at(std::path::Path::new(&dir)),
        "conv":row.conv, "last":run.last, "err":error_of(&row), "state":jump::attention(&row, &jump::reads()).name()
    });
    if row.state == status::State::Ask {
        let mut a = answer::asking(&run, &backend::capture(&row.pane));
        let tool = agent::of(&cfg, &s).ok().map(|(a, _)| a);
        let offer = match pane.filter(|p| p.agent && p.pane == row.pane) {
            Some(pane) => {
                a = a.at(&s, &pane);
                answer::offer(tool.as_deref(), &a)
            }
            None => answer::Offer::Nothing,
        };
        let p = prompt(&a, offer.clone(), a.stamp);
        if verb == "reply" {
            if args.len() != 3 || p["token"] != args[1] {
                return Err(crate::ops::changed_msg());
            }
            let reply = match (offer, args[2].parse::<usize>()) {
                (answer::Offer::Number(max), Ok(n)) if (1..=max).contains(&n) => n.to_string(),
                (answer::Offer::YesNo, Ok(1)) => "yes".into(),
                (answer::Offer::YesNo, Ok(2)) => "no".into(),
                _ => return Err(crate::ops::changed_msg()),
            };
            let msg = answer::answer_checked(&store, &cfg, &s.id, &reply, Some(&a))?;
            return Ok(json!({"msg":msg}));
        }
        out["prompt"] = p;
    } else if verb == "reply" {
        return Err(crate::ops::changed_msg());
    }
    Ok(out)
}

/// What adopting would make of an agent the jump page is over: `pane`, `title`, `tool`, `who` (tool:account)
fn offered(p: &adopt::Plan) -> Value {
    json!({ "pane": p.pane, "title": p.title(), "tool": p.s.tool, "who": p.who() })
}

/// `aca tern adopt --from PANE`: the agent in that block becomes an aca session. `id`, `title`, `who`, and `notes` (what to
/// know: no hooks until a restart, a conversation not recognized…)
fn adopt_here(args: &[String]) -> Res<Value> {
    let from = opt(args, "--from").unwrap_or_default();
    let store = Store::open_scoped()?;
    let cfg = aca_core::config::load();
    let Some(p) = adopt::offer(&store, &cfg, &from) else {
        return Err(tr!(
            "这个格子里没有能纳入的 agent(已是 aca 的,或认不出在跑的 claude / codex / pi / omp / opencode / agy)",
            "nothing in this block to adopt (aca's already, or no claude / codex / pi / omp / opencode / agy recognized running)"
        ));
    };
    let (s, _) = adopt::apply(&store, &p)?;
    Ok(json!({ "id": s.id, "title": p.title(), "who": p.who(), "notes": p.notes }))
}

/// Goes to session `id`: its block here; one that runs in tmux shown as it runs there, through a tmux client in a block of
/// this window ([`show_tmux`], `from` the block you are in); one that runs nowhere started here first
fn go(id: &str, from: &str) -> Res<Value> {
    let w = load()?;
    let s = w.store.get(id)?;
    if live_pane(&w.panes, &s.id).is_none() {
        if backend::tmux_agents().into_iter().any(|p| p.id == s.id) {
            return show_tmux(&s.id, from);
        }
        session::take(&w.store, &w.cfg, &s.id)?;
    }
    show_here(&s.id)
}

/// Commits a verified local Tern visit without clearing newer events or overriding a newer manual mark or restart.
fn confirm_tern_visit(
    id: &str,
    view: &mut backend::route::Viewport,
    receipt: &aca_core::marks::Receipt,
    observed: backend::route::Location<'_>,
    before: &aca_core::runtime::Run,
    after_probe: &aca_core::runtime::Run,
) -> Res<()> {
    if after_probe.is_migrated() {
        aca_core::marks::confirm(view, receipt, observed)?;
        return Ok(());
    }
    // Legacy unmigrated runtime state (`state_version == 0`): update `run.seen` and `ui/read` only if still
    // unmigrated and neither restarted, manually marked, nor updated with a newer event during focus.
    let now = paths::now();
    let unchanged = |r: &aca_core::runtime::Run| {
        r.run_gen == before.run_gen && r.mark_rev == before.mark_rev && r.event_seq == before.event_seq && r.done == before.done
    };
    let (_, updated) = aca_core::runtime::try_update(id, |r| {
        if !r.is_migrated() && unchanged(r) {
            r.seen = r.seen.max(now);
        }
    })?;
    if updated.is_migrated() {
        aca_core::marks::confirm(view, receipt, observed)?;
        return Ok(());
    }
    if unchanged(&updated) && view.confirm(&receipt.ticket, observed) {
        let mut reads = Reads::open(Reads::default_path());
        reads.mark_read(id, now, &|_| true).map_err(|e| tr!("无法保存已读记录:{e}", "failed to save read marks: {e}"))?;
    }
    Ok(())
}

/// Has Tern show the block session `id` runs in here, acknowledging the visit only after verified arrival.
fn show_here(id: &str) -> Res<Value> {
    if backend::get().kind() != tern::KIND {
        return Err(t!("当前后端不是 Tern", "the current backend is not Tern").into());
    }
    show_here_in_tern(id)
}

/// Verified focus + visit confirmation for a native Tern session, usable even when the caller's default backend is tmux.
pub(crate) fn show_here_in_tern(id: &str) -> Res<Value> {
    let (expected, before_run) = session::verify_tern(id, false)?;
    let client = tern::viewport_key(expected.server.as_deref(), tern::window().as_deref());
    let mut view = backend::route::Viewport::new(&client);
    let receipt = aca_core::marks::request_from(&mut view, expected.location(id)?, &before_run)?;
    tern::try_focus(&expected.pane).map_err(|e| tr!("无法切到 Tern 格子 {}: {}", "couldn't focus Tern block {}: {}", expected.pane, e))?;
    let (observed, after_run) = session::verify_tern(id, true)?;
    if observed != expected {
        return Err(tr!("切换过程中 {id} 的 Tern 归属发生变化", "Tern ownership for {id} changed during focus"));
    }
    confirm_tern_visit(id, &mut view, &receipt, observed.location(id)?, &before_run, &after_run)?;
    Ok(json!({ "id": id, "pane": observed.pane }))
}

/// A tmux client run by a Tern block: its terminal, the block, and the Tern daemon the block is of (None: Tern's own)
#[derive(Clone, Debug, PartialEq)]
pub struct Viewing {
    pub tty: String,
    pub block: String,
    pub server: Option<String>,
}

/// The client that is to show a session in tmux: the one in `from` (the block you are in) first, else another of this
/// window's `blocks`; only one of the daemon in use (`ours`), as each daemon numbers its blocks itself. None: a tab of its
/// own is opened
pub fn viewer<'a>(all: &'a [Viewing], blocks: &[String], from: &str, ours: Option<&str>) -> Option<&'a Viewing> {
    let mine: Vec<&Viewing> = all.iter().filter(|c| c.server.as_deref() == ours && blocks.contains(&c.block)).collect();
    mine.iter().find(|c| !from.is_empty() && c.block == from).or(mine.first()).copied()
}

/// The tmux clients that Tern blocks run, each told by the block number in its environment (`TERN_PANE`: every Tern
/// terminal has it and its shell passes it on)
fn viewings() -> Vec<Viewing> {
    let of = |(pid, tty): (u32, String)| {
        let im = aca_core::proc::image(pid)?;
        let server = im.var("TERN_DAEMON_SOCKET").filter(|v| !v.is_empty()).map(String::from);
        Some(Viewing { tty, block: im.var("TERN_PANE")?.to_string(), server })
    };
    tmux::client_pids().into_iter().filter_map(of).collect()
}

/// How long a newly opened Tern tab attaching to tmux has to finish registering its live tmux client.
const TMUX_ATTACH_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// Live non-exited blocks in this Tern window's tabs.
fn live_blocks(world: &tern::World) -> Vec<String> {
    world.sessions.iter().flat_map(|s| &s.tabs).flat_map(|t| &t.blocks).filter(|b| b.exited.is_none()).map(|b| b.id.to_string()).collect()
}

/// Live interactive tmux clients verified to run inside live blocks of this Tern window on this daemon.
fn window_viewings(blocks: &[String], ours: Option<&str>) -> Res<Vec<Viewing>> {
    let mut out = Vec::new();
    for c in tmux::try_live_clients()? {
        let Some(im) = aca_core::proc::image(c.pid) else { continue };
        let Some(block) = im.var("TERN_PANE").filter(|b| !b.is_empty()) else { continue };
        let im_server = im.var("TERN_DAEMON_SOCKET").filter(|v| !v.is_empty());
        let server_ok = match (im_server, ours) {
            (Some(a), Some(b)) => a == b || paths::real(a) == paths::real(b),
            (None, _) => true,
            (Some(_), None) => false,
        };
        if server_ok && blocks.iter().any(|b| b == block) && session::tern_block_has_pid(block, c.pid) {
            out.push(Viewing { tty: c.name, block: block.to_string(), server: ours.map(String::from) });
        }
    }
    Ok(out)
}

/// Shows session `id` running in tmux through a Tern block of this window without restarting it, confirming the visit
/// only after the Tern block is verified in front and its live tmux client displays the target session and pane.
fn show_tmux(id: &str, from: &str) -> Res<Value> {
    if backend::get().kind() != tern::KIND {
        return Err(t!("当前后端不是 Tern", "the current backend is not Tern").into());
    }
    show_tmux_in_tern(id, from)
}

/// Verified tmux-viewer reuse/attach inside Tern, usable even when the caller's default backend is tmux.
pub(crate) fn show_tmux_in_tern(id: &str, from: &str) -> Res<Value> {
    let server_tern = tern::server();
    let window_tern = tern::window();
    let world = tern::try_world()?;
    let (expected, before_run) = session::verify_tmux(id)?;
    let client = tern::viewport_key(server_tern.as_deref(), window_tern.as_deref());
    let mut view = backend::route::Viewport::new(&client);
    let receipt = aca_core::marks::request_from(&mut view, expected.location(id)?, &before_run)?;
    let blocks = live_blocks(&world);
    let all = window_viewings(&blocks, server_tern.as_deref())?;
    let (block, client_name, wait_attach) = if let Some(v) = viewer(&all, &blocks, from, server_tern.as_deref()) {
        let to = backend::Target { session: &expected.sid, pane: Some(&expected.pane) };
        tmux::Tmux.go(&to, &backend::Viewer { client: Some(&v.tty), ..Default::default() })?;
        tern::try_focus(&v.block).map_err(|e| tr!("无法切到 Tern 格子 {}: {}", "couldn't focus Tern block {}: {}", v.block, e))?;
        (v.block.clone(), Some(v.tty.clone()), false)
    } else {
        let block = tern::open_tab(&world, Some(from).filter(|f| !f.is_empty()), &tern::shell_line(&tmux::attach_words(&expected.pane)))?;
        tern::try_focus(&block).map_err(|e| tr!("无法切到 Tern 格子 {}: {}", "couldn't focus Tern block {}: {}", block, e))?;
        (block, None, true)
    };
    let started = std::time::Instant::now();
    let (observed, after_run) = loop {
        match session::verify_tern_tmux_arrival(id, &block, client_name.as_deref(), &expected)? {
            Some(arrived) => break arrived,
            None if wait_attach && started.elapsed() < TMUX_ATTACH_WITHIN && !backend::out_of_time() => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            None => {
                return Err(tr!(
                    "Tern 格子 {block} 未能确认附着到 tmux 会话 {id}",
                    "Tern block {block} did not attach to tmux session {id}"
                ));
            }
        }
    };
    confirm_tern_visit(id, &mut view, &receipt, observed.location(id)?, &before_run, &after_run)?;
    Ok(json!({ "id": id, "pane": block, "at": "tmux" }))
}

/// Shows an unregistered tmux session/pane inside a Tern viewer tab (reusing an existing tmux viewer block in this window
/// when present, otherwise opening a new Tern tab attaching to that tmux pane).
pub(crate) fn show_unregistered_tmux_in_tern(sid: &str, pane: Option<&str>, from: &str) -> Res<String> {
    let server_tern = tern::server();
    let world = tern::try_world()?;
    let blocks = live_blocks(&world);
    let all = window_viewings(&blocks, server_tern.as_deref())?;
    let pane = pane.filter(|p| !p.is_empty());
    if let Some(v) = viewer(&all, &blocks, from, server_tern.as_deref()) {
        let to = backend::Target { session: sid, pane };
        tmux::Tmux.go(&to, &backend::Viewer { client: Some(&v.tty), ..Default::default() })?;
        tern::try_focus(&v.block).map_err(|e| tr!("无法切到 Tern 格子 {}: {}", "couldn't focus Tern block {}: {}", v.block, e))?;
        return Ok(v.block.clone());
    }
    let attach_target = pane.map(str::to_string).unwrap_or_else(|| tmux::Tmux.session_pane(sid));
    let block = tern::open_tab(&world, Some(from).filter(|f| !f.is_empty()), &tern::shell_line(&tmux::attach_words(&attach_target)))?;
    tern::try_focus(&block).map_err(|e| tr!("无法切到 Tern 格子 {}: {}", "couldn't focus Tern block {}: {}", block, e))?;
    Ok(block)
}

/// Returns `(tmux_session_id, tmux_pane_id)` if Tern block `block` currently hosts a live tmux client.
pub(crate) fn tmux_session_in_tern_block(block: &str) -> Option<(String, String)> {
    if block.is_empty() {
        return None;
    }
    let ours = tern::server();
    for c in tmux::try_live_clients().ok()? {
        let Some(im) = aca_core::proc::image(c.pid) else { continue };
        let Some(b) = im.var("TERN_PANE").filter(|v| !v.is_empty()) else { continue };
        if b != block {
            continue;
        }
        let im_server = im.var("TERN_DAEMON_SOCKET").filter(|v| !v.is_empty());
        let server_ok = match (im_server, ours.as_deref()) {
            (Some(a), Some(s)) => a == s || paths::real(a) == paths::real(s),
            (None, _) => true,
            (Some(_), None) => false,
        };
        if server_ok && !c.session.is_empty() {
            return Some((c.session, c.pane));
        }
    }
    None
}

// The new TUI must be able to register while its launcher still holds this lock.
fn launch_lock(key: &EndpointKey) -> std::io::Result<File> {
    let dir = key.state_root.join("tern-tui");
    std::fs::create_dir_all(&dir)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(format!("launch-{}.lock", key.hash())))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    file.lock()?;
    Ok(file)
}

// Tern can return the new block before the child publishes its marker.
fn launching(file: &File, world: &tern::World) -> Option<String> {
    let meta = file.metadata().ok()?;
    if !(1..=20).contains(&meta.len()) || meta.modified().ok()?.elapsed().ok()? >= Duration::from_secs(15) {
        return None;
    }
    let pane = std::io::read_to_string(file).ok()?;
    live_blocks(world).contains(&pane).then_some(pane)
}

/// Focuses this Tern window's live resident `aca-tui` tab if present, or opens a new tab named `ACA` in Tern's `home`
/// session (creating `home` if missing) and focuses it.
fn tui_home(args: &[String]) -> Res<Value> {
    let key = super::endpoint().map_err(|e| tr!("无法定位 ACA 界面:{e}", "couldn't locate ACA TUI: {e}"))?;
    let lock = launch_lock(&key).map_err(|e| tr!("无法锁定 ACA 标签页启动:{e}", "couldn't lock ACA tab launch: {e}"))?;
    let from = opt(args, "--from");
    let focus = |pane: &str| {
        tern::try_focus(pane).map_err(|e| tr!("无法切到 ACA 格子 {pane}: {e}", "couldn't focus ACA block {pane}: {e}"))?;
        Ok(json!({ "pane": pane, "created": false }))
    };
    if let Ok(mut client) = ControlClient::connect(&key, Role::Ctl) {
        let result = focus(&client.pane)?;
        if let Some(from) = from
            && client.send(&bridge::return_focus(1, &from, &paths::short_id())).is_err()
        {
            tern::write_tui_origin(&from);
        }
        return Ok(result);
    }
    if let Some(from) = from {
        tern::write_tui_origin(&from);
    }
    let world = tern::try_world()?;
    if let Some(pane) = tern::live_tui_home(&world).map(|home| home.pane).or_else(|| launching(&lock, &world)) {
        return focus(&pane);
    }
    let mut words: Vec<String> = vec!["env".into()];
    for var in ["ACA_HOME", "ACA_TMUX_SOCKET", "TERN_DAEMON_SOCKET", "ACA_LANG"] {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
        {
            words.push(format!("{var}={v}"));
        }
    }
    words.push(aca_core::agent::self_exe());
    let cmd = tern::shell_line(&words);
    let block = tern::open_home_tab("ACA", &cmd)?;
    lock.set_len(0)
        .and_then(|()| lock.write_all_at(block.as_bytes(), 0))
        .map_err(|e| tr!("已打开 ACA 格子 {block},但无法记录启动信息:{e}", "opened ACA block {block} but couldn't record its launch: {e}"))?;
    Ok(json!({ "pane": block, "created": true }))
}

/// `aca tern hop <id>`: the key for where a session runs. One in tmux comes here ([`session::take`]) and is shown. One
/// running here goes to tmux and one stopped starts there: `aca start --take`, run under tmux, which lets go of it here
/// first (only when nothing is lost by stopping it, and its tab closes) and resumes it there
fn hop(id: &str) -> Res<Value> {
    let w = load()?;
    let s = w.store.get(id)?;
    if backend::in_tmux().contains(&s.id) {
        session::take(&w.store, &w.cfg, &s.id)?;
        let mut v = show_here(&s.id)?;
        v["to"] = json!(tern::KIND);
        v["msg"] = json!(tr!("已搬到 Tern", "moved to Tern"));
        return Ok(v);
    }
    let here = live_pane(&w.panes, &s.id).is_some();
    let out = std::process::Command::new(aca_core::agent::self_exe())
        .args(["start", "--take", s.id.as_str()])
        .env("ACA_BACKEND", tmux::Tmux.kind())
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let msg = if here { tr!("已搬到 tmux", "moved to tmux") } else { tr!("已在 tmux 里启动", "started in tmux") };
    Ok(json!({ "id": s.id, "title": s.title, "to": tmux::Tmux.kind(), "msg": msg }))
}

/// Between two sessions brought over: several agents loading at once stall the machine
const BETWEEN: std::time::Duration = std::time::Duration::from_secs(1);

/// The sessions `aca tern take` was asked for: the ids given, or with `--all` every registered one (`listed`, in the
/// list's order) that runs in tmux
fn asked(args: &[String], listed: &[&str], away: &HashSet<String>) -> Vec<String> {
    if args.iter().any(|a| a == "--all") {
        return listed.iter().filter(|id| away.contains(**id)).map(|id| id.to_string()).collect();
    }
    let mut ids = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--from" => drop(it.next()),
            a if a.starts_with('-') => {}
            a => ids.push(a.to_string()),
        }
    }
    ids
}

/// Brings them over one after the other; one that can't come says why and the rest go on. `moved` and `left`, each with
/// `id` and `title`, `left` also with `why`
fn take(args: &[String]) -> Res<Value> {
    let w = load()?;
    let listed: Vec<&str> = w.rows.iter().map(|r| r.id.as_str()).collect();
    let ids = asked(args, &listed, &backend::in_tmux());
    if ids.is_empty() && !args.iter().any(|a| a == "--all") {
        return Err(tr!("需要会话 id,或 --all", "needs session ids, or --all"));
    }
    let (mut moved, mut left) = (vec![], vec![]);
    for id in &ids {
        let title = w.rows.iter().find(|r| &r.id == id || r.id.starts_with(id.as_str())).map(|r| r.title.clone()).unwrap_or_default();
        if !moved.is_empty() {
            std::thread::sleep(BETWEEN);
        }
        match session::take(&w.store, &w.cfg, id) {
            Ok(_) => moved.push(json!({ "id": id, "title": title })),
            Err(why) => left.push(json!({ "id": id, "title": title, "why": why })),
        }
    }
    // Each new tab took the view along: back to where it was asked from
    if let Some(from) = opt(args, "--from")
        && !moved.is_empty()
    {
        backend::get().focus(&from);
    }
    Ok(json!({ "moved": moved, "left": left }))
}

/// What [`take`] did, for someone who typed it: a line for each
fn said(v: &Value) -> String {
    let line = |mark: &str, r: &Value| {
        let why = r["why"].as_str().map(|w| format!("  {w}")).unwrap_or_default();
        format!("{mark} {}  {}{why}\n", r["id"].as_str().unwrap_or_default(), r["title"].as_str().unwrap_or_default())
    };
    let rows = |k: &str, mark: &str| v[k].as_array().map(|a| a.iter().map(|r| line(mark, r)).collect::<String>()).unwrap_or_default();
    let out = rows("moved", "▶") + &rows("left", "✕");
    if out.is_empty() { format!("{}\n", tr!("tmux 里没有在跑的会话", "no session runs in tmux")) } else { out }
}

fn menu(args: &[String]) -> Res<Value> {
    let w = load()?;
    let o = origin_at(&w, &opt(args, "--from").unwrap_or_default());
    let (group, _) = joins(&o, &o.dir, |d| w.store.dir_group(d).ok().map(|(g, _)| g));
    let rows: Vec<Value> = serde_json::from_str(&crate::names_json()).unwrap_or_default();
    Ok(json!({ "dir": o.dir, "group": group, "items": choices(&rows) }))
}

/// Creates the session by running `aca new` itself (one place knows how a session is registered), then goes to it.
/// `--group G` (the sidebar's n on a group): in that group, in the directory the TUI's n on a group takes unless `--dir`
/// gives one (see `group_home`)
fn new(args: &[String]) -> Res<Value> {
    let what = args.first().filter(|a| !a.starts_with('-')).ok_or_else(|| tr!("需要 TOOL[:ACCOUNT]", "needs TOOL[:ACCOUNT]"))?;
    let w = load()?;
    let from = opt(args, "--from").unwrap_or_default();
    let o = origin_at(&w, &from);
    let asked = opt(args, "--group");
    let home = asked.as_ref().and_then(|g| group_home(&w, g));
    let dir = opt(args, "--dir").map(|d| paths::expand(&d)).or(home).unwrap_or_else(|| o.dir.clone());
    let group = match asked {
        Some(g) => Some(g),
        None => joins(&o, &dir, |d| w.store.dir_group(d).ok().map(|(g, _)| g)).1,
    };
    let mut c = std::process::Command::new(aca_core::agent::self_exe());
    c.args(["new", what.as_str(), dir.as_str(), "--parent", "-"]);
    if let Some(g) = &group {
        c.args(["-g", g.as_str()]);
    }
    // In no group the tab opens in the Tern session of the block it was asked from: the backend reads that from `$TERN_PANE`,
    // which the plugin's processes don't have
    if !from.is_empty() {
        c.env("TERN_PANE", &from);
    }
    let o = c.stdin(std::process::Stdio::null()).output().map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
    }
    let id = String::from_utf8_lossy(&o.stdout).trim().to_string();
    go(&id, &from)
}

/// A group's new default directory as the TUI takes it (`group_home_given`): empty clears it; otherwise `~` expanded, an
/// existing directory, not another group's default, kept as its real path. Unchanged stays as it was
fn home_given(groups: &[aca_core::store::Group], group: &str, was: &str, text: &str) -> Res<String> {
    let real = paths::real;
    let t = text.trim();
    if t.is_empty() {
        return Ok(String::new());
    }
    let abs = crate::create::expand(t);
    if !was.is_empty() && real(&abs) == real(was) {
        return Ok(was.to_string());
    }
    if !std::path::Path::new(&abs).is_dir() {
        return Err(tr!("{} 不是目录", "{} is not a directory", abs));
    }
    if let Some(x) = groups.iter().find(|x| x.path != group && !x.default_path.is_empty() && real(&x.default_path) == real(&abs)) {
        return Err(tr!("该目录已是分组 {} 的默认目录", "this directory is already the default of group {}", x.path));
    }
    Ok(real(&abs))
}

/// Where a new session in group `g` starts: the group's default directory while it exists, else the directory of the
/// group's session that was active last (as the TUI's `group_dir`)
fn group_home(w: &World, g: &str) -> Option<String> {
    let set = w.store.groups().ok()?.into_iter().find(|x| x.path == g).map(|x| x.default_path);
    if let Some(d) = set.filter(|d| !d.is_empty() && std::path::Path::new(d).is_dir()) {
        return Some(d);
    }
    w.rows.iter().filter(|r| r.group == g && !r.dir.is_empty()).max_by_key(|r| r.active).map(|r| r.dir.clone())
}

fn trash_list() -> Res<Value> {
    use crate::trash::Trash;
    let store = Store::open_scoped()?;
    let mut trash = Trash::open(Trash::default_path());
    trash.retain_visible(&store)?;
    let items = trash.items(paths::now());
    Ok(Value::Array(items.iter().map(|i| json!({ "id": i.id, "label": i.name(), "at": i.at, "count": i.taken() })).collect()))
}

fn pin(args: &[String]) -> Res<Value> {
    let w = load()?;
    let row = here_row(&w, args)?;
    let id = row.id.clone();
    let mut pins = Pins::open(Pins::default_path());
    let pinned = pins.toggle(&id).map_err(|e| e.to_string())?;
    Ok(json!({ "id": id, "title": row.title, "pinned": pinned }))
}

/// The session a verb is for: the one `--id` names (picked on the jump page, wherever it runs or stopped), else the one in
/// the block `--from` names; an error when there is none
fn here_row(w: &World, args: &[String]) -> Res<Row> {
    if let Some(id) = opt(args, "--id") {
        let id = w.store.get(&id)?.id;
        return w.rows.iter().find(|r| r.id == id).cloned().ok_or_else(|| tr!("没有会话 {id}", "no session {id}"));
    }
    let id = session_at(&w.panes, &opt(args, "--from").unwrap_or_default());
    let row = w.rows.iter().find(|r| r.id == id && !id.is_empty());
    row.cloned().ok_or_else(|| tr!("这个格子里不是 aca 的会话", "no aca session in this block"))
}

/// Whether a turn of it is on now, or it waits for your answer: what `H` and `X` warn about
fn busy(w: &World, r: &Row) -> bool {
    let reads = Reads::open(Reads::default_path());
    let (rows, away) = with_tmux(w);
    let r = rows.iter().find(|x| x.id == r.id).unwrap_or(r);
    matches!(state_of(r, &w.panes, &reads, &away), Attention::Running | Attention::Ask)
}

/// The visible rows follow the new-session picker, even across families. Show
/// hidden registrations last, without making them available in the picker.
fn accounts(args: &[String]) -> Res<Value> {
    use crate::{accounts, tools};
    let cfg = aca_core::config::load();
    let hide = crate::config::list("ui", "hide");
    let layout = tools::Layout { menu: crate::config::list("ui", "menu"), hide: vec![] };
    let mut menu = tools::menu(&cfg, &layout);
    menu.retain(|t| t.tool != "shell");
    menu.sort_by_key(|t| hide.contains(&t.name));
    let movable = |t: &tools::Tool| t.within.is_empty() && !hide.contains(&t.name);
    if let [action, id, dir] = args {
        if action != "move" || !matches!(dir.as_str(), "up" | "down") {
            return Err(t!("无效的排序操作", "invalid order change").into());
        }
        let up = dir == "up";
        let visible = menu.iter().filter(|t| movable(t)).collect::<Vec<_>>();
        let i = visible
            .iter()
            .position(|t| tools::spec(&t.tool, &t.account) == *id)
            .ok_or_else(|| tr!("该项不能排序:{id}", "cannot reorder {id}"))?;
        let Some(other) = visible.get(if up { i.wrapping_sub(1) } else { i + 1 }) else {
            return Err(t!("已到菜单边界", "already at the end of the menu").into());
        };
        if !accounts::move_next_to(&crate::config::path(), &visible[i].name, &other.name, up, accounts::on_path)? {
            return Err(t!("菜单已改变，请刷新", "menu changed, refresh first").into());
        }
        return Ok(json!({ "moved": id }));
    }
    if !args.is_empty() {
        return Err(t!("用法:aca tern accounts [move ID up|down]", "usage: aca tern accounts [move ID up|down]").into());
    }
    let registered = accounts::all();
    let uses = crate::setup::session_accounts();
    let mut rows = tools::rows(&menu, &|_| None, &|_| String::new());
    for (row, t) in rows.iter_mut().zip(&menu) {
        let entry = registered.iter().find(|a| accounts::fam(a.agent) == Some(t.tool.as_str()) && a.name == t.account);
        row["hidden"] = json!(hide.contains(&t.name));
        row["movable"] = json!(movable(t));
        row["registered"] = json!(entry.is_some());
        row["dir"] = json!(entry.map_or("", |a| a.dir.as_str()));
        row["sessions"] = json!(uses.iter().filter(|(a, name, ..)| *a == t.agent && name == &t.account).count());
        row["login_allowed"] = json!(
            matches!(t.tool.as_str(), "claude" | "codex")
                && t.within.is_empty()
                && t.problem.is_none()
                && accounts::unsafe_dir(t.agent, &t.account).is_none()
        );
    }
    Ok(json!({ "items": rows }))
}

/// The `n` menu's rows as `aca names --json` writes them
fn menu_rows() -> Vec<Value> {
    serde_json::from_str(&crate::names_json()).unwrap_or_default()
}

fn reference(args: &[String]) -> Res<Value> {
    let w = load()?;
    let r = here_row(&w, args)?;
    let text = crate::reference_of(&r.id)
        .ok_or_else(|| tr!("{} 不是登记的 agent 会话,没有引用", "{} isn't a registered agent session: no reference", r.id))?;
    Ok(json!({ "id": r.id, "title": r.title, "text": text }))
}

fn cite(args: &[String]) -> Res<Value> {
    let id = args.first().filter(|a| !a.starts_with('-')).ok_or_else(|| tr!("需要会话 id", "needs a session id"))?;
    let into = opt(args, "--into").ok_or_else(|| tr!("需要 --into 格子", "needs --into BLOCK"))?;
    let s = Store::open_scoped()?.get(id)?;
    let text = crate::reference_of(&s.id)
        .ok_or_else(|| tr!("{} 不是登记的 agent 会话,没有引用", "{} isn't a registered agent session: no reference", s.id))?;
    crate::data::paste_into(&into, &text).map_err(String::from)?;
    Ok(json!({ "id": s.id, "title": s.title }))
}

/// The tool family a session runs ("claude", "codex", …)
fn family(w: &World, id: &str) -> Res<String> {
    let s = w.store.get(id)?;
    Ok(aca_core::agent::of(&w.cfg, &s)?.0.name().to_string())
}

fn handoff(args: &[String]) -> Res<Value> {
    let w = load()?;
    let r = here_row(&w, args)?;
    if !matches!(family(&w, &r.id)?.as_str(), "claude" | "codex") {
        return Err(t!("只能交接 Claude / Codex 会话", "only Claude / Codex sessions can be handed off").into());
    }
    let Some(to) = opt(args, "--to") else {
        return Ok(json!({ "id": r.id, "title": r.title, "busy": busy(&w, &r), "items": choices(&menu_rows()) }));
    };
    // `aca handoff` itself, as `aca new` is run for a new session. With no group the new tab opens in the Tern session of the
    // block it was asked from: the backend reads that from `$TERN_PANE`, which the plugin's processes don't have
    let mut c = std::process::Command::new(aca_core::agent::self_exe());
    c.args(["handoff", r.id.as_str(), "--to", to.as_str(), "--json"]);
    if let Some(from) = opt(args, "--from") {
        c.env("TERN_PANE", from);
    }
    let o = c.stdin(std::process::Stdio::null()).output().map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
    }
    let mut v: Value = serde_json::from_slice(&o.stdout).map_err(|e| e.to_string())?;
    v["from"] = json!(r.id);
    v["title"] = json!(Store::open_scoped()?.get(v["id"].as_str().unwrap_or_default()).map(|s| s.title).unwrap_or_default());
    Ok(v)
}

fn switch(args: &[String]) -> Res<Value> {
    let w = load()?;
    let r = here_row(&w, args)?;
    // Moved here it would start a second time while tmux still runs it
    if backend::in_tmux().contains(&r.id) {
        return Err(tr!("「{}」在 tmux 里跑:先搬到 Tern(⇧T)再换账号", "\"{}\" runs in tmux: move it to Tern first (⇧T)", r.title));
    }
    let agent = family(&w, &r.id)?;
    let rows = menu_rows();
    let current = crate::tools::spec(&r.tool, &r.account);
    let items = switch_choices(&rows, &agent, &current);
    let Some(to) = opt(args, "--to") else {
        if items.is_empty() {
            return Err(tr!("没有可以换过去的账号:{agent} 只登记了这一个", "no account to move to: this is the only {agent} one"));
        }
        let now = rows.iter().find(|x| x["id"] == current.as_str()).and_then(|x| x["text"].as_str()).unwrap_or_default().to_string();
        return Ok(json!({ "id": r.id, "title": r.title, "busy": busy(&w, &r), "now": now, "items": items }));
    };
    // What the box refuses: one that can't start or isn't logged in
    if let Some(why) = items.iter().find(|i| i["arg"] == to.as_str()).and_then(|i| i["why"].as_str()).filter(|w| !w.is_empty()) {
        return Err(why.to_string());
    }
    let done = session::rehome(&w.store, &w.cfg, &r.id, &to)?;
    Ok(json!({ "id": r.id, "title": r.title, "to": done.to, "copied": done.copied, "note": done.note }))
}

/// Sidebar requests run in separate processes. Only a random handle crosses the CLI boundary.
fn group_undo_path(key: &str) -> Res<PathBuf> {
    if key.len() != 36 || !key.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(t!("无效的分组撤销凭据", "invalid group undo token").into());
    }
    Ok(paths::state_dir().join("ui/group-undo").join(key))
}

fn undo_op(store: &Store, item: &str) -> Res<Value> {
    let invalid = || t!("撤销凭据无效或已使用", "invalid or already used undo token").to_string();
    if let Some((id, token)) = item.strip_prefix("history:").and_then(|s| s.split_once(':')) {
        if id.is_empty() || token.is_empty() || store.get(id)?.id != id {
            return Err(invalid());
        }
        session::from_history(store, id, Some(token))?;
        return Ok(json!({ "msg": tr!("已恢复会话 {id}", "restored session {id}") }));
    }
    let key = item.strip_prefix("group:").ok_or_else(invalid)?;
    let path = group_undo_path(key)?;
    let file = File::open(&path).map_err(|_| invalid())?;
    file.try_lock().map_err(|_| invalid())?;
    if !path.exists() {
        return Err(invalid());
    }
    let (caller, snapshot): (Option<String>, crate::groups::Deleted) = serde_json::from_reader(&file).map_err(|_| invalid())?;
    if caller.as_deref() != store.caller_id() || snapshot.undo_key != key {
        return Err(invalid());
    }
    let msg = crate::groups::restore(store, &snapshot)?;
    std::fs::remove_file(path).map_err(|e| e.to_string())?;
    Ok(json!({ "msg": msg }))
}

/// Run the same jobs as the TUI. Successful removals return an opaque item for `undo --item`.
fn op(args: &[String]) -> Res<Value> {
    use crate::groups::Act;
    use crate::ops::{Job, Outcome, Target};
    let store = Store::open_scoped()?;
    let (verb, rest) = args.split_first().map(|(v, r)| (v.as_str(), r)).unwrap_or(("", &[]));
    let after = rest.iter().any(|a| a == "--after");
    let profile = crate::data::REGISTERED.to_string();
    let positional = verb == "rm" && rest.first().is_some_and(|v| !v.starts_with('-'));
    let normalized;
    let rest = if positional {
        normalized = [vec!["--id".to_string()], rest.to_vec()].concat();
        &normalized[..]
    } else {
        rest
    };
    let need = |name: &str| opt(rest, name).ok_or_else(|| tr!("需要 {name}", "needs {name}"));
    // Older sidebar callers do not pass an owner. Resolve again before stopping or moving.
    if matches!(verb, "stop" | "restart" | "rm") && backend::get().kind() == tern::KIND {
        let id = store.get(&need("--id")?)?.id;
        let away = backend::in_tmux().contains(&id);
        let owner = if away { tmux::Tmux.kind() } else { tern::KIND };
        if opt(rest, "--at").is_some_and(|at| at != owner) {
            return Err(t!("会话的位置已变化，请刷新后再试", "session moved, refresh and try again").into());
        }
        if away {
            let out = std::process::Command::new(aca_core::agent::self_exe())
                .args(["tern", "op", verb, "--id", &id])
                .env("ACA_BACKEND", owner)
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            return serde_json::from_slice(&out.stdout).map_err(|e| e.to_string());
        }
    }
    let target = || -> Res<Target> {
        let w = load()?;
        let r = here_row(&w, rest)?;
        Ok(Target { name: r.id.clone(), title: r.title.clone(), profile: profile.clone(), id: r.id.clone() })
    };
    let job = match verb {
        "read" | "unread" => {
            let t = target()?;
            let mark = if verb == "read" { aca_core::marks::Mark::Read(paths::now()) } else { aca_core::marks::Mark::Unread };
            aca_core::marks::manual(&t.id, Some(mark))?;
            let msg = if verb == "read" { t!("已标为已读", "Marked read") } else { t!("已标为未读", "Marked unread") };
            return Ok(json!({ "msg": msg }));
        }
        "rename" => Job::Rename { t: target()?, to: need("--to")?, unlock: false },
        "move" => {
            let t = target()?;
            let from = store.get(&t.id)?.group;
            let to = need("--to")?;
            if from != to {
                store.can_move_session(&from, &to)?;
            }
            let groups = store.groups().unwrap_or_default().into_iter().map(|g| g.path).collect();
            Job::Move { t, from, to, groups, home: String::new() }
        }
        "stop" => {
            let t = target()?;
            if backend::find(&t.id).is_none_or(|p| p.dead) {
                return Err(t!("会话已停止或已移走", "session stopped or moved").into());
            }
            Job::Stop { t }
        }
        "restart" => Job::Restart { t: target()?, force: false },
        "rm" => Job::ToHistory { t: target()?, mode: session::HistoryMode::Manual },
        "order" => {
            let t = target()?;
            let by = need("--by")?;
            store.get(&by)?;
            Job::Order { t, by, after }
        }
        "group-new" => {
            let group = need("--group")?;
            store.can_create_in_group(&group)?;
            Job::Group(Act::Create { group })
        }
        "group-edit" => {
            let group = need("--group")?;
            let groups = store.groups()?;
            if !groups.iter().any(|g| g.path == group) {
                return Err(tr!("没有分组 {group}", "no group {group}"));
            }
            let to = need("--to")?;
            store.check_group_rename(&group, &to)?;
            let was = groups.iter().find(|g| g.path == group).map(|g| g.default_path.clone()).unwrap_or_default();
            let dir = match rest.iter().any(|a| a == "--dir") {
                true => Some((was.clone(), home_given(&groups, &group, &was, &opt(rest, "--dir").unwrap_or_default())?)),
                false => None,
            };
            if let Some((_, ref d)) = dir {
                store.check_dir_free(&group, d)?;
            }
            Job::Group(Act::Edit { profile: profile.clone(), group, to, dir })
        }
        "group-rm" => {
            let group = need("--group")?;
            store.can_remove_group_to(&group)?;
            // Refuse before touching any sibling if this window cannot archive the whole group.
            let away = backend::in_tmux();
            if store.sessions(false)?.iter().any(|s| crate::groups::within(&s.group, &group) && away.contains(&s.id)) {
                return Err(t!("请先停止这个分组里的 tmux 对话", "stop this group's tmux sessions first").into());
            }
            Job::Group(Act::Delete { profile: profile.clone(), group })
        }
        "group-order" => {
            let group = need("--group")?;
            let by = need("--by")?;
            let groups = store.groups()?;
            if !groups.iter().any(|g| g.path == group) {
                return Err(tr!("没有分组 {group}", "no group {group}"));
            }
            if !groups.iter().any(|g| g.path == by) {
                return Err(tr!("没有分组 {by}", "no group {by}"));
            }
            Job::GroupOrder { group, by, after }
        }
        "group-visibility" => {
            let group = need("--group")?;
            let to = need("--to")?;
            let visibility = aca_core::acl::Visibility::parse(&to)
                .map_err(|_| tr!("可见性只能是 share 或 private:{to}", "visibility must be share or private: {to}"))?;
            Job::Group(Act::Visibility { group, visibility })
        }
        "undo" => return undo_op(&store, &need("--item")?),
        _ => {
            return Err(tr!(
                "aca tern op rename | move | read | unread | stop | restart | rm | order | group-new | group-edit | group-rm | group-order | group-visibility | undo",
                "aca tern op rename | move | read | unread | stop | restart | rm | order | group-new | group-edit | group-rm | group-order | group-visibility | undo"
            ));
        }
    };
    match crate::ops::run(&job) {
        Outcome::Done(msg) | Outcome::Made { msg, .. } | Outcome::Handed { msg, .. } => Ok(json!({ "msg": msg })),
        Outcome::Historied { msg, moved } => {
            let Some((t, _, token)) = moved.first() else { return Err(t!("会话未移入历史", "session not moved to History").into()) };
            Ok(json!({ "msg": msg, "undo": format!("history:{}:{token}", t.id) }))
        }
        Outcome::GroupDeleted { msg, snapshot } => {
            let path = group_undo_path(&snapshot.undo_key)?;
            let text = serde_json::to_string(&(store.caller_id(), &snapshot)).map_err(|e| e.to_string())?;
            if let Err(e) = paths::write_private(&path, &text) {
                let restored = crate::groups::restore(&store, &snapshot)
                    .unwrap_or_else(|error| tr!("恢复分组失败:{error}", "group restore failed: {error}"));
                return Err(tr!("无法保存撤销凭据:{e} · {restored}", "couldn't save undo token: {e} · {restored}"));
            }
            Ok(json!({ "msg": msg, "undo": format!("group:{}", snapshot.undo_key) }))
        }
        #[cfg(test)]
        Outcome::Binned { .. } => unreachable!(),
        Outcome::Failed(e) => Err(e),
        Outcome::Many(_) => Ok(json!({ "msg": "" })),
    }
}

/// X2 context staging basket JSON endpoints for `tern-aca-side`:
/// `aca tern context sources|turns|check|preview|paste|new`.
/// Delegates all ACL, sandbox, token, 0600 file, and verified delivery checks to `aca_records::context` and `aca_core::session`.
fn context_cmd(args: &[String]) -> Res<Value> {
    use aca_records::context::{self, DEFAULT_BUDGET, MAX_BUDGET, MIN_BUDGET, Request, Selection, Target};
    use std::io::Read;

    let store = Store::open_scoped()?;
    let cfg = aca_core::config::load();
    let (verb, rest) = args.split_first().map(|(v, r)| (v.as_str(), r)).unwrap_or(("", &[]));

    let read_json = || -> Res<Value> {
        let mut raw = String::new();
        std::io::stdin().take(256 * 1024 + 1).read_to_string(&mut raw).map_err(|e| e.to_string())?;
        if raw.len() > 256 * 1024 {
            return Err(t!("请求过大", "request too large").into());
        }
        serde_json::from_str(&raw).map_err(|e| tr!("请求 JSON 无效:{e}", "invalid request JSON: {e}"))
    };

    let parse_items = |v: &Value| -> Res<Vec<Selection>> {
        let arr = v.get("items").and_then(Value::as_array).ok_or_else(|| t!("缺少 items", "missing items").to_string())?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            let session = item.get("session").and_then(Value::as_str).unwrap_or("").to_string();
            match kind {
                "turns" => {
                    let start = item.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let end = item.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;
                    out.push(Selection::Turns { session, start, end });
                }
                "diff" => out.push(Selection::Diff { session }),
                _ => return Err(tr!("未知的暂存项类型:{kind}", "unknown staged item kind: {kind}")),
            }
        }
        Ok(out)
    };

    let parse_budget = |v: &Value| -> usize { v.get("budget").and_then(Value::as_u64).map(|n| n as usize).unwrap_or(DEFAULT_BUDGET) };

    let parse_target = |v: &Value| -> Res<(Target, String)> {
        let t = v.get("target").ok_or_else(|| t!("缺少 target", "missing target").to_string())?;
        let kind = t.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "session" => {
                let id = t.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                if id.is_empty() {
                    return Err(t!("目标会话 id 不能为空", "target session id is empty").into());
                }
                Ok((Target::Session(id), String::new()))
            }
            "new" => {
                let tool = t.get("tool").and_then(Value::as_str).unwrap_or("").to_string();
                let account = t.get("account").and_then(Value::as_str).unwrap_or("").to_string();
                let group = t.get("group").and_then(Value::as_str).unwrap_or("").to_string();
                let dir = t.get("dir").and_then(Value::as_str).unwrap_or("").to_string();
                let title = t.get("title").and_then(Value::as_str).unwrap_or("").to_string();
                Ok((Target::NewSession { group, tool, account, title }, dir))
            }
            _ => Err(tr!("未知的目标类型:{kind}", "unknown target kind: {kind}")),
        }
    };

    let unsent_text = |err: session::Unsent, cleaned: bool| -> String {
        match (err, cleaned) {
            (session::Unsent::Asking, false) => t!("目标会话正在等待确认，未粘贴上下文", "target session is waiting for confirmation; context not pasted").into(),
            (session::Unsent::Asking, true) => {
                t!("目标会话正在等待确认，已取消粘贴并清理临时文件", "target session is waiting for confirmation; paste cancelled and bundle removed").into()
            }
            (session::Unsent::Stopped, false) => t!("目标会话未运行，未粘贴上下文", "target session is not running; context not pasted").into(),
            (session::Unsent::Stopped, true) => {
                t!("目标会话未运行，已取消粘贴并清理临时文件", "target session is not running; paste cancelled and bundle removed").into()
            }
            (session::Unsent::Failed(e), false) => e,
            (session::Unsent::Failed(e), true) => tr!("粘贴上下文失败，已清理未交付文件:{e}", "failed to paste context (undelivered bundle removed): {e}"),
        }
    };

    match verb {
        "sources" => {
            let to = opt(rest, "--to");
            let target = to.as_deref().map(|id| Target::Session(id.to_string()));
            let sources = context::list_sources(&store, &cfg, target.as_ref())?;
            let pinned = if let Some(ref id) = to {
                match store.get(id) {
                    Ok(s) => {
                        let (can_paste, why) = match session::can_paste_verified(&store, &cfg, &s.id) {
                            Ok(()) => (true, String::new()),
                            Err(err) => (false, unsent_text(err, false)),
                        };
                        json!({
                            "id": s.id,
                            "title": status::title(&s, &aca_core::runtime::load(&s.id)),
                            "group": s.group,
                            "dir": s.dir,
                            "can_paste": can_paste,
                            "why": why,
                        })
                    }
                    Err(why) => json!({ "id": id, "title": "", "group": "", "dir": "", "can_paste": false, "why": why }),
                }
            } else {
                Value::Null
            };
            let tools: Vec<Value> = crate::tools::load()
                .into_iter()
                .filter(|t| t.tool != "shell" && t.within.is_empty() && t.problem.is_none())
                .map(|t| {
                    let spec = crate::tools::spec(&t.tool, &t.account);
                    json!({ "label": t.name, "tool": t.tool, "account": t.account, "spec": spec })
                })
                .collect();
            let groups: Vec<Value> = store
                .groups()
                .unwrap_or_default()
                .into_iter()
                .map(|g| json!({ "path": g.path, "dir": g.default_path }))
                .collect();
            Ok(json!({
                "sources": sources.into_iter().map(|s| json!({
                    "id": s.id, "title": s.title, "group": s.group,
                    "tool": s.tool, "account": s.account, "dir": s.dir,
                })).collect::<Vec<_>>(),
                "groups": groups,
                "tools": tools,
                "pinned": pinned,
                "default_budget": DEFAULT_BUDGET,
                "min_budget": MIN_BUDGET,
                "max_budget": MAX_BUDGET,
            }))
        }
        "turns" => {
            let source = opt(rest, "--source").ok_or_else(|| tr!("需要 --source 会话 id", "needs --source session id"))?;
            let target = match opt(rest, "--to") {
                Some(id) => Target::Session(id),
                None => Target::NewSession { group: String::new(), tool: "claude".into(), account: String::new(), title: String::new() },
            };
            let turns = context::list_turns(&store, &cfg, &target, &source)?;
            Ok(json!({
                "source": source,
                "turns": turns.into_iter().map(|t| json!({ "index": t.index, "snippet": t.snippet })).collect::<Vec<_>>(),
            }))
        }
        "check" => {
            let target = opt(rest, "--to").map(Target::Session);
            let live = context::live_access(&store, &cfg, target.as_ref())?;
            Ok(json!({
                "target_ok": live.target_ok,
                "sources": live.sources.into_iter().map(|(id, group)| json!({ "id": id, "group": group })).collect::<Vec<_>>(),
                "groups": live.groups,
            }))
        }
        "preview" => {
            let v = read_json()?;
            let (target, _) = parse_target(&v)?;
            let req = Request { target, items: parse_items(&v)?, budget: parse_budget(&v) };
            let pv = context::preview(&store, &cfg, &req)?;
            Ok(json!({
                "token": pv.token,
                "target": pv.target,
                "budget": pv.budget,
                "bytes": pv.bytes,
                "truncated": pv.truncated,
                "items": pv.items,
                "content": pv.content,
            }))
        }
        "paste" => {
            let v = read_json()?;
            let token = v
                .get("token")
                .and_then(Value::as_str)
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| t!("缺少预览确认 token", "missing preview confirmation token").to_string())?;
            let (target, _) = parse_target(&v)?;
            let target_id = match &target {
                Target::Session(id) => id.clone(),
                Target::NewSession { .. } => return Err(t!("paste 需要已登记的会话目标", "paste requires a session target").into()),
            };
            if let Err(err) = session::can_paste_verified(&store, &cfg, &target_id) {
                return Err(unsent_text(err, false));
            }
            let req = Request { target, items: parse_items(&v)?, budget: parse_budget(&v) };
            let delivered = context::deliver(&store, &cfg, &req, Some(token))?;
            if let Err(err) = session::paste_verified(&store, &cfg, &target_id, &delivered.handoff_note) {
                let _ = std::fs::remove_file(&delivered.path);
                return Err(unsent_text(err, true));
            }
            Ok(json!({
                "msg": tr!(
                    "已粘贴上下文({} 项，{} 字节，未发送回车)",
                    "pasted context ({} items, {} bytes; Enter not sent)",
                    delivered.items.len(),
                    delivered.bytes
                ),
                "path": delivered.path.display().to_string(),
                "bytes": delivered.bytes,
                "items": delivered.items.len(),
            }))
        }
        "new" => {
            let v = read_json()?;
            let token = v
                .get("token")
                .and_then(Value::as_str)
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| t!("缺少预览确认 token", "missing preview confirmation token").to_string())?;
            let (target, dir) = parse_target(&v)?;
            let (group, tool, account, title) = match &target {
                Target::NewSession { group, tool, account, title } => (group.clone(), tool.clone(), account.clone(), title.clone()),
                Target::Session(_) => return Err(t!("new 需要新建会话目标", "new requires a new-session target").into()),
            };
            let expanded_dir = paths::expand(&dir);
            if dir.trim().is_empty() || !std::path::Path::new(&expanded_dir).is_dir() {
                return Err(tr!("新建会话目录无效:{dir}", "invalid directory for new session: {dir}"));
            }
            if !group.is_empty() {
                store.can_create_in_group(&group)?;
            }
            let req = Request { target, items: parse_items(&v)?, budget: parse_budget(&v) };
            let delivered = context::deliver(&store, &cfg, &req, Some(token))?;
            let n = session::New {
                tool: crate::tools::spec(&tool, &account),
                dir,
                title,
                group,
                parent: "-".into(),
                by_you: store.is_owner(),
                ..Default::default()
            };
            match session::create_saying(&store, &cfg, n, &delivered.handoff_note) {
                Ok((s, None)) => Ok(json!({
                    "id": s.id,
                    "title": s.title,
                    "msg": tr!(
                        "已新建会话「{}」并交付上下文({} 项，{} 字节)",
                        "created session “{}” with context ({} items, {} bytes)",
                        s.title,
                        delivered.items.len(),
                        delivered.bytes
                    ),
                    "bytes": delivered.bytes,
                    "items": delivered.items.len(),
                })),
                Ok((_, Some(why))) => {
                    let _ = std::fs::remove_file(&delivered.path);
                    Err(tr!(
                        "新会话已启动但上下文未送达，已清理未交付文件:{why}",
                        "new session started but context was not delivered (bundle removed): {why}"
                    ))
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&delivered.path);
                    Err(tr!(
                        "新建会话失败，已清理未交付文件:{e}",
                        "failed to create session (undelivered bundle removed): {e}"
                    ))
                }
            }
        }
        _ => Err(tr!(
            "aca tern context sources | turns | check | preview | paste | new",
            "aca tern context sources | turns | check | preview | paste | new"
        )),
    }
}

/// `aca tern <verb> …`: prints what the verb gives as one line of JSON; an error goes to standard error, status 1
pub fn run(args: &[String]) -> i32 {
    let (verb, rest) = args.split_first().map(|(v, r)| (v.as_str(), r)).unwrap_or(("", &[]));
    let worker = matches!(verb, "tui" | "bridge" | "visit")
        || (backend::get().kind() == tmux::Tmux.kind()
            && (matches!(verb, "info" | "diff" | "reply")
                || (verb == "op" && matches!(rest.first().map(String::as_str), Some("stop" | "restart" | "rm")))));
    if backend::get().kind() != tern::KIND && !worker {
        eprintln!("{}", tr!("aca tern 只在 Tern 后端下用(ACA_BACKEND=tern)", "aca tern works only on the Tern backend (ACA_BACKEND=tern)"));
        return 1;
    }
    let out = match verb {
        "jump" => jump_json(rest),
        "visit" => visit_cmd(rest),
        "next" => next(rest),
        "tui" => tui_home(rest),
        "bridge" => match bridge::run() {
            Ok(()) => return 0,
            Err(e) => Err(e),
        },
        "trash" => trash_list(),
        "info" | "reply" | "diff" => inspect(verb, rest),
        "go" => rest.first().ok_or_else(|| tr!("需要会话 id", "needs a session id")).and_then(|id| go(id, &opt(rest, "--from").unwrap_or_default())),
        "hop" => rest.first().ok_or_else(|| tr!("需要会话 id", "needs a session id")).and_then(|id| hop(id)),
        "menu" => menu(rest),
        "accounts" => accounts(rest),
        "ime" => crate::ime::tern().map(|()| Value::Null),
        "new" => new(rest),
        "pin" => pin(rest),
        "adopt" => adopt_here(rest),
        "take" => take(rest),
        "ref" => reference(rest),
        "cite" => cite(rest),
        "handoff" => handoff(rest),
        "switch" => switch(rest),
        "op" => op(rest),
        "context" => context_cmd(rest),
        _ => Err(tr!(
            "aca tern jump | visit <格子> | next | tui | bridge | trash | info <id> | reply <id> | diff <id> | go <id> [--from <格子>] | hop <id> | take <id>… | take --all | menu | accounts [move ID up|down] | ime | new <TOOL[:ACCOUNT]> | pin | adopt | ref | cite <id> --into <格子> | handoff [--to …] | switch [--to …] | op … | context …",
            "aca tern jump | visit <block> | next | tui | bridge | trash | info <id> | reply <id> | diff <id> | go <id> [--from <block>] | hop <id> | take <id>… | take --all | menu | accounts [move ID up|down] | ime | new <TOOL[:ACCOUNT]> | pin | adopt | ref | cite <id> --into <block> | handoff [--to …] | switch [--to …] | op … | context …"
        )),
    };
    match out {
        // Typed in a terminal: what came and what stayed, in words
        Ok(v) if verb == "take" && std::io::IsTerminal::is_terminal(&std::io::stdout()) => {
            print!("{}", said(&v));
            0
        }
        Ok(v) => {
            println!("{v}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_history_tokens_and_group_snapshots_round_trip_once() {
        if crate::host::isolated_history() {
            return;
        }
        let store = Store::open_scoped().unwrap();
        let add = |id: &str, group: &str, history, archived| {
            store
                .insert(&aca_core::store::Session {
                    id: id.into(),
                    title: id.into(),
                    group: group.into(),
                    tool: "shell".into(),
                    dir: "/".into(),
                    history,
                    archived,
                    created: 1,
                    ..Default::default()
                })
                .unwrap();
        };
        let call = |args: &[&str]| op(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let undo = |item: &str| call(&["undo", "--item", item]);
        add("one", "work", 0, 0);
        let first = call(&["rm", "one"]).unwrap();
        let token = first["undo"].as_str().unwrap();
        assert_eq!(token, format!("history:one:{}", aca_core::runtime::load("one").history_token));
        assert!(store.get("one").unwrap().history > 0);
        assert!(undo("history:one:wrong").is_err());
        undo(token).unwrap();
        assert_eq!(store.get("one").unwrap().history, 0);
        let second = call(&["rm", "--id", "one"]).unwrap();
        assert_ne!(first["undo"], second["undo"]);
        assert!(undo(token).is_err());
        assert!(store.get("one").unwrap().history > 0);
        undo(second["undo"].as_str().unwrap()).unwrap();

        let group = "work/sub";
        let remove = || call(&["group-rm", "--group", group]);
        add("new", group, 0, 0);
        add("was", "work/sub/nested", 42, 0);
        add("archived", "work/sub/nested", 0, 8);
        let note = store.note_add("work/sub/nested", "original", "").unwrap();
        store.group_set_dir(group, "/tmp").unwrap();
        store.group_order(group, 17).unwrap();
        store.group_set_visibility("work/sub/nested", aca_core::acl::Visibility::Private).unwrap();
        assert!(remove().unwrap_err().contains("private"));
        assert_eq!(store.get("new").unwrap().history, 0);
        assert_eq!(store.notes().unwrap(), std::slice::from_ref(&note));
        store.group_set_visibility("work/sub/nested", aca_core::acl::Visibility::Share).unwrap();
        let result = remove().unwrap();
        let item = result["undo"].as_str().unwrap();
        assert!(item.starts_with("group:"));
        assert!(store.notes().unwrap().is_empty());
        assert!(store.groups().unwrap().iter().all(|g| !crate::groups::within(&g.path, group)));
        for id in ["new", "was", "archived"] {
            assert_eq!(store.get(id).unwrap().group, "work");
        }
        assert!(store.get("new").unwrap().history > 0);
        assert_eq!(store.get("was").unwrap().history, 42);
        assert_eq!(store.get("archived").unwrap().archived, 8);
        assert!(undo("group:../../bad").is_err());
        undo(item).unwrap();
        assert!(undo(item).is_err());
        let g = store.groups().unwrap().into_iter().find(|g| g.path == group).unwrap();
        assert_eq!((g.order, g.default_path.as_str()), (17, "/tmp"));
        assert_eq!(store.notes().unwrap(), [note]);
        assert_eq!(store.get("new").unwrap().group, group);
        assert_eq!(store.get("new").unwrap().history, 0);
        assert_eq!(store.get("was").unwrap().group, "work/sub/nested");
        assert_eq!(store.get("was").unwrap().history, 42);
        assert_eq!(store.get("archived").unwrap().archived, 8);
        assert_eq!(store.get("archived").unwrap().group, "work/sub/nested");
        assert!(!paths::state_dir().join("ui/deleted").exists());
    }

    #[test]
    fn a_pending_choice_expires_on_option_or_question_generation_change() {
        use aca_core::answer::{Asking, Offer};
        let mut a = Asking { kind: "choice".into(), ask: "Pick".into(), opts: vec!["a".into(), "b".into()], ..Default::default() };
        let first = prompt(&a, Offer::Number(2), 1);
        assert_eq!(first["options"], json!(["a", "b"]));
        assert_ne!(first["token"], prompt(&a, Offer::Number(2), 2)["token"]);
        a.opts.reverse();
        assert_ne!(first["token"], prompt(&a, Offer::Number(2), 1)["token"]);
        assert_eq!(prompt(&a, Offer::Nothing, 1)["options"], json!([]));
    }

    #[test]
    fn visiting_tmux_gives_it_a_shortcut_without_claiming_a_tern_pane() {
        let mut reads = Reads::open(None);
        let pins = Pins::open(None);
        let away = HashSet::from(["remote".to_owned()]);
        let rows = [mid_turn("remote"), mid_turn("gone")];
        reads.mark_read("remote", 10, &|_| true).unwrap();
        let keys = letters(&BTreeMap::new(), &entries(&rows, &[], &pins, &reads, &away));
        let data = page(&rows, &[], &pins, &reads, &keys, "", &away);
        assert_eq!(data["rows"][0]["part"], "recent");
        assert_eq!(data["rows"][0]["at"], "tmux");
        assert_eq!(data["rows"][0]["pane"], "");
        assert_eq!(data["rows"][1]["state"], "stopped");
        assert_eq!(keys.len(), 1);
    }

    #[test]
    fn the_current_session_keeps_its_group_even_outside_recent_and_pinned() {
        let mut first = mid_turn("first");
        first.group = "work".into();
        let mut here = mid_turn("current");
        here.group = "work/nested".into();
        here.order = 4;
        let mut pins = Pins::open(None);
        pins.toggle("first").unwrap();
        let data = page(&[first, here], &[], &pins, &Reads::open(None), &BTreeMap::new(), "current", &HashSet::from(["current".into()]));
        assert_eq!(data["here"], "current");
        assert_eq!(data["rows"][0]["id"], "first");
        assert_eq!(data["rows"][1]["group"], "work/nested");
        assert_eq!(data["rows"][1]["order"], 4);
        assert_eq!(data["rows"][1]["part"], "rest");
    }

    fn e(id: &str, pin: Option<usize>, running: bool, seen: u64) -> Entry {
        Entry { id: id.into(), pin, running, seen }
    }

    fn ids(v: Vec<&Entry>) -> Vec<&str> {
        v.into_iter().map(|e| e.id.as_str()).collect()
    }

    #[test]
    fn the_page_is_the_pinned_then_the_ones_gone_to_last() {
        let all = vec![
            e("old", None, true, 10),
            e("pin2", Some(1), false, 0),
            e("new", None, true, 30),
            e("stopped", None, false, 99),
            e("pin1", Some(0), true, 5),
            e("mid", None, true, 20),
        ];
        // Pinned stay whether running or not, in their own order; a stopped one that isn't pinned is found by searching
        assert_eq!(ids(shown(&all)), ["pin1", "pin2", "new", "mid", "old"]);
        // Only so many recent ones
        let many: Vec<Entry> = (0..20).map(|i| e(&format!("s{i:02}"), None, true, i)).collect();
        let page = ids(shown(&many));
        assert_eq!((page.len(), page[0], page[RECENT - 1]), (RECENT, "s19", "s12"));
    }

    #[test]
    fn a_session_keeps_its_letter_while_it_is_on_the_page() {
        let a = vec![e("one", None, true, 3), e("two", None, true, 2), e("three", Some(0), false, 0)];
        let first = letters(&BTreeMap::new(), &a);
        // In the page's order (pinned first), in aca's order of letters
        assert_eq!((first["three"], first["one"], first["two"]), ('s', 'd', 'f'));
        // Going to another one changes the order on the page, not the letters; a new one takes the next free letter
        let b = vec![e("one", None, true, 3), e("two", None, true, 9), e("three", Some(0), false, 0), e("four", None, true, 10)];
        let second = letters(&first, &b);
        assert_eq!((second["three"], second["one"], second["two"], second["four"]), ('s', 'd', 'f', 'j'));
        // One that's gone gives its letter up; one that only left the page (stopped) keeps it while nobody needs it
        let c = vec![e("two", None, false, 9), e("three", Some(0), false, 0), e("four", None, true, 10), e("five", None, true, 11)];
        let third = letters(&second, &c);
        assert_eq!(third.get("one"), None);
        assert_eq!((third["two"], third["four"], third["five"]), ('f', 'j', 'd'));
    }

    #[test]
    fn the_picker_lists_the_menu_as_it_is_ordered_without_the_terminals() {
        let cfg: Config =
            toml::from_str("[accounts.claude]\nwork = \"/tmp/w\"\nhome = \"/tmp/h\"\n[accounts.codex]\nteam = \"/tmp/c\"\n").unwrap();
        let lay = crate::tools::Layout { menu: vec!["team".into(), "work".into()], hide: vec!["home".into()] };
        let menu = crate::tools::menu(&cfg, &lay);
        let rows = crate::tools::rows(&menu, &|_| None, &|t| if t.account == "work" { "7d 16%".into() } else { String::new() });
        let got = choices(&rows);
        let args: Vec<&str> = got.iter().map(|c| c["arg"].as_str().unwrap()).collect();
        // Your order first, what you hid left out, no terminal
        assert_eq!(args, ["codex:team", "claude:work"], "{got:?}");
        // Named as the menu names it, saying what the menu says; the family for the icon
        let work = &got[1];
        assert_eq!((work["label"].as_str(), work["tool"].as_str()), (Some("work"), Some("claude")));
        assert!(work["detail"].as_str().unwrap().contains("7d 16%"), "{work}");
    }

    #[test]
    fn switching_offers_the_other_accounts_of_the_same_tool_and_says_which_cannot_be_picked() {
        let row = |id: &str, name: &str, agent: &str, login: Option<&str>, problem: Option<&str>, within: &str| {
            json!({ "id": id, "name": name, "agent": agent, "login": login, "login_text": "", "problem": problem,
                    "within": within, "text": format!("{name} text") })
        };
        let menu = vec![
            row("shell", "shell", "", None, None, ""),
            row("claude:sub", "sub", "claude", Some("in"), None, ""),
            row("claude:team", "team", "claude", Some("in"), None, ""),
            row("codex:codex", "codex", "codex", Some("in"), None, ""),
            row("claude:lab", "lab", "claude", Some("out"), None, ""),
            row("claude:bad", "bad", "claude", None, Some("目录不存在"), ""),
            row("claude:cage", "cage", "claude", Some("in"), None, "unis"),
        ];
        let got = switch_choices(&menu, "claude", "claude:sub");
        let args: Vec<&str> = got.iter().map(|c| c["arg"].as_str().unwrap()).collect();
        // Not the one it's on, not another tool's, not a closed sandbox's
        assert_eq!(args, ["claude:team", "claude:lab", "claude:bad"]);
        assert_eq!((got[0]["ok"].as_bool(), got[0]["label"].as_str(), got[0]["detail"].as_str()), (Some(true), Some("team"), Some("team text")));
        // Logged out, or a problem: listed, not to be picked, with why
        assert_eq!(got[1]["ok"].as_bool(), Some(false));
        assert!(got[1]["why"].as_str().unwrap().contains("lab"), "{}", got[1]);
        assert_eq!((got[2]["ok"].as_bool(), got[2]["why"].as_str()), (Some(false), Some("目录不存在")));
        assert!(switch_choices(&menu, "codex", "codex:codex").is_empty());
    }

    #[test]
    fn a_new_session_joins_the_group_of_where_it_was_asked_unless_another_directory_decides() {
        let base = std::env::temp_dir().join(format!("aca-ternui-joins-{}", std::process::id()));
        let (proj, other) = (base.join("proj"), base.join("other"));
        std::fs::create_dir_all(proj.join("src")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let (proj, other) = (proj.display().to_string(), other.display().to_string());
        let by_dir = |d: &str| Some(std::path::Path::new(d).file_name().unwrap().to_string_lossy().into_owned());
        let at = |dir: &str, group: Option<&str>| Origin { dir: dir.into(), group: group.map(Into::into) };
        // From an aca session, or a Tern session named after a group: that group while the directory stays
        assert_eq!(joins(&at(&proj, Some("ops")), &proj, by_dir), ("ops".into(), Some("ops".into())));
        assert_eq!(joins(&at(&proj, Some("ops")), &format!("{proj}/"), by_dir), ("ops".into(), Some("ops".into())));
        // An aca session in no group: none, so the tab stays in the Tern session it was asked from
        assert_eq!(joins(&at(&proj, Some("")), &proj, by_dir), (String::new(), None));
        // Another directory, or a plain block in a Tern session that isn't a group: the directory decides, as `-g .`
        assert_eq!(joins(&at(&proj, Some("ops")), &other, by_dir), ("other".into(), Some(".".into())));
        assert_eq!(joins(&at(&proj, None), &proj, by_dir), ("proj".into(), Some(".".into())));
        // Your home directory decides none
        let home = paths::home().display().to_string();
        assert_eq!(joins(&at(&home, None), &home, by_dir), (String::new(), None));
        // A group's own directory: it and what's under it, and nothing for a group without one
        assert!(within(&proj, &proj) && within(&format!("{proj}/src"), &proj));
        assert!(!within(&other, &proj) && !within(&format!("{proj}-2"), &proj) && !within(&other, ""));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn take_is_asked_for_the_ids_given_or_for_every_one_in_tmux() {
        let args = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let rows = ["a1", "b2", "c3"];
        let away: HashSet<String> = ["c3".to_string(), "a1".to_string(), "gone".to_string()].into();
        // The ids as given, whatever runs where; the block to come back to isn't one
        assert_eq!(asked(&args(&["b2", "--from", "77", "a1"]), &rows, &away), ["b2", "a1"]);
        // Every registered one that runs in tmux, in the list's order
        assert_eq!(asked(&args(&["--all", "--from", "77"]), &rows, &away), ["a1", "c3"]);
        assert!(asked(&args(&["--from", "77"]), &rows, &away).is_empty());
    }

    #[test]
    fn letters_run_out_before_sessions_do_and_one_letter_is_one_session() {
        // Thirty pinned: the first twenty-six get one each
        let all: Vec<Entry> = (0..30).map(|i| e(&format!("p{i:02}"), Some(i), true, 0)).collect();
        let l = letters(&BTreeMap::new(), &all);
        assert_eq!(l.len(), 26);
        let mut used: Vec<char> = l.values().copied().collect();
        used.sort();
        used.dedup();
        assert_eq!(used.len(), 26);
        assert!(!l.contains_key("p26"));
        // A file saying two on the page share a letter: the first keeps it
        let both: BTreeMap<String, char> = [("p00".to_string(), 'x'), ("p01".to_string(), 'x')].into();
        let fixed = letters(&both, &all[..2]);
        assert_eq!((fixed["p00"], fixed["p01"]), ('x', 's'));
        // A letter held by one off the page is left to it while others are free, and taken once none is
        let off: BTreeMap<String, char> = [("off".to_string(), 's')].into();
        let two = vec![e("off", None, false, 0), e("here", None, true, 1)];
        let l = letters(&off, &two);
        assert_eq!((l.get("here"), l.get("off")), (Some(&'d'), Some(&'s')));
        let mut full: Vec<Entry> = LOWER.chars().map(|c| e(&format!("off-{c}"), None, false, 0)).collect();
        let every: BTreeMap<String, char> = LOWER.chars().map(|c| (format!("off-{c}"), c)).collect();
        full.push(e("here", None, true, 1));
        let l = letters(&every, &full);
        assert_eq!((l.get("here"), l.get("off-s"), l.get("off-d")), (Some(&'s'), None, Some(&'d')));
    }

    fn mid_turn(id: &str) -> Row {
        Row {
            id: id.into(),
            title: id.into(),
            state: status::State::Running,
            tool: "claude".into(),
            account: String::new(),
            group: String::new(),
            dir: String::new(),
            parent: String::new(),
            fork_of: String::new(),
            tmux: String::new(),
            pane: format!("%{id}"),
            attached: 0,
            conv: String::new(),
            ask: String::new(),
            ran: 0,
            active: 1,
            bg: 0,
            locked: false,
            created: 0,
            order: 0,
            tokens: Default::default(),
            idle_stopped: 0,
            context: None,
        }
    }

    #[test]
    fn a_session_in_tmux_is_shown_by_the_tmux_client_in_the_block_you_are_in_first() {
        let v = |tty: &str, block: &str, server: Option<&str>| Viewing { tty: tty.into(), block: block.into(), server: server.map(String::from) };
        let blocks: Vec<String> = ["3", "7", "9"].map(String::from).to_vec();
        let all = [v("/dev/ttys001", "3", None), v("/dev/ttys002", "7", None), v("/dev/ttys004", "9", Some("/tmp/lab.sock"))];
        let tty = |from: &str, ours: Option<&str>| viewer(&all, &blocks, from, ours).map(|c| c.tty.as_str());
        // The block you are in runs one: that one, else the first of this window's
        assert_eq!(tty("7", None), Some("/dev/ttys002"));
        assert_eq!(tty("5", None), Some("/dev/ttys001"));
        assert_eq!(tty("", None), Some("/dev/ttys001"));
        // Another daemon's block 9 isn't one of ours, though the number is in this window
        assert_eq!(tty("9", None), Some("/dev/ttys001"));
        assert_eq!(tty("3", Some("/tmp/lab.sock")), Some("/dev/ttys004"));
        // A client in a block of another window (or a terminal that isn't Tern's): none, a tab of its own opens
        assert_eq!(viewer(&[v("/dev/ttys008", "12", None)], &blocks, "3", None), None);
        assert_eq!(viewer(&[], &blocks, "3", None), None);
    }

    #[test]
    fn a_block_whose_tmux_client_shows_a_session_in_tmux_is_that_sessions() {
        let v = |tty: &str, block: &str, server: Option<&str>| Viewing { tty: tty.into(), block: block.into(), server: server.map(String::from) };
        let agent = |id: &str, sid: &str| Pane { id: id.into(), sid: sid.into(), agent: true, ..Default::default() };
        let agents = [agent("a1", "$3"), agent("b2", "$7"), agent("", "$9")];
        let clients = [v("/dev/ttys001", "12", None), v("/dev/ttys002", "14", Some("/tmp/lab.sock")), v("/dev/ttys003", "16", None)];
        // Which tmux session each client is on: ttys003 is on one aca didn't start
        let on = |tty: &str| match tty {
            "/dev/ttys001" => Some("$7".to_string()),
            "/dev/ttys002" => Some("$3".to_string()),
            "/dev/ttys003" => Some("$9".to_string()),
            _ => None,
        };
        let seen = |block: &str, ours: Option<&str>| seen_through(&clients, block, ours, on, &agents);
        assert_eq!(seen("12", None), "b2");
        // Block 14 is another daemon's: not this one's block 14
        assert_eq!(seen("14", None), "");
        assert_eq!(seen("14", Some("/tmp/lab.sock")), "a1");
        // No client in the block, or one on a tmux session that isn't aca's
        assert_eq!(seen("13", None), "");
        assert_eq!(seen("16", None), "");
    }

    #[test]
    fn a_session_running_in_tmux_keeps_its_state_and_one_running_nowhere_is_stopped() {
        let reads = Reads::open(None);
        let away: HashSet<String> = ["in-tmux".to_string()].into();
        // No Tern block for either: the one in tmux is mid-turn there, the other one's last state is stale
        assert_eq!(state_of(&mid_turn("in-tmux"), &[], &reads, &away), Attention::Running);
        assert_eq!(state_of(&mid_turn("gone"), &[], &reads, &away), Attention::Stopped);
    }

    #[test]
    fn entries_use_migrated_seen_without_legacy_ui_read() {
        let dir = std::env::temp_dir().join(format!("aca-ternui-seen-{}", paths::short_id()));
        let run_dir = dir.join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let run = aca_core::runtime::Run { state_version: aca_core::runtime::STATE_VERSION, seen: 500, ..Default::default() };
        std::fs::write(run_dir.join("sess0001.json"), serde_json::to_string(&run).unwrap()).unwrap();
        let reads = Reads::open(Some(dir.join("ui/read")));
        let got = entries(&[mid_turn("sess0001")], &[], &Pins::open(None), &reads, &HashSet::new());
        assert_eq!(got[0].seen, 500);
        assert!(!dir.join("ui/read").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn page_exposes_host_and_backend_and_groups_json_exposes_visibility_inheritance() {
        let mut reads = Reads::open(None);
        let pins = Pins::open(None);
        let away = HashSet::from(["in-tmux".to_owned()]);
        let rows = [mid_turn("in-tern"), mid_turn("in-tmux"), mid_turn("stopped-one")];
        let panes = [Pane { id: "in-tern".into(), pane: "42".into(), ..Default::default() }];
        reads.mark_read("in-tmux", 10, &|_| true).unwrap();
        let keys = letters(&BTreeMap::new(), &entries(&rows, &panes, &pins, &reads, &away));
        let data = page(&rows, &panes, &pins, &reads, &keys, "", &away);
        let by = |id: &str| data["rows"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone();
        assert_eq!((by("in-tern")["host"].as_str(), by("in-tern")["backend"].as_str()), (Some("local"), Some("tern")));
        assert_eq!((by("in-tmux")["host"].as_str(), by("in-tmux")["backend"].as_str()), (Some("local"), Some("tmux")));
        assert_eq!((by("stopped-one")["host"].as_str(), by("stopped-one")["backend"].as_str()), (Some("local"), Some("stopped")));

        // Verify groups_json visibility inheritance with an in-memory SQLite store.
        let store = Store::memory();
        store.group_create("secret", "").unwrap();
        store.group_create("secret/child", "").unwrap();
        store.group_create("public", "").unwrap();
        store.group_set_visibility("secret", aca_core::acl::Visibility::Private).unwrap();
        let gs = groups_json(&store);
        let arr = gs.as_array().unwrap();
        let g = |p: &str| arr.iter().find(|x| x["path"] == p).unwrap();
        assert_eq!((g("secret")["visibility"].as_str(), g("secret")["effective_visibility"].as_str(), g("secret")["inherited_private"].as_bool()), (Some("private"), Some("private"), Some(false)));
        assert_eq!((g("secret/child")["visibility"].as_str(), g("secret/child")["effective_visibility"].as_str(), g("secret/child")["inherited_private"].as_bool()), (Some("share"), Some("private"), Some(true)));
        assert_eq!((g("public")["visibility"].as_str(), g("public")["effective_visibility"].as_str(), g("public")["inherited_private"].as_bool()), (Some("share"), Some("share"), Some(false)));
    }
}
