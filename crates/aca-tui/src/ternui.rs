//! What aca's Tern plugin (`tern-aca`, kept outside this repository as rex-aca is) asks aca for, as `aca tern <verb>`. The plugin draws and takes keys; which
//! sessions there are, their letters, what's pinned and where a new one goes are worked out here, printed as JSON.
//!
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
//! - `aca tern trash`: restorable sessions and groups, newest first. Use `op undo --item ID` to restore one.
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
use std::path::PathBuf;

use aca_core::backend::rex::keys::LOWER;
use aca_core::backend::{self, Backend, Pane, tern, tmux};
use aca_core::config::Config;
use aca_core::paths::{self, Res};
use aca_core::status::{self, Row};
use aca_core::store::Store;
use aca_core::{adopt, session, t, tr};
use serde_json::{Value, json};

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
        json!({
            "id": r.id, "title": r.title, "part": part,
            "key": keys.get(&r.id).filter(|_| part != "rest").map(|c| c.to_string()).unwrap_or_default(),
            "state": state_of(r, panes, reads, away).name(), "pane": live_pane(panes, &r.id).map(|p| p.pane.clone()).unwrap_or_default(),
            "at": if away.contains(&r.id) { "tmux" } else { "" },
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

/// Every group in its order, with its default directory, for the sidebar (one with no session in it shows too)
fn groups_json(store: &Store) -> Value {
    let groups = store.groups().unwrap_or_default();
    Value::Array(groups.into_iter().map(|g| json!({ "path": g.path, "order": g.order, "dir": g.default_path })).collect())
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
        .map(|r| Entry {
            id: r.id.clone(),
            pin: pins.rank(&r.id),
            running: live_pane(panes, &r.id).is_some() || (away.contains(&r.id) && reads.read_at(&r.id).is_some()),
            seen: crate::reads::visited_at(&r.id, &r.id, reads).unwrap_or(0),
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
    let store = Store::open()?;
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

fn jump_json(args: &[String]) -> Res<Value> {
    let w = load()?;
    let mut reads = Reads::open(Reads::default_path());
    let visit = opt(args, "--visit").unwrap_or_default();
    let seen = session_at(&w.panes, &visit);
    if !seen.is_empty() {
        let _ = reads.mark_read(&seen, paths::now(), &|_| true);
        let _ = session::seen(&w.store, &seen);
    }
    // `here`: the session in the block the page is opened over (`--from`) or the sidebar beside (`--here`), else the one
    // just gone to
    let from = opt(args, "--from");
    let here = match from.clone().or_else(|| opt(args, "--here")) {
        Some(block) => session_at(&w.panes, &block),
        None => seen,
    };
    let pins = Pins::open(Pins::default_path());
    let before = load_letters();
    let (rows, away) = with_tmux(&w);
    let keys = letters(&before, &entries(&rows, &w.panes, &pins, &reads, &away));
    if keys != before {
        save_letters(&keys);
    }
    let mut out = page(&rows, &w.panes, &pins, &reads, &keys, &here, &away);
    out["groups"] = groups_json(&w.store);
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
    let store = Store::open()?;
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
    let store = Store::open()?;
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
        if let Some(p) = backend::tmux_agents().into_iter().find(|p| p.id == s.id) {
            let block = show_tmux(&p, from)?;
            jump::seen(&w.store, &s.id);
            return Ok(json!({ "id": s.id, "pane": block, "at": "tmux" }));
        }
        session::take(&w.store, &w.cfg, &s.id)?;
    }
    show_here(&s.id)
}

/// Verified live native Tern target identity (daemon instance, block handle, and owning process).
#[derive(Clone, Debug, PartialEq, Eq)]
struct TernTarget {
    server: Option<String>,
    pane: String,
    pid: u32,
    adopted: bool,
}

impl TernTarget {
    fn location<'a>(&'a self, id: &'a str) -> Res<backend::route::Location<'a>> {
        let session = backend::route::SessionRef::parse(id)
            .filter(|s| s.host == "local")
            .ok_or_else(|| tr!("会话 id 无效:{id}", "invalid session id: {id}"))?;
        Ok(backend::route::Location { session, kind: backend::Kind::Tern, server: self.server.as_deref(), pane: &self.pane })
    }
}

fn tern_ownership_err(id: &str) -> String {
    tr!(
        "无法确认 {id} 的 Tern 归属（实例、格子或进程不匹配）",
        "couldn't verify Tern ownership for {id} (instance, block, or process mismatch)"
    )
}

fn pid_under(kids: &aca_core::proc::Kids, root: u32, target: u32) -> bool {
    let mut todo = vec![root];
    let mut seen = HashSet::new();
    while let Some(p) = todo.pop() {
        if p == target {
            return true;
        }
        if !seen.insert(p) {
            continue;
        }
        for (c, _) in kids.get(&p).into_iter().flatten() {
            todo.push(*c);
        }
    }
    false
}

/// Verifies that `block` currently hosts the recorded runner or adopted agent process for `id`.
fn verify_tern_owner(id: &str, block: &str, state: &aca_core::runtime::BackendState) -> Res<(u32, bool)> {
    match (state.runner_pid, state.agent_pid) {
        (Some(rpid), _) => {
            let matches_runner = tern::alive(rpid)
                && aca_core::proc::image(rpid).is_some_and(|im| im.argv.windows(2).any(|w| w[0] == "tern-run" && w[1] == id));
            if !matches_runner {
                return Err(tern_ownership_err(id));
            }
            let (child, fg) = tern::block_pids(block)?;
            let in_block = child == Some(rpid) || fg == Some(rpid) || child.is_some_and(|c| pid_under(&aca_core::proc::fg_kids(), c, rpid));
            if in_block { Ok((rpid, false)) } else { Err(tern_ownership_err(id)) }
        }
        (None, Some(apid)) => {
            if !tern::alive(apid) {
                return Err(tern_ownership_err(id));
            }
            let kids = aca_core::proc::fg_kids();
            if aca_core::proc::agent_at(&kids, apid).is_none_or(|a| a.1 != apid) {
                return Err(tern_ownership_err(id));
            }
            let (child, fg) = tern::block_pids(block)?;
            let in_block = child == Some(apid) || fg == Some(apid) || child.is_some_and(|c| pid_under(&kids, c, apid));
            if in_block { Ok((apid, true)) } else { Err(tern_ownership_err(id)) }
        }
        (None, None) => Err(tern_ownership_err(id)),
    }
}

/// Verifies that `id` maps uniquely to a live Tern block on `server` and, when requested, is currently in front.
fn verify_tern_in(
    id: &str,
    server: Option<&str>,
    world: &tern::World,
    marks: &[(String, aca_core::runtime::BackendState)],
    run: &aca_core::runtime::Run,
    require_front: bool,
    verify_proc: impl FnOnce(&str, &aca_core::runtime::BackendState) -> Res<(u32, bool)>,
) -> Res<TernTarget> {
    let session = backend::route::SessionRef::parse(id)
        .filter(|s| s.host == "local")
        .ok_or_else(|| tr!("会话 id 无效:{id}", "invalid session id: {id}"))?;
    let Some(state) = run.backend.as_ref() else {
        return Err(tr!("{id} 没有运行中的 Tern 格子", "{id} has no running Tern block"));
    };
    if state.kind != tern::KIND
        || state.pane.trim().is_empty()
        || server.is_some_and(|s| s.trim().is_empty())
        || state.server.as_deref().is_some_and(|s| s.trim().is_empty())
        || state.server.as_deref() != server
    {
        return Err(tern_ownership_err(id));
    }
    let my_marks: Vec<&aca_core::runtime::BackendState> = marks.iter().filter(|(mid, _)| mid == id).map(|(_, m)| m).collect();
    if my_marks.len() != 1 || my_marks[0] != state || marks.iter().filter(|(_, m)| m.pane == state.pane).count() != 1 {
        return Err(tern_ownership_err(id));
    }
    let blocks: Vec<&tern::TernBlock> = world
        .sessions
        .iter()
        .flat_map(|s| &s.tabs)
        .flat_map(|t| &t.blocks)
        .chain(&world.detached)
        .filter(|b| b.id.to_string() == state.pane)
        .collect();
    let [block] = blocks.as_slice() else {
        return Err(tr!("Tern 格子 {} 不存在或不唯一", "Tern block {} is missing or ambiguous", state.pane));
    };
    if block.exited.is_some() {
        return Err(tr!("Tern 格子 {} 中的进程已退出", "the process in Tern block {} has exited", state.pane));
    }
    if require_front && !tern::in_front(world, &state.pane) {
        return Err(tr!("Tern 未将焦点切到格子 {}", "Tern did not bring block {} to the front", state.pane));
    }
    let (pid, adopted) = verify_proc(&state.pane, state)?;
    if pid == 0 {
        return Err(tern_ownership_err(id));
    }
    let mut panes = tern::panes_in(world, marks, &|p| p == pid || tern::alive(p));
    let Some(pane) = panes.iter_mut().find(|p| p.pane == state.pane && p.id == id) else {
        return Err(tern_ownership_err(id));
    };
    pane.pid = pid;
    pane.dead = false;
    let probe = backend::route::Probe { host: session.host, kind: tern::KIND, server, panes: Some(&panes) };
    match backend::route::locate(session, Some(state), &[probe]) {
        backend::route::Owner::Live(loc) if loc.kind == backend::Kind::Tern && loc.server == server && loc.pane == state.pane.as_str() => {
            Ok(TernTarget { server: server.map(str::to_owned), pane: state.pane.clone(), pid, adopted })
        }
        _ => Err(tern_ownership_err(id)),
    }
}

fn probe_tern(id: &str, require_front: bool) -> Res<(TernTarget, aca_core::runtime::Run)> {
    let server = tern::server();
    let world = tern::try_world()?;
    let run = aca_core::runtime::try_load(id)?;
    let marks = tern::marks();
    let target = verify_tern_in(id, server.as_deref(), &world, &marks, &run, require_front, |block, state| {
        verify_tern_owner(id, block, state)
    })?;
    Ok((target, run))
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
    let now = paths::now();
    let note_migrated_seen = || -> Res<()> {
        aca_core::runtime::try_update(id, |r| {
            if r.is_migrated() && r.run_gen == before.run_gen && r.mark_rev == before.mark_rev {
                r.seen = r.seen.max(now);
            }
        })
        .map(drop)
    };
    let confirm_migrated = |view: &mut backend::route::Viewport| -> Res<()> {
        match aca_core::marks::confirm(view, receipt, observed) {
            Ok(true) => note_migrated_seen(),
            Ok(false) => {
                view.cancel(&receipt.ticket);
                Ok(())
            }
            Err(e) => {
                view.cancel(&receipt.ticket);
                Err(e)
            }
        }
    };
    if after_probe.is_migrated() {
        return confirm_migrated(view);
    }
    // Legacy unmigrated runtime state (`state_version == 0`): update `run.seen` and `ui/read` only if still
    // unmigrated and neither restarted, manually marked, nor updated with a newer event during focus.
    let unchanged = |r: &aca_core::runtime::Run| {
        r.run_gen == before.run_gen && r.mark_rev == before.mark_rev && r.event_seq == before.event_seq && r.done == before.done
    };
    let (_, updated) = match aca_core::runtime::try_update(id, |r| {
        if !r.is_migrated() && unchanged(r) {
            r.seen = r.seen.max(now);
        }
    }) {
        Ok(v) => v,
        Err(e) => {
            view.cancel(&receipt.ticket);
            return Err(e);
        }
    };
    if updated.is_migrated() {
        return confirm_migrated(view);
    }
    if !unchanged(&updated) {
        view.cancel(&receipt.ticket);
        return Ok(());
    }
    if view.confirm(&receipt.ticket, observed) {
        let mut reads = Reads::open(Reads::default_path());
        reads.mark_read(id, now, &|_| true).map_err(|e| tr!("无法保存已读记录:{e}", "failed to save read marks: {e}"))?;
    } else {
        view.cancel(&receipt.ticket);
    }
    Ok(())
}

/// Has Tern show the block session `id` runs in here, acknowledging the visit only after verified arrival.
fn show_here(id: &str) -> Res<Value> {
    if backend::get().kind() != tern::KIND {
        return Err(t!("当前后端不是 Tern", "the current backend is not Tern").into());
    }
    let (expected, _) = probe_tern(id, false)?;
    let expected_loc = expected.location(id)?;
    let before_run = aca_core::runtime::try_load(id)?;
    let mut view = backend::route::Viewport::new(expected.server.as_deref().unwrap_or(tern::KIND));
    let receipt = aca_core::marks::request(&mut view, expected_loc)?;
    if let Err(e) = tern::try_focus(&expected.pane) {
        view.cancel(&receipt.ticket);
        return Err(tr!("无法切到 Tern 格子 {}: {}", "couldn't focus Tern block {}: {}", expected.pane, e));
    }
    let (observed, after_run) = match probe_tern(id, true) {
        Ok(got) => got,
        Err(e) => {
            view.cancel(&receipt.ticket);
            return Err(e);
        }
    };
    if observed != expected {
        view.cancel(&receipt.ticket);
        return Err(tr!("切换过程中 {id} 的 Tern 归属发生变化", "Tern ownership for {id} changed during focus"));
    }
    let observed_loc = match observed.location(id) {
        Ok(loc) => loc,
        Err(e) => {
            view.cancel(&receipt.ticket);
            return Err(e);
        }
    };
    confirm_tern_visit(id, &mut view, &receipt, observed_loc, &before_run, &after_run)?;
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

/// Shows pane `p` of a session that runs in tmux, nothing restarted: a block of this window that runs a tmux client
/// switches it there, else a new tab attaches. Returns the block
fn show_tmux(p: &Pane, from: &str) -> Res<String> {
    let world = tern::world();
    let all = viewings();
    let to = backend::Target { session: &p.sid, pane: Some(&p.pane) };
    if let Some(v) = viewer(&all, &tern::blocks(&world), from, tern::server().as_deref()) {
        tmux::Tmux.go(&to, &backend::Viewer { client: Some(&v.tty), ..Default::default() })?;
        backend::get().focus(&v.block);
        return Ok(v.block.clone());
    }
    let block = tern::open_tab(&world, Some(from).filter(|f| !f.is_empty()), &tern::shell_line(&tmux::attach_words(&p.pane)))?;
    backend::get().focus(&block);
    Ok(block)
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

fn trash_list() -> Value {
    use crate::trash::Trash;
    let items = Trash::open(Trash::default_path()).items(paths::now());
    Value::Array(items.iter().map(|i| json!({ "id": i.id, "label": i.name(), "at": i.at, "count": i.taken() })).collect())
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
    let s = Store::open()?.get(id)?;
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
    v["title"] = json!(Store::open()?.get(v["id"].as_str().unwrap_or_default()).map(|s| s.title).unwrap_or_default());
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

/// What the sidebar does to a session or a group, done as aca's own interface does it ([`ops::run`]): `rename --id ID --to
/// TITLE`, `read|unread --id ID`, `move --id ID --to GROUP`, `stop --id ID`, `restart --id ID`, `rm --id ID` (to the trash), `order --id ID --by ID
/// [--after]`, `group-new --group G`, `group-edit --group G --to NAME [--dir DIR]`, `group-rm --group G` (to the trash, with
/// its subgroups and sessions), `group-order --group G --by G [--after]`, and `undo --item ITEM` (brings a trash entry back).
/// Prints `msg`, what was done, and for what went to the trash `undo`, its entry for `undo --item`
fn op(args: &[String]) -> Res<Value> {
    use crate::groups::Act;
    use crate::ops::{Job, Outcome, Target};
    use crate::trash::Trash;
    let (verb, rest) = args.split_first().map(|(v, r)| (v.as_str(), r)).unwrap_or(("", &[]));
    let need = |name: &str| opt(rest, name).ok_or_else(|| tr!("需要 {name}", "needs {name}"));
    let after = rest.iter().any(|a| a == "--after");
    let profile = crate::data::REGISTERED.to_string();
    // Older sidebar callers do not pass an owner. Resolve again before stopping or archiving.
    if matches!(verb, "stop" | "restart" | "rm") && backend::get().kind() == tern::KIND {
        let id = Store::open()?.get(&need("--id")?)?.id;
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
            let store = Store::open()?;
            let from = store.get(&t.id)?.group;
            let groups = store.groups().unwrap_or_default().into_iter().map(|g| g.path).collect();
            Job::Move { t, from, to: need("--to")?, groups, home: String::new() }
        }
        "stop" => {
            let t = target()?;
            if backend::find(&t.id).is_none_or(|p| p.dead) {
                return Err(t!("会话已停止或已移走", "session stopped or moved").into());
            }
            Job::Stop { t }
        }
        "restart" => Job::Restart { t: target()?, force: false },
        "rm" => Job::Remove { t: target()?, pane: None },
        "order" => Job::Order { t: target()?, by: need("--by")?, after },
        "group-new" => Job::Group(Act::Create { group: need("--group")? }),
        "group-edit" => {
            let group = need("--group")?;
            let groups = Store::open()?.groups()?;
            let was = groups.iter().find(|g| g.path == group).map(|g| g.default_path.clone()).unwrap_or_default();
            let dir = match rest.iter().any(|a| a == "--dir") {
                true => Some((was.clone(), home_given(&groups, &group, &was, &opt(rest, "--dir").unwrap_or_default())?)),
                false => None,
            };
            Job::Group(Act::Edit { profile: profile.clone(), group, to: need("--to")?, dir })
        }
        "group-rm" => {
            let group = need("--group")?;
            // Refuse before touching any sibling if this window cannot archive the whole group.
            let away = backend::in_tmux();
            if Store::open()?.sessions(false)?.iter().any(|s| crate::groups::within(&s.group, &group) && away.contains(&s.id)) {
                return Err(t!("请先停止这个分组里的 tmux 对话", "stop this group's tmux sessions first").into());
            }
            Job::Group(Act::Delete { profile: profile.clone(), group })
        }
        "group-order" => Job::GroupOrder { group: need("--group")?, by: need("--by")?, after },
        "undo" => {
            let id = need("--item")?;
            let item = Trash::open(Trash::default_path())
                .get(&id)
                .filter(|item| !item.expired(paths::now()))
                .cloned()
                .ok_or_else(|| tr!("回收站里没有 {id}", "no {id} in the trash"))?;
            Job::Restore { item: Box::new(item), start: vec![] }
        }
        _ => {
            return Err(tr!(
                "aca tern op rename | move | read | unread | stop | restart | rm | order | group-new | group-edit | group-rm | group-order | undo",
                "aca tern op rename | move | read | unread | stop | restart | rm | order | group-new | group-edit | group-rm | group-order | undo"
            ));
        }
    };
    match crate::ops::run(&job) {
        Outcome::Done(msg) | Outcome::Made { msg, .. } | Outcome::Handed { msg, .. } => {
            if let Job::Restore { item, .. } = &job {
                let _ = Trash::open(Trash::default_path()).forget(&item.id);
            }
            Ok(json!({ "msg": msg }))
        }
        // Gone to the trash, as d does in aca's interface: kept there so it can come back
        Outcome::Binned { msg, item } => {
            let undo = item.id.clone();
            Trash::open(Trash::default_path()).add(*item).map_err(|e| tr!("已删除,但未能记入回收站:{e}", "deleted, but the trash didn't record it: {e}"))?;
            Ok(json!({ "msg": msg, "undo": undo }))
        }
        Outcome::Failed(e) => Err(e),
        Outcome::Many(_) => Ok(json!({ "msg": "" })),
    }
}

/// `aca tern <verb> …`: prints what the verb gives as one line of JSON; an error goes to standard error, status 1
pub fn run(args: &[String]) -> i32 {
    let (verb, rest) = args.split_first().map(|(v, r)| (v.as_str(), r)).unwrap_or(("", &[]));
    let worker = backend::get().kind() == tmux::Tmux.kind()
        && (matches!(verb, "info" | "diff" | "reply")
            || (verb == "op" && matches!(rest.first().map(String::as_str), Some("stop" | "restart" | "rm"))));
    if backend::get().kind() != tern::KIND && !worker {
        eprintln!("{}", tr!("aca tern 只在 Tern 后端下用(ACA_BACKEND=tern)", "aca tern works only on the Tern backend (ACA_BACKEND=tern)"));
        return 1;
    }
    let out = match verb {
        "jump" => jump_json(rest),
        "next" => next(rest),
        "trash" => Ok(trash_list()),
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
        _ => Err(tr!(
            "aca tern jump | next | trash | info <id> | reply <id> | diff <id> | go <id> [--from <格子>] | hop <id> | take <id>… | take --all | menu | accounts [move ID up|down] | ime | new <TOOL[:ACCOUNT]> | pin | adopt | ref | cite <id> --into <格子> | handoff [--to …] | switch [--to …] | op …",
            "aca tern jump | next | trash | info <id> | reply <id> | diff <id> | go <id> [--from <block>] | hop <id> | take <id>… | take --all | menu | accounts [move ID up|down] | ime | new <TOOL[:ACCOUNT]> | pin | adopt | ref | cite <id> --into <block> | handoff [--to …] | switch [--to …] | op …"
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
    fn tern_focus_verification_checks_front_instance_block_and_ownership() {
        let state = aca_core::runtime::BackendState {
            kind: tern::KIND.into(),
            pane: "20".into(),
            runner_pid: Some(4242),
            agent_pid: None,
            server: Some("/tmp/lab.sock".into()),
        };
        let run = aca_core::runtime::Run { backend: Some(state.clone()), ..Default::default() };
        let marks = vec![("targ1234".to_string(), state.clone())];
        let mut world = tern::World {
            sessions: vec![tern::TernSession {
                id: 1,
                name: Some("focus".into()),
                shown: true,
                tabs: vec![
                    tern::TernTab {
                        id: 2,
                        number: 1,
                        shown: true,
                        blocks: vec![tern::TernBlock { id: 10, focused: true, ..Default::default() }],
                        ..Default::default()
                    },
                    tern::TernTab {
                        id: 3,
                        number: 2,
                        shown: false,
                        blocks: vec![tern::TernBlock { id: 20, focused: true, ..Default::default() }],
                        ..Default::default()
                    },
                ],
            }],
            detached: vec![],
        };
        let ok_proc = |_: &str, _: &aca_core::runtime::BackendState| Ok((4242, false));

        // Pre-focus accepts a live non-front block on the matching instance; post-focus rejects it until in front.
        let want = TernTarget { server: Some("/tmp/lab.sock".into()), pane: "20".into(), pid: 4242, adopted: false };
        assert_eq!(verify_tern_in("targ1234", Some("/tmp/lab.sock"), &world, &marks, &run, false, ok_proc), Ok(want.clone()));
        assert!(verify_tern_in("targ1234", Some("/tmp/lab.sock"), &world, &marks, &run, true, ok_proc).is_err());
        assert!(verify_tern_in("targ1234", Some("/tmp/other.sock"), &world, &marks, &run, false, ok_proc).is_err());
        let dup_marks = vec![("targ1234".to_string(), state.clone()), ("peer5678".to_string(), state)];
        assert!(verify_tern_in("targ1234", Some("/tmp/lab.sock"), &world, &dup_marks, &run, false, ok_proc).is_err());

        // Switching the target tab to the front satisfies arrival; exited, detached, or vanished blocks fail.
        world.sessions[0].tabs[0].shown = false;
        world.sessions[0].tabs[1].shown = true;
        assert_eq!(verify_tern_in("targ1234", Some("/tmp/lab.sock"), &world, &marks, &run, true, ok_proc), Ok(want));

        let mut exited = world.clone();
        exited.sessions[0].tabs[1].blocks[0].exited = Some(0);
        assert!(verify_tern_in("targ1234", Some("/tmp/lab.sock"), &exited, &marks, &run, true, ok_proc).is_err());

        let mut detached = world.clone();
        let blk = detached.sessions[0].tabs[1].blocks.remove(0);
        detached.detached.push(blk);
        assert!(verify_tern_in("targ1234", Some("/tmp/lab.sock"), &detached, &marks, &run, true, ok_proc).is_err());

        let mut lost = world;
        lost.sessions[0].tabs[1].blocks.clear();
        assert!(verify_tern_in("targ1234", Some("/tmp/lab.sock"), &lost, &marks, &run, true, ok_proc).is_err());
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
}
