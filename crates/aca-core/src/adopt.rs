//! `aca adopt`: adopt a running tmux session that aca didn't start — without stopping it.
//!
//! Adopting = registering one row + marking `@aca_id` on that tmux session (`@aca_agent` on the agent's pane, remain-on-exit on
//! its window) + renaming the session to the title. The processes inside keep running as they are; not a single key is pressed
//! into them. From then on it's an ordinary aca session: rename, move groups, stop, restart in place, fork.
//!
//! Under Tern the same goes for a block (a tab's first block, or one named by its id): Tern keeps no marks, so the block and
//! the agent's process are recorded in the session's state ([`crate::runtime::BackendState::agent_pid`]), and the tab takes the
//! title as its name. Restarting it opens a new tab, as Tern can't start a program again in a block aca didn't open.
//!
//! How much it can recognize:
//! - **Which tool**: from the process running in the pane ([`proc::agent_at`]); if unrecognized, it's registered as shell, or
//!   named with `--as`
//! - **Which account**: the configuration directory in the process environment, matched to an account registered in config.toml
//!   ([`account_of`]); an unregistered directory is recorded as the directory itself
//! - **Which conversation, title, arguments**: each tool recognizes its own ([`agent::Agent::live`]). Claude's are all
//!   recognized; for Codex, only one started with `codex resume <id>` has a recognizable conversation
//! - **Started by agent-deck**: title, group and id as registered there (notes and other things kept by id carry over). Its
//!   database is only read, never written
//!
//! After adopting and before a restart, the process doesn't carry aca's hooks: state comes only from reading the screen
//! (running / needs you show, unread doesn't), and the title follows what it writes into the pane title
//! ([`status::follow_titles`]).
//! The exception is one started by agent-deck: it carries agent-deck's hooks and keeps reporting, the list borrows what that
//! side records ([`status::load`]), and unread doesn't wait for a restart.
//! After one restart (resuming the conversation) it's the same as one aca started itself. The reverse is
//! [`crate::session::release`]: only the registration is removed, the process stays.

use serde_json::json;

use crate::agent::{self, Live};
use crate::config::{self, Account, Config};
use crate::import::{self, Record};
use crate::paths::{self, Res};
use crate::proc::{self, Image, Kids};
use crate::store::naming::{Naming, normalize_title};
use crate::store::{Session, Store};
use crate::backend::{self, Pane};
use crate::{event, runtime, session, status};
use crate::{t, tr};

#[derive(Clone, Debug, Default)]
pub struct Opts {
    /// When given, used as the title (locked; no longer follows the one the agent sets)
    pub title: String,
    pub group: Option<String>,
    /// `--as tool[:account]`: explicit identity, checked against the process and any import.
    pub spec: String,
    /// `--conv`: conversation id (give it yourself when it can't be recognized)
    pub conv: String,
    /// What follows `--`: arguments added at every start. When given, the ones on its command line aren't copied
    pub args: Option<Vec<String>>,
}

/// What was recognized and how it would be registered. [`plan`] only looks; [`apply`] writes
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub s: Session,
    /// The registry already has this id (the row moved over from agent-deck that's still stopped): don't register anew, attach this
    /// tmux session to it
    pub previous: Option<Session>,
    /// Which backend holds the pane being adopted (Tmux, Tern, or Rex).
    pub backend: backend::Kind,
    /// tmux's session id, the current session name, the agent's pane (Tern: the tab, its name, the block)
    pub sid: String,
    pub tmux: String,
    pub pane: String,
    /// The agent's own process (the pane's, when no agent was recognized)
    pub pid: u32,
    pub transcript: String,
    /// The title the agent set itself (shown when the name isn't locked)
    pub auto_title: String,
    /// The name was given by hand (`-t`): refused when it's taken, where any other is numbered
    pub title_given: bool,
    /// agent-deck has it registered: (profile, id)
    pub deck: Option<(String, String)>,
    /// For telling people: what wasn't recognized, what to watch out for afterwards
    pub notes: Vec<String>,
}

impl Plan {
    /// The title shown after adopting (the tmux session is renamed to it)
    pub fn title(&self) -> &str {
        if self.s.title_locked || self.auto_title.is_empty() { &self.s.title } else { &self.auto_title }
    }

    /// "claude:sub"
    pub fn who(&self) -> String {
        match self.s.account.as_str() {
            "" => self.s.tool.clone(),
            a => format!("{}:{}", self.s.tool, agent::account_label(a)),
        }
    }
}

/// Read from outside: all panes, the process table
struct World {
    panes: Vec<Pane>,
    kids: Kids,
}

impl World {
    fn read_on(kind: backend::Kind) -> World {
        Self::of_on(kind, backend::of(kind).panes(), |_| true)
    }

    /// With the pid of every pane `ask` picks that the backend listed without one ([`backend::Backend::pid_of`]; asked side
    /// by side, Tern takes a call for each)
    fn of_on(kind: backend::Kind, mut panes: Vec<Pane>, ask: impl Fn(&Pane) -> bool + Sync) -> World {
        let b = backend::of(kind);
        std::thread::scope(|sc| {
            for p in panes.iter_mut().filter(|p| p.pid == 0 && !p.dead && p.id.is_empty() && ask(p)) {
                sc.spawn(move || p.pid = b.pid_of(p));
            }
        });
        World { panes, kids: proc::fg_kids() }
    }
}

/// What `kind` calls what's adopted, and its panes: for messages
pub fn host_of(kind: backend::Kind) -> (&'static str, &'static str) {
    match kind {
        backend::Kind::Rex => (t!("Rex 标签页", "Rex tab"), t!("窗格", "block")),
        backend::Kind::Tern => (t!("Tern 标签页", "Tern tab"), t!("格子", "block")),
        _ => (t!("tmux 会话", "tmux session"), t!("窗格", "pane")),
    }
}

/// What the backend calls what's adopted, and its panes: for messages
pub fn host() -> (&'static str, &'static str) {
    host_of(backend::current_kind())
}

/// The registry has this id (an exact match, not "the first few characters")
fn registered(store: &Store, id: &str) -> Option<Session> {
    store.sessions(true).ok()?.into_iter().find(|s| s.id == id)
}

/// "Which one to adopt" → (tmux session id, the named pane). Accepts: `%pane-id` (Tern: a block id), `$session-id`, a session
/// name, or part of a session name (when it matches only one)
fn locate_on<'a>(kind: backend::Kind, panes: &'a [Pane], target: &str) -> Res<(&'a str, Option<&'a Pane>)> {
    let (what, part) = host_of(kind);
    if let Some(p) = panes.iter().find(|p| p.pane == target && !target.is_empty()) {
        return Ok((&p.sid, Some(p)));
    }
    if target.starts_with('%') || kind == backend::Kind::Rex && target.starts_with("block:") {
        return Err(tr!("没有{part} {target}", "no {part} {target}"));
    }
    let exact = panes.iter().find(|p| p.sid == target || (!p.session.is_empty() && p.session == target));
    if let Some(p) = exact {
        return Ok((&p.sid, None));
    }
    let mut hits: Vec<&Pane> = panes.iter().filter(|p| !target.is_empty() && p.session.contains(target)).collect();
    hits.dedup_by_key(|p| p.sid.as_str());
    match hits.as_slice() {
        [] => Err(tr!(
            "没有 {what} {target}(不带参数运行 aca adopt 可列出能接管的)",
            "no {what} {target} (aca adopt with no arguments lists what can be adopted)"
        )),
        [one] => Ok((&one.sid, None)),
        many => Err(tr!(
            "{target} 匹配到 {} 个会话:{},请写得更完整",
            "{target} matches {} sessions: {}; type more of it",
            many.len(),
            many.iter().map(|p| p.session.as_str()).collect::<Vec<_>>().join(t!("、", ", "))
        )),
    }
}

/// A tmux session's panes, by window number and pane number
fn panes_of<'a>(panes: &'a [Pane], sid: &str) -> Vec<&'a Pane> {
    let mut v: Vec<&Pane> = panes.iter().filter(|p| p.sid == sid).collect();
    v.sort_by_key(|p| (p.window, p.index));
    v
}

/// Whether `a` appears contiguously in `b` (empty doesn't count)
fn within(a: &[String], b: &[String]) -> bool {
    !a.is_empty() && b.windows(a.len()).any(|w| w == a)
}

/// Which account this process uses. `home` is the configuration directory in its environment (same directory = None).
/// - Changed directory: the registered account with the same directory; if there are several, pick the ones whose environment
///   variables and arguments all match the process, the one carrying the most first; if none match (the directory is
///   registered, but that account carries more arguments that this process doesn't have) or it was never registered: record the
///   directory itself
/// - Same directory: the matching one among accounts that only carry environment variables / arguments; none match = no
///   account (it uses the default)
fn account_of(cfg: &Config, kind: &str, home: Option<&str>, im: Option<&Image>) -> String {
    let fits = |a: &Account| {
        let env_ok = a.env.iter().all(|(k, v)| im.and_then(|im| im.var(k)) == Some(paths::expand(v).as_str()));
        let args_ok = a.args.is_empty() || im.is_some_and(|im| within(&a.args, &im.argv));
        env_ok && args_ok
    };
    let weight = |a: &Account| a.env.len() + a.args.len();
    let best = cfg
        .accounts
        .get(kind)
        .into_iter()
        .flatten()
        .filter(|(_, a)| a.home == home.unwrap_or("") && fits(a))
        // With the directory unchanged, an "account" that carries nothing matches nothing; one relying only on env_file can't be told
        // (it holds a key, which isn't read)
        .filter(|(_, a)| home.is_some() || weight(a) > 0)
        .max_by_key(|(name, a)| (weight(a), std::cmp::Reverse(name.as_str())))
        .map(|(name, _)| name.clone());
    best.or_else(|| home.map(String::from)).unwrap_or_default()
}

/// From the copied arguments, drop the run the tool / account already adds itself (or after a restart they'd be passed twice)
fn without_known(mut args: Vec<String>, known: &[&[String]]) -> Vec<String> {
    for k in known.iter().filter(|k| !k.is_empty()) {
        if let Some(at) = args.windows(k.len()).position(|w| w == *k) {
            args.drain(at..at + k.len());
        }
    }
    args
}

/// Not a name a person gave: a number tmux made up (`0`, `1` …), or one agent-deck made up (`agentdeck_xxx_3f2a`; only reached
/// when its registration on that side is already gone)
fn default_name(name: &str) -> bool {
    !name.is_empty() && (name.chars().all(|c| c.is_ascii_digit()) || name.starts_with("agentdeck_"))
}

/// The recognized pieces, put together into the row to register. A pure function
fn draft(
    pane: &Pane,
    tool: &str,
    account: String,
    live: &Live,
    known_args: &[&[String]],
    extra_argv: bool,
    record: Option<&Record>,
    opts: &Opts,
) -> (Session, Vec<String>) {
    let mut notes = vec![];
    let rec = record.map(|r| &r.s);
    let title = opts.title.trim();
    let (title, locked) = match (title.is_empty(), rec) {
        (false, _) => (title.to_string(), true),
        (true, Some(r)) => (r.title.clone(), r.title_locked),
        // A tab Tern didn't give a name: the directory's, following the title the agent sets
        (true, None) if pane.session.is_empty() => {
            (std::path::Path::new(&pane.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), false)
        }
        // A tmux session name you gave yourself stays as it is (to follow the title the agent sets: aca rename <id> --auto)
        (true, None) => (pane.session.clone(), !default_name(&pane.session)),
    };
    let conv = [opts.conv.trim(), live.conv.as_str(), rec.map_or("", |r| r.conv.as_str())].into_iter().find(|c| !c.is_empty());
    if conv.is_none() && tool != "shell" {
        notes.push(
            t!(
                "无法识别当前对话,重启后将开始新对话。如果知道对话 id,接管时加 --conv <id>",
                "couldn't tell which conversation it's in: a restart starts a new one. If you know the id, adopt with --conv <id>"
            )
            .into(),
        );
    }
    let args = match (&opts.args, &live.args) {
        (Some(given), _) => given.clone(),
        (None, Some(found)) => without_known(found.clone(), known_args),
        (None, None) => {
            if extra_argv {
                notes.push(t!("未沿用它的命令行参数(其中有一段文字,无法区分哪些是参数);需要每次启动都带的参数,接管时写在 -- 后面", "its command-line arguments weren't copied (they contain a message, so it can't tell which are arguments); for arguments on every start, put them after -- when adopting").into());
            }
            vec![]
        }
    };
    let s = Session {
        // id and order are decided outside (the registry has to be looked up)
        id: String::new(),
        title,
        title_locked: locked,
        group: opts.group.as_deref().map(|g| g.trim_matches('/').to_string()).or(rec.map(|r| r.group.clone())).unwrap_or_default(),
        order: 0,
        tool: tool.to_string(),
        account,
        dir: if pane.path.is_empty() { rec.map(|r| r.dir.clone()).unwrap_or_default() } else { pane.path.clone() },
        args,
        conv: conv.unwrap_or_default().to_string(),
        parent: rec.map(|r| r.parent.clone()).unwrap_or_default(),
        fork_of: String::new(),
        created: rec.map_or_else(paths::now, |r| r.created),
        archived: 0,
        history: 0,
    };
    (s, notes)
}

fn visible_panes(store: &Store, panes: &[Pane]) -> Res<Vec<Pane>> {
    if store.is_owner() {
        return Ok(panes.to_vec());
    }
    let visible: std::collections::HashSet<String> = store.sessions(true)?.into_iter().map(|s| s.id).collect();
    let raw = store.raw_session_ids(true)?;
    let hidden_sids: std::collections::HashSet<&str> = panes
        .iter()
        .filter(|p| !p.id.is_empty() && raw.contains(&p.id) && !visible.contains(&p.id))
        .map(|p| p.sid.as_str())
        .collect();
    Ok(panes
        .iter()
        .filter(|p| !hidden_sids.contains(p.sid.as_str()) && (p.id.is_empty() || !raw.contains(&p.id) || visible.contains(&p.id)))
        .cloned()
        .collect())
}

fn plan_in(store: &Store, cfg: &Config, kind: backend::Kind, w: &World, target: &str, opts: &Opts) -> Res<Plan> {
    if let Some(g) = opts.group.as_deref().map(|g| g.trim_matches('/')).filter(|g| !g.is_empty() && *g != session::BY_DIR) {
        store.can_create_in_group(g)?;
    }
    let panes = visible_panes(store, &w.panes)?;
    let (sid, named) = locate_on(kind, &panes, target)?;
    let all = panes_of(&panes, sid);
    if let Some(p) = all.iter().find(|p| !p.id.is_empty() && registered(store, &p.id).is_some()) {
        return Err(tr!("「{}」已是 aca 会话({})", "“{}” is already an aca session ({})", p.session, p.id));
    }
    // Which pane the agent is in: the named one; if none is named, the first one with a recognizable agent; if none, the first pane
    let found = |p: &Pane| if p.dead { None } else { proc::agent_at(&w.kids, p.pid) };
    if named.is_none() && all.len() > 1 && all.iter().filter(|p| found(p).is_some()).count() != 1 {
        return Err(t!("有多个窗格,请指定其中一个", "ambiguous target, specify the pane").into());
    }
    let pane = named
        .or_else(|| all.iter().copied().find(|p| found(p).is_some()))
        .or(all.first().copied())
        .ok_or(t!("该会话中没有窗格", "this session has no panes"))?;
    if pane.dead {
        return Err(tr!("{} {} 中的程序已退出,无法接管", "the program in {} {} has exited; nothing to adopt", host_of(kind).1, pane.pane));
    }
    let running = found(pane);
    if kind == backend::Kind::Rex && running.is_none() {
        return Err(t!("未在该 Rex 窗格中识别到可接管的 agent", "no recognizable agent in this Rex block").into());
    }
    let mut notes = vec![];
    let (tool, given) = match opts.spec.split_once(':') {
        Some((t, a)) => (t.to_string(), Some(a)),
        None if !opts.spec.is_empty() => (opts.spec.clone(), None),
        None => (running.map_or("shell", |r| r.0).to_string(), None),
    };
    if opts.spec.is_empty() && running.is_none() {
        notes.push(t!("无法识别其中运行的 agent,已登记为 shell;如果不对,先移出 aca(aca release)再接管,并加上 --as 工具[:账号]", "couldn't tell which agent runs inside, so it's registered as a shell; if it's something else, let go (aca release) and adopt again with --as TOOL[:ACCOUNT]").into());
    }
    let (agent, def) = agent::resolve(cfg, &tool)?;
    let pid = running.map_or(pane.pid, |r| r.1);
    let image = proc::image(pid);
    let var = |name: &str| match &image {
        Some(im) => im.var(name).map(String::from),
        None => proc::env_var(pid, name),
    };
    let home = agent.home_var().and_then(var).filter(|d| !d.is_empty()).map(|d| config::dir(&d));
    let account = match given {
        // An account was named: recognized the way `aca new` does (a registered name, or a directory)
        Some(_) => agent::pick(cfg, &opts.spec)?.account,
        None => account_of(cfg, agent.name(), home.as_deref(), image.as_ref()),
    };
    let layer = agent::account(cfg, &*agent, &account)?;
    let argv: &[String] = image.as_ref().map_or(&[], |im| &im.argv);
    let mut live = agent.live(pid, home.as_deref(), argv, &|path| crate::mount::owns_path(path.as_ref()));
    let deck_id = var("AGENTDECK_INSTANCE_ID").filter(|x| !x.is_empty());
    let record = import::agent_deck_record(deck_id.as_deref(), &pane.session);
    if deck_id.as_ref().is_some_and(|id| record.as_ref().is_none_or(|r| r.s.id != *id)) {
        return Err(t!("无法核对 agent-deck 身份", "cannot verify agent-deck identity").into());
    }
    let known_args = [def.args.as_slice(), layer.args.as_slice()];
    let (mut s, more) = draft(pane, &tool, account, &live, &known_args, argv.len() > 1, record.as_ref(), opts);
    notes.extend(more);
    let rows = store.sessions(true)?;
    let old = record.as_ref().and_then(|r| rows.iter().find(|o| o.id == r.s.id));
    let known = old.is_some();
    let hooked = var("ACA_SESSION_ID").filter(|id| !id.is_empty() && !id.contains('/'));
    let conflict = || {
        t!("接管身份冲突,请检查工具、账号、会话和对话 id", "adoption conflict: check tool, account, session and conversation id")
            .to_string()
    };
    if running.is_some_and(|(kind, _)| kind != agent.name())
        || (!opts.conv.trim().is_empty() && !live.conv.is_empty() && live.conv != s.conv)
        || record.as_ref().is_some_and(|r| hooked.as_ref().is_some_and(|id| *id != r.s.id))
    {
        return Err(conflict());
    }
    for (prior, imported) in record.iter().map(|r| (&r.s, false)).chain(old.map(|s| (s, true))) {
        // Agent Deck account labels are profile-local. An unregistered label cannot override the live home.
        let check_account = imported
            || given.is_some()
            || home.is_none()
            || std::path::Path::new(&prior.account).is_absolute()
            || cfg.account(agent.name(), &prior.account).is_some();
        if prior.tool != "shell" && agent::of(cfg, prior)?.0.name() != agent.name()
            || (check_account && !prior.account.is_empty() && !s.account.is_empty() && prior.account != s.account)
            || (!prior.conv.is_empty() && !s.conv.is_empty() && prior.conv != s.conv && (live.conv.is_empty() || !opts.conv.is_empty()))
        {
            return Err(conflict());
        }
    }
    if let Some(o) = old {
        if s.conv.is_empty() {
            s.conv.clone_from(&o.conv);
        }
        if s.account.is_empty() {
            s.account.clone_from(&o.account);
        }
        if opts.args.is_none() && s.args.is_empty() {
            s.args.clone_from(&o.args);
        }
        if opts.spec.is_empty() && o.tool != "shell" {
            s.tool.clone_from(&o.tool);
        }
        let (title, title_locked) =
            if opts.title.trim().is_empty() { (o.title.clone(), o.title_locked) } else { (s.title, true) };
        s = Session {
            title,
            title_locked,
            tool: s.tool,
            account: s.account,
            conv: s.conv,
            args: s.args,
            archived: 0,
            history: 0,
            ..o.clone()
        };
    } else {
        s.id = hooked.clone().or_else(|| record.as_ref().map(|r| r.s.id.clone())).unwrap_or_else(|| session::fresh_id(store));
        if rows.iter().any(|o| o.id == s.id) || store.raw_session_exists(&s.id)? {
            return Err(conflict());
        }
    }
    if !s.group.is_empty() && s.group != session::BY_DIR {
        store.can_create_in_group(&s.group)?;
    }
    if w.panes.iter().any(|p| p.id == s.id) || s.id.is_empty() || s.id.contains('/') || session::elsewhere(&s.id).is_some() {
        return Err(conflict());
    }
    // The conversation was given by hand / is the one agent-deck recorded: its record has to be found separately (Claude can't
    // resume without the record)
    if s.conv != live.conv {
        live.transcript =
            import::locate(cfg, agent.name(), &s.conv, &s.account).map(|(_, t)| t.to_string_lossy().into_owned()).unwrap_or_default();
    }
    let (_, mut restart) = agent::of(cfg, &s)?;
    restart.args.extend(agent::account(cfg, &*agent, &s.account)?.args);
    agent.validate_adoption(&restart, &s, &live, argv)?;
    if !known {
        s.order = store.next_order(&s.group);
        if !s.parent.is_empty() && registered(store, &s.parent).is_none() {
            s.parent.clear();
        }
    }
    if let Some(r) = &record {
        notes.push(tr!(
            "agent-deck 中仍登记着它,接管后在 agent-deck 中会显示为已停止:不要在 agent-deck 中再次启动(会为同一对话再启动一个),不再需要时可删除:agent-deck -p {} remove {}", "agent-deck still has it registered and will show it as stopped: don't start it there again (that would start a second copy of the same conversation); once you don't need it, remove it: agent-deck -p {} remove {}",
            r.profile, r.s.id
        ));
    }
    if tool != "shell" && hooked.is_none() {
        notes.push(
            match import::agent_deck_hook(&s.id) {
                Some(_) => t!("重启前「未读」由 agent-deck 的 hook 记录;重启一次(aca restart,继续原对话)后改用 aca 自己的 hook", "until a restart, “finished, unread” comes from agent-deck's hooks; restart once (aca restart, the conversation continues) and it carries aca's own hooks"),
                None => t!("重启前状态只能通过读取屏幕判断(没有「未读」);重启一次(aca restart,继续原对话)后即可使用 hook", "until a restart, state comes only from reading the screen (no “finished, unread”); restart once (aca restart, the conversation continues) and it carries the hooks"),
            }
            .into(),
        );
    }
    Ok(Plan {
        previous: old.cloned(),
        backend: kind,
        sid: sid.to_string(),
        tmux: pane.session.clone(),
        pane: pane.pane.clone(),
        pid,
        transcript: live.transcript,
        // What's written in the pane title wins: after adopting, the list follows it too (`status::follow_titles`). Asked
        // knowing the directory, as it will be afterwards (omp shows the directory's name before it has a title)
        auto_title: agent
            .live_title(&runtime::Run { cwd: s.dir.clone(), ..Default::default() }, &pane.title)
            .unwrap_or(live.title),
        title_given: !opts.title.trim().is_empty(),
        deck: record.map(|r| (r.profile, r.s.id)),
        notes,
        s,
    })
}

/// Show what a session would look like once adopted. Only looks, changes nothing.
/// `target`: a tmux session name (or part of the name), `$session-id`, `%pane-id` (to name the pane when the agent isn't in the
/// first one)
pub fn plan(store: &Store, cfg: &Config, target: &str, opts: &Opts) -> Res<Plan> {
    plan_on(store, cfg, backend::current_kind(), target, opts)
}

/// [`plan`] targeting an explicit backend kind.
pub fn plan_on(store: &Store, cfg: &Config, kind: backend::Kind, target: &str, opts: &Opts) -> Res<Plan> {
    plan_in(store, cfg, kind, &World::read_on(kind), target, opts)
}

/// What the agent in pane `pane` would be adopted as ([`plan`]) when one runs there that isn't aca's, to offer it (Tern's jump
/// page, over that block). Only that pane's process is looked up. None: nothing to offer (aca's already, no agent recognized,
/// or it can't be adopted)
pub fn offer(store: &Store, cfg: &Config, pane: &str) -> Option<Plan> {
    offer_on(store, cfg, backend::current_kind(), pane)
}

/// [`offer`] targeting an explicit backend kind.
pub fn offer_on(store: &Store, cfg: &Config, kind: backend::Kind, pane: &str) -> Option<Plan> {
    let w = World::of_on(kind, backend::of(kind).panes(), |p| p.pane == pane);
    let p = w.panes.iter().find(|p| p.pane == pane && !pane.is_empty())?;
    if !p.id.is_empty() || p.dead || proc::agent_at(&w.kids, p.pid).is_none() {
        return None;
    }
    plan_in(store, cfg, kind, &w, pane, &Opts::default()).ok()
}

/// The ones that can be adopted directly: unregistered tmux sessions with a recognizable agent running in the first pane.
/// Second return value: the other unregistered tmux sessions (no agent recognized, or the agent isn't in the first pane) — to
/// adopt those, name them
pub fn candidates(store: &Store, cfg: &Config) -> Res<(Vec<Plan>, Vec<String>)> {
    let kind = backend::current_kind();
    let w = World::read_on(kind);
    let mine = store.raw_session_ids(true)?;
    let mut sids: Vec<&str> = w.panes.iter().map(|p| p.sid.as_str()).collect();
    sids.dedup();
    let (mut plans, mut others) = (vec![], vec![]);
    for sid in sids {
        let all = panes_of(&w.panes, sid);
        if all.iter().any(|p| !p.id.is_empty() && mine.contains(&p.id)) {
            continue;
        }
        let Some(first) = all.first() else { continue };
        match (!first.dead && proc::agent_at(&w.kids, first.pid).is_some()).then(|| plan_in(store, cfg, kind, &w, sid, &Opts::default())) {
            Some(Ok(p)) => plans.push(p),
            _ => others.push(if first.session.is_empty() { first.pane.clone() } else { first.session.clone() }),
        }
    }
    Ok((plans, others))
}

/// -g .: the group by directory is decided only when actually registering (several adopted at once with the same directory name
/// each get their own number)
fn by_dir(store: &Store, s: &mut Session) -> Res<()> {
    if s.group == session::BY_DIR {
        s.group = store.group_claim(&s.dir)?.0;
        s.order = store.next_order(&s.group);
    }
    Ok(())
}

/// Adopt as recognized by [`plan`]: mark the identity on the tmux session, register, rename the session to the title. Returns the
/// registered row and the current tmux session name
pub fn apply(store: &Store, p: &Plan) -> Res<(Session, String)> {
    let mut s = p.s.clone();
    // Two plans for the same unregistered pane can have different session IDs.
    let _session = crate::router::lock_shift(&s.id)?;
    let claim = std::fs::File::options()
        .create(true)
        .append(true)
        .open(crate::paths::inbox_dir().join("adopt.lock"))
        .map_err(|e| e.to_string())?;
    claim.lock().map_err(|e| e.to_string())?;
    let target = &p.pane;
    let b = backend::of(p.backend);
    let world = World::read_on(p.backend);
    let current = world.panes.iter().find(|v| v.sid == p.sid && v.pane == p.pane && !v.dead);
    if current.is_none_or(|v| proc::agent_at(&world.kids, v.pid).map_or(v.pid, |r| r.1) != p.pid)
        || world.panes.iter().any(|v| v.id == s.id || v.sid == p.sid && !v.id.is_empty())
        || session::elsewhere_for(&s.id, p.backend).is_some()
        || store.raw_get_exact(&s.id)?.as_ref() != p.previous.as_ref()
    {
        return Err(t!("接管目标已改变", "adoption target changed").into());
    }
    // What the agent calls itself is the name shown when nobody gave one: that is the one that has to be free
    let auto = normalize_title(&p.auto_title);
    let naming = if p.title_given || p.previous.is_some() && s.title_locked { Naming::Refuse } else { Naming::Auto };
    if naming == Naming::Refuse {
        store
            .check_title(&s.title, Some(&s.id), p.title_given)
            .map_err(|e| session::Refused::from(e).said(&format!("aca adopt {}", agent::sh_quote(&p.pane))))?;
    } else if !s.title_locked {
        s.title = match &p.previous {
            _ if !auto.is_empty() => auto.clone(),
            Some(previous) => store.effective_title(previous),
            None => s.title,
        };
    }
    b.mark_checked(&p.sid, target, &s.id, p.pid, proc::matches_agent)
        .map_err(|e| tr!("无法记下接管:{e}", "can't mark it as adopted: {e}"))?;
    let updated = match &p.previous {
        Some(previous) => store.attach_import(previous, &mut s, &naming),
        None => by_dir(store, &mut s).and_then(|()| store.register(&mut s, &naming)),
    };
    if let Err(e) = updated {
        let _ = b.unmark(&p.sid, target, backend::Unmark::Undo);
        return Err(e);
    }
    drop(claim);
    b.ensure_keys(&crate::plugin::hotkey_binds);
    runtime::record_unlaunched(&s.id, runtime::MountState::Adopted)?;
    let (_, r) = runtime::try_update(&s.id, |r| {
        r.mark_started(paths::now());
        r.locked = s.title_locked;
        r.note_conv(&s.conv);
        r.transcript = p.transcript.clone();
        // Where it runs, until its hooks say: omp's pane title shows this directory's name before it has a title of its own
        if r.cwd.is_empty() {
            r.cwd = s.dir.clone();
        }
        if !auto.is_empty() {
            r.auto_title_raw.clone_from(&auto);
        }
        if !s.title_locked && !(auto.is_empty() && r.auto_title.is_empty()) {
            r.auto_title.clone_from(&s.title);
        } else if !auto.is_empty() {
            r.auto_title.clone_from(&auto);
        }
        // Don't keep the marks from when it was stopped: it's running now
        r.clear_error();
        if r.status == "ended" {
            r.status = "idle".into();
        }
    })?;
    let title = status::title(&s, &r);
    let name = b.rename(&s.id, &title).unwrap_or_else(|| p.tmux.clone());
    event::emit(
        "session.created",
        &s.id,
        json!({ "title": title, "tool": s.tool, "account": s.account, "dir": s.dir, "group": s.group, "parent": s.parent, "adopted": true, "tmux": name }),
    );
    Ok((s, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(sid: &str, session: &str, pane: &str, window: u32) -> Pane {
        Pane { sid: sid.into(), session: session.into(), pane: pane.into(), window, pid: 1, path: "/p/app".into(), ..Default::default() }
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_session_is_named_by_pane_by_number_by_name_or_by_part_of_its_name() {
        let panes = vec![
            pane("$1", "agentdeck_iron-dune_92cb", "%1", 1),
            pane("$1", "agentdeck_iron-dune_92cb", "%2", 2),
            pane("$2", "agentdeck_iron-moon_573c", "%3", 1),
            pane("$3", "iron", "%4", 1),
        ];
        let at = |t: &str| locate_on(backend::Kind::Tmux, &panes, t).map(|(sid, p)| (sid.to_string(), p.map(|p| p.pane.clone())));
        assert_eq!(at("%2"), Ok(("$1".into(), Some("%2".into()))));
        assert_eq!(at("$2"), Ok(("$2".into(), None)));
        // A full name match wins over "contains this part"
        assert_eq!(at("iron"), Ok(("$3".into(), None)));
        assert_eq!(at("dune"), Ok(("$1".into(), None)));
        assert!(at("agentdeck_iron").unwrap_err().contains("2 个"));
        assert!(at("nope").unwrap_err().contains("没有"));
        assert!(at("%9").unwrap_err().contains("%9"));
        // Tern: a block by its id; a tab nobody named isn't matched by an empty name, nor by part of one
        let tern = vec![pane("tab:2", "", "3", 0), pane("tab:4", "fun", "5", 0)];
        let at = |t: &str| locate_on(backend::Kind::Tern, &tern, t).map(|(sid, p)| (sid.to_string(), p.map(|p| p.pane.clone())));
        assert_eq!(at("3"), Ok(("tab:2".into(), Some("3".into()))));
        assert_eq!(at("fun"), Ok(("tab:4".into(), None)));
        assert!(at("").is_err());
    }

    #[test]
    fn the_account_is_the_registered_one_the_process_environment_points_at() {
        let cfg = config::parse(
            "[accounts.claude]\nsub = \"/h/.cs\"\nbedrock = { env = { CLAUDE_CODE_USE_BEDROCK = \"1\", AWS_PROFILE = \"work\" } }\nkeyed = { env_file = \"/h/k.env\" }\n\
             [accounts.codex]\ncorp = \"/h/.dd\"\nlabs = { home = \"/h/.ll\", args = [\"--profile\", \"labs\"] }\nlabs2 = \"/h/.ll\"\n",
        );
        let im = |argv: &[&str], env: &[(&str, &str)]| Image {
            argv: words(argv),
            env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        };
        let plain = im(&["claude"], &[]);
        assert_eq!(account_of(&cfg, "claude", Some("/h/.cs"), Some(&plain)), "sub");
        // An unregistered directory: record the directory itself
        assert_eq!(account_of(&cfg, "claude", Some("/h/.new"), Some(&plain)), "/h/.new");
        // Same directory: the default one, no account
        assert_eq!(account_of(&cfg, "claude", None, Some(&plain)), "");
        // An account with only environment variables: counts only when they all match the process
        let br = im(&["claude"], &[("CLAUDE_CODE_USE_BEDROCK", "1"), ("AWS_PROFILE", "work")]);
        assert_eq!(account_of(&cfg, "claude", None, Some(&br)), "bedrock");
        assert_eq!(account_of(&cfg, "claude", None, Some(&im(&["claude"], &[("AWS_PROFILE", "work")]))), "");
        // Two accounts on one directory: the one whose arguments the process carries is it; without them, it's the one that only changes
        // the directory
        let ll = im(&["codex", "--yolo", "--profile", "labs"], &[]);
        assert_eq!(account_of(&cfg, "codex", Some("/h/.ll"), Some(&ll)), "labs");
        assert_eq!(account_of(&cfg, "codex", Some("/h/.ll"), Some(&im(&["codex", "--yolo"], &[]))), "labs2");
        // The process can't be read (not ours): an account that only changes the directory is still recognized
        assert_eq!(account_of(&cfg, "codex", Some("/h/.dd"), None), "corp");
        assert_eq!(account_of(&cfg, "codex", Some("/h/.ll"), None), "labs2");
        assert_eq!(account_of(&cfg, "gemini", Some("/h/.g"), None), "/h/.g");
    }

    #[test]
    fn the_row_takes_what_was_given_then_what_agent_deck_recorded_then_what_is_on_the_process() {
        let p = pane("$1", "agentdeck_iron-dune_92cb", "%1", 1);
        let live = Live {
            conv: "c-live".into(),
            title: "它自己起的".into(),
            args: Some(words(&["--yolo", "--profile", "labs", "--search"])),
            ..Default::default()
        };
        let rec = Record {
            profile: "default".into(),
            s: Session {
                id: "ad-1".into(),
                title: "那边的标题".into(),
                group: "work".into(),
                conv: "c-deck".into(),
                created: 7,
                parent: "ad-0".into(),
                dir: "/p/reg".into(),
                ..Default::default()
            },
        };
        let account_args = words(&["--profile", "labs"]);
        let known: [&[String]; 2] = [&[], &account_args];
        // Started by agent-deck: title, group, parent session and creation time as on that side; the conversation goes by what's on the
        // process now; arguments the account already adds aren't recorded again
        let (s, notes) = draft(&p, "codex", "labs".into(), &live, &known, true, Some(&rec), &Opts::default());
        assert_eq!(
            (s.title.as_str(), s.title_locked, s.group.as_str(), s.parent.as_str(), s.created),
            ("那边的标题", false, "work", "ad-0", 7)
        );
        assert_eq!((s.conv.as_str(), s.dir.as_str(), s.args), ("c-live", "/p/app", words(&["--yolo", "--search"])));
        assert!(notes.is_empty(), "{notes:?}");
        // No conversation recognized on the process: use the one recorded on that side
        let quiet = Live { args: Some(vec![]), ..Default::default() };
        assert_eq!(draft(&p, "codex", String::new(), &quiet, &known, false, Some(&rec), &Opts::default()).0.conv, "c-deck");
        // Whatever's given by hand wins; a given title gets locked
        let opts = Opts {
            title: " 我起的 ".into(),
            group: Some("/play/".into()),
            conv: "c-mine".into(),
            args: Some(words(&["--x"])),
            ..Default::default()
        };
        let (s, _) = draft(&p, "codex", String::new(), &live, &known, true, Some(&rec), &opts);
        assert_eq!(
            (s.title.as_str(), s.title_locked, s.group.as_str(), s.conv.as_str(), s.args),
            ("我起的", true, "play", "c-mine", words(&["--x"]))
        );

        // Not from agent-deck: the tmux session name you gave is the title, locked; numbers tmux made up don't count
        let mine = pane("$2", "修登录", "%2", 1);
        let (s, notes) = draft(&mine, "claude", "sub".into(), &Live::default(), &known, true, None, &Opts::default());
        assert_eq!((s.title.as_str(), s.title_locked, s.group.as_str(), s.conv.as_str()), ("修登录", true, "", ""));
        // No conversation recognized, arguments not copied for safety: both get mentioned
        assert!(notes.iter().any(|n| n.contains("--conv")) && notes.iter().any(|n| n.contains("未沿用")), "{notes:?}");
        for machine in ["0", "agentdeck_iron-dune_92cb"] {
            let (s, _) = draft(&pane("$3", machine, "%3", 1), "claude", String::new(), &quiet, &known, false, None, &Opts::default());
            assert_eq!((s.title.as_str(), s.title_locked), (machine, false));
        }
        // A shell has no conversation, so nothing to mention
        assert!(draft(&mine, "shell", String::new(), &Live::default(), &known, false, None, &Opts::default()).1.is_empty());
        // A Tern tab with no name: the directory's, following the agent's own title
        let unnamed = pane("tab:2", "", "3", 0);
        let (s, _) = draft(&unnamed, "claude", String::new(), &quiet, &known, false, None, &Opts::default());
        assert_eq!((s.title.as_str(), s.title_locked), ("app", false));
    }

    #[test]
    fn a_plan_shows_the_agents_own_title_unless_the_name_is_locked() {
        let p = |locked: bool, auto: &str| Plan {
            s: Session {
                title: "登记的".into(),
                title_locked: locked,
                tool: "claude".into(),
                account: "/h/.claude-x".into(),
                ..Default::default()
            },
            previous: None,
            backend: backend::Kind::Tmux,
            sid: "$1".into(),
            tmux: "t".into(),
            pane: "%1".into(),
            pid: 1,
            transcript: String::new(),
            auto_title: auto.into(),
            title_given: false,
            deck: None,
            notes: vec![],
        };
        assert_eq!(p(false, "它起的").title(), "它起的");
        assert_eq!(p(true, "它起的").title(), "登记的");
        assert_eq!(p(false, "").title(), "登记的");
        assert_eq!(p(false, "").who(), "claude:.claude-x");
    }
}
