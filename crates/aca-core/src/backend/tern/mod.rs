//! The Tern backend: the Tern terminal holds the sessions, aca keeps records on top.
//!
//! How aca's sessions sit in Tern: one aca session is one tab, its agent in a block whose program is `aca tern-run <id>`
//! ([`crate::tern_run`]) itself, with no shell under it. Tern keeps no marks of ours, so which block is whose is in aca's own
//! state: `Run.backend` ([`BackendState`]) holds the block, the pid of the `tern-run` in it and the daemon it's on. A pane's
//! pid and whether it's dead go by that pid ([`panes_in`]). Tern's sessions are groups of tabs: a session in an aca group
//! opens in the Tern session named after the group (made on first use), one in no group in the Tern session of the terminal
//! this process runs in (`$TERN_PANE`), else in the one its window shows.
//!
//! Everything goes through the `tern` command line (`tern inspect --json`, `tern new tab`, `tern send`, `tern capture`,
//! `tern focus`, `tern rename`, `tern close`): about 20 ms a call. It talks to the daemon `TERN_DAEMON_SOCKET` names, else
//! Tern's own, and never starts one: with no Tern running there are no panes.
//!
//! Restarting in place (`aca restart`, another account with `--as`) keeps the tab: the runner stays the block's program and
//! starts the next agent itself ([`again`]). A session whose runner is gone gets a new tab in the Tern session the old one
//! was in.
//!
//! An agent started by hand (typed into a shell block, or a block Tern opened with it) can be adopted as it runs (`aca
//! adopt`, [`Backend::mark`]): its block and the agent's own process go into the session's state instead of a runner's,
//! and the session runs there while that process lives. It has no runner to wait in its block, so it starts again in a new
//! tab (as one whose runner is gone); the block it was in is left to what it was typed into, and only one whose program
//! has ended too is closed (also when the session is deleted).
//!
//! Not here yet: moving a running tab to another group's Tern session (`tern move` can't), splits and popups
//! ([`Backend::open`]).

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{Attention, Backend, Going, Here, Key, New, Pane, Paste, PasteError, SessionInfo, Shot, Spawn, Target, Unmark, Viewer};
use crate::paths::{self, Res};
use crate::runtime::{self, BackendState};
use crate::tr;

pub mod again;
pub mod tag;

/// The Tern backend
pub struct Tern;

/// The kind written into `Run.backend`
pub const KIND: &str = "tern";
/// How long [`Backend::create`] waits for `aca tern-run` to say it's up
const UP_WITHIN: Duration = Duration::from_secs(15);
/// The most text one paste carries: it goes as one argument of `tern send` (macOS takes about 1 MB of arguments in all)
const PASTE_AT_MOST: usize = 512 * 1024;

/// What Tern has, as `tern inspect --json` prints it: the sessions of one window, their tabs and the blocks in them
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct World {
    pub sessions: Vec<TernSession>,
    /// Blocks that are in no tab right now: parked ones, and one another block was opened over (it comes back to its tab
    /// when that closes). Their programs run on
    pub detached: Vec<TernBlock>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct TernSession {
    pub id: u64,
    pub name: Option<String>,
    /// The one its window shows
    pub shown: bool,
    pub tabs: Vec<TernTab>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct TernTab {
    pub id: u64,
    /// Its place among the session's tabs, from 1
    pub number: u32,
    /// The name it was given (`tern rename`); None = it shows its program's title
    pub name: Option<String>,
    pub shown: bool,
    pub blocks: Vec<TernBlock>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct TernBlock {
    pub id: u64,
    /// The terminal title the program set
    pub title: String,
    pub cwd: Option<String>,
    pub program: Option<String>,
    /// The command line it was opened with (`tern new tab -- …`); None = a shell
    pub command: Option<String>,
    pub rows: u32,
    /// Its program's exit status, once it has exited and the block stays to be read
    pub exited: Option<i32>,
    /// The block focused in its tab
    pub focused: bool,
    /// Non-terminal viewer blocks reported by `tern inspect --json` (file preview, embedded browser, git panel).
    pub file: Option<serde_json::Value>,
    pub browser: Option<serde_json::Value>,
    pub git: Option<serde_json::Value>,
    pub live: Option<bool>,
}

impl TernBlock {
    /// Non-terminal viewer block (file preview, embedded browser, git view): holds no running shell or agent.
    pub fn is_auxiliary(&self) -> bool {
        (self.file.is_some() || self.browser.is_some() || self.git.is_some())
            && self.command.is_none()
            && self.program.as_deref().unwrap_or("").is_empty()
    }
}

impl TernSession {
    fn label(&self) -> &str {
        self.name.as_deref().unwrap_or("")
    }
}

impl TernTab {
    fn label(&self) -> &str {
        self.name.as_deref().unwrap_or("")
    }

    fn handle(&self) -> String {
        tab_handle(self.id)
    }
}

/// A tab's handle: tabs and blocks are both plain numbers in Tern, so a tab's says which it is
fn tab_handle(id: u64) -> String {
    format!("tab:{id}")
}

/// What stands for the tab of a block that is in none ([`World::detached`]): the block itself
fn alone_handle(block: u64) -> String {
    format!("block:{block}")
}

/// The `tern` program: the one whose terminal this is (`$TERN_EXE`), on PATH, or the Mac app's
fn tern_bin() -> PathBuf {
    let own = std::env::var_os("TERN_EXE").map(PathBuf::from).filter(|p| p.is_file());
    let on_path = || {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path).map(|d| d.join("tern")).find(|f| f.is_file())
    };
    let app = || {
        let p = PathBuf::from("/Applications/Tern.app/Contents/MacOS/tern");
        p.is_file().then_some(p)
    };
    own.or_else(on_path).or_else(app).unwrap_or_else(|| PathBuf::from("tern"))
}

/// Whether there's a `tern` program to run
pub fn available() -> bool {
    let p = tern_bin();
    p.is_absolute() && p.is_file()
}

/// The daemon to talk to when it isn't Tern's own: `TERN_DAEMON_SOCKET`, which `tern` reads itself and the terminals of
/// such a daemon carry. None = Tern's own
pub fn server() -> Option<String> {
    std::env::var("TERN_DAEMON_SOCKET").ok().filter(|v| !v.is_empty())
}

/// Explicit Tern window key from `TERN_WINDOW_KEY`, preserving `""` (Tern's first window key).
/// Returns `None` when `TERN_WINDOW_KEY` is unset.
pub fn window() -> Option<String> {
    std::env::var("TERN_WINDOW_KEY").ok()
}

/// Viewport client identity for local Tern receipts: daemon identity plus explicit window key when set.
/// Window identity stays strictly scoped to viewports and is never mixed into daemon ownership records.
pub fn viewport_key(server: Option<&str>, window: Option<&str>) -> String {
    match window {
        Some(win) => format!(
            "tern:server={};window={}",
            serde_json::to_string(&server).unwrap_or_default(),
            serde_json::to_string(win).unwrap_or_default()
        ),
        None => server.unwrap_or(KIND).to_string(),
    }
}

fn inspect_args(window: Option<&str>) -> Vec<String> {
    let mut args = vec!["inspect".into(), "--json".into()];
    if let Some(win) = window {
        args.extend(["--window".into(), win.into()]);
    }
    args
}

fn focus_args(block: &str, window: Option<&str>) -> Vec<String> {
    let mut args = vec!["focus".into(), block.into()];
    if let Some(win) = window {
        args.extend(["--window".into(), win.into()]);
    }
    args
}

fn close_args(block: &str, window: Option<&str>) -> Vec<String> {
    let mut args = vec!["close".into(), block.into()];
    if let Some(win) = window {
        args.extend(["--window".into(), win.into()]);
    }
    args
}

/// Runs `tern` with these arguments; its output, or its message
fn call<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Res<String> {
    let mut cmd = Command::new(tern_bin());
    // When `TERN_WINDOW_KEY` is explicitly set, prevent an inherited `TERN_PANE` from taking precedence in `tern`.
    if window().is_some() {
        cmd.env_remove("TERN_PANE");
    }
    let o = cmd.args(args).stdin(Stdio::null()).output().map_err(|e| tr!("无法运行 tern:{e}", "can't run tern: {e}"))?;
    if !o.status.success() {
        let msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
        return Err(if msg.is_empty() { tr!("tern 退出码 {}", "tern exited with {}", o.status.code().unwrap_or(-1)) } else { msg });
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Everything Tern has now; empty when no Tern runs or `tern` isn't there
pub fn world() -> World {
    try_world().unwrap_or_default()
}

/// Everything Tern has now, or why it can't be read
pub fn try_world() -> Res<World> {
    let out = call(&inspect_args(window().as_deref()))?;
    serde_json::from_str(&out).map_err(|e| tr!("tern 给出的会话列表无法读取:{}", "can't read the sessions tern gave: {}", e))
}

/// Focuses `block` in Tern and returns any error from `tern focus`.
pub fn try_focus(block: &str) -> Res<()> {
    call(&focus_args(block, window().as_deref())).map(drop)
}

/// The Tern blocks aca sessions run in on this daemon, from their state files: (session id, where)
pub fn marks() -> Vec<(String, BackendState)> {
    marks_in(&paths::state_dir().join("run"), server().as_deref())
}

/// [`marks`] from the state files in `dir`, for the daemon `server` (None: Tern's own)
fn marks_in(dir: &std::path::Path, server: Option<&str>) -> Vec<(String, BackendState)> {
    #[derive(Deserialize)]
    struct Only {
        #[serde(default)]
        backend: Option<BackendState>,
    }
    let Ok(dir) = std::fs::read_dir(dir) else { return vec![] };
    let mut out = vec![];
    for e in dir.flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else { continue };
        let Some(b) = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Only>(&t).ok()).and_then(|o| o.backend)
        else {
            continue;
        };
        // Block ids are per daemon: one recorded on another daemon is another block
        if b.kind == KIND && !b.pane.is_empty() && b.server.as_deref().filter(|s| !s.is_empty()) == server {
            out.push((id, b));
        }
    }
    out
}

pub use super::rex::alive;

/// The working directory of the program in the foreground of `block` (`tern process`), else of the block's first program
pub fn cwd_of(block: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(&call(&["process", block, "--json"]).ok()?).ok()?;
    let dir = |who: &str| v[who]["cwd"].as_str().filter(|d| !d.is_empty()).map(String::from);
    dir("foreground").or_else(|| dir("child"))
}

/// The root (`child`) and foreground process pids of `block` (`tern process <block> --json`).
pub fn block_pids(block: &str) -> Res<(Option<u32>, Option<u32>)> {
    let out = call(&["process", block, "--json"])?;
    let v: serde_json::Value =
        serde_json::from_str(&out).map_err(|e| tr!("tern 给出的进程信息无法读取:{e}", "can't read the process info tern gave: {e}"))?;
    let pid = |who: &str| v[who]["pid"].as_u64().and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0);
    Ok((pid("child"), pid("foreground")))
}

/// The pid of the program `block` was opened with (`tern process`): its shell, or what it runs in place of one
fn program_of_block(block: &str) -> Option<u32> {
    block_pids(block).ok()?.0
}

/// The blocks an agent was adopted in ([`BackendState::agent_pid`]), from `marks`
fn adopted_in(marks: &[(String, BackendState)]) -> Vec<String> {
    marks.iter().filter(|(_, m)| m.agent_pid.is_some()).map(|(_, m)| m.pane.clone()).collect()
}

/// Block `block` is present in `world` (whether still running or already exited)
fn block_exists(world: &World, block: &str) -> bool {
    let tabs = world.sessions.iter().flat_map(|s| &s.tabs).flat_map(|t| &t.blocks);
    tabs.chain(&world.detached).any(|b| b.id.to_string() == block)
}

/// Tab `sid` (`"tab:<id>"`) is present in `world`.
fn tab_exists(world: &World, sid: &str) -> bool {
    !sid.is_empty() && world.sessions.iter().flat_map(|s| &s.tabs).any(|t| t.handle() == sid)
}

/// Orders `blocks` so `self_pane` (if present) is closed last.
fn order_self_last(blocks: Vec<String>, self_pane: Option<&str>) -> Vec<String> {
    let Some(sp) = self_pane else { return blocks };
    let mut had_self = false;
    let mut out = Vec::with_capacity(blocks.len());
    for b in blocks {
        if b == sp {
            had_self = true;
        } else {
            out.push(b);
        }
    }
    if had_self {
        out.push(sp.to_string());
    }
    out
}

/// Closes one Tern block, passing `--window` when set and tolerating the race where Tern already auto-closed it.
fn close_block(block: &str) -> Res<()> {
    match call(&close_args(block, window().as_deref())) {
        Ok(_) => Ok(()),
        Err(e) => {
            if try_world().is_ok_and(|w| !block_exists(&w, block)) {
                Ok(())
            } else {
                Err(e)
            }
        }
    }
}

/// Unified block selection for closing an aca-owned Tern tab (`owner = Some(id)`) or a tab handle (`owner = None`).
/// - If `owner` is adopted, or the tab has an adopted block / another aca session: closes only closable owned block(s).
/// - Otherwise closes every block in the tab (agent, split shells, file/browser/git viewers), ordering `self_pane` last.
fn tab_blocks_to_close(
    w: &World,
    marks: &[(String, BackendState)],
    owner: Option<&str>,
    sid: &str,
    pane: &str,
    self_pane: Option<&str>,
    program: &dyn Fn(&str) -> Option<u32>,
) -> Vec<String> {
    let single = |target: &str| {
        if target.is_empty() || !block_exists(w, target) {
            return vec![];
        }
        closable(w, marks, [target], program).into_iter().map(String::from).collect()
    };
    if let Some(id) = owner
        && marks.iter().any(|(mid, m)| mid == id && m.agent_pid.is_some())
    {
        return single(pane);
    }
    let tab = w.sessions.iter().flat_map(|s| &s.tabs).find(|t| {
        (!sid.is_empty() && t.handle() == sid) || (!pane.is_empty() && t.blocks.iter().any(|b| b.id.to_string() == pane))
    });
    let Some(t) = tab else {
        let fallback = if !pane.is_empty() { pane } else { sid.strip_prefix("block:").unwrap_or(sid) };
        return single(fallback);
    };
    let ids: Vec<String> = t.blocks.iter().map(|b| b.id.to_string()).collect();
    match owner {
        Some(id) => {
            let shared_or_adopted =
                marks.iter().any(|(other, m)| ids.iter().any(|b| b == &m.pane) && (other != id || m.agent_pid.is_some()));
            if shared_or_adopted {
                return single(pane);
            }
            order_self_last(ids, self_pane)
        }
        None => {
            let adopted = adopted_in(marks);
            let blocks: Vec<&str> = match ids.iter().any(|b| adopted.contains(b)) {
                true => ids.iter().map(String::as_str).filter(|b| adopted.iter().any(|a| a == b)).collect(),
                false => ids.iter().map(String::as_str).collect(),
            };
            let allowed: Vec<String> = closable(w, marks, blocks, program).into_iter().map(String::from).collect();
            order_self_last(allowed, self_pane)
        }
    }
}

/// Closes an aca-owned Tern tab (or tab handle when `owner` is `None`).
fn close_tab_for(owner: Option<&str>, sid: &str, pane: &str) -> Res<()> {
    let w = try_world()?;
    let marks = marks();
    let self_pane = std::env::var("TERN_PANE").ok().filter(|b| !b.is_empty());
    for b in tab_blocks_to_close(&w, &marks, owner, sid, pane, self_pane.as_deref(), &program_of_block) {
        close_block(&b)?;
    }
    Ok(())
}

/// Block `block` is there and its program hasn't exited
fn block_runs(world: &World, block: &str) -> bool {
    let tabs = world.sessions.iter().flat_map(|s| &s.tabs).flat_map(|t| &t.blocks);
    tabs.chain(&world.detached).any(|b| b.id.to_string() == block && b.exited.is_none())
}

/// What closing `blocks` leaves alone: a block an agent was adopted in whose own program is something else that still runs,
/// the shell it was typed into (aca closes only what it opened, and what has ended). `program` gives a block's program
/// ([`program_of_block`]): one that is the agent itself goes with it, even before Tern has seen it exit
fn closable<'a>(
    world: &World,
    marks: &[(String, BackendState)],
    blocks: impl IntoIterator<Item = &'a str>,
    program: &dyn Fn(&str) -> Option<u32>,
) -> Vec<&'a str> {
    let left = |b: &str| {
        let Some(agent) = marks.iter().find(|(_, m)| m.pane == b).and_then(|(_, m)| m.agent_pid) else { return false };
        block_runs(world, b) && program(b).is_some_and(|p| p != agent && alive(p))
    };
    blocks.into_iter().filter(|b| !left(b)).collect()
}

/// The name of the program a block was opened with: the first word of its command line, else its program
fn program_of(b: &TernBlock) -> String {
    let name = |w: &str| w.trim_matches('\'').rsplit('/').next().unwrap_or("").to_string();
    let words = b.command.as_deref().into_iter().flat_map(|c| c.split_whitespace());
    let own = words.map(name).find(|w| !w.is_empty() && w != "exec" && w != "env" && !w.contains('='));
    own.unwrap_or_else(|| name(b.program.as_deref().unwrap_or("")))
}

/// Every block as a pane. A block an aca session runs in (`marks`) gets that session's id, and its pid is the runner recorded
/// there (the agent's own process, for one adopted where it ran) while `alive` says it runs and Tern says the block's
/// program hasn't exited; else the pane is dead (pid 0). Other
/// blocks have no pid (Tern doesn't list them with one) and are dead once their program exited. A session whose block isn't
/// in Tern any more has no pane at all. A block in no tab (parked, or with another block opened over it) is a pane as well:
/// its program runs on, so the session in it does; it stands alone, with a handle of its own for its tab
pub fn panes_in(world: &World, marks: &[(String, BackendState)], alive: &dyn Fn(u32) -> bool) -> Vec<Pane> {
    let pane = |b: &TernBlock| {
        let handle = b.id.to_string();
        let (id, pid, dead) = match marks.iter().find(|(_, m)| m.pane == handle) {
            Some((id, m)) => {
                let live = m.runner_pid.or(m.agent_pid).filter(|&p| b.exited.is_none() && alive(p));
                (id.clone(), live.unwrap_or(0), live.is_none())
            }
            None => (String::new(), 0, b.exited.is_some()),
        };
        // An aca session's agent has its tool's word before its titles (see [`tag`]): read back without it
        let title = if id.is_empty() { b.title.clone() } else { tag::bare(&b.title).to_string() };
        Pane {
            agent: !id.is_empty(),
            id,
            sid: alone_handle(b.id),
            space: String::new(),
            session: String::new(),
            pane: handle,
            pid,
            cmd: program_of(b),
            dead,
            window: 0,
            index: 0,
            path: b.cwd.clone().unwrap_or_default(),
            win_panes: 1,
            win_name: String::new(),
            title,
            seen: Attention::default(),
        }
    };
    let mut out = vec![];
    for s in &world.sessions {
        for t in &s.tabs {
            let terminal_blocks: Vec<&TernBlock> = t.blocks.iter().filter(|b| !b.is_auxiliary()).collect();
            let win_panes = terminal_blocks.len() as u32;
            for (i, b) in terminal_blocks.into_iter().enumerate() {
                out.push(Pane {
                    sid: t.handle(),
                    space: s.id.to_string(),
                    session: t.label().to_string(),
                    window: t.number.saturating_sub(1),
                    index: i as u32,
                    win_panes,
                    win_name: t.label().to_string(),
                    ..pane(b)
                });
            }
        }
    }
    out.extend(world.detached.iter().filter(|b| !b.is_auxiliary()).map(pane));
    out
}

/// One pane by its handle: a block id, or a tab's handle for the block focused in that tab (the handle of a block in no
/// tab: that block)
pub fn pane_in(world: &World, panes: &[Pane], at: &str) -> Option<Pane> {
    if let Some(p) = panes.iter().find(|p| p.pane == at) {
        return Some(p.clone());
    }
    let tab = world.sessions.iter().flat_map(|s| &s.tabs).find(|t| t.handle() == at);
    let focused = tab.and_then(|t| t.blocks.iter().find(|b| b.focused)).map(|b| b.id.to_string());
    let in_focus = panes.iter().find(|p| Some(&p.pane) == focused.as_ref());
    in_focus.or_else(|| panes.iter().find(|p| p.sid == at)).cloned()
}

/// Rows for [`Backend::sessions`]: one per tab (an aca session is a tab)
pub fn sessions_in(world: &World, panes: &[Pane]) -> Vec<SessionInfo> {
    let mut out = vec![];
    for t in world.sessions.iter().flat_map(|s| &s.tabs) {
        let at = t.handle();
        let mine: Vec<&Pane> = panes.iter().filter(|p| p.sid == at).collect();
        let focused = t.blocks.iter().find(|b| b.focused).map(|b| b.id.to_string());
        let current = mine.iter().find(|p| Some(&p.pane) == focused.as_ref()).or(mine.first());
        let tag = mine.iter().find(|p| p.agent).map(|p| p.id.clone()).unwrap_or_default();
        out.push(SessionInfo {
            id: at,
            name: t.label().to_string(),
            tag,
            cmd: current.map(|p| p.cmd.clone()).unwrap_or_default(),
            path: current.map(|p| p.path.clone()).unwrap_or_default(),
        });
    }
    out
}

/// What a new session's runner runs: written by [`Backend::create`] for `aca tern-run` to take, so the agent starts the way
/// the session layer prepared it (fresh, with its opening message), not worked out again
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Spawned {
    pub dir: String,
    pub env: Vec<(String, String)>,
    pub argv: Vec<String>,
}

fn spawn_file(id: &str) -> PathBuf {
    paths::state_dir().join("tern").join(format!("{id}.json"))
}

/// Leaves what to run for this session's runner (readable only by us: the environment can hold an account's keys)
pub fn leave_spawn(id: &str, s: &Spawned) -> Res<()> {
    let path = spawn_file(id);
    paths::write_private(&path, &serde_json::to_string(s).unwrap_or_default()).map_err(|e| e.to_string())
}

/// Takes what [`leave_spawn`] left (it's gone afterwards); None = nothing left, work it out afresh
pub fn take_spawn(id: &str) -> Option<Spawned> {
    let path = spawn_file(id);
    let text = std::fs::read_to_string(&path).ok();
    let _ = std::fs::remove_file(&path);
    serde_json::from_str(&text?).ok()
}

/// Whether something is left for this session's runner to start ([`leave_spawn`])
pub fn spawn_left(id: &str) -> bool {
    spawn_file(id).exists()
}

impl Spawned {
    fn of(run: &Spawn) -> Spawned {
        Spawned { dir: run.dir.to_string(), env: run.env.to_vec(), argv: run.argv.to_vec() }
    }
}

/// The variables the runner takes from its command line ([`runner_env`]); it sets no others from there
pub const RUNNER_VARS: [&str; 7] =
    ["ACA_BACKEND", "ACA_HOME", "ACA_LANG", "TERN_DAEMON_SOCKET", "ACA_TMUX_SOCKET", "TMUX_TMPDIR", "REX_SERVER"];

/// The variables the runner has to be started with, as `NAME=value`: which backend, and where aca keeps its things, the
/// daemon and the tmux server it checks sessions against when they aren't the usual ones. A block's program gets your login shell's environment from Tern, not this
/// process's, so they go on its command line ([`runner_words`]) and into what Tern runs to bring it back
/// ([`crate::tern_run`])
pub fn runner_env() -> Vec<String> {
    runner_env_of(|k| std::env::var(k).ok())
}

/// [`runner_env`], from these variables
pub fn runner_env_of(var: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut out = vec![format!("ACA_BACKEND={KIND}")];
    for k in RUNNER_VARS.iter().skip(1) {
        if let Some(v) = var(k).filter(|v| !v.is_empty()) {
            out.push(format!("{k}={v}"));
        }
    }
    out
}

/// `<aca> tern-run <id> NAME=value…`. `aca` comes first because Tern labels a block with the first word of its command
/// line, and the variables after the id because of that
pub fn runner_words(aca: &str, env: &[String], id: &str) -> Vec<String> {
    let mut words = vec![aca.to_string(), "tern-run".to_string(), id.to_string()];
    words.extend(env.iter().cloned());
    words
}

/// The aca a session's runner is: the one its command names (`ACA_BIN`), else this program, as a full path
fn aca_for(run: &Spawn) -> String {
    let named = run.env.iter().rev().find(|(k, _)| k == "ACA_BIN").map(|(_, v)| v.clone());
    named.or_else(|| std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned())).unwrap_or_else(|| "aca".into())
}

/// How the shell line names `aca` (a full path): plain `aca` when that is what `aca` finds on `path` (`$PATH`), so the block
/// is labelled `aca` and not with a path; else the path itself
pub fn aca_word(aca: &str, path: &str) -> String {
    let same = |a: &std::path::Path, b: &std::path::Path| matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y);
    let found = std::env::split_paths(path).map(|d| d.join("aca")).find(|p| p.is_file());
    if found.is_some_and(|p| same(&p, std::path::Path::new(aca))) { "aca".into() } else { aca.to_string() }
}

/// One command line for the shell Tern starts a block's program with (`zsh -c`, which runs a lone command in its own
/// place: the runner is the block's program itself). The first word stays bare when it is a plain name, as Tern shows it
/// as the block's label; every other word is in single quotes
pub fn shell_line(words: &[String]) -> String {
    let q = |w: &str| format!("'{}'", w.replace('\'', "'\\''"));
    let plain = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let word = |(i, w): (usize, &String)| if i == 0 && plain(w) { w.clone() } else { q(w) };
    words.iter().enumerate().map(word).collect::<Vec<_>>().join(" ")
}

/// What `tern new … --json` says it made
#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
struct Made {
    tab: u64,
    block: u64,
}

fn made(out: &str) -> Option<Made> {
    serde_json::from_str::<Made>(out).ok().filter(|m| m.block != 0)
}

/// The Tern session holding block `block`
fn session_of(world: &World, block: &str) -> Option<u64> {
    world.sessions.iter().find(|s| s.tabs.iter().flat_map(|t| &t.blocks).any(|b| b.id.to_string() == block)).map(|s| s.id)
}

/// Where a new tab opens: a Tern session to open it in, or the name of one to make
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    In(u64),
    Make(String),
}

/// The session a tab of no group makes when Tern has none at all (a window always has one)
const FIRST_SESSION: &str = "home";

/// Where the tab of a session in `group` opens. In a group: the Tern session named after the group, made when there's none.
/// In no group: the Tern session of the terminal this was asked from (`here`, `$TERN_PANE`), else the one the window shows.
/// No session is kept for tabs of no group: one named like that may be a group's
pub fn place_for(world: &World, here: Option<&str>, group: &str) -> Place {
    let group = group.trim_matches('/');
    if !group.is_empty() {
        return named_session(world, group).map_or_else(|| Place::Make(group.to_string()), Place::In);
    }
    let shown = || world.sessions.iter().find(|s| s.shown).or(world.sessions.first()).map(|s| s.id);
    here.and_then(|b| session_of(world, b)).or_else(shown).map_or_else(|| Place::Make(FIRST_SESSION.into()), Place::In)
}

/// The Tern session named `name`
fn named_session(world: &World, name: &str) -> Option<u64> {
    world.sessions.iter().find(|s| s.label() == name).map(|s| s.id)
}

/// The name of Tern session `space` (its id, as [`Pane::space`] holds it); None when it has none or is gone
pub fn session_name(world: &World, space: &str) -> Option<String> {
    world.sessions.iter().find(|s| s.id.to_string() == space).map(|s| s.label().to_string()).filter(|n| !n.is_empty())
}

/// The `tern` arguments that open a tab running `line` in `dir`
pub fn open_args(place: &Place, dir: &str, line: &str) -> Vec<String> {
    let mut a: Vec<String> = match place {
        Place::In(s) => vec!["new".into(), "tab".into(), s.to_string()],
        Place::Make(name) => vec!["new".into(), "session".into(), name.clone()],
    };
    if !dir.is_empty() {
        a.extend(["--cwd".into(), dir.into()]);
    }
    a.extend(["--json".into(), "--".into(), line.into()]);
    a
}

/// The blocks in this window's tabs, by number as `tern` names them (not the parked ones: nothing shows them)
pub fn blocks(world: &World) -> Vec<String> {
    world.sessions.iter().flat_map(|s| &s.tabs).flat_map(|t| &t.blocks).map(|b| b.id.to_string()).collect()
}

/// Marker recording a resident `aca-tui` pane in one Tern window so `Ctrl+Q` can return directly to it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TuiHome {
    pub v: u32,
    pub instance: String,
    pub phase: String,
    pub pid: u32,
    pub pane: String,
    pub window: String,
    pub server: Option<String>,
    pub ts: u64,
}

fn tui_home_name(window: &str) -> String {
    if window.is_empty() {
        return "main".into();
    }
    window.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect()
}

fn tui_path_for(prefix: &str, server: Option<&str>, window: Option<&str>) -> PathBuf {
    use sha2::{Digest, Sha256};

    let win = window.unwrap_or_default();
    let name = tui_home_name(win);
    let mut root = paths::state_dir();
    // Keep unambiguous plugin filenames for the default daemon, including on case-insensitive filesystems.
    let simple = win == name && win != "main" && win.len() <= 200 && !win.bytes().any(|b| b.is_ascii_uppercase());
    if server.is_some() || window.is_none() || (!win.is_empty() && !simple) {
        let scope = serde_json::to_vec(&(server.map(paths::real), window)).unwrap();
        let hash = format!("{:x}", Sha256::digest(scope));
        root = root.join("tern").join(&hash[..32]);
    }
    root.join("tern-tui").join(format!("{prefix}-{}.json", &name[..name.len().min(200)]))
}

pub fn tui_home_path_for(server: Option<&str>, window: Option<&str>) -> PathBuf {
    tui_path_for("win", server, window)
}

/// Path to the per-window marker file for a resident `aca-tui` pane.
pub fn tui_home_path(window: &str) -> PathBuf {
    tui_home_path_for(server().as_deref(), Some(window))
}

/// Source Tern block recorded right before `Ctrl+Q` switches back to `aca-tui`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiOrigin {
    pub pane: String,
    pub window: String,
    pub ts: u64,
}

/// Maximum age (seconds) for a `Ctrl+Q` origin handoff to still move the `aca-tui` cursor.
const TUI_ORIGIN_MAX_AGE: u64 = 15;

pub fn tui_origin_path_for(server: Option<&str>, window: Option<&str>) -> PathBuf {
    tui_path_for("from", server, window)
}

/// Path to the per-window `Ctrl+Q` source-pane handoff file.
pub fn tui_origin_path(window: &str) -> PathBuf {
    tui_origin_path_for(server().as_deref(), Some(window))
}

/// Records the Tern block `Ctrl+Q` was pressed from so `aca-tui` can highlight that tab/session.
pub fn write_tui_origin(pane: &str) {
    if pane.is_empty() {
        return;
    }
    let win = window();
    let path = tui_origin_path_for(server().as_deref(), win.as_deref());
    let rec = TuiOrigin { pane: pane.to_string(), window: win.unwrap_or_default(), ts: paths::now() };
    let _ = paths::write_private(&path, &serde_json::to_string(&rec).unwrap_or_default());
}

/// Consumes and returns the recent `Ctrl+Q` source Tern block for this window, if any.
pub fn take_tui_origin() -> Option<String> {
    let win = window();
    let path = tui_origin_path_for(server().as_deref(), win.as_deref());
    take_tui_origin_at(&path, win.as_deref().unwrap_or_default(), paths::now())
}

fn take_tui_origin_at(path: &std::path::Path, win: &str, now: u64) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    let _ = std::fs::remove_file(path);
    let rec: TuiOrigin = serde_json::from_str(&text).ok()?;
    if rec.pane.is_empty() || rec.window != win {
        return None;
    }
    if rec.ts > 0 && now.saturating_sub(rec.ts) > TUI_ORIGIN_MAX_AGE {
        return None;
    }
    Some(rec.pane)
}

/// Returns the live resident `aca-tui` pane for the current Tern window if both its process and Tern block are alive.
pub fn live_tui_home(world: &World) -> Option<TuiHome> {
    let (srv, win) = (server(), window());
    let path = tui_home_path_for(srv.as_deref(), win.as_deref());
    let win = win.as_deref().unwrap_or_default();
    let read = |p: &std::path::Path| live_tui_home_in(world, p, win, srv.as_deref(), &alive);
    read(&path).or_else(|| {
        // Old markers carry the daemon and window in the record only. Never use a different v1 scope.
        let old = paths::state_dir().join("tern-tui").join(format!("win-{}.json", tui_home_name(win)));
        if path == old { None } else { read(&old).filter(|rec| rec.v == 0) }
    })
}

fn live_tui_home_in(world: &World, path: &std::path::Path, win: &str, srv: Option<&str>, is_alive: &dyn Fn(u32) -> bool) -> Option<TuiHome> {
    let text = std::fs::read_to_string(path).ok()?;
    let rec: TuiHome = serde_json::from_str(&text).ok()?;
    if rec.pane.is_empty() || rec.window != win || rec.server.as_deref().map(paths::real) != srv.map(paths::real) || !is_alive(rec.pid) {
        return None;
    }
    let live = world
        .sessions
        .iter()
        .flat_map(|s| &s.tabs)
        .flat_map(|t| &t.blocks)
        .chain(&world.detached)
        .any(|b| b.id.to_string() == rec.pane && b.exited.is_none());
    live.then_some(rec)
}

/// Renames a Tern block's tab (or a Tern session by id) directly.
pub fn rename_block(block: &str, title: &str) -> Res<()> {
    let mut args = vec!["rename".to_string(), block.to_string(), title.to_string()];
    if let Some(win) = window() {
        args.extend(["--window".into(), win]);
    }
    call(&args).map(drop)
}

/// Computes `(session_id, new_name)` updates for Tern sessions whose name matches `from` or sits under `from/`.
/// Skips any target name already owned by another Tern session to avoid clobbering unrelated sessions.
pub fn rename_group_plan(world: &World, from: &str, to: &str) -> Vec<(u64, String)> {
    let (from, to) = (from.trim_matches('/'), to.trim_matches('/'));
    if from.is_empty() || to.is_empty() || from == to {
        return vec![];
    }
    let within = |name: &str| name == from || name.strip_prefix(from).is_some_and(|r| r.starts_with('/'));
    let mut out: Vec<(u64, String)> = vec![];
    for s in &world.sessions {
        let cur = s.label().trim_matches('/');
        if !within(cur) {
            continue;
        }
        let next = format!("{to}{}", &cur[from.len()..]);
        let collides = world.sessions.iter().any(|o| o.id != s.id && o.label().trim_matches('/') == next)
            || out.iter().any(|(_, n)| n == &next);
        if !collides {
            out.push((s.id, next));
        }
    }
    out
}

/// Best-effort sync of Tern session names after renaming group `from` (and its subgroups) to `to`.
pub fn rename_groups(from: &str, to: &str) -> Res<()> {
    if !available() {
        return Ok(());
    }
    let (from, to) = (from.trim_matches('/'), to.trim_matches('/'));
    if from.is_empty() || to.is_empty() || from == to {
        return Ok(());
    }
    let world = try_world()?;
    let mut first_err = None;
    for (id, next) in rename_group_plan(&world, from, to) {
        if let Err(e) = rename_block(&id.to_string(), &next)
            && first_err.is_none()
        {
            first_err = Some(e);
        }
    }
    first_err.map_or(Ok(()), Err)
}

/// Opens a tab running `line` inside the `home` Tern session (creating `home` if missing), names it `title`,
/// focuses it in the current window, and returns its block handle.
pub fn open_home_tab(title: &str, line: &str) -> Res<String> {
    let w = try_world()?;
    let home_id = w
        .sessions
        .iter()
        .find(|s| s.label() == "home")
        .or_else(|| w.sessions.iter().find(|s| s.label().eq_ignore_ascii_case("home")))
        .map(|s| s.id);
    let place = home_id.map_or_else(|| Place::Make("home".into()), Place::In);
    let mut args: Vec<String> = match &place {
        Place::In(s) => vec!["new".into(), "tab".into(), s.to_string()],
        Place::Make(name) => vec!["new".into(), "session".into(), name.clone()],
    };
    if let Some(win) = window() {
        args.extend(["--window".into(), win]);
    }
    args.extend(["--json".into(), "--".into(), line.into()]);
    let out = call(&args)?;
    let block =
        made(&out).map(|m| m.block.to_string()).ok_or_else(|| tr!("tern 没有给出新标签页:{}", "tern gave no new tab: {}", out.trim()))?;
    if !title.is_empty() {
        let _ = rename_block(&block, title);
    }
    try_focus(&block)?;
    Ok(block)
}

/// Opens a tab running the shell command `line` in the Tern session of block `here` (else the one the window shows) and
/// returns its block: for a program that isn't a session's runner (a tmux client showing a session that runs there)
pub fn open_tab(world: &World, here: Option<&str>, line: &str) -> Res<String> {
    let out = call(&open_args(&place_for(world, here, ""), "", line))?;
    made(&out).map(|m| m.block.to_string()).ok_or_else(|| tr!("tern 没有给出新标签页:{}", "tern gave no new tab: {}", out.trim()))
}

/// Notes the block a session's runner is to run in, and waits for the runner to say it's up there (it writes its own pid).
/// Transactional starts wait for a child acknowledgement even when the runner already owns the pane.
fn wait_up(id: &str, block: &str, run: &Spawn) -> Res<()> {
    runtime::update(id, |r| {
        let b = r.backend.get_or_insert_with(Default::default);
        // The runner may have written its own already
        if b.kind != KIND || b.pane != block {
            b.kind = KIND.into();
            b.pane = block.to_string();
            b.runner_pid = None;
        }
        b.server = server();
    });
    super::again::wait_for_agent(id, run, UP_WITHIN, || {
        let b = runtime::load(id).backend.unwrap_or_default();
        b.kind == KIND && b.pane == block && b.runner_pid.is_some_and(alive)
    })
    .inspect_err(|_| {
        take_spawn(id);
    })
}

/// Opens a tab at `place` whose program is session `id`'s runner, named `title`; returns once the runner is up, with the
/// tab's handle. A runner that doesn't come up takes its tab with it
fn open_runner(place: &Place, id: &str, title: &str, run: &Spawn) -> Res<String> {
    leave_spawn(id, &Spawned::of(run))?;
    let aca = aca_word(&aca_for(run), &std::env::var("PATH").unwrap_or_default());
    let line = shell_line(&runner_words(&aca, &runner_env(), id));
    let out = call(&open_args(place, run.dir, &line)).inspect_err(|_| {
        take_spawn(id);
    })?;
    let Some(m) = made(&out) else {
        take_spawn(id);
        return Err(tr!("tern 没有给出新标签页:{}", "tern gave no new tab: {}", out.trim()));
    };
    let block = m.block.to_string();
    if let Err(e) = wait_up(id, &block, run) {
        let _ = close_block(block.as_str());
        return Err(e);
    }
    if !title.is_empty() {
        let _ = call(&["rename", block.as_str(), title]);
    }
    Ok(tab_handle(m.tab))
}

/// A key as `tern send … keys` names it; a character is typed as text
fn key_word(k: Key) -> Result<&'static str, char> {
    match k {
        Key::Char(c) => Err(c),
        Key::Enter => Ok("enter"),
        Key::Escape => Ok("escape"),
        Key::Up => Ok("up"),
        Key::Down => Ok("down"),
    }
}

/// The `tern send` calls typing `keys` into `block`, in order: named keys next to each other go in one call, so do
/// characters
pub fn key_calls(block: &str, keys: &[Key]) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = vec![];
    for &k in keys {
        match key_word(k) {
            Ok(name) => match out.last_mut().filter(|c| c[2] == "keys") {
                Some(c) => c.push(name.to_string()),
                None => out.push(vec!["send".into(), block.into(), "keys".into(), name.into()]),
            },
            Err(ch) => match out.last_mut().filter(|c| c[2] == "text") {
                Some(c) => c[4].push(ch),
                None => out.push(vec!["send".into(), block.into(), "text".into(), "--".into(), ch.to_string()]),
            },
        }
    }
    out
}

/// The text with the screen plus `back` lines above it kept (`rows` 0 = keep all)
fn cut(content: &str, rows: usize, back: u32) -> String {
    let text = content.replace("\r\n", "\n");
    let mut lines: Vec<&str> = text.lines().collect();
    if rows > 0 {
        let keep = rows + back as usize;
        if lines.len() > keep {
            lines.drain(..lines.len() - keep);
        }
    }
    lines.iter().map(|l| format!("{l}\n")).collect()
}

/// One block's screen (`tern capture`): with `back`, its scrollback too, cut to that many lines above the screen
fn screen(block: &str, how: Shot, rows: usize) -> String {
    let mut args = vec!["capture", block];
    if how.ansi {
        args.push("--ansi");
    }
    if how.back > 0 {
        args.push("--scrollback");
    }
    let out = call(&args).unwrap_or_default();
    if how.back > 0 { cut(&out, rows, how.back) } else { out }
}

/// How many rows each of `blocks` has, for cutting its scrollback; asked only when scrollback is wanted
fn rows_of(blocks: &[&str], how: Shot) -> Vec<usize> {
    if how.back == 0 {
        return vec![0; blocks.len()];
    }
    let w = world();
    let all: Vec<&TernBlock> = w.sessions.iter().flat_map(|s| &s.tabs).flat_map(|t| &t.blocks).collect();
    blocks.iter().map(|b| all.iter().find(|x| x.id.to_string() == *b).map_or(0, |x| x.rows as usize)).collect()
}

/// Whether `block` is what a window shows: focused in the shown tab of a shown Tern session
pub fn in_front(world: &World, block: &str) -> bool {
    let shown = world.sessions.iter().filter(|s| s.shown).flat_map(|s| &s.tabs).filter(|t| t.shown);
    shown.flat_map(|t| &t.blocks).any(|b| b.focused && b.id.to_string() == block)
}

/// Whether the tab `sid` (or detached `block`) is currently shown in a Tern window.
pub fn tab_in_front(world: &World, sid: &str, block: &str) -> bool {
    world
        .sessions
        .iter()
        .filter(|s| s.shown)
        .flat_map(|s| &s.tabs)
        .any(|t| t.shown && (t.handle() == sid || t.blocks.iter().any(|b| b.id.to_string() == block)))
        || in_front(world, block)
}

/// Seconds since the last key press or mouse move on this Mac (IOKit's `HIDIdleTime`); None when it can't be read
fn idle_secs() -> Option<u64> {
    let o = Command::new("/usr/sbin/ioreg").args(["-c", "IOHIDSystem", "-d", "4"]).stderr(Stdio::null()).output().ok()?;
    hid_idle(&String::from_utf8_lossy(&o.stdout))
}

/// `"HIDIdleTime" = <nanoseconds>` → seconds
fn hid_idle(out: &str) -> Option<u64> {
    let line = out.lines().find(|l| l.contains("\"HIDIdleTime\""))?;
    let ns: u64 = line.rsplit('=').next()?.trim().parse().ok()?;
    Some(ns / 1_000_000_000)
}

/// The block going to `to` lands on: the block `to.pane` names; else the tab `to.session` names (a tab's handle, or the name
/// of one tab: an aca session's tab is named after it), on the block focused in it; a block id there works too
pub fn spot_of(world: &World, to: &Target) -> Option<String> {
    let tabs = || world.sessions.iter().flat_map(|s| &s.tabs);
    let blocks = || tabs().flat_map(|t| &t.blocks).chain(&world.detached);
    let block = |id: &str| blocks().find(|b| b.id.to_string() == id || alone_handle(b.id) == id).map(|b| b.id.to_string());
    if let Some(found) = to.pane.filter(|p| !p.is_empty()).and_then(block) {
        return Some(found);
    }
    let named = tabs().find(|t| t.handle() == to.session).or_else(|| {
        let mut labeled = tabs().filter(|t| !to.session.is_empty() && t.label() == to.session);
        // A name two tabs share names neither
        labeled.next().filter(|_| labeled.next().is_none())
    });
    match named {
        Some(t) => t.blocks.iter().find(|b| b.focused).or(t.blocks.first()).map(|b| b.id.to_string()),
        None => block(to.session),
    }
}

impl Backend for Tern {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn panes(&self) -> Vec<Pane> {
        panes_in(&world(), &marks(), &alive)
    }

    /// A block no aca session runs in: its program's, from `tern process` (about 20 ms)
    fn pid_of(&self, pane: &Pane) -> u32 {
        if pane.pid != 0 || pane.dead || !pane.id.is_empty() {
            return pane.pid;
        }
        program_of_block(&pane.pane).unwrap_or(0)
    }

    fn reachable(&self) -> Res<()> {
        try_world().map(|_| ())
    }

    fn server(&self) -> Option<String> {
        server()
    }

    fn pane(&self, at: &str) -> Res<Pane> {
        let w = world();
        let panes = panes_in(&w, &marks(), &alive);
        pane_in(&w, &panes, at).ok_or_else(|| tr!("Tern 中没有 {at}", "{at} isn't in Tern"))
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        let w = world();
        sessions_in(&w, &panes_in(&w, &marks(), &alive))
    }

    fn capture(&self, pane: &str, how: Shot) -> String {
        screen(pane, how, rows_of(&[pane], how)[0])
    }

    fn capture_many(&self, panes: &[&str], how: Shot) -> Vec<String> {
        if panes.is_empty() {
            return vec![];
        }
        let rows = rows_of(panes, how);
        if panes.len() == 1 {
            return vec![screen(panes[0], how, rows[0])];
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let out: Vec<std::sync::Mutex<String>> = (0..panes.len()).map(|_| std::sync::Mutex::new(String::new())).collect();
        let workers = panes.len().min(8);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= panes.len() {
                            break;
                        }
                        let cap = screen(panes[i], how, rows[i]);
                        if let Ok(mut slot) = out[i].lock() {
                            *slot = cap;
                        }
                    }
                });
            }
        });
        out.into_iter().map(|m| m.into_inner().unwrap_or_default()).collect()
    }

    /// A tab whose program is `aca tern-run <id>`: the runner starts the agent the session layer prepared (left for it in a
    /// file). In the Tern session of the session's group ([`place_for`]). Returns once the runner is up, with the tab's handle
    fn create(&self, new: &New) -> Res<String> {
        let here = self.self_pane();
        let place = place_for(&try_world()?, here.as_deref(), new.group);
        open_runner(&place, new.id, new.title, &new.run)
    }

    /// Tern can't start another program in a block, but a runner paused there ([`again`]) starts the next agent itself:
    /// the same tab, named anew. A block whose runner is gone is closed and a new tab opened for the session: in the Tern
    /// session the old one was in, else (the block is in no tab, or gone) where its group puts it; a block whose runner
    /// still runs is left alone
    fn respawn_as(&self, pane: &str, new: &New) -> Res<()> {
        if again::waiting(new.id, pane).is_some() {
            again::resume(new.id, pane, &new.run)?;
            if !new.title.is_empty() {
                let _ = call(&["rename", pane, new.title]);
            }
            return Ok(());
        }
        let w = try_world()?;
        let panes = panes_in(&w, &marks(), &alive);
        let old = panes.iter().find(|p| p.pane == pane);
        if old.is_some_and(|p| !p.dead || p.id != new.id) {
            return Err(tr!(
                "Tern 不能在原处重新启动这个标签页里的程序:关掉这个标签页后再启动(会打开新标签页)",
                "Tern can't start a program again in this tab: close the tab, then start the session (it opens a new one)"
            ));
        }
        let place = match old.and_then(|p| p.space.parse().ok()) {
            Some(s) => Place::In(s),
            None => place_for(&w, self.self_pane().as_deref(), new.group),
        };
        // Taken before the runner records its own block over it
        let close = closable(&w, &marks(), [pane], &program_of_block).len() == 1;
        open_runner(&place, new.id, new.title, &new.run)?;
        if old.is_some() && close {
            let _ = close_block(pane);
        }
        Ok(())
    }

    fn kill_pane(&self, pane: &str) -> Res<()> {
        let w = try_world()?;
        let marks = marks();
        if !block_exists(&w, pane) || closable(&w, &marks, [pane], &program_of_block).is_empty() {
            return Ok(());
        }
        close_block(pane)
    }

    /// The runner stops its agent and waits in its block for the next one ([`again`])
    fn pause(&self, pane: &str) -> Res<bool> {
        again::pause(pane)
    }

    /// `session` is the tab: every block in it is closed. For a block in no tab, that block. A tab an agent was adopted in
    /// isn't aca's: only that block goes, and only once its program has ended too
    fn kill_session(&self, session: &str) -> Res<()> {
        close_tab_for(None, session, "")
    }

    fn owns_whole_tab(&self) -> bool {
        true
    }

    fn releases_on_kill(&self) -> bool {
        true
    }

    fn close_after_stop(&self, id: &str, sid: &str, pane: &str, was_dead: bool) -> Res<()> {
        if pane.is_empty() && sid.is_empty() {
            return Ok(());
        }
        if !was_dead && !pane.is_empty() {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_millis(300) {
                if try_world().is_ok_and(|w| !block_exists(&w, pane)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        if try_world().is_ok_and(|w| !block_exists(&w, pane) && !tab_exists(&w, sid)) {
            return Ok(());
        }
        close_tab_for(Some(id), sid, pane)
    }

    fn release_session_pane(&self, id: &str, sid: &str, pane: &str) -> Res<()> {
        close_tab_for(Some(id), sid, pane)
    }

    /// Tern keeps no marks of ours: the block and the agent's process go into the session's state, as a runner records itself
    /// ([`BackendState::agent_pid`]). A block another aca session runs in is refused
    fn mark(&self, _session: &str, pane: &str, id: &str, agent: u32) -> Res<()> {
        if agent == 0 {
            return Err(tr!("不知道格子 {pane} 里 agent 的进程,无法接管", "can't tell the agent's process in block {pane}; nothing to adopt"));
        }
        if let Some((other, _)) = marks().into_iter().find(|(i, m)| m.pane == pane && i != id) {
            return Err(tr!("格子 {pane} 已是 aca 会话 {other}", "block {pane} is aca session {other} already"));
        }
        let here = BackendState { kind: KIND.into(), pane: pane.into(), runner_pid: None, agent_pid: Some(agent), server: server() };
        runtime::update(id, |r| r.backend = Some(here.clone()));
        Ok(())
    }

    /// Takes back what [`Backend::mark`] recorded. A block aca opened itself (a runner's) isn't let go of: stop or delete it
    fn unmark(&self, _session: &str, pane: &str, how: Unmark) -> Res<()> {
        let Some((id, m)) = marks().into_iter().find(|(_, m)| m.pane == pane) else { return Ok(()) };
        if m.agent_pid.is_none() {
            return match how {
                Unmark::Undo => Ok(()),
                Unmark::Release => Err(tr!(
                    "这个标签页是 aca 自己开的,不能移出 aca:停掉(aca stop)或删除(aca rm)",
                    "aca opened this tab itself, so it can't let go of it: stop it (aca stop) or delete it (aca rm)"
                )),
            };
        }
        runtime::update(&id, |r| {
            if r.backend.as_ref().is_some_and(|b| b.pane == pane) {
                r.backend = None;
            }
        });
        Ok(())
    }

    /// The tab of session `id` takes the title as its name
    fn rename(&self, id: &str, title: &str) -> Option<String> {
        let (_, m) = marks().into_iter().find(|(m, _)| m == id)?;
        call(&["rename", m.pane.as_str(), title]).ok()?;
        Some(title.to_string())
    }

    fn rename_pane(&self, pane: &str, title: &str) -> Res<()> {
        rename_block(pane, title)
    }

    fn paste(&self, pane: &str, what: Paste) -> Result<(), PasteError> {
        let text = match what {
            Paste::Text(t) => t.to_string(),
            Paste::File(p) => std::fs::read_to_string(p).map_err(|e| PasteError::Failed(e.to_string()))?,
        };
        if text.is_empty() {
            return Ok(());
        }
        if text.len() > PASTE_AT_MOST {
            return Err(PasteError::Failed(tr!(
                "要粘贴的内容太长({} 字节),Tern 后端一次最多 {} 字节",
                "too much to paste ({} bytes): the Tern backend takes {} at most",
                text.len(),
                PASTE_AT_MOST
            )));
        }
        call(&["send", pane, "paste", "--", text.as_str()]).map(drop).map_err(PasteError::Failed)
    }

    fn keys(&self, pane: &str, keys: &[Key]) -> Res<()> {
        for c in key_calls(pane, keys) {
            call(&c)?;
        }
        Ok(())
    }

    /// Only in the block its window shows (the shown tab of the shown Tern session, focused there): any other one you
    /// can't be typing in. There, anyone using this Mac's keyboard or mouse within `secs` seconds counts: Tern doesn't say
    /// when a key last went to a block (better to wait for nothing than to type over you)
    fn typing(&self, pane: &str, secs: u64) -> bool {
        in_front(&world(), pane) && idle_secs().is_some_and(|idle| idle < secs)
    }

    fn here(&self) -> Here {
        match self.self_pane() {
            Some(b) => Here::Pane(b),
            None => Here::Outside,
        }
    }

    fn self_pane(&self) -> Option<String> {
        std::env::var("TERN_PANE").ok().filter(|b| !b.is_empty())
    }

    /// The tab: [`Backend::pane`] takes it for the block focused in it
    fn session_pane(&self, session: &str) -> String {
        session.to_string()
    }

    fn session_named(&self, name: &str) -> String {
        let w = world();
        let found = w.sessions.iter().flat_map(|s| &s.tabs).find(|t| t.label() == name).map(|t| t.handle());
        found.unwrap_or_else(|| name.to_string())
    }

    /// Its window shows it: the Tern session it's in, on its tab
    fn focus(&self, pane: &str) {
        let _ = try_focus(pane);
    }

    fn try_focus(&self, pane: &str) -> Res<()> {
        try_focus(pane)
    }

    /// The window shows it (`tern focus`). Always [`Going::Shown`]: Tern has no terminal to hand over
    fn go(&self, to: &Target, _from: &Viewer) -> Res<Going> {
        let w = try_world()?;
        let block = spot_of(&w, to).ok_or_else(|| tr!("Tern 中没有 {}", "{} isn't in Tern", to.pane.unwrap_or(to.session)))?;
        try_focus(block.as_str())?;
        Ok(Going::Shown)
    }

    /// For this terminal (`client` None): on its error output. Another one's: not shown
    fn notify(&self, client: Option<&str>, text: &str) {
        if client.is_none() {
            eprintln!("{text}");
        }
    }

    fn look_command(&self, pane: &str) -> String {
        let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let bin = tern_bin();
        let bin = if bin.is_absolute() { q(&bin.to_string_lossy()) } else { "tern".into() };
        match server() {
            Some(s) => format!("TERN_DAEMON_SOCKET={} {bin} capture {}", q(&s), q(pane)),
            None => format!("{bin} capture {}", q(pane)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `tern inspect --json` printed on a test daemon (2026-12-10, Tern 0.9.50), cut to the fields read here: session
    /// `app` with an aca session's runner (tab named after it), a plain shell, and a block whose program exited with 3; and
    /// session `ops` with one more runner
    const WORLD_JSON: &str = r#"{"sessions":[
      {"id":1,"name":"app","shown":true,"tabs":[
        {"id":2,"number":1,"name":"重构后端","shown":true,"zoomed":false,"blocks":[
          {"id":3,"title":"✳ 重构后端","cwd":"/p","program":"/bin/zsh",
           "args":["-c","exec '/usr/bin/env' 'ACA_BACKEND=tern' '/opt/aca' 'tern-run' 'aaaa'"],
           "command":"exec '/usr/bin/env' 'ACA_BACKEND=tern' '/opt/aca' 'tern-run' 'aaaa'",
           "cols":80,"rows":24,"exited":null,"keep_open":false,"focused":true,"live":true}],"splits":{"Leaf":3}},
        {"id":4294967297,"number":2,"name":null,"shown":false,"zoomed":false,"blocks":[
          {"id":4294967298,"title":"~/q","cwd":"/q","program":"/bin/zsh","args":[],"command":null,
           "cols":80,"rows":24,"exited":null,"keep_open":false,"focused":true,"live":true}],"splits":{"Leaf":4294967298}},
        {"id":25769803777,"number":3,"name":null,"shown":false,"zoomed":false,"blocks":[
          {"id":25769803778,"title":"","cwd":"/r","program":"/bin/zsh","args":["-c","echo bye; exit 3"],
           "command":"echo bye; exit 3","cols":80,"rows":24,"exited":3,"keep_open":false,"focused":true,"live":true}],
         "splits":{"Leaf":25769803778}}]},
      {"id":8589934593,"name":"ops","shown":false,"tabs":[
        {"id":8589934594,"number":1,"name":null,"shown":false,"zoomed":false,"blocks":[
          {"id":8589934595,"title":"","cwd":"/s","program":"/bin/zsh","args":["-c","exec '/opt/aca' 'tern-run' 'bbbb'"],
           "command":"exec '/opt/aca' 'tern-run' 'bbbb'","cols":80,"rows":24,"exited":null,"keep_open":false,
           "focused":true,"live":true}],"splits":{"Leaf":8589934595}}]}],
      "detached":[],"panes":[{"pane":3,"program":"/bin/zsh","quiet_ms":62031,"working":false}],
      "clients":[{"conn":7,"window":"","kind":"cli","since":1796893387501}]}"#;

    fn world() -> World {
        serde_json::from_str(WORLD_JSON).unwrap()
    }

    fn mark(pane: &str, pid: Option<u32>) -> BackendState {
        BackendState { kind: KIND.into(), pane: pane.into(), runner_pid: pid, agent_pid: None, server: None }
    }

    #[test]
    fn a_pane_is_the_runner_pid_while_it_lives_and_dead_without_it() {
        let w = world();
        // aaaa runs in block 3 (runner 9001 alive); bbbb in 8589934595 (runner 9002 gone); cccc's block was closed in Tern;
        // dddd's runner pid is alive (the pid was taken by something else) but Tern says the block's program exited
        let marks = vec![
            ("aaaa".to_string(), mark("3", Some(9001))),
            ("bbbb".to_string(), mark("8589934595", Some(9002))),
            ("cccc".to_string(), mark("77", Some(9003))),
            ("dddd".to_string(), mark("25769803778", Some(9001))),
        ];
        let panes = panes_in(&w, &marks, &|pid| pid == 9001);
        assert_eq!(panes.len(), 4);
        let a = panes.iter().find(|p| p.id == "aaaa").unwrap();
        assert_eq!((a.pid, a.dead, a.agent, a.pane.as_str(), a.sid.as_str(), a.space.as_str()), (9001, false, true, "3", "tab:2", "1"));
        assert_eq!((a.cmd.as_str(), a.path.as_str(), a.title.as_str(), a.session.as_str()), ("aca", "/p", "✳ 重构后端", "重构后端"));
        assert_eq!((a.window, a.index, a.win_panes), (0, 0, 1));
        let b = panes.iter().find(|p| p.id == "bbbb").unwrap();
        assert_eq!((b.pid, b.dead, b.space.as_str()), (0, true, "8589934593"));
        assert!(!panes.iter().any(|p| p.id == "cccc"));
        let d = panes.iter().find(|p| p.id == "dddd").unwrap();
        assert_eq!((d.pid, d.dead), (0, true));
        // A block that isn't aca's: no id, no pid, alive until its program exits
        let shell = panes.iter().find(|p| p.pane == "4294967298").unwrap();
        assert_eq!((shell.id.as_str(), shell.agent, shell.pid, shell.dead, shell.cmd.as_str()), ("", false, 0, false, "zsh"));
    }

    fn adopted(pane: &str, agent: u32) -> BackendState {
        BackendState { agent_pid: Some(agent), ..mark(pane, None) }
    }

    #[test]
    fn an_adopted_agent_runs_while_its_own_process_does() {
        let w = world();
        // eeee's agent (7001, alive) was typed into the shell of block 4294967298; ffff's (7002) is gone and its shell stays
        let marks = vec![("eeee".to_string(), adopted("4294967298", 7001))];
        let panes = panes_in(&w, &marks, &|pid| pid == 7001);
        let e = panes.iter().find(|p| p.id == "eeee").unwrap();
        assert_eq!((e.pid, e.dead, e.agent, e.sid.as_str(), e.path.as_str()), (7001, false, true, "tab:4294967297", "/q"));
        let marks = vec![("ffff".to_string(), adopted("4294967298", 7002))];
        let f = panes_in(&w, &marks, &|pid| pid == 7001).into_iter().find(|p| p.id == "ffff").unwrap();
        assert_eq!((f.pid, f.dead), (0, true));
        // Its block's program (the shell) still runs: not aca's to close
        assert!(block_runs(&w, "4294967298"));
    }

    #[test]
    fn aca_closes_only_what_it_opened_or_what_has_ended() {
        let w = world();
        let marks = vec![
            ("aaaa".to_string(), mark("3", Some(9001))),
            // Adopted in a shell that still runs, and in a block whose program exited (the agent was the block's program)
            ("eeee".to_string(), adopted("4294967298", 7001)),
            ("gggg".to_string(), adopted("25769803778", 7003)),
        ];
        let all = ["3", "4294967298", "25769803778", "8589934595"];
        // The shell of 4294967298 is this test (a process that runs)
        let me = std::process::id();
        let shell = |b: &str| (b == "4294967298").then_some(me);
        assert_eq!(closable(&w, &marks, all, &shell), ["3", "25769803778", "8589934595"]);
        assert_eq!(adopted_in(&marks), ["4294967298", "25769803778"]);
        // The agent was that block's program: it goes, even while Tern still says it runs; so does one Tern can't tell
        let marks = vec![("eeee".to_string(), adopted("4294967298", me))];
        assert_eq!(closable(&w, &marks, ["4294967298"], &|_| Some(me)), ["4294967298"]);
        assert_eq!(closable(&w, &marks, ["4294967298"], &|_| None), ["4294967298"]);
    }

    #[test]
    fn a_block_in_no_tab_is_still_a_pane() {
        // Another block opened over aaaa's (or it was parked): Tern lists it apart from the tabs, its program running on
        let mut w = world();
        let tab = &mut w.sessions[0].tabs[0];
        let block = tab.blocks.remove(0);
        tab.blocks.push(TernBlock { id: 99, program: Some("aca.jump".into()), focused: true, ..TernBlock::default() });
        w.detached.push(block);
        let marks = vec![("aaaa".to_string(), mark("3", Some(9001)))];
        let panes = panes_in(&w, &marks, &|pid| pid == 9001);
        let a = panes.iter().find(|p| p.id == "aaaa").unwrap();
        assert_eq!((a.pid, a.dead, a.pane.as_str(), a.sid.as_str(), a.space.as_str()), (9001, false, "3", "block:3", ""));
        // By its block and by what stands for its tab; going there names the block
        assert_eq!(pane_in(&w, &panes, "3").map(|p| p.id), Some("aaaa".to_string()));
        assert_eq!(pane_in(&w, &panes, "block:3").map(|p| p.id), Some("aaaa".to_string()));
        assert_eq!(spot_of(&w, &Target { session: "block:3", pane: None }), Some("3".to_string()));
        assert_eq!(spot_of(&w, &Target { session: "", pane: Some("3") }), Some("3".to_string()));
        // It isn't what a window shows
        assert!(!in_front(&w, "3"));
    }

    #[test]
    fn a_tab_handle_gives_the_block_focused_in_it() {
        let w = world();
        let panes = panes_in(&w, &[("aaaa".to_string(), mark("3", Some(1)))], &|_| true);
        assert_eq!(pane_in(&w, &panes, "3").unwrap().id, "aaaa");
        assert_eq!(pane_in(&w, &panes, "tab:2").unwrap().pane, "3");
        assert_eq!(pane_in(&w, &panes, "tab:4294967297").unwrap().pane, "4294967298");
        assert_eq!(pane_in(&w, &panes, "tab:9"), None);
        // A tab's number alone is no handle: block 2 doesn't exist
        assert_eq!(pane_in(&w, &panes, "2"), None);
        let rows = sessions_in(&w, &panes);
        assert_eq!(rows.len(), 4);
        assert_eq!(
            (rows[0].id.as_str(), rows[0].name.as_str(), rows[0].tag.as_str(), rows[0].path.as_str()),
            ("tab:2", "重构后端", "aaaa", "/p")
        );
        assert_eq!((rows[1].tag.as_str(), rows[1].cmd.as_str()), ("", "zsh"));
    }

    #[test]
    fn a_new_tab_opens_in_its_groups_tern_session() {
        let w = world();
        // In a group: the Tern session of that name, wherever it's asked from; none yet: one is made
        assert_eq!(place_for(&w, Some("3"), "ops"), Place::In(8589934593));
        assert_eq!(place_for(&w, None, "/ops/"), Place::In(8589934593));
        assert_eq!(place_for(&w, Some("3"), "fun/aca"), Place::Make("fun/aca".into()));
        // In no group: where it's asked from, else the one the window shows (a session named aca is no catch-all: it may
        // be a group's)
        assert_eq!(place_for(&w, Some("8589934595"), ""), Place::In(8589934593));
        assert_eq!(place_for(&w, None, ""), Place::In(1));
        assert_eq!(place_for(&w, Some("gone"), ""), Place::In(1));
        assert_eq!(place_for(&World::default(), None, ""), Place::Make("home".into()));
        assert_eq!(session_name(&w, "8589934593").as_deref(), Some("ops"));
        assert_eq!(session_name(&w, "1").as_deref(), Some("app"));
        assert_eq!(session_name(&w, "77"), None);
        let env = ["ACA_BACKEND=tern".to_string(), "ACA_HOME=/tmp/it's".to_string()];
        let line = shell_line(&runner_words("/opt/my aca", &env, "ab12"));
        assert_eq!(line, r#"'/opt/my aca' 'tern-run' 'ab12' 'ACA_BACKEND=tern' 'ACA_HOME=/tmp/it'\''s'"#);
        // A plain name stays bare: Tern labels the block with the first word as it is written
        assert_eq!(shell_line(&runner_words("aca", &env[..1], "ab12")), "aca 'tern-run' 'ab12' 'ACA_BACKEND=tern'");
        // `aca` is written plain only when that finds this very program
        let dir = std::env::temp_dir().join(format!("aca-tern-word-{}", std::process::id()));
        let (bin, other) = (dir.join("bin"), dir.join("other"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(bin.join("aca"), "").unwrap();
        std::fs::write(other.join("aca"), "").unwrap();
        let (mine, path) = (bin.join("aca").display().to_string(), format!("/nowhere:{}:{}", bin.display(), other.display()));
        assert_eq!(aca_word(&mine, &path), "aca");
        let theirs = other.join("aca").display().to_string();
        assert_eq!(aca_word(&theirs, &path), theirs);
        assert_eq!(aca_word(&mine, "/nowhere"), mine);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            open_args(&Place::In(1), "/p", "exec x"),
            ["new", "tab", "1", "--cwd", "/p", "--json", "--", "exec x"].map(String::from).to_vec()
        );
        assert_eq!(
            open_args(&Place::Make("ops".into()), "", "exec x"),
            ["new", "session", "ops", "--json", "--", "exec x"].map(String::from).to_vec()
        );
        assert_eq!(
            made(r#"{"session": 1, "tab": 21474836481, "block": 21474836482}"#),
            Some(Made { tab: 21474836481, block: 21474836482 })
        );
        assert_eq!(made("17179869186\n"), None);
    }

    #[test]
    fn rename_group_plan_renames_matching_subtree_and_skips_collisions() {
        let mk = |id: u64, name: &str| TernSession { id, name: Some(name.into()), ..Default::default() };
        let w = World { sessions: vec![mk(1, "fun"), mk(2, "fun/aca"), mk(3, "funny"), mk(4, "ops"), mk(5, "play/taken")], detached: vec![] };
        assert_eq!(rename_group_plan(&w, "fun", "play"), vec![(1, "play".into()), (2, "play/aca".into())]);
        // Case-only rename on the same session stays allowed.
        assert_eq!(rename_group_plan(&w, "ops", "OPS"), vec![(4, "OPS".into())]);
        // Colliding target name on a different session is skipped.
        assert_eq!(rename_group_plan(&w, "fun", "ops"), vec![(2, "ops/aca".into())]);
        let w2 = World { sessions: vec![mk(1, "fun"), mk(2, "fun/taken"), mk(5, "play/taken")], detached: vec![] };
        assert_eq!(rename_group_plan(&w2, "fun", "play"), vec![(1, "play".into())]);
        // Empty or unchanged input is a no-op.
        assert!(rename_group_plan(&w, "", "play").is_empty());
        assert!(rename_group_plan(&w, "fun", "fun").is_empty());
    }

    #[test]
    fn the_runner_is_started_with_what_tells_it_where_things_are() {
        let var = |k: &str| match k {
            "ACA_HOME" => Some("/tmp/lab".to_string()),
            "ACA_LANG" => Some(String::new()),
            "TERN_DAEMON_SOCKET" => Some("/tmp/d.sock".to_string()),
            _ => None,
        };
        assert_eq!(runner_env_of(var), ["ACA_BACKEND=tern", "ACA_HOME=/tmp/lab", "TERN_DAEMON_SOCKET=/tmp/d.sock"]);
        assert_eq!(runner_env_of(|_| None), ["ACA_BACKEND=tern"]);
    }

    #[test]
    fn keys_go_in_as_few_calls_as_keep_their_order() {
        let calls = key_calls("7", &[Key::Char('2'), Key::Char('y'), Key::Enter, Key::Escape, Key::Char('-'), Key::Down, Key::Up]);
        let want: Vec<Vec<&str>> = vec![
            vec!["send", "7", "text", "--", "2y"],
            vec!["send", "7", "keys", "enter", "escape"],
            vec!["send", "7", "text", "--", "-"],
            vec!["send", "7", "keys", "down", "up"],
        ];
        assert_eq!(calls, want);
        assert!(key_calls("7", &[]).is_empty());
    }

    #[test]
    fn going_lands_on_a_block() {
        let w = world();
        let at = |session: &str, pane: Option<&str>| spot_of(&w, &Target { session, pane });
        assert_eq!(at("tab:2", Some("4294967298")), Some("4294967298".into()));
        assert_eq!(at("tab:4294967297", None), Some("4294967298".into()));
        assert_eq!(at("重构后端", None), Some("3".into()));
        assert_eq!(at("8589934595", None), Some("8589934595".into()));
        assert_eq!(at("nothing", Some("")), None);
    }

    #[test]
    fn you_can_only_be_typing_in_the_block_on_show() {
        let w = world();
        // Session app is shown, on its first tab: block 3. The other tabs of app and everything in ops are out of sight
        assert!(in_front(&w, "3"));
        assert!(!in_front(&w, "4294967298"));
        assert!(!in_front(&w, "8589934595"));
        assert!(!in_front(&w, "77"));
    }

    #[test]
    fn scrollback_is_cut_to_the_lines_asked_for() {
        assert_eq!(cut("a\r\nb\nc\nd\n", 2, 1), "b\nc\nd\n");
        assert_eq!(cut("a\nb\n", 0, 5), "a\nb\n");
        assert_eq!(hid_idle("    | |   \"HIDIdleTime\" = 4123456789\n"), Some(4));
    }

    #[test]
    fn marks_of_another_daemon_are_not_ours() {
        let dir = std::env::temp_dir().join(format!("aca-tern-marks-{}", paths::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |id: &str, b: BackendState| {
            let text = serde_json::json!({ "status": "running", "backend": b }).to_string();
            std::fs::write(dir.join(format!("{id}.json")), text).unwrap();
        };
        write("aaaa", mark("3", Some(1)));
        write("bbbb", BackendState { server: Some("/tmp/lab.sock".into()), ..mark("3", Some(1)) });
        write("cccc", BackendState { kind: "rex".into(), ..mark("block:b1", Some(1)) });
        // A session that never ran in a backend of this kind has no record
        std::fs::write(dir.join("dddd.json"), r#"{"status":"done"}"#).unwrap();
        let ids = |server| marks_in(&dir, server).into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        assert_eq!(ids(None), ["aaaa"]);
        assert_eq!(ids(Some("/tmp/lab.sock")), ["bbbb"]);
        assert!(ids(Some("/tmp/other.sock")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_window_key_routes_cli_args_and_viewport_without_mixing_daemon_marks() {
        assert_eq!(inspect_args(None), ["inspect", "--json"]);
        assert_eq!(inspect_args(Some("")), ["inspect", "--json", "--window", ""]);
        assert_eq!(inspect_args(Some("2")), ["inspect", "--json", "--window", "2"]);
        assert_eq!(focus_args("12", None), ["focus", "12"]);
        assert_eq!(focus_args("12", Some("")), ["focus", "12", "--window", ""]);
        assert_eq!(focus_args("12", Some("2")), ["focus", "12", "--window", "2"]);

        assert_eq!(viewport_key(None, None), KIND);
        assert_eq!(viewport_key(Some("/tmp/d.sock"), None), "/tmp/d.sock");
        let keys = [
            viewport_key(None, None),
            viewport_key(None, Some("")),
            viewport_key(None, Some("2")),
            viewport_key(Some("/tmp/d.sock"), None),
            viewport_key(Some("/tmp/d.sock"), Some("")),
            viewport_key(Some("/tmp/d.sock"), Some("2")),
            viewport_key(Some("/tmp/other.sock"), Some("")),
        ];
        let unique: std::collections::HashSet<&str> = keys.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), keys.len(), "{keys:?}");
    }

    #[test]
    fn tui_paths_scope_daemons_and_windows_and_keep_legacy_json_readable() {
        let old: TuiHome = serde_json::from_str(r#"{"pid":4242,"pane":"3","window":"","server":null,"ts":100}"#).unwrap();
        assert_eq!((old.v, old.instance.as_str(), old.phase.as_str()), (0, "", ""));
        assert_eq!(old.pane, "3");
        let mut seen = std::collections::HashSet::new();
        for server in [None, Some("/tmp/a.sock"), Some("/tmp/b.sock")] {
            for window in [None, Some(""), Some("main"), Some("w2"), Some("W2"), Some("a/b"), Some("a:b"), Some("a_b")] {
                assert!(seen.insert(tui_home_path_for(server, window)));
                assert!(seen.insert(tui_origin_path_for(server, window)));
            }
        }
        assert_eq!(tui_home_path_for(None, Some("")), paths::state_dir().join("tern-tui/win-main.json"));
        assert_eq!(tui_origin_path_for(None, Some("")), paths::state_dir().join("tern-tui/from-main.json"));
        assert_eq!(tui_home_path_for(Some("/tmp/."), None), tui_home_path_for(Some("/tmp"), None));
    }

    #[test]
    fn tui_home_tracks_live_block_per_window_and_rejects_stale_or_exited() {
        let main_path = tui_home_path("");
        let w2_path = tui_home_path("w2");
        let weird_path = tui_home_path("win/2:foo");
        assert!(main_path.ends_with("tern-tui/win-main.json"), "{main_path:?}");
        assert!(w2_path.ends_with("tern-tui/win-w2.json"), "{w2_path:?}");
        assert!(weird_path.ends_with("tern-tui/win-win_2_foo.json"), "{weird_path:?}");

        let dir = std::env::temp_dir().join(format!("aca-tui-home-{}", paths::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("win-main.json");
        let w = world();
        let write = |rec: &TuiHome| std::fs::write(&path, serde_json::to_string(rec).unwrap()).unwrap();

        // Live block 3 on matching window and daemon succeeds.
        let rec = TuiHome { pid: 4242, pane: "3".into(), window: String::new(), server: None, ts: 100, ..Default::default() };
        write(&rec);
        assert_eq!(live_tui_home_in(&w, &path, "", None, &|p| p == 4242), Some(rec.clone()));
        // Dead pid or wrong window or wrong daemon server returns None.
        assert_eq!(live_tui_home_in(&w, &path, "", None, &|_| false), None);
        assert_eq!(live_tui_home_in(&w, &path, "w2", None, &|p| p == 4242), None);
        assert_eq!(live_tui_home_in(&w, &path, "", Some("/tmp/other.sock"), &|p| p == 4242), None);
        // Exited block 25769803778 returns None even if pid is alive.
        write(&TuiHome { pane: "25769803778".into(), ..rec.clone() });
        assert_eq!(live_tui_home_in(&w, &path, "", None, &|p| p == 4242), None);
        // Unknown block returns None.
        write(&TuiHome { pane: "999999".into(), ..rec });
        assert_eq!(live_tui_home_in(&w, &path, "", None, &|p| p == 4242), None);

        // Origin handoff consumes fresh matching window entries and rejects stale or mismatched windows.
        assert!(tui_origin_path("").ends_with("tern-tui/from-main.json"));
        assert!(tui_origin_path("w2").ends_with("tern-tui/from-w2.json"));
        let opath = dir.join("from-main.json");
        std::fs::write(&opath, serde_json::to_string(&TuiOrigin { pane: "3".into(), window: String::new(), ts: 500 }).unwrap()).unwrap();
        assert_eq!(take_tui_origin_at(&opath, "", 505), Some("3".into()));
        assert!(!opath.exists(), "origin marker must be consumed once");
        std::fs::write(&opath, serde_json::to_string(&TuiOrigin { pane: "3".into(), window: String::new(), ts: 500 }).unwrap()).unwrap();
        assert_eq!(take_tui_origin_at(&opath, "", 530), None);
        std::fs::write(&opath, serde_json::to_string(&TuiOrigin { pane: "3".into(), window: "w2".into(), ts: 500 }).unwrap()).unwrap();
        assert_eq!(take_tui_origin_at(&opath, "", 505), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auxiliary_blocks_do_not_count_as_terminal_panes_and_close_args_propagate_window() {
        let raw = r#"{"sessions":[{"id":1,"name":"work","shown":true,"tabs":[
            {"id":2,"number":1,"name":"task","shown":true,"blocks":[
                {"id":3,"title":"codex","cwd":"/p","program":"/bin/zsh","args":["-c","exec '/opt/aca' 'tern-run' 'aaaa'"],
                 "command":"exec '/opt/aca' 'tern-run' 'aaaa'","rows":24,"exited":null,"focused":true,"live":true},
                {"id":9001,"title":"README.md","cwd":"/p","program":"","args":[],"command":null,"rows":24,
                 "exited":null,"focused":false,"file":"/p/README.md","live":false},
                {"id":9002,"title":"docs","cwd":"/p","program":"","args":[],"command":null,"rows":24,
                 "exited":null,"focused":false,"browser":"https://example.com","live":false},
                {"id":9003,"title":"git","cwd":"/p","program":"","args":[],"command":null,"rows":24,
                 "exited":null,"focused":false,"git":"/p","live":false}
            ]}
        ]}],"detached":[],"panes":[],"clients":[]}"#;
        let w: World = serde_json::from_str(raw).unwrap();
        let marks = vec![("aaaa".to_string(), mark("3", Some(4242)))];
        let panes = panes_in(&w, &marks, &|pid| pid == 4242);
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].id, "aaaa");
        assert_eq!(panes[0].win_panes, 1);
        assert!(block_exists(&w, "3"));
        assert!(block_exists(&w, "9001"));
        assert!(!block_exists(&w, "999999"));
        assert_eq!(close_args("3", None), vec!["close", "3"]);
        assert_eq!(close_args("3", Some("w2")), vec!["close", "3", "--window", "w2"]);
        assert_eq!(close_args("3", Some("")), vec!["close", "3", "--window", ""]);
    }

    #[test]
    fn owned_tab_blocks_closes_entire_owned_tab_and_protects_adopted_or_shared_tabs() {
        let raw = r#"{"sessions":[{"id":1,"name":"work","shown":true,"tabs":[
            {"id":2,"number":1,"name":"task","shown":true,"blocks":[
                {"id":3,"title":"codex","cwd":"/p","program":"/bin/zsh","args":["-c","exec '/opt/aca' 'tern-run' 'aaaa'"],
                 "command":"exec '/opt/aca' 'tern-run' 'aaaa'","rows":24,"exited":null,"focused":true,"live":true},
                {"id":4,"title":"zsh","cwd":"/p","program":"/bin/zsh","args":[],"command":null,"rows":24,
                 "exited":null,"focused":false,"live":true},
                {"id":5,"title":"README.md","cwd":"/p","program":"","args":[],"command":null,"rows":24,
                 "exited":null,"focused":false,"file":"/p/README.md","live":false}
            ]}
        ]}],"detached":[],"panes":[],"clients":[]}"#;
        let w: World = serde_json::from_str(raw).unwrap();
        let me = std::process::id();
        let live_prog = |_: &str| Some(me);

        // Owned tab: every block in the tab closes together, with `self_pane` ordered last.
        let owned = vec![("aaaa".to_string(), mark("3", Some(4242)))];
        assert_eq!(tab_blocks_to_close(&w, &owned, Some("aaaa"), "tab:2", "3", None, &live_prog), vec!["3", "4", "5"]);
        assert_eq!(tab_blocks_to_close(&w, &owned, Some("aaaa"), "tab:2", "3", Some("4"), &live_prog), vec!["3", "5", "4"]);
        assert_eq!(tab_blocks_to_close(&w, &owned, None, "tab:2", "", Some("4"), &live_prog), vec!["3", "5", "4"]);
        assert!(tab_exists(&w, "tab:2") && !tab_exists(&w, "tab:999"));
        assert!(tab_in_front(&w, "tab:2", "3"));

        // Even after block 3 already auto-closed on exit-0, `sid = "tab:2"` still closes remaining sibling blocks 4 & 5.
        let mut w_after_exit = w.clone();
        w_after_exit.sessions[0].tabs[0].blocks.retain(|b| b.id != 3);
        assert_eq!(tab_blocks_to_close(&w_after_exit, &owned, Some("aaaa"), "tab:2", "3", None, &live_prog), vec!["4", "5"]);

        // Tab shared with a second aca session: only closes `aaaa`'s block, leaving `bbbb` and sibling alone.
        let shared = vec![("aaaa".to_string(), mark("3", Some(4242))), ("bbbb".to_string(), mark("4", Some(4243)))];
        assert_eq!(tab_blocks_to_close(&w, &shared, Some("aaaa"), "tab:2", "3", None, &live_prog), vec!["3"]);

        // Adopted tab with live user shell: protects the user's shell and sibling blocks.
        let adopted_marks = vec![("aaaa".to_string(), adopted("3", 7001))];
        assert!(tab_blocks_to_close(&w, &adopted_marks, Some("aaaa"), "tab:2", "3", None, &live_prog).is_empty());
        assert!(tab_blocks_to_close(&w, &adopted_marks, None, "tab:2", "", None, &live_prog).is_empty());
    }
}
