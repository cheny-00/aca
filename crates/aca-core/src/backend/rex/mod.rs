//! The Rex backend (<https://www.superlogical.com/rex>): Rex holds the sessions, aca keeps records on top.
//!
//! How aca's sessions sit in Rex: one aca session is one Rex window (a tab), its agent in a terminal block that runs
//! `aca rex-run <id>` ([`crate::rex_run`]). Rex keeps no marks of ours, so which block is whose is in aca's own state:
//! `Run.backend` ([`BackendState`]) holds the block and the pid of the `rex-run` in it. A pane's pid and whether it's dead go
//! by that pid ([`panes_in`]), never by the process Rex reports for the block: the relay records reports under its own pid, and
//! the block may hold a shell above it. Rex sessions are groups of tabs: a new tab opens in the Rex session of the terminal this
//! process runs in (`$REX_BLOCK`), else in the one labeled `aca` (made on first use).
//!
//! Every read is one `rex do` running one Lua script ([`WORLD`]): about 20 ms each time. Every call goes to the server
//! `REX_SERVER` names (passed as `-S`), else the default local one, and never starts a server (`--autostart=false`).

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use super::{Attention, Backend, Going, Here, Key, New, Pane, Paste, PasteError, SessionInfo, Shot, Spawn, Target, Viewer};
use crate::paths::{self, Res};
use crate::runtime::{self, BackendState};
use crate::tr;

pub mod again;
pub mod group;
pub mod keys;

/// The Rex backend
pub struct Rex;

/// The kind written into `Run.backend`
pub const KIND: &str = "rex";
/// The Rex session new tabs go into when this process isn't in a Rex terminal
const HOME_SESSION: &str = "aca";
/// How long [`Backend::create`] waits for `aca rex-run` to say it's up
const UP_WITHIN: Duration = Duration::from_secs(15);

/// What Rex has, read in one go: every session, its windows (tabs) and their terminal blocks; and, when asked for, the apps
/// connected (Rex.app on this Mac or another device)
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct World {
    #[serde(default, deserialize_with = "list")]
    pub sessions: Vec<RexSession>,
    #[serde(default, deserialize_with = "list")]
    pub clients: Vec<RexClient>,
    /// The server's configuration has rex-aca's `aca_jump` action (its jump mode): sessions and groups get letters
    /// ([`keys`])
    #[serde(default)]
    pub jump: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct RexSession {
    pub session_id: String,
    pub label: String,
    /// The window the session shows (its active tab; the same for every app showing the session)
    pub active: String,
    #[serde(deserialize_with = "list")]
    pub windows: Vec<RexWindow>,
}

/// An app connected to the server (`client.list`, kind app)
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct RexClient {
    pub client_id: String,
    /// connected, or lost while it may still come back
    pub connection_state: String,
    /// The sessions it joined (`session.attach`): an app joins the one it shows. Which one it shows when it joined several,
    /// and whether it's in front, the server doesn't know
    #[serde(deserialize_with = "list")]
    pub session_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct RexWindow {
    pub window_id: String,
    pub label: String,
    /// Its place among the session's tabs, from 0
    pub index: u32,
    /// The block focused in it
    pub focused: String,
    #[serde(deserialize_with = "list")]
    pub blocks: Vec<RexBlock>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct RexBlock {
    pub block_id: String,
    pub label: String,
    /// The terminal title the program set
    pub title: String,
    /// What runs in it, as Rex sees it (the terminal's `process` method)
    pub process: Option<Processes>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Processes {
    /// The terminal's first process
    pub child: Option<Proc>,
    /// The one in the foreground now
    pub foreground: Option<Proc>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Proc {
    pub pid: u32,
    pub name: String,
    pub cwd: String,
}

/// A list Lua wrote: an empty Lua table comes out as `{}`, not `[]`
fn list<'de, D: Deserializer<'de>, T: DeserializeOwned>(d: D) -> Result<Vec<T>, D::Error> {
    match Value::deserialize(d)? {
        Value::Array(a) => a.into_iter().map(|v| serde_json::from_value(v).map_err(serde::de::Error::custom)).collect(),
        _ => Ok(vec![]),
    }
}

/// Attaches to every session (needed before asking about one), and `where_is[block or window id]` = its session. Only to
/// read and act: this connection doesn't join any session (it isn't one of a session's clients, as Rex.app is), and with the
/// `session` scope it isn't sent the terminals' output or the client events either
const PRELUDE: &str = r#"
rex.call("session.attach_all", { event_scope = "session" })
local function each(t) return type(t) == "table" and t or {} end
local where_is = {}
for _, s in ipairs(each((rex.call("session.list") or {}).sessions)) do
  for _, b in ipairs(each((rex.call("session.list_blocks", { session_id = s.session_id }) or {}).blocks)) do
    where_is[b.block_id] = s.session_id
    if b.window_id then where_is[b.window_id] = s.session_id end
  end
end
local function method(block, name, args)
  return (rex.call("block.method", { session_id = where_is[block], block_id = block, method = name, args = args or {} }))
end
"#;

/// Every session, window and terminal block, with each block's title and processes
const WORLD: &str = r#"
local out = { sessions = {} }
for _, s in ipairs(each((rex.call("session.list") or {}).sessions)) do
  local v = rex.call("session.view", { session_id = s.session_id }) or {}
  local S = { session_id = s.session_id, label = s.label, active = v.active_window_id, windows = {} }
  for wi, w in ipairs(each(v.windows)) do
    local W = { window_id = w.window_id, label = w.label, index = wi - 1, focused = w.focused_block_id, blocks = {} }
    for _, layer in ipairs(each(w.layers)) do
      for _, b in ipairs(each(layer.blocks)) do
        if b.creator_name == "com.superlogical.terminal" then
          W.blocks[#W.blocks + 1] = {
            block_id = b.block_id, label = b.label,
            title = (method(b.block_id, "title") or {}).title, process = method(b.block_id, "process"),
          }
        end
      end
    end
    S.windows[#S.windows + 1] = W
  end
  out.sessions[#out.sessions + 1] = S
end
if rex.args.clients then out.clients = (rex.call("client.list", { kinds = { "app" } }) or {}).clients end
for _, a in ipairs(each((rex.call("client.keymap", { server_actions = "configured" }) or {}).actions)) do
  if a.name == "aca_jump" then out.jump = true end
end
return out
"#;

/// Going to a place: focus `rex.args.block` (its tab becomes the one its Rex session shows), then ask each app in
/// `rex.args.clients` to show that Rex session on that tab (`session.select`, which an app takes from another client only with
/// Remote Control on). Returns the apps that did and why the others didn't
const GO: &str = r#"
local a = rex.args
local _, e = rex.call("session.focus_block", { session_id = a.session, block_id = a.block })
if e then error(tostring(e), 0) end
local out = { switched = {}, failed = {} }
for _, c in ipairs(each(a.clients)) do
  local _, err = rex.call("client.perform", { client_id = c, action = "session.select",
    args = { session_id = a.session, window_id = a.window }, timeout_ms = 3000 })
  if err then out.failed[#out.failed + 1] = tostring(err) else out.switched[#out.switched + 1] = c end
end
return out
"#;

/// Screens: `rex.args.blocks`, each as `format` text; `rows` = the terminal's height, to cut the scrollback off
const SCREENS: &str = r#"
local out = {}
for i, b in ipairs(each(rex.args.blocks)) do
  local f = method(b, "format", { format = rex.args.format, unwrap = rex.args.unwrap })
  local z = method(b, "size")
  out[i] = { content = f and f.content or "", rows = z and z.rows or 0 }
end
return out
"#;

/// Typing into `rex.args.block`: `rex.args.parts`, in order, on one connection. A part is `{ paste = text }`, `{ file = path }`
/// (pasted), `{ key = name }`, `{ write = bytes }` or `{ wait = seconds }`
const TYPE: &str = r#"
local b = rex.args.block
local s = where_is[b]
if not s then error("no block " .. tostring(b), 0) end
for _, p in ipairs(each(rex.args.parts)) do
  local r, e = true, nil
  if p.paste or p.file then
    local text = p.paste
    if p.file then
      local f = assert(io.open(p.file, "rb"))
      text = f:read("*a")
      f:close()
    end
    r, e = rex.call("block.event", { session_id = s, block_id = b, event = { type = "paste", payload = { text = text } } })
  elseif p.key then
    r, e = rex.call("block.event", { session_id = s, block_id = b, event = { type = "key", payload = { key = p.key } } })
  elseif p.write then
    r, e = rex.call("block.method", { session_id = s, block_id = b, method = "write", args = { data = p.write } })
  elseif p.wait then
    rex.sleep(p.wait)
  end
  if e then error(e, 0) end
end
"#;

/// The `rex` program: next to the server whose terminal this is (`$REX_BIN_DIR`), on PATH, or where the Mac app keeps it
fn rex_bin() -> PathBuf {
    let dir = std::env::var_os("REX_BIN_DIR").map(PathBuf::from).map(|d| d.join("rex")).filter(|p| p.is_file());
    let on_path = || {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path).map(|d| d.join("rex")).find(|f| f.is_file())
    };
    let app = || {
        let p = paths::home()
            .join("Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex");
        p.is_file().then_some(p)
    };
    dir.or_else(on_path).or_else(app).unwrap_or_else(|| PathBuf::from("rex"))
}

/// Whether there's a `rex` program to run
pub fn available() -> bool {
    let p = rex_bin();
    p.is_absolute() && p.is_file()
}

/// The server to talk to: `REX_SERVER` (Rex sets it in its terminals), passed on as `-S`; None = rex's own default
fn server() -> Option<String> {
    std::env::var("REX_SERVER").ok().filter(|v| !v.is_empty())
}

/// A `rex` command for the server in use, never starting one
fn rex() -> Command {
    let mut c = Command::new(rex_bin());
    if let Some(s) = server() {
        c.arg("-S").arg(s);
    }
    c.arg("--autostart=false");
    c
}

/// Runs `rex` with these arguments; its output, or its message
fn call<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Res<String> {
    let o = rex().args(args).stdin(Stdio::null()).output().map_err(|e| tr!("无法运行 rex:{e}", "can't run rex: {e}"))?;
    if !o.status.success() {
        let msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
        return Err(if msg.is_empty() { tr!("rex 退出码 {}", "rex exited with {}", o.status.code().unwrap_or(-1)) } else { msg });
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Runs a Lua script (after [`PRELUDE`]) with `args` as `rex.args`; what it returns, as JSON text
fn lua(script: &str, args: &Value) -> Res<String> {
    let mut c = rex();
    c.args(["do", "--args"]).arg(args.to_string()).arg("-");
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| tr!("无法运行 rex:{e}", "can't run rex: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(PRELUDE.as_bytes());
        let _ = stdin.write_all(script.as_bytes());
    }
    let o = child.wait_with_output().map_err(|e| e.to_string())?;
    if !o.status.success() {
        let msg = String::from_utf8_lossy(&o.stderr).trim().trim_start_matches("Error: ").to_string();
        return Err(if msg.is_empty() { tr!("rex 退出码 {}", "rex exited with {}", o.status.code().unwrap_or(-1)) } else { msg });
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Everything Rex has now; empty when no server runs or rex isn't there
pub fn world() -> World {
    try_world().unwrap_or_default()
}

/// Everything Rex has now, or why it can't be read
fn try_world() -> Res<World> {
    read_world(false)
}

/// The same, with the connected apps (`clients`) too
pub(crate) fn read_world(clients: bool) -> Res<World> {
    let out = lua(WORLD, &json!({ "clients": clients }))?;
    let w: World =
        serde_json::from_str(&out).map_err(|e| tr!("rex 给出的会话列表无法读取:{}", "can't read the sessions rex gave: {}", e))?;
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(w.clone());
    Ok(w)
}

/// What this process read from Rex last ([`read_world`])
static LAST: std::sync::Mutex<Option<World>> = std::sync::Mutex::new(None);

/// What this process read from Rex last, if it did: for working on the same reading (`aca ls --json` giving the letters of
/// the panes it listed)
pub fn last_world() -> Option<World> {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The Rex blocks aca sessions run in, from their state files: (session id, where)
pub fn marks() -> Vec<(String, BackendState)> {
    #[derive(Deserialize)]
    struct Only {
        #[serde(default)]
        backend: Option<BackendState>,
    }
    let Ok(dir) = std::fs::read_dir(paths::state_dir().join("run")) else { return vec![] };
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
        if b.kind == KIND && !b.pane.is_empty() {
            out.push((id, b));
        }
    }
    out
}

/// Whether process `pid` is alive (one of another user's counts too)
pub fn alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    unsafe { libc::kill(pid as i32, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

/// Every terminal block as a pane. A block an aca session runs in (`marks`) gets that session's id, and its pid is the runner
/// recorded there while `alive` says it runs; once it doesn't, the pane is dead (pid 0). Other blocks go by what Rex says.
/// A session whose block isn't in Rex any more has no pane at all
pub fn panes_in(world: &World, marks: &[(String, BackendState)], alive: &dyn Fn(u32) -> bool) -> Vec<Pane> {
    let mut out = vec![];
    for s in &world.sessions {
        for w in &s.windows {
            for (i, b) in w.blocks.iter().enumerate() {
                let procs = b.process.clone().unwrap_or_default();
                let fg = procs.foreground.clone().or_else(|| procs.child.clone()).unwrap_or_default();
                let (id, pid, dead) = match marks.iter().find(|(_, m)| m.pane == b.block_id) {
                    Some((id, m)) => {
                        let live = m.runner_pid.filter(|&p| alive(p));
                        (id.clone(), live.unwrap_or(0), live.is_none())
                    }
                    None => (String::new(), procs.child.as_ref().map_or(0, |c| c.pid), procs.child.is_none()),
                };
                // An aca session's title is the agent's: without the letter its runner writes before it
                let title = if id.is_empty() { b.title.clone() } else { keys::bare_title(&b.title).to_string() };
                out.push(Pane {
                    agent: !id.is_empty(),
                    id,
                    sid: w.window_id.clone(),
                    space: s.session_id.clone(),
                    session: w.label.clone(),
                    pane: b.block_id.clone(),
                    pid,
                    cmd: fg.name,
                    dead,
                    window: w.index,
                    index: i as u32,
                    path: fg.cwd,
                    win_panes: w.blocks.len() as u32,
                    win_name: w.label.clone(),
                    title,
                    seen: Attention::default(),
                });
            }
        }
    }
    out
}

/// One pane by its handle: a block id, or a window id for the block focused in that window
pub fn pane_in(world: &World, panes: &[Pane], at: &str) -> Option<Pane> {
    if let Some(p) = panes.iter().find(|p| p.pane == at) {
        return Some(p.clone());
    }
    let w = world.sessions.iter().flat_map(|s| &s.windows).find(|w| w.window_id == at)?;
    let focused = panes.iter().find(|p| p.pane == w.focused);
    focused.or_else(|| panes.iter().find(|p| p.sid == at)).cloned()
}

/// Rows for [`Backend::sessions`]: one per window (an aca session is a tab)
pub fn sessions_in(world: &World, panes: &[Pane]) -> Vec<SessionInfo> {
    let mut out = vec![];
    for w in world.sessions.iter().flat_map(|s| &s.windows) {
        let mine: Vec<&Pane> = panes.iter().filter(|p| p.sid == w.window_id).collect();
        let current = mine.iter().find(|p| p.pane == w.focused).or(mine.first());
        let tag = mine.iter().find(|p| p.agent).map(|p| p.id.clone()).unwrap_or_default();
        out.push(SessionInfo {
            id: w.window_id.clone(),
            name: w.label.clone(),
            tag,
            cmd: current.map(|p| p.cmd.clone()).unwrap_or_default(),
            path: current.map(|p| p.path.clone()).unwrap_or_default(),
        });
    }
    out
}

/// What a new session's runner runs: written by [`Backend::create`] for `aca rex-run` to take, so the agent starts the way
/// the session layer prepared it (fresh, with its opening message), not worked out again
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Spawned {
    pub dir: String,
    pub env: Vec<(String, String)>,
    pub argv: Vec<String>,
}

fn spawn_file(id: &str) -> PathBuf {
    paths::state_dir().join("rex").join(format!("{id}.json"))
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

impl Spawned {
    fn of(run: &Spawn) -> Spawned {
        Spawned { dir: run.dir.to_string(), env: run.env.to_vec(), argv: run.argv.to_vec() }
    }
}

/// `aca rex-run <id>`, naming aca as the session's command does (`ACA_BIN`), else this program
fn runner_argv(run: &Spawn, id: &str) -> Vec<String> {
    let aca = run
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == "ACA_BIN")
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "aca".into());
    vec![aca, "rex-run".into(), id.into()]
}

/// Notes the block a session's runner is to run in, and waits for the runner to say it's up there (it writes its own pid).
/// Not up in time: what was left for it is taken back
fn wait_up(id: &str, block: &str) -> Res<()> {
    runtime::update(id, |r| {
        let b = r.backend.get_or_insert_with(Default::default);
        b.kind = KIND.into();
        // The runner may have written its own already
        if b.pane != block {
            b.pane = block.to_string();
            b.runner_pid = None;
        }
        // The server the tab is on, for the runner to put back if Rex brings the tab back without it
        if let Some(s) = server() {
            b.server = Some(s);
        }
    });
    let t = Instant::now();
    loop {
        let b = runtime::load(id).backend.unwrap_or_default();
        if b.pane == block && b.runner_pid.is_some_and(alive) {
            return Ok(());
        }
        if t.elapsed() > UP_WITHIN || crate::backend::out_of_time() {
            take_spawn(id);
            return Err(tr!(
                "Rex 标签页里的 aca rex-run 在 {} 秒内没有启动",
                "aca rex-run didn't start in its Rex tab within {} seconds",
                t.elapsed().as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Waits for a new tab's shell to be at its prompt: it's the block's foreground process and has drawn something
fn shell_ready(rex: &Rex, block: &str) -> Res<()> {
    let t = Instant::now();
    loop {
        if rex.pane(block).is_ok_and(|p| at_a_shell(&p)) && !rex.capture(block, Shot::default()).trim().is_empty() {
            return Ok(());
        }
        if t.elapsed() > UP_WITHIN {
            return Err(tr!(
                "Rex 新标签页里的 shell 在 {} 秒内没有就绪",
                "the shell in the new Rex tab wasn't ready within {} seconds",
                UP_WITHIN.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Shells a block can be sitting at (a login shell's name starts with `-`)
const SHELLS: [&str; 8] = ["zsh", "bash", "fish", "sh", "dash", "ksh", "tcsh", "nu"];

/// Whether the block is at a shell's prompt: the shell is what runs in its foreground
fn at_a_shell(p: &Pane) -> bool {
    !p.pane.is_empty() && SHELLS.contains(&p.cmd.trim_start_matches('-'))
}

/// A command line for a shell: `env NAME=value … argv…`, each word in single quotes. It starts with a space, so it stays out
/// of your shell history where the shell skips such lines (zsh's `HIST_IGNORE_SPACE`, bash's `HISTCONTROL=ignorespace`) and
/// out of atuin's, which always skips them (checked with atuin 18.24.6)
fn shell_line(env: &[String], argv: &[String]) -> String {
    let q = |w: &str| format!("'{}'", w.replace('\'', "'\\''"));
    let mut words = vec![" env".to_string()];
    words.extend(env.iter().map(|e| q(e)));
    words.extend(argv.iter().map(|a| q(a)));
    words.join(" ")
}

/// The fields of `rex window new --json` / `rex new --json` that matter here
fn created(out: &str) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(out).ok()?;
    let w = v.get("initial_windows").and_then(|w| w.get(0)).unwrap_or(&v);
    let window = w.get("window_id")?.as_str()?.to_string();
    let block = w.get("block_ids")?.get(0)?.as_str()?.to_string();
    Some((window, block))
}

/// Where to open a new tab. Asked from a terminal (`here`, `$REX_BLOCK`): that terminal's Rex session, and an error when this
/// server has no such terminal (`$REX_SERVER` names another server than the terminal's), rather than a tab somewhere else.
/// Not asked from one: the session labeled `aca` (None = none yet, a new one is made)
fn home_session(world: &World, here: Option<&str>) -> Res<Option<String>> {
    let holds = |s: &RexSession, b: &str| s.windows.iter().flat_map(|w| &w.blocks).any(|x| x.block_id == b);
    let Some(b) = here else {
        return Ok(world.sessions.iter().find(|s| s.label.eq_ignore_ascii_case(HOME_SESSION)).map(|s| s.session_id.clone()));
    };
    match world.sessions.iter().find(|s| holds(s, b)) {
        Some(s) => Ok(Some(s.session_id.clone())),
        None => Err(tr!(
            "REX_BLOCK 指向的终端({})不在这个 Rex 服务上,未打开标签页",
            "REX_BLOCK names a terminal ({}) that isn't on this Rex server; no tab opened",
            b
        )),
    }
}

/// `--env` for the runner's terminal: where aca keeps its things and which backend, so `aca rex-run` (and Rex bringing it back
/// after a restart) finds the same ones. Saved with the terminal by Rex
fn runner_env() -> Vec<String> {
    runner_env_of(|k| std::env::var(k).ok())
}

/// [`runner_env`], from these variables. With the Rex server too (`REX_SERVER`), so what runs in the tab (the agent's hooks,
/// trust-watch, aca commands the agent runs) talks to the server the tab is on: Rex 1.0.1 doesn't put `REX_SERVER` in the
/// terminals of a server with its own `--listen`, and without it they'd go to the default server. A resume rule can't keep
/// it (Rex reserves `REX_*` names); whether a tab Rex brings back after a restart still has it isn't checked
fn runner_env_of(var: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut out = vec![format!("ACA_BACKEND={KIND}")];
    for k in ["ACA_HOME", "ACA_LANG", "REX_SERVER"] {
        if let Some(v) = var(k).filter(|v| !v.is_empty()) {
            out.push(format!("{k}={v}"));
        }
    }
    out
}

/// The `rex` arguments that open a tab with your shell in `dir`: in Rex session `session`, or a new Rex session labeled `aca`
pub fn open_args(session: Option<&str>, dir: &str, env: &[String]) -> Vec<String> {
    let mut a: Vec<String> = match session {
        Some(s) => ["window", "new", "-s", s, "--json", "--focus=false"].map(String::from).to_vec(),
        None => ["new", HOME_SESSION, "--json"].map(String::from).to_vec(),
    };
    a.extend(["-c".into(), dir.into()]);
    for e in env {
        a.extend(["--env".into(), e.clone()]);
    }
    a
}

/// A key as a part for [`TYPE`]: a key event names the physical key by its W3C `KeyboardEvent.code` in snake_case
/// (`arrow_down`, not `down`: Rex 1.0.1 drops a key it doesn't know without an error); a character is typed as text
fn key_name(k: Key) -> Value {
    match k {
        Key::Char(c) => json!({ "write": c.to_string() }),
        Key::Enter => json!({ "key": "enter" }),
        Key::Escape => json!({ "key": "escape" }),
        Key::Up => json!({ "key": "arrow_up" }),
        Key::Down => json!({ "key": "arrow_down" }),
    }
}

/// Types `parts` into a block ([`TYPE`])
fn type_parts(block: &str, parts: Vec<Value>) -> Res<()> {
    lua(TYPE, &json!({ "block": block, "parts": parts })).map(drop)
}

fn paste_part(what: Paste) -> Value {
    match what {
        Paste::Text(t) => json!({ "paste": t }),
        Paste::File(p) => json!({ "file": p.to_string_lossy() }),
    }
}

/// Screens of blocks in one `rex do`; the screen alone (the last `rows` lines) unless scrollback is asked for
fn screens(blocks: &[&str], how: Shot) -> Vec<String> {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct One {
        content: String,
        rows: usize,
    }
    let args = json!({ "blocks": blocks, "format": if how.ansi { "vt" } else { "text" }, "unwrap": how.join });
    let got: Vec<One> = lua(SCREENS, &args).ok().and_then(|o| serde_json::from_str::<Value>(&o).ok()).map_or(vec![], |v| match v {
        Value::Array(a) => a.into_iter().map(|x| serde_json::from_value(x).unwrap_or_default()).collect(),
        _ => vec![],
    });
    blocks.iter().enumerate().map(|(i, _)| got.get(i).map_or(String::new(), |o| cut(&o.content, o.rows, how.back))).collect()
}

/// The text with Rex's line ends, cut to the screen plus `back` lines above it (`rows` 0 = keep all)
fn cut(content: &str, rows: usize, back: u32) -> String {
    let text = content.replace("\r\n", "\n");
    let mut lines: Vec<&str> = text.lines().collect();
    // A screen ends in its empty rows; the scrollback above is everything before the last `rows`
    if rows > 0 {
        let keep = rows + back as usize;
        if lines.len() > keep {
            lines.drain(..lines.len() - keep);
        }
    }
    lines.iter().map(|l| format!("{l}\n")).collect()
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

/// Where going to a session lands: the Rex session, the tab in it and the block in that
#[derive(Clone, Debug, PartialEq)]
pub struct Spot {
    pub session: String,
    pub window: String,
    pub block: String,
}

/// Where going to `to` lands: the block `to.pane` names; else the tab `to.session` names (a window id, or the label of one
/// tab: an aca session's tab is labeled after it), on the block focused in it; a block id there works too
pub fn spot_of(world: &World, to: &Target) -> Option<Spot> {
    let tabs = || world.sessions.iter().flat_map(|s| s.windows.iter().map(move |w| (s, w)));
    let at =
        |s: &RexSession, w: &RexWindow, b: &str| Spot { session: s.session_id.clone(), window: w.window_id.clone(), block: b.to_string() };
    let block = |id: &str| tabs().find_map(|(s, w)| w.blocks.iter().any(|b| b.block_id == id).then(|| at(s, w, id)));
    if let Some(found) = to.pane.filter(|p| !p.is_empty()).and_then(block) {
        return Some(found);
    }
    let named = tabs().find(|(_, w)| w.window_id == to.session).or_else(|| {
        let mut labeled = tabs().filter(|(_, w)| !to.session.is_empty() && w.label == to.session);
        // A label two tabs share names neither
        labeled.next().filter(|_| labeled.next().is_none())
    });
    match named {
        Some((s, w)) => {
            let b = w.blocks.iter().find(|b| b.block_id == w.focused).or(w.blocks.first())?;
            Some(at(s, w, &b.block_id))
        }
        None => block(to.session),
    }
}

/// The Rex session a block is in
fn session_of(world: &World, block: &str) -> Option<String> {
    let mut all = world.sessions.iter().flat_map(|s| s.windows.iter().flat_map(move |w| w.blocks.iter().map(move |b| (s, b))));
    all.find(|(_, b)| b.block_id == block).map(|(s, _)| s.session_id.clone())
}

/// Which apps go along to `to` (a Rex session): the one asked for; none when this terminal is in that Rex session already
/// (focusing the tab is enough: every app showing the session follows); else the apps that joined this terminal's Rex session
/// (`here`), and when none did or this isn't a Rex terminal, every app connected
pub fn viewers(world: &World, asked: Option<&str>, here: Option<&str>, to: &str) -> Vec<String> {
    if let Some(c) = asked.filter(|c| !c.is_empty()) {
        return vec![c.to_string()];
    }
    if here == Some(to) {
        return vec![];
    }
    let apps: Vec<&RexClient> = world.clients.iter().filter(|c| c.connection_state != "lost").collect();
    let near: Vec<&RexClient> = apps.iter().copied().filter(|c| here.is_some_and(|h| c.session_ids.iter().any(|s| s == h))).collect();
    let pick = if near.is_empty() { apps } else { near };
    pick.into_iter().map(|c| c.client_id.clone()).collect()
}

/// The arguments [`GO`] runs with
pub fn go_args(spot: &Spot, clients: &[String]) -> Value {
    json!({ "session": spot.session, "window": spot.window, "block": spot.block, "clients": clients })
}

/// What [`GO`] did
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Went {
    #[serde(deserialize_with = "list")]
    switched: Vec<String>,
    #[serde(deserialize_with = "list")]
    failed: Vec<String>,
}

/// The tail of rex's error (`… (status=403 code=refused)` → its message), for saying why an app didn't switch
fn rex_reason(e: &str) -> String {
    let e = e.rsplit_once(" failed: ").map_or(e, |(_, m)| m);
    e.split(" (status=").next().unwrap_or(e).trim().to_string()
}

impl Backend for Rex {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn panes(&self) -> Vec<Pane> {
        panes_in(&world(), &marks(), &alive)
    }

    fn server(&self) -> Option<String> {
        server()
    }

    fn pane(&self, at: &str) -> Res<Pane> {
        let w = world();
        let panes = panes_in(&w, &marks(), &alive);
        pane_in(&w, &panes, at).ok_or_else(|| tr!("Rex 中没有 {at}", "{at} isn't in Rex"))
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        let w = world();
        sessions_in(&w, &panes_in(&w, &marks(), &alive))
    }

    fn capture(&self, pane: &str, how: Shot) -> String {
        screens(&[pane], how).pop().unwrap_or_default()
    }

    fn capture_many(&self, panes: &[&str], how: Shot) -> Vec<String> {
        if panes.is_empty() {
            return vec![];
        }
        screens(panes, how)
    }

    /// A tab with your shell, and `aca rex-run <id>` typed into it once it's at its prompt: the runner starts the agent the
    /// session layer prepared (left for it in a file). A shell under it, not the runner as the tab's program, so the tab is the
    /// same as one Rex brings back after a restart: once the agent has stopped it's back at the prompt, and starting the
    /// session again types the runner in again ([`Backend::respawn`]). Returns once the runner is up, with the window id; a
    /// runner that doesn't come up takes its tab with it
    fn create(&self, new: &New) -> Res<String> {
        self.create_in(new, None)
    }

    /// [`Backend::create`] in Rex session `held` (its group's), else where tabs of no group go
    fn create_in(&self, new: &New, held: Option<&str>) -> Res<String> {
        let here = std::env::var("REX_BLOCK").ok().filter(|b| !b.is_empty());
        let home = group::place_for(&try_world()?, here.as_deref(), held)?;
        leave_spawn(new.id, &Spawned::of(&new.run))?;
        let args = open_args(home.as_deref(), new.run.dir, &runner_env());
        let out = call(&args).inspect_err(|_| {
            take_spawn(new.id);
        })?;
        let Some((window, block)) = created(&out) else {
            take_spawn(new.id);
            return Err(tr!("rex 没有给出新标签页:{}", "rex gave no new tab: {}", out.trim()));
        };
        let line = shell_line(&runner_env(), &runner_argv(&new.run, new.id));
        let up =
            shell_ready(self, &block).and_then(|_| self.paste_and_enter(&block, Paste::Text(&line))).and_then(|_| wait_up(new.id, &block));
        if let Err(e) = up {
            take_spawn(new.id);
            let _ = call(&["window", "close", window.as_str()]);
            return Err(e);
        }
        Ok(window)
    }

    /// Rex can't start another program in a terminal block. What it can do: type the runner's command into the shell the
    /// block is at (what a tab Rex brought back after a restart is left with once its runner exits). A block whose program
    /// exited with nothing left in it can't be used again: close it, and starting the session opens a new tab
    fn respawn(&self, pane: &str, run: Option<&Spawn>) -> Res<()> {
        let run = run.ok_or_else(|| super::unsupported(KIND))?;
        let id = run.env.iter().rev().find(|(k, _)| k == "ACA_SESSION_ID").map(|(_, v)| v.clone()).unwrap_or_default();
        if again::waiting(&id, pane).is_some() {
            return again::resume(&id, pane, run);
        }
        let p = self.pane(pane)?;
        if id.is_empty() || !at_a_shell(&p) {
            return Err(tr!(
                "Rex 不能在原处重新启动这个标签页里的程序:关掉这个标签页后再启动(会打开新标签页)",
                "Rex can't start a program again in this tab: close the tab, then start the session (it opens a new one)"
            ));
        }
        leave_spawn(&id, &Spawned::of(run))?;
        let line = shell_line(&runner_env(), &runner_argv(run, &id));
        if let Err(e) = self.paste_and_enter(pane, Paste::Text(&line)) {
            take_spawn(&id);
            return Err(e);
        }
        wait_up(&id, pane)
    }

    fn kill_pane(&self, pane: &str) -> Res<()> {
        call(&["block", "close", pane]).map(drop)
    }

    /// `session` is the window (tab)
    fn kill_session(&self, session: &str) -> Res<()> {
        call(&["window", "close", session]).map(drop)
    }

    fn paste(&self, pane: &str, what: Paste) -> Result<(), PasteError> {
        type_parts(pane, vec![paste_part(what)]).map_err(PasteError::Failed)
    }

    fn keys(&self, pane: &str, keys: &[Key]) -> Res<()> {
        type_parts(pane, keys.iter().map(|&k| key_name(k)).collect())
    }

    /// The paste and Enter as two events on one connection, in order: nothing else gets between them from aca's side. The
    /// terminal's `input` method that does both in one call isn't in Rex 1.0.1 (build 2275)
    fn paste_and_enter(&self, pane: &str, what: Paste) -> Res<()> {
        type_parts(pane, vec![paste_part(what), json!({ "wait": 0.15 }), json!({ "key": "enter" })])
    }

    /// No way yet to tell which tab you're typing in: anyone using this Mac's keyboard or mouse within `secs` seconds counts
    /// (better to wait for nothing than to type over you)
    fn typing(&self, _pane: &str, secs: u64) -> bool {
        idle_secs().is_some_and(|idle| idle < secs)
    }

    fn here(&self) -> Here {
        match self.self_pane() {
            Some(b) => Here::Pane(b),
            None => Here::Outside,
        }
    }

    fn self_pane(&self) -> Option<String> {
        std::env::var("REX_BLOCK").ok().filter(|b| !b.is_empty())
    }

    /// The window: [`Backend::pane`] takes it for the block focused in it
    fn session_pane(&self, session: &str) -> String {
        session.to_string()
    }

    fn session_named(&self, name: &str) -> String {
        let w = world();
        let found = w.sessions.iter().flat_map(|s| &s.windows).find(|x| x.label == name).map(|x| x.window_id.clone());
        found.unwrap_or_else(|| name.to_string())
    }

    /// Its tab becomes the one its Rex session shows, with this block focused: every app showing that Rex session follows. Another
    /// Rex session isn't brought up ([`Backend::go`] does that)
    fn focus(&self, pane: &str) {
        let Ok(w) = try_world() else { return };
        if let Some(spot) = spot_of(&w, &Target { session: pane, pane: Some(pane) }) {
            let _ = lua(GO, &go_args(&spot, &[]));
        }
    }

    /// Focuses it in its Rex session ([`Backend::focus`]), then has the app looking on show that Rex session on that tab: the
    /// `client` asked for; when none is, the apps showing this terminal's Rex session if it's another one (nothing more to do
    /// when it's the same), or every app when this isn't a Rex terminal. An app takes that from another program only with Remote
    /// Control on (Rex.app settings); a Lua action shows it on the app that ran it itself (`rex.client.queue`). Always
    /// [`Going::Shown`]: Rex has no terminal to hand over
    fn go(&self, to: &Target, from: &Viewer) -> Res<Going> {
        let w = read_world(true)?;
        let spot = spot_of(&w, to).ok_or_else(|| tr!("Rex 中没有 {}", "{} isn't in Rex", to.pane.unwrap_or(to.session)))?;
        let here = self.self_pane().and_then(|b| session_of(&w, &b));
        let apps = viewers(&w, from.client, here.as_deref(), &spot.session);
        let out = lua(GO, &go_args(&spot, &apps))?;
        let went: Went = serde_json::from_str(&out).unwrap_or_default();
        let label = w.sessions.iter().find(|s| s.session_id == spot.session).map(|s| s.label.clone()).unwrap_or_default();
        let moved = from.client.is_some() || here.as_deref() != Some(spot.session.as_str());
        if !moved || !went.switched.is_empty() {
            return Ok(Going::Shown);
        }
        if apps.is_empty() {
            return Err(tr!(
                "已在 Rex 会话「{label}」中切到这个标签页;没有连接着的 Rex.app 可以切过去",
                "brought its tab up in Rex session “{label}”; no Rex.app is connected to switch there"
            ));
        }
        let why = went.failed.iter().map(|e| rex_reason(e)).collect::<Vec<_>>().join("; ");
        Err(tr!(
            "已在 Rex 会话「{label}」中切到这个标签页,但 Rex.app 没有切过去({why})。Rex.app 要打开 Remote Control 才接受命令行切换;用 aca 在 Rex 中的动作(总览、下一个待处理)跳转不需要",
            "brought its tab up in Rex session “{label}”, but Rex.app didn't switch there ({why}). Rex.app takes that from the command line only with Remote Control on; aca's actions in Rex (overview, next) don't need it"
        ))
    }

    /// For this terminal (`client` None): on its error output, as a command run in a Rex terminal has one. Another app's: not
    /// shown (Rex has no way to put a message on an app)
    fn notify(&self, client: Option<&str>, text: &str) {
        if client.is_none() {
            eprintln!("{text}");
        }
    }

    fn look_command(&self, pane: &str) -> String {
        let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let bin = rex_bin();
        let bin = if bin.is_absolute() { q(&bin.to_string_lossy()) } else { "rex".into() };
        match server() {
            Some(s) => format!("{bin} -S {} capture -b {}", q(&s), q(pane)),
            None => format!("{bin} capture -b {}", q(pane)),
        }
    }

    // Groups and pausing in place: see the `group` and `again` modules
    fn holds_groups(&self) -> bool {
        true
    }

    fn hold_group(&self, group: &str, recorded: &str, dir: &str) -> Res<String> {
        group::hold(group, recorded, dir)
    }

    fn held_here(&self) -> Option<String> {
        group::held_at(&self.self_pane()?)
    }

    fn regroup(&self, id: &str, to: Option<&str>) -> Res<()> {
        group::regroup(id, to)
    }

    fn rename_held(&self, held: &str, path: &str) -> Res<()> {
        group::rename(held, path)
    }

    fn show_letters(&self) -> Res<()> {
        keys::relabel(&try_world()?).map(drop)
    }

    fn pause(&self, pane: &str) -> Res<bool> {
        again::pause(pane)
    }

    fn screen_before_agent(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the batch script printed on a test server (2026-12-08, Rex 1.0.1): one Rex session with three tabs — an aca
    /// session's runner, a block whose runner is gone, and a plain shell. Lua writes an empty list as `{}`
    const WORLD_JSON: &str = r#"{"sessions":[{"label":"lab","session_id":"session:s1","windows":[
      {"window_id":"window:w1","label":"Window w1","index":0,"focused":"block:b1","blocks":[
        {"block_id":"block:b1","label":"shell","title":"✳ 修登录","process":{
          "child":{"pid":4101,"name":"zsh","cwd":"/p"},"foreground":{"pid":4102,"name":"aca","cwd":"/p"}}}]},
      {"window_id":"window:w2","label":"Window w2","index":1,"focused":"block:b2","blocks":[
        {"block_id":"block:b2","label":"shell","title":"","process":{"child":{"pid":4201,"name":"aca","cwd":"/q"}}}]},
      {"window_id":"window:w3","label":"Window w3","index":2,"focused":"block:b3","blocks":[
        {"block_id":"block:b3","label":"shell","title":"","process":{"child":{"pid":4301,"name":"zsh","cwd":"/r"}}},
        {"block_id":"block:b4","label":"shell","title":"","process":{"last_exit":0}}]},
      {"window_id":"window:w4","label":"Window w4","index":3,"focused":"","blocks":{}}]},
      {"label":"empty","session_id":"session:s2","windows":{}}]}"#;

    fn mark(pane: &str, pid: Option<u32>) -> BackendState {
        BackendState { kind: KIND.into(), pane: pane.into(), runner_pid: pid, agent_pid: None, server: None }
    }

    #[test]
    fn a_pane_is_the_runner_pid_while_it_lives_and_dead_without_it() {
        let w: World = serde_json::from_str(WORLD_JSON).unwrap();
        // aaaa runs in b1 (runner 9001 alive); bbbb in b2 (runner 9002 gone); cccc's block was closed in Rex
        let marks = vec![
            ("aaaa".to_string(), mark("block:b1", Some(9001))),
            ("bbbb".to_string(), mark("block:b2", Some(9002))),
            ("cccc".to_string(), mark("block:gone", Some(9003))),
        ];
        let panes = panes_in(&w, &marks, &|pid| pid == 9001);
        let a = panes.iter().find(|p| p.id == "aaaa").unwrap();
        // Not the shell Rex reports for the block (4101), nor its foreground (4102): the runner the relay records under
        assert_eq!((a.pid, a.dead, a.agent, a.pane.as_str(), a.sid.as_str()), (9001, false, true, "block:b1", "window:w1"));
        assert_eq!((a.cmd.as_str(), a.path.as_str(), a.title.as_str()), ("aca", "/p", "✳ 修登录"));
        let b = panes.iter().find(|p| p.id == "bbbb").unwrap();
        assert_eq!((b.pid, b.dead), (0, true));
        // A session whose block Rex doesn't have isn't there at all
        assert!(!panes.iter().any(|p| p.id == "cccc"));
        assert_eq!(super::super::agent_pane(&panes, "cccc"), None);
        // Blocks aca doesn't run go by Rex: a shell, and one whose program exited
        let others: Vec<(&str, u32, bool)> = panes.iter().filter(|p| p.id.is_empty()).map(|p| (p.pane.as_str(), p.pid, p.dead)).collect();
        assert_eq!(others, [("block:b3", 4301, false), ("block:b4", 0, true)]);
        // Where each sits in its tab
        let b4 = panes.iter().find(|p| p.pane == "block:b4").unwrap();
        assert_eq!((b4.window, b4.index, b4.win_panes), (2, 1, 2));
    }

    #[test]
    fn a_runner_never_recorded_is_a_dead_pane_not_the_blocks_process() {
        let w: World = serde_json::from_str(WORLD_JSON).unwrap();
        let panes = panes_in(&w, &[("aaaa".to_string(), mark("block:b1", None))], &|_| true);
        let a = panes.iter().find(|p| p.id == "aaaa").unwrap();
        assert_eq!((a.pid, a.dead), (0, true));
    }

    #[test]
    fn a_window_handle_is_its_focused_block_and_sessions_are_tabs() {
        let w: World = serde_json::from_str(WORLD_JSON).unwrap();
        let marks = vec![("aaaa".to_string(), mark("block:b1", Some(1)))];
        let panes = panes_in(&w, &marks, &|_| true);
        assert_eq!(pane_in(&w, &panes, "window:w3").unwrap().pane, "block:b3");
        assert_eq!(pane_in(&w, &panes, "block:b4").unwrap().pane, "block:b4");
        assert!(pane_in(&w, &panes, "window:nope").is_none());
        let rows = sessions_in(&w, &panes);
        assert_eq!(rows.len(), 4);
        assert_eq!((rows[0].id.as_str(), rows[0].tag.as_str(), rows[0].cmd.as_str()), ("window:w1", "aaaa", "aca"));
        assert_eq!(rows[2].tag, "");
    }

    #[test]
    fn nothing_from_rex_is_no_panes() {
        assert!(panes_in(&World::default(), &[("a".into(), mark("block:b1", Some(1)))], &|_| true).is_empty());
        let w: World = serde_json::from_str(r#"{"sessions":{}}"#).unwrap();
        assert!(w.sessions.is_empty());
    }

    #[test]
    fn a_new_tab_opens_beside_the_terminal_it_was_asked_from() {
        let mut w: World = serde_json::from_str(WORLD_JSON).unwrap();
        // REX_BLOCK set, and on this server: that terminal's session, even with a session labeled aca there
        assert_eq!(home_session(&w, Some("block:b3")), Ok(Some("session:s1".into())));
        w.sessions[1].label = "ACA".into();
        assert_eq!(home_session(&w, Some("block:b3")), Ok(Some("session:s1".into())));
        // REX_BLOCK set, but not on this server (a terminal of another one): an error, not the aca session
        let err = home_session(&w, Some("block:elsewhere")).unwrap_err();
        assert!(err.contains("block:elsewhere"), "{err}");
        assert!(home_session(&World::default(), Some("block:b3")).is_err());
        // REX_BLOCK not set: the session labeled aca, or none yet
        assert_eq!(home_session(&w, None), Ok(Some("session:s2".into())));
        w.sessions[1].label = "work".into();
        assert_eq!(home_session(&w, None), Ok(None));
    }

    #[test]
    fn the_runners_terminal_gets_the_aca_home_and_the_rex_server_it_was_opened_with() {
        fn vars<'a>(set: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
            move |k| set.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        }
        let all = [("ACA_HOME", "/h"), ("ACA_LANG", "en"), ("REX_SERVER", "unix:///lab/rex.sock"), ("REX_BLOCK", "block:b1")];
        assert_eq!(runner_env_of(vars(&all)), ["ACA_BACKEND=rex", "ACA_HOME=/h", "ACA_LANG=en", "REX_SERVER=unix:///lab/rex.sock"]);
        // Unset or empty: left out (the default server's terminals have Rex's own)
        assert_eq!(runner_env_of(vars(&[("REX_SERVER", ""), ("ACA_HOME", "/h")])), ["ACA_BACKEND=rex", "ACA_HOME=/h"]);
        assert_eq!(runner_env_of(vars(&[])), ["ACA_BACKEND=rex"]);
    }

    #[test]
    fn a_new_tab_goes_into_a_session_or_makes_the_aca_one() {
        let env = vec!["ACA_BACKEND=rex".to_string()];
        let argv = ["/x/aca".to_string(), "rex-run".into(), "ab12".into()];
        assert_eq!(
            open_args(Some("session:s1"), "/p", &env),
            ["window", "new", "-s", "session:s1", "--json", "--focus=false", "-c", "/p", "--env", "ACA_BACKEND=rex"]
        );
        assert_eq!(open_args(None, "/p", &env)[..3], ["new", "aca", "--json"]);
        // What's typed into it
        assert_eq!(shell_line(&env, &argv), " env 'ACA_BACKEND=rex' '/x/aca' 'rex-run' 'ab12'");
        // Both answers rex gives: a new window, and a new session with its first window
        let run = r#"{"window_id":"window:w9","block_ids":["block:b9"],"revision":4}"#;
        assert_eq!(created(run), Some(("window:w9".into(), "block:b9".into())));
        let new = r#"{"session_id":"session:s9","initial_windows":[{"window_id":"window:w8","block_ids":["block:b8"]}]}"#;
        assert_eq!(created(new), Some(("window:w8".into(), "block:b8".into())));
    }

    #[test]
    fn the_screen_is_cut_from_rexs_capture_and_idle_time_read_from_ioreg() {
        let content = "old 1\r\nold 2\r\nrow 1\r\nrow 2\r\n";
        assert_eq!(cut(content, 2, 0), "row 1\nrow 2\n");
        assert_eq!(cut(content, 2, 1), "old 2\nrow 1\nrow 2\n");
        assert_eq!(cut(content, 0, 0), "old 1\nold 2\nrow 1\nrow 2\n");
        let out = "    | |   \"HIDIdleTime\" = 42621625000\n    | |   \"Other\" = 1\n";
        assert_eq!(hid_idle(out), Some(42));
        assert_eq!(hid_idle("nothing"), None);
    }

    #[test]
    fn a_tab_at_a_shell_gets_the_runner_typed_in() {
        let line = shell_line(&["ACA_BACKEND=rex".into()], &["/a b/aca".into(), "rex-run".into(), "it's".into()]);
        // The leading space keeps it out of the shell's history
        assert_eq!(line, " env 'ACA_BACKEND=rex' '/a b/aca' 'rex-run' 'it'\\''s'");
        let at = |cmd: &str| at_a_shell(&Pane { pane: "block:1".into(), cmd: cmd.into(), ..Default::default() });
        assert!(at("zsh") && at("-zsh") && at("fish"));
        assert!(!at("aca") && !at("") && !at("claude"));
    }

    /// Two Rex sessions, each with aca sessions in tabs, and two apps: one showing `work`, one (on another device) showing `lab`;
    /// a third app lost its connection
    const TWO: &str = r#"{"sessions":[
      {"session_id":"session:lab","label":"lab","active":"window:l1","windows":[
        {"window_id":"window:l1","label":"Window l1","index":0,"focused":"block:l1","blocks":[{"block_id":"block:l1"}]},
        {"window_id":"window:l2","label":"修登录","index":1,"focused":"block:l2b","blocks":[{"block_id":"block:l2a"},{"block_id":"block:l2b"}]}]},
      {"session_id":"session:work","label":"work","active":"window:w1","windows":[
        {"window_id":"window:w1","label":"Window w1","index":0,"focused":"block:w1","blocks":[{"block_id":"block:w1"}]},
        {"window_id":"window:w2","label":"修登录","index":1,"focused":"block:w2","blocks":[{"block_id":"block:w2"}]}]}],
     "clients":[
      {"client_id":"client:mac","connection_state":"connected","session_ids":["session:work"]},
      {"client_id":"client:ipad","connection_state":"connected","session_ids":["session:lab"]},
      {"client_id":"client:gone","connection_state":"lost","session_ids":["session:work"]}]}"#;

    #[test]
    fn going_lands_on_the_block_asked_for_else_the_tab_and_its_focused_block() {
        let w: World = serde_json::from_str(TWO).unwrap();
        let spot = |session: &str, pane: Option<&str>| spot_of(&w, &Target { session, pane });
        let at = |s: &str, win: &str, b: &str| Some(Spot { session: s.into(), window: win.into(), block: b.into() });
        // The agent's block, wherever its tab is: a tab of another Rex session than the one shown
        assert_eq!(spot("", Some("block:l2a")), at("session:lab", "window:l2", "block:l2a"));
        // A tab: the block focused in it
        assert_eq!(spot("window:l2", None), at("session:lab", "window:l2", "block:l2b"));
        assert_eq!(spot("window:w2", None), at("session:work", "window:w2", "block:w2"));
        // A block given where the tab goes (focus(pane) passes it as both)
        assert_eq!(spot("block:w1", None), at("session:work", "window:w1", "block:w1"));
        // A label: only when one tab has it (two tabs are labeled 修登录 here)
        assert_eq!(spot("Window w1", None), at("session:work", "window:w1", "block:w1"));
        assert_eq!(spot("修登录", None), None);
        // A pane that's gone falls back to the tab; nothing at all is None
        assert_eq!(spot("window:w2", Some("block:gone")), at("session:work", "window:w2", "block:w2"));
        assert_eq!(spot("window:nope", Some("block:gone")), None);
        assert_eq!(session_of(&w, "block:w2").as_deref(), Some("session:work"));
    }

    #[test]
    fn going_asks_the_app_looking_on_to_follow_into_another_rex_session() {
        let w: World = serde_json::from_str(TWO).unwrap();
        // The app asked for (a key pressed there): only that one, even into the Rex session it's in
        assert_eq!(viewers(&w, Some("client:ipad"), Some("session:work"), "session:work"), ["client:ipad"]);
        // From a terminal in work, to work: focusing the tab is enough
        assert!(viewers(&w, None, Some("session:work"), "session:work").is_empty());
        // From a terminal in work, to lab: the apps that joined work (not the iPad showing lab, nor the lost one)
        assert_eq!(viewers(&w, None, Some("session:work"), "session:lab"), ["client:mac"]);
        // From a terminal no app joined, or from outside Rex: every connected app
        assert_eq!(viewers(&w, None, Some("session:none"), "session:lab"), ["client:mac", "client:ipad"]);
        assert_eq!(viewers(&w, None, None, "session:work"), ["client:mac", "client:ipad"]);
        assert!(viewers(&World::default(), None, None, "session:work").is_empty());
    }

    #[test]
    fn going_and_focusing_send_these_calls() {
        let w: World = serde_json::from_str(TWO).unwrap();
        let spot = spot_of(&w, &Target { session: "window:l2", pane: Some("block:l2a") }).unwrap();
        let apps = viewers(&w, None, Some("session:work"), &spot.session);
        // session.focus_block { session, block }, then session.select { session, window } on each app
        assert_eq!(
            go_args(&spot, &apps),
            json!({ "session": "session:lab", "window": "window:l2", "block": "block:l2a", "clients": ["client:mac"] })
        );
        // focus(pane): the block, in its own Rex session, and no app asked
        let focus = spot_of(&w, &Target { session: "block:w2", pane: Some("block:w2") }).unwrap();
        assert_eq!(go_args(&focus, &[]), json!({ "session": "session:work", "window": "window:w2", "block": "block:w2", "clients": [] }));
        // What rex says when an app turns it down, in short
        let e = r#"stream response "control-3" failed: Remote Control is turned off (status=403 code=refused)"#;
        assert_eq!(rex_reason(e), "Remote Control is turned off");
        assert_eq!(rex_reason("timeout"), "timeout");
        // The apps and each session's shown tab come with the world when asked for
        assert_eq!((w.sessions[0].active.as_str(), w.clients.len()), ("window:l1", 3));
        let panes = panes_in(&w, &[], &|_| true);
        assert_eq!(
            panes.iter().find(|p| p.pane == "block:w2").map(|p| (p.space.as_str(), p.sid.as_str())),
            Some(("session:work", "window:w2"))
        );
    }

    #[test]
    fn keys_become_rex_key_events() {
        assert_eq!(key_name(Key::Enter), json!({ "key": "enter" }));
        assert_eq!(key_name(Key::Down), json!({ "key": "arrow_down" }));
        assert_eq!(key_name(Key::Char('2')), json!({ "write": "2" }));
    }

    /// The letters for jumping (`keys`) are written before the tab's title and the group's Rex session name, never into a
    /// window's label: a tab is found by its label as before, and an aca session's title reads without its letter (a block
    /// aca doesn't run keeps its title as it is); the server having rex-aca's jump action is read along with the rest
    #[test]
    fn letters_leave_the_labels_tabs_are_found_by_and_the_titles_read_back() {
        let lettered = WORLD_JSON
            .replace(r#""title":"✳ 修登录""#, r#""title":"s  ✳ 修登录""#)
            .replace(r#""block_id":"block:b3","label":"shell","title":"""#, r#""block_id":"block:b3","label":"shell","title":"d  not ours""#)
            .replace(r#"{"label":"lab","#, r#"{"label":"L  lab","#)
            .replace(r#"{"label":"empty","session_id":"session:s2","windows":{}}]}"#, r#"{"label":"empty","session_id":"session:s2","windows":{}}],"jump":true}"#);
        let w: World = serde_json::from_str(&lettered).unwrap();
        assert!(w.jump);
        assert!(!serde_json::from_str::<World>(WORLD_JSON).unwrap().jump);
        let marks = vec![("aaaa".to_string(), mark("block:b1", Some(9001)))];
        let panes = panes_in(&w, &marks, &|_| true);
        let title = |b: &str| panes.iter().find(|p| p.pane == b).map(|p| p.title.clone()).unwrap();
        assert_eq!((title("block:b1"), title("block:b3")), ("✳ 修登录".to_string(), "d  not ours".to_string()));
        let spot = |session: &str| spot_of(&w, &Target { session, pane: None }).map(|s| s.window);
        assert_eq!(spot("Window w2").as_deref(), Some("window:w2"));
        assert_eq!(spot("window:w1").as_deref(), Some("window:w1"));
        assert_eq!(spot("s  ✳ 修登录"), None);
    }
}
