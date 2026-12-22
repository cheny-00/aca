//! Operations on sessions: create, start, stop, restart, fork, rename, move to a group, delete, send messages. Both the
//! CLI and the interface call into here.
//!
//! A session = one row in the registry + one tmux session (whose name is the title). The agent is in the pane marked
//! `@aca_agent`, and that window has remain-on-exit on: after the agent exits, the pane stays with its last screen, so
//! **stopping and restarting both happen in place**, and other windows you opened in this tmux session aren't affected.
//! If the whole thing is gone from tmux (the computer restarted), that's fine too: the registration remains, and `start`
//! recreates it and picks up the conversation.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::agent::{self, How};
use crate::config::Config;
use crate::event;
use crate::i18n::Tr;
use crate::paths::{self, Res};
use crate::proc;
use crate::runtime::{self, Attempt, Confirmation, Run};
use crate::status::{self, State};
use crate::store::{Session, Store};
use crate::backend::{self, Pane};
use crate::{t, tr};

mod history;
pub use history::{HistoryMode, ToHistoryOutcome, drop_history, from_history, observe_stopped, to_history};

/// Sweep both caches independently. A missing receipt must never make a running copy look unused.
pub fn run_gc(min_age: Duration) -> Res<(usize, usize)> {
    use crate::mount::{Catalog, ResolveCtx, resolve};
    use crate::runtime::MountState;

    if paths::state_dir().is_symlink() || paths::data_dir().is_symlink() {
        return Ok((0, 0));
    }
    let store = Store::open()?;
    let cfg = crate::config::load_ro()?.unwrap_or_default();
    let mut catalog = Catalog::from_config(cfg.clone())?;
    let mut safe = catalog.diagnostics.is_empty() && catalog.entries.iter().all(|e| e.schema >= crate::plugin::SCHEMA);
    let mut live_refs = vec![];
    let mut live_keys = HashSet::new();
    // Include global offerings even when no session currently uses that harness.
    for &kind in crate::plugin::MCP_AGENTS {
        let ctx = ResolveCtx { kind, tool: kind, ..Default::default() };
        live_refs.extend(resolve(&catalog, &ctx).receipt(&catalog, kind, None).artifacts.into_iter().map(|a| a.path));
    }
    live_keys.extend(crate::gateway::live_schema_keys(&catalog, &ResolveCtx::default(), &Session::default(), None));
    for s in store.sessions(true)? {
        let record = match runtime::load_mount_record(&s.id) {
            Ok(record) => record,
            Err(_) => {
                safe = false;
                None
            }
        };
        // A pending launch cannot prove what an older, still-running process is using.
        if s.archived == 0 && s.history == 0 {
            safe &= match &record {
                Some(r) => r.pending.is_none() && r.committed.as_ref().is_some_and(|c| c.receipt.state != MountState::Unknown),
                None => runtime::mount_state(&s.id) == MountState::Legacy,
            };
        }
        if let Some(r) = &record {
            if let Some(c) = &r.committed
                && (!c.instance_token.is_empty() || r.pending.is_some())
            {
                live_refs.extend(c.receipt.artifacts.iter().map(|a| a.path.clone()));
            }
            if let Some(p) = &r.pending {
                live_refs.extend(p.receipt.artifacts.iter().map(|a| a.path.clone()));
            }
        }
        let kind = agent::tool(&cfg, &s.tool).map(|t| t.kind).unwrap_or_default();
        let role = store.router_role(&s.id)?;
        catalog.select_group(&store, &s, role);
        let ctx = ResolveCtx { kind: &kind, tool: &s.tool, account: &s.account, role, project_root: None };
        if safe {
            live_refs.extend(resolve(&catalog, &ctx).receipt(&catalog, &kind, None).artifacts.into_iter().map(|a| a.path));
        }
        live_keys.extend(crate::gateway::live_schema_keys(&catalog, &ctx, &s, record.as_ref()));
    }
    let mounts = if safe { crate::mount::gc_sweep(&live_refs, min_age) } else { Ok(0) };
    let schemas = crate::gateway::gc(&live_keys, min_age)?;
    Ok((mounts?, schemas))
}

/// Opportunistic daily maintenance. The winner rechecks the stamp under the cross-process lock.
pub fn maybe_gc() {
    const DAY: u64 = 86_400;
    let state = paths::state_dir();
    let stamp = state.join("gc.stamp");
    let recent = || {
        let now = paths::now();
        fs::read_to_string(&stamp)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .is_some_and(|t| now.saturating_sub(paths::not_future(t, now)) < DAY)
    };
    if state.is_symlink() || paths::data_dir().is_symlink() || recent() || fs::create_dir_all(&state).is_err() {
        return;
    }
    let Ok(lock) = fs::File::options().create(true).append(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(state.join("gc.lock"))
    else {
        return;
    };
    if lock.try_lock().is_ok() && !recent() && run_gc(Duration::from_secs(30 * DAY)).is_ok() {
        let _ = paths::write_atomic(&stamp, &paths::now().to_string());
    }
}

/// Report a successful mutation here, above Store and plugin, after releasing their locks.
pub enum MountChange {
    GroupChanged { group: String },
    PluginChanged { plugin: Option<String> },
    SessionRevoked { session: String, run_gen: u64, instance_token: String },
}

/// A stopped or unresponsive gateway must not affect the operation that triggered this.
pub fn notify_mount_change(change: MountChange) {
    match change {
        MountChange::SessionRevoked { session, run_gen, instance_token } => {
            crate::gateway::revoke(&session, run_gen, &instance_token);
        }
        MountChange::GroupChanged { .. } => {
            let _ = crate::gateway::ctl_within(json!({ "cmd": "changed" }), Duration::from_millis(300));
        }
        MountChange::PluginChanged { .. } => {
            crate::mount::agy::on_plugin_changed();
            let _ = crate::gateway::ctl_within(json!({ "cmd": "changed" }), Duration::from_millis(300));
        }
    }
}

fn disconnect_legacy(id: &str) {
    notify_mount_change(MountChange::SessionRevoked { session: id.into(), run_gen: 0, instance_token: String::new() });
}

fn commit_start(key: &Attempt, id: &str, target: backend::Kind) -> Res<Confirmation> {
    let previous = runtime::load_mount_record(id)?.and_then(|r| r.committed);
    let result = key.commit_start(id, backend::of(target).server())?;
    if result == Confirmation::Committed
        && let Some(old) = previous.filter(|c| !c.instance_token.is_empty())
    {
        notify_mount_change(MountChange::SessionRevoked { session: id.into(), run_gen: old.run_gen, instance_token: old.instance_token });
    }
    Ok(result)
}

fn rollback_start(key: &Attempt, id: &str, store: &Store) -> Res<()> {
    if key.rollback_start(id, store)? == Confirmation::RolledBack {
        notify_mount_change(MountChange::SessionRevoked { session: id.into(), run_gen: key.run_gen, instance_token: key.token.clone() });
    }
    Ok(())
}

/// Preserve the generation and receipt for restart and GC, but never revive a stopped token on unarchive.
fn revoke_mount(id: &str) -> Res<()> {
    let revoked = runtime::update_mount_record(id, |record| {
        let mut identities = vec![];
        if let Some(c) = &mut record.committed
            && !c.instance_token.is_empty()
        {
            identities.push((c.run_gen, std::mem::take(&mut c.instance_token)));
        }
        if let Some(p) = record.pending.take() {
            identities.push((p.run_gen, p.instance_token));
        }
        for (run_gen, token) in &identities {
            crate::gateway::record_revocation(id, *run_gen, token)?;
        }
        Ok(identities)
    })?;
    for (run_gen, instance_token) in revoked {
        notify_mount_change(MountChange::SessionRevoked { session: id.into(), run_gen, instance_token });
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct New {
    /// Tool name, or "tool:account"
    pub tool: String,
    pub dir: String,
    pub title: String,
    pub group: String,
    /// Parent session; empty = if created from inside a session, it goes under that one (see `ACA_SESSION_ID`); `-` = no parent
    pub parent: String,
    pub args: Vec<String>,
    /// Only register, don't start
    pub hold: bool,
    /// Which events notify the parent (see [`Run::notify`]); empty = per the config
    pub notify: String,
    /// Start in a git worktree on this branch (see [`crate::worktree`]); empty = right in `dir`
    pub worktree: String,
    /// Started by the person at the interface. The interface may itself run in some session's pane: that session isn't the
    /// one starting this, so `ACA_SESSION_ID` says nothing here
    pub by_you: bool,
    pub router: bool,
    /// The ticket, assignment message and optional watch change to record before the worker can emit a hook.
    pub ticket: Option<(i64, String, Option<bool>)>,
    /// Optional explicit backend to launch this session on (None uses the process default backend).
    pub backend: Option<backend::Kind>,
}

pub(crate) fn fresh_id(store: &Store) -> String {
    loop {
        let id = paths::short_id();
        match store.raw_session_exists(&id) {
            Ok(false) | Err(_) => return id,
            Ok(true) => continue,
        }
    }
}

/// Writing the group as this (`-g .`) picks the group from the session's directory — the group whose default directory it
/// is, otherwise a group named after the directory, numbered when the name is taken (by another directory): aca-2,
/// aca-3… (see `Store::dir_group`)
pub const BY_DIR: &str = ".";

pub fn create(store: &Store, cfg: &Config, n: New) -> Res<Session> {
    make(store, cfg, n, None).map(|(s, _)| s)
}

/// Creates a session and says its opening prompt (`aca new --say`). The second value = why the prompt wasn't said; the
/// session is created all the same. Tools that take it as a launch argument (Claude, Codex, see
/// [`agent::Agent::opening`]) count as said once it's passed in: they carry it past the startup gates and send it
/// themselves once up, and nothing waits here; other tools are waited for and then typed into ([`send_fresh`], waiting
/// up to a minute)
pub fn create_saying(store: &Store, cfg: &Config, n: New, text: &str) -> Res<(Session, Option<String>)> {
    if text.len() > agent::OPENING_MAX {
        return Err(tr!(
            "开场消息过长({} 字节,上限 {})",
            "the opening message is too long ({} bytes, at most {})",
            text.len(),
            agent::OPENING_MAX
        ));
    }
    make(store, cfg, n, Some(text))
}

fn make(store: &Store, cfg: &Config, n: New, say: Option<&str>) -> Res<(Session, Option<String>)> {
    let agent::Pick { tool, account, agent, .. } = agent::pick(cfg, &n.tool)?;
    let dir = Path::new(&paths::expand(&n.dir)).canonicalize().map_err(|e| format!("{}:{e}", n.dir))?;
    if !dir.is_dir() {
        return Err(tr!("{} 不是目录", "{} is not a directory", dir.display()));
    }
    // Whose command this is: the session it is run in, whatever parent it names for the new one (none, when it is the
    // person at the interface)
    let by = if n.by_you {
        None
    } else if let Some(id) = store.caller_id() {
        Some(id.to_string())
    } else if !store.is_owner() {
        None
    } else {
        std::env::var("ACA_SESSION_ID").ok().filter(|p| store.raw_get_exact(p).ok().flatten().is_some())
    };
    // A cage is closed (see crate::sandbox): no session in it is started by another session, unless it takes work in.
    // A session that says the new one has no parent (`--parent -`) is starting it all the same
    if let Some((name, _)) = crate::sandbox::cage_of(cfg, agent.name(), &account).filter(|(_, b)| !b.delegate) {
        let named = match n.parent.as_str() {
            "" | "-" => None,
            p => Some(p.to_string()),
        };
        if let Some(from) = by.clone().or(named) {
            return Err(tr!(
                "账号 {account} 只在沙箱 {name} 中使用,沙箱是封闭的:不从别的会话({from})往里派活([sandbox.{name}] 写 delegate = true 打开)",
                "account {account} is only used inside sandbox {name}, which is closed: no work goes in from another session ({from}) (delegate = true in [sandbox.{name}] opens it)"
            ));
        }
    }
    let requested_group = n.group.trim_matches('/');
    if !n.group.is_empty() && requested_group != BY_DIR {
        store.can_create_in_group(requested_group)?;
    }
    let dir = if n.worktree.is_empty() { dir } else { crate::worktree::make(&dir, n.worktree.trim())? };
    // Created from inside a session: becomes its child and joins the same group
    let parent = match n.parent.as_str() {
        "" => by.as_ref().and_then(|p| store.get(p).ok()),
        // Nobody's child: created from the interface, or by a session that hands the work on and won't look after it (a
        // router). What it does then comes back to you, not to that session
        "-" => None,
        p => Some(store.get(p)?),
    };
    let group = match requested_group {
        // No group named: the parent's; with no parent, the group of where it's asked from (Rex: the Rex session of the
        // terminal it's run in, when that session holds one)
        _ if n.group.is_empty() => match &parent {
            Some(p) => p.group.clone(),
            None => group_here(store),
        },
        BY_DIR => store.group_claim(&dir.to_string_lossy())?.0,
        g => g.to_string(),
    };
    if !group.is_empty() {
        store.can_create_in_group(&group)?;
    }
    let title = n.title.trim();
    let s = Session {
        id: fresh_id(store),
        title: if title.is_empty() {
            dir.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| "aca".into())
        } else {
            title.to_string()
        },
        title_locked: !title.is_empty(),
        order: store.next_order(&group),
        group,
        tool,
        account,
        dir: dir.to_string_lossy().into_owned(),
        args: n.args,
        conv: agent.new_conv(),
        parent: parent.map(|p| p.id).unwrap_or_default(),
        fork_of: String::new(),
        created: paths::now(),
        archived: 0,
        history: 0,
    };
    // Lock the canonical id before registration is visible so concurrent `start` calls cannot double-launch it.
    let guard = crate::router::lock_shift(&s.id)?;
    store.insert(&s)?;
    if n.router {
        if let Err(e) = store.claim_router(&s) {
            store.remove(&s.id)?;
            return Err(e);
        }
        notify_mount_change(MountChange::GroupChanged { group: s.group.clone() });
    }
    if n.hold
        && let Err(e) = runtime::record_unlaunched(&s.id, runtime::MountState::Unstarted)
    {
        store.remove(&s.id)?;
        return Err(e);
    }
    runtime::update(&s.id, |r| {
        r.locked = s.title_locked;
        r.notify = n.notify.clone();
    });
    // `by`: which session's command made it (null = nobody's, you did), whether or not it is the parent
    let me = by.as_ref().and_then(|id| store.get(id).ok());
    let say = say.map(|text| crate::inbox::forward(store, me.as_ref(), &s.id, text));
    let by = by.map_or(serde_json::Value::Null, |b| json!(b));
    event::emit(
        "session.created",
        &s.id,
        json!({ "title": s.title, "tool": s.tool, "account": s.account, "dir": s.dir, "group": s.group, "parent": s.parent, "by": by }),
    );
    let mut previous = None;
    if let Some((n, words, watch)) = n.ticket {
        match crate::task::start_with(store, cfg, me.as_ref(), n, &s.id, &words, watch) {
            Ok(old) => previous = Some((old, watch)),
            Err(e) => {
                remove_resolved(store, s)?;
                return Err(e);
            }
        }
    }
    if n.hold {
        let unsaid = say.map(|_| t!("仅登记,未启动", "only registered, not started; not carried").to_string());
        return Ok((s, unsaid));
    }
    let target_kind = n.backend.unwrap_or_else(backend::current_kind);
    match launch_saying_on(store, cfg, &s, None, How::Fresh, say.as_deref(), false, target_kind) {
        Ok(said) => {
            drop(guard);
            let unsaid = say.filter(|_| !said).and_then(|text| send_fresh_on(store, cfg, &s.id, &text, Duration::from_secs(60), target_kind).err());
            Ok((s, unsaid))
        }
        Err(e) => {
            // Undo the registration on failed launch. Leave any worktree and its contents intact.
                    if backend::find_in(target_kind, &s.id).is_none()
                && runtime::load_mount_record(&s.id).is_ok_and(|m| m.is_none_or(|r| r.pending.is_none() && r.committed.is_none()))
            {
                if let Some((old, watch)) = previous
                    && store.undo_task_start(&old, &s.id, watch)?
                {
                    event::emit(
                        "task.changed",
                        &old.session,
                        json!({ "n": old.n, "group": old.group, "title": old.title, "by": by.as_str().unwrap_or_default() }),
                    );
                }
                let _ = remove_resolved(store, s);
            }
            Err(e)
        }
    }
}

/// Whether to resume the old conversation or start a new one (each tool decides); the second value is the current
/// conversation's id
fn how_to_resume(cfg: &Config, s: &Session, r: &Run) -> (How, String) {
    let conv = if r.conv.is_empty() { s.conv.clone() } else { r.conv.clone() };
    let found = inside_record(cfg, s, &conv, r);
    let r = &found.unwrap_or_else(|| r.clone());
    let conv = if conv.is_empty() { r.conv.clone() } else { conv };
    let how = agent::of(cfg, s).map_or(How::Fresh, |(agent, _)| agent.resume(&conv, r));
    (how, conv)
}

/// The state with where its conversation record is, for a session inside a sandbox ([`inside_record`]); as it was otherwise
pub(crate) fn inside(cfg: &Config, s: &Session, r: &Run) -> Run {
    let conv = if r.conv.is_empty() { s.conv.clone() } else { r.conv.clone() };
    inside_record(cfg, s, &conv, r).unwrap_or_else(|| r.clone())
}

/// A session inside a sandbox has no hook to say where its conversation record is: look for it in the sandbox's config
/// directory (mounted at the same path), and remember it. With no conversation id either (Codex takes none at start), the
/// newest one it started in the session's directory since the session was created. None = not in a sandbox, already known,
/// or not found
fn inside_record(cfg: &Config, s: &Session, conv: &str, r: &Run) -> Option<Run> {
    if !r.transcript.is_empty() && Path::new(&r.transcript).is_file() {
        return None;
    }
    crate::sandbox::cage_of_session(cfg, s)?;
    let (agent, _) = agent::of(cfg, s).ok()?;
    let home = agent::home(cfg, &s.tool, &s.account).ok()??;
    let (conv, file) = match agent.conv_files(&home, conv).first() {
        Some(f) => (conv.to_string(), home.join(f)),
        None if conv.is_empty() => agent.conv_started_in(&home, Path::new(&s.dir), s.created)?,
        None => return None,
    };
    let file = file.to_string_lossy().into_owned();
    runtime::update(&s.id, |x| {
        x.transcript = file.clone();
        if x.conv.is_empty() {
            x.conv = conv.clone();
        }
        if !x.convs.contains(&conv) {
            x.convs.push(conv.clone());
        }
    });
    Some(Run { conv, transcript: file, ..r.clone() })
}

/// Starts the agent on `target`: in place if there's a pane, otherwise creates a session named after the title
fn launch_on(store: &Store, cfg: &Config, s: &Session, pane: Option<&Pane>, how: How, target: backend::Kind) -> Res<()> {
    launch_saying_on(store, cfg, s, pane, how, None, false, target).map(drop)
}

/// [`backend::elsewhere_for`], looked at twice: a runner another backend recorded counts only while that process still is the
/// runner (`aca <kind>-run <id>`). One hung up with its terminal leaves its pid on the record, and the system gives the
/// number to another process sooner or later; taken for the runner, that would keep the session from ever starting here.
/// A process whose command line can't be read counts as the runner. An agent adopted where it ran there has no runner: it
/// counts while it is an agent still
pub(crate) fn elsewhere_for(id: &str, target: backend::Kind) -> Option<String> {
    let kind = backend::elsewhere_for(id, target)?;
    let b = runtime::load(id).backend.filter(|b| b.kind == kind);
    let live_tmux = || {
        (target != backend::Kind::Tmux && backend::tmux_agents_all().iter().any(|p| p.id == id))
            .then(|| backend::Backend::kind(&backend::tmux::Tmux).to_string())
    };
    if let Some(agent) = b.as_ref().filter(|b| b.runner_pid.is_none()).and_then(|b| b.agent_pid) {
        if proc::agent_at(&proc::fg_kids(), agent).is_some_and(|a| a.1 == agent) {
            return Some(kind);
        }
        return live_tmux();
    }
    let Some(pid) = b.and_then(|b| b.runner_pid) else { return Some(kind) };
    let run = format!("{kind}-run");
    if proc::image(pid).is_none_or(|im| im.argv.contains(&run) && im.argv.iter().any(|a| a == id)) {
        return Some(kind);
    }
    // Not the runner any more: what tmux says still stands
    live_tmux()
}

pub(crate) fn elsewhere(id: &str) -> Option<String> {
    elsewhere_for(id, backend::current_kind())
}

/// Whether session `s` runs under `target` somewhere that can't be seen from here. A Tern window has its own
/// sessions, and a tab of another window isn't among the panes of this one, so the session looks stopped; started here
/// as well it would be a second agent on the conversation. Its runner says where things stand: still running (really
/// it, `aca tern-run <id>`, not another process that got its pid since) with no pane here to go with it. For one adopted
/// where it ran, the agent itself
fn out_of_sight_on(s: &Session, target: backend::Kind) -> bool {
    if target != backend::Kind::Tern {
        return false;
    }
    let b = backend::of(target);
    let Some(r) = runtime::load(&s.id).backend.filter(|r| r.kind == b.kind()) else { return false };
    let runs = match (r.runner_pid, r.agent_pid) {
        (Some(pid), _) => proc::image(pid).is_some_and(|im| im.argv.iter().any(|a| a == "tern-run") && im.argv.contains(&s.id)),
        (None, Some(agent)) => proc::agent_at(&proc::fg_kids(), agent).is_some_and(|a| a.1 == agent),
        (None, None) => false,
    };
    runs && !b.panes().iter().any(|p| p.id == s.id && !p.dead)
}

pub(crate) fn local_kind() -> Option<backend::Kind> {
    match backend::get().kind() {
        "tmux" => Some(backend::Kind::Tmux),
        "tern" => Some(backend::Kind::Tern),
        _ => None,
    }
}

fn already_elsewhere(id: &str, kind: &str) -> String {
    tr!(
        "{id} 已在 {kind} 中运行:先在那边停掉(ACA_BACKEND={kind} aca stop {id})再在这里启动",
        "{id} already runs in {kind}: stop it there first (ACA_BACKEND={kind} aca stop {id}), then start it here"
    )
}

fn location_conflict(id: &str) -> String {
    tr!(
        "无法确认 {id} 的唯一运行位置(可能存在重复窗格、失联、socket 不符或状态记录冲突),已拒绝操作",
        "can't verify a unique location for {id} (duplicate panes, unreachable backend, socket mismatch, or conflicting state); refused"
    )
}

/// Verified live location of a session on this host.
struct LiveLoc {
    kind: backend::Kind,
    server: Option<String>,
    pane: Pane,
}

/// Verified ownership derived from strict local probes and [`backend::route::locate`].
enum LocalSlot {
    /// Uniquely live in `kind` (`Tmux` or `Tern`).
    Live(LiveLoc),
    /// Verified stopped across probed backends, with an optional unique dead agent pane in the current backend.
    Stopped(Option<Pane>),
}

/// Result of checking whether a recorded PID still belongs to this session's runner or adopted agent.
enum PidCheck {
    /// Confirmed alive and matching this session's runner or adopted agent.
    Matches,
    /// Confirmed exited or definitively reused by an unrelated process with a readable command line.
    Stale,
    /// Still alive, but its command line or process identity cannot be read; never treated as stopped.
    Uncertain,
}

fn check_tern_runner(id: &str, pid: u32) -> PidCheck {
    if !backend::tern::alive(pid) {
        return PidCheck::Stale;
    }
    match proc::image(pid) {
        Some(im) if im.argv.iter().any(|a| a == "tern-run") && im.argv.iter().any(|a| a == id) => PidCheck::Matches,
        Some(im) if !im.argv.is_empty() => PidCheck::Stale,
        _ => PidCheck::Uncertain,
    }
}

fn check_adopted_agent(kids: &proc::Kids, pid: u32) -> PidCheck {
    if !backend::tern::alive(pid) {
        return PidCheck::Stale;
    }
    if proc::agent_at(kids, pid).is_some_and(|a| a.1 == pid) {
        return PidCheck::Matches;
    }
    match proc::image(pid) {
        Some(im) if !im.argv.is_empty() => PidCheck::Stale,
        _ => PidCheck::Uncertain,
    }
}

fn pid_under(kids: &proc::Kids, root: u32, target: u32) -> bool {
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

fn tern_blocks(world: &backend::tern::World) -> impl Iterator<Item = &backend::tern::TernBlock> {
    world.sessions.iter().flat_map(|s| &s.tabs).flat_map(|t| &t.blocks).chain(&world.detached)
}

/// Verifies a uniquely claimed Tern block against its real runner or adopted agent process (`tern process`).
fn verify_tern_block(id: &str, block: &backend::tern::TernBlock, m: &runtime::BackendState) -> Res<Option<u32>> {
    let handle = block.id.to_string();
    if block.exited.is_some() {
        let runner_stale = m.runner_pid.is_none_or(|p| matches!(check_tern_runner(id, p), PidCheck::Stale));
        let agent_stale =
            m.runner_pid.is_some() || m.agent_pid.is_none_or(|p| matches!(check_adopted_agent(&proc::fg_kids(), p), PidCheck::Stale));
        return if runner_stale && agent_stale { Ok(None) } else { Err(location_conflict(id)) };
    }
    match (m.runner_pid, m.agent_pid) {
        (Some(rpid), _) => {
            if !matches!(check_tern_runner(id, rpid), PidCheck::Matches) {
                return Err(location_conflict(id));
            }
            let (child, fg) = backend::tern::block_pids(&handle)?;
            let in_block = child == Some(rpid) || fg == Some(rpid) || child.is_some_and(|c| pid_under(&proc::fg_kids(), c, rpid));
            if in_block { Ok(Some(rpid)) } else { Err(location_conflict(id)) }
        }
        (None, Some(apid)) => {
            let kids = proc::fg_kids();
            match check_adopted_agent(&kids, apid) {
                // Adopted agent exited while the shell it ran in remains open.
                PidCheck::Stale => Ok(None),
                PidCheck::Uncertain => Err(location_conflict(id)),
                PidCheck::Matches => {
                    let (child, fg) = backend::tern::block_pids(&handle)?;
                    let in_block = child == Some(apid) || fg == Some(apid) || child.is_some_and(|c| pid_under(&kids, c, apid));
                    if in_block { Ok(Some(apid)) } else { Err(location_conflict(id)) }
                }
            }
        }
        // A live block with neither runner_pid nor agent_pid lacks ownership evidence unless paused for resume.
        (None, None) => {
            if backend::tern::again::waiting(id, &handle).is_some() {
                Ok(None)
            } else {
                Err(location_conflict(id))
            }
        }
    }
}

/// Verified live native Tern target identity (daemon instance, block handle, and owning process).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TernTarget {
    pub server: Option<String>,
    pub pane: String,
    pid: u32,
    adopted: bool,
}

impl TernTarget {
    pub fn location<'a>(&'a self, id: &'a str) -> Res<backend::route::Location<'a>> {
        let session = backend::route::SessionRef::parse(id)
            .filter(|s| s.host == "local")
            .ok_or_else(|| tr!("会话 id 无效:{id}", "invalid session id: {id}"))?;
        Ok(backend::route::Location { session, kind: backend::Kind::Tern, server: self.server.as_deref(), pane: &self.pane })
    }
}

/// Verifies that `id` maps uniquely to a live Tern block on `server` and, when requested, is currently in front.
fn verify_tern_in(
    id: &str,
    server: Option<&str>,
    world: &backend::tern::World,
    marks: &[(String, runtime::BackendState)],
    run: &Run,
    require_front: bool,
    verify_proc: impl FnOnce(&backend::tern::TernBlock, &runtime::BackendState) -> Res<Option<u32>>,
) -> Res<TernTarget> {
    let session = backend::route::SessionRef::parse(id)
        .filter(|s| s.host == "local")
        .ok_or_else(|| tr!("会话 id 无效:{id}", "invalid session id: {id}"))?;
    let Some(state) = run.backend.as_ref() else {
        return Err(tr!("{id} 没有运行中的 Tern 格子", "{id} has no running Tern block"));
    };
    if state.kind != backend::tern::KIND
        || state.pane.trim().is_empty()
        || server.is_some_and(|s| s.trim().is_empty())
        || state.server.as_deref().is_some_and(|s| s.trim().is_empty())
        || state.server.as_deref() != server
    {
        return Err(location_conflict(id));
    }
    let my_marks: Vec<&runtime::BackendState> = marks.iter().filter(|(mid, _)| mid == id).map(|(_, m)| m).collect();
    if my_marks.len() != 1 || my_marks[0] != state || marks.iter().filter(|(_, m)| m.pane == state.pane).count() != 1 {
        return Err(location_conflict(id));
    }
    let blocks: Vec<&backend::tern::TernBlock> = tern_blocks(world).filter(|b| b.id.to_string() == state.pane).collect();
    let [block] = blocks.as_slice() else {
        return Err(tr!("Tern 格子 {} 不存在或不唯一", "Tern block {} is missing or ambiguous", state.pane));
    };
    if block.exited.is_some() {
        return Err(tr!("Tern 格子 {} 中的进程已退出", "the process in Tern block {} has exited", state.pane));
    }
    if require_front && !backend::tern::in_front(world, &state.pane) {
        return Err(tr!("Tern 未将焦点切到格子 {}", "Tern did not bring block {} to the front", state.pane));
    }
    let Some(pid) = verify_proc(block, state)?.filter(|&p| p > 0) else {
        return Err(location_conflict(id));
    };
    let panes = backend::tern::panes_in(world, marks, &|p| p == pid);
    let probe = backend::route::Probe { host: session.host, kind: backend::tern::KIND, server, panes: Some(&panes) };
    match backend::route::locate(session, Some(state), &[probe]) {
        backend::route::Owner::Live(loc) if loc.kind == backend::Kind::Tern && loc.server == server && loc.pane == state.pane.as_str() => {
            Ok(TernTarget {
                server: server.map(str::to_owned),
                pane: state.pane.clone(),
                pid,
                adopted: state.runner_pid.is_none() && state.agent_pid == Some(pid),
            })
        }
        _ => Err(location_conflict(id)),
    }
}

/// Verifies `id`'s live native Tern block and returns both the verified target and the exact [`Run`] snapshot read.
pub fn verify_tern(id: &str, require_front: bool) -> Res<(TernTarget, Run)> {
    let run = runtime::try_load(id)?;
    let server = backend::tern::server();
    let world = backend::tern::try_world()?;
    let marks = backend::tern::marks();
    let target = verify_tern_in(id, server.as_deref(), &world, &marks, &run, require_front, |block, m| verify_tern_block(id, block, m))?;
    Ok((target, run))
}

/// Verified live tmux target identity (tmux server instance, session id, agent pane handle, and pid).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TmuxTarget {
    pub server: String,
    pub sid: String,
    pub pane: String,
    pid: u32,
}

impl TmuxTarget {
    pub fn location<'a>(&'a self, id: &'a str) -> Res<backend::route::Location<'a>> {
        let session = backend::route::SessionRef::parse(id)
            .filter(|s| s.host == "local")
            .ok_or_else(|| tr!("会话 id 无效:{id}", "invalid session id: {id}"))?;
        Ok(backend::route::Location { session, kind: backend::Kind::Tmux, server: Some(&self.server), pane: &self.pane })
    }
}

/// Verifies that `id` maps uniquely to a live tmux agent pane on `server` with no conflicting persisted owner.
fn verify_tmux_in(id: &str, server: &str, panes: &[Pane], run: &Run) -> Res<TmuxTarget> {
    let session = backend::route::SessionRef::parse(id)
        .filter(|s| s.host == "local")
        .ok_or_else(|| tr!("会话 id 无效:{id}", "invalid session id: {id}"))?;
    if server.trim().is_empty() {
        return Err(location_conflict(id));
    }
    let probe_server = match run.backend.as_ref() {
        Some(b) if b.kind == backend::Kind::Tmux.as_str() && b.server.is_none() => None,
        _ => Some(server),
    };
    let probe = backend::route::Probe { host: session.host, kind: backend::Kind::Tmux.as_str(), server: probe_server, panes: Some(panes) };
    let pane_id = match backend::route::locate(session, run.backend.as_ref(), &[probe]) {
        backend::route::Owner::Live(loc) if loc.kind == backend::Kind::Tmux => loc.pane,
        _ => return Err(location_conflict(id)),
    };
    let matches: Vec<&Pane> = panes.iter().filter(|p| p.id == id && p.agent && !p.dead && p.pane == pane_id).collect();
    let &[pane] = matches.as_slice() else {
        return Err(location_conflict(id));
    };
    if pane.sid.trim().is_empty() {
        return Err(location_conflict(id));
    }
    Ok(TmuxTarget { server: server.to_owned(), sid: pane.sid.clone(), pane: pane.pane.clone(), pid: pane.pid })
}

/// Verifies `id`'s live tmux agent pane and returns both the verified target and the exact [`Run`] snapshot read.
pub fn verify_tmux(id: &str) -> Res<(TmuxTarget, Run)> {
    let run = runtime::try_load(id)?;
    let server = backend::tmux::try_server()?;
    let panes = backend::tmux::try_panes()?;
    let target = verify_tmux_in(id, &server, &panes, &run)?;
    Ok((target, run))
}

fn check_front_tern_block(world: &backend::tern::World, block: &str) -> Res<()> {
    let blocks: Vec<&backend::tern::TernBlock> = tern_blocks(world).filter(|b| b.id.to_string() == block).collect();
    let &[found] = blocks.as_slice() else {
        return Err(tr!("Tern 格子 {block} 不存在或不唯一", "Tern block {block} is missing or ambiguous"));
    };
    if found.exited.is_some() {
        return Err(tr!("Tern 格子 {block} 中的进程已退出", "the process in Tern block {block} has exited"));
    }
    if !backend::tern::in_front(world, block) {
        return Err(tr!("Tern 未将焦点切到格子 {block}", "Tern did not bring block {block} to the front"));
    }
    Ok(())
}

fn client_in_block(block_pids: (Option<u32>, Option<u32>), client_pid: u32, kids: &mut Option<proc::Kids>) -> bool {
    if client_pid == 0 {
        return false;
    }
    let (child, fg) = block_pids;
    if child == Some(client_pid) || fg == Some(client_pid) {
        return true;
    }
    let Some(root) = child else { return false };
    let table = kids.get_or_insert_with(proc::fg_kids);
    pid_under(table, root, client_pid)
}

/// Checks whether `client_pid` runs inside Tern `block`'s process tree on the current daemon.
pub fn tern_block_has_pid(block: &str, client_pid: u32) -> bool {
    let Ok(pids) = backend::tern::block_pids(block) else { return false };
    let mut kids = None;
    client_in_block(pids, client_pid, &mut kids)
}

fn verify_tern_tmux_arrival_in(
    id: &str,
    block: &str,
    client_name: Option<&str>,
    expected: &TmuxTarget,
    world: &backend::tern::World,
    tmux_server: &str,
    panes: &[Pane],
    run: &Run,
    clients: &[backend::tmux::LiveClient],
    mut in_block: impl FnMut(u32) -> bool,
) -> Res<Option<(TmuxTarget, Run)>> {
    check_front_tern_block(world, block)?;
    let observed = verify_tmux_in(id, tmux_server, panes, run)?;
    if observed != *expected {
        return Err(tr!("切换过程中 {id} 的 tmux 归属发生变化", "tmux ownership for {id} changed during switch"));
    }
    let mine: Vec<&backend::tmux::LiveClient> =
        clients.iter().filter(|c| in_block(c.pid) && client_name.is_none_or(|name| c.name == name)).collect();
    match mine.as_slice() {
        [] => Ok(None),
        [client] if client.session == expected.sid && client.pane == expected.pane => Ok(Some((observed, run.clone()))),
        [client] => Err(tr!(
            "Tern 格子 {block} 中的 tmux 客户端 {} 显示的是 {} {},而非目标 {} {}",
            "tmux client {} in Tern block {block} shows {} {}, not target {} {}",
            client.name,
            client.session,
            client.pane,
            expected.sid,
            expected.pane
        )),
        _ => Err(tr!("Tern 格子 {block} 中存在多个活跃 tmux 客户端", "multiple live tmux clients in Tern block {block}")),
    }
}

/// Verifies that Tern `block` is live and in front in this window and its live tmux client displays `expected`.
///
/// Returns `Ok(Some(..))` on verified arrival, `Ok(None)` when the block is live and in front with `expected` intact
/// but no interactive tmux client has attached inside `block` yet, and `Err` on any mismatch or focus failure.
pub fn verify_tern_tmux_arrival(id: &str, block: &str, client_name: Option<&str>, expected: &TmuxTarget) -> Res<Option<(TmuxTarget, Run)>> {
    let world = backend::tern::try_world()?;
    check_front_tern_block(&world, block)?;
    let run = runtime::try_load(id)?;
    let tmux_server = backend::tmux::try_server()?;
    let panes = backend::tmux::try_panes()?;
    let clients = backend::tmux::try_live_clients()?;
    let pids = backend::tern::block_pids(block)?;
    let mut kids = None;
    verify_tern_tmux_arrival_in(id, block, client_name, expected, &world, &tmux_server, &panes, &run, &clients, |pid| {
        client_in_block(pids, pid, &mut kids)
    })
}

fn verify_tern_tmux_block_in(
    block: &str,
    world: &backend::tern::World,
    tmux_server: &str,
    panes: &[Pane],
    clients: &[backend::tmux::LiveClient],
    mut in_block: impl FnMut(u32) -> bool,
    load_run: impl FnOnce(&str) -> Res<Run>,
) -> Res<(String, TmuxTarget, Run)> {
    check_front_tern_block(world, block)?;
    let mine: Vec<&backend::tmux::LiveClient> = clients.iter().filter(|c| in_block(c.pid)).collect();
    let &[client] = mine.as_slice() else {
        return Err(tr!("Tern 格子 {block} 中没有唯一的活跃 tmux 客户端", "Tern block {block} has no unique live tmux client"));
    };
    let matched: Vec<&Pane> =
        panes.iter().filter(|p| p.sid == client.session && p.pane == client.pane && p.agent && !p.dead && !p.id.is_empty()).collect();
    let &[pane] = matched.as_slice() else {
        return Err(tr!(
            "Tern 格子 {block} 中的 tmux 客户端 {} 未显示活跃的 aca 会话窗格",
            "tmux client {} in Tern block {block} is not showing a live aca agent pane",
            client.name
        ));
    };
    let run = load_run(&pane.id)?;
    let target = verify_tmux_in(&pane.id, tmux_server, panes, &run)?;
    if target.sid != client.session || target.pane != client.pane {
        return Err(location_conflict(&pane.id));
    }
    Ok((pane.id.clone(), target, run))
}

/// Verifies that Tern `block` is live and in front in this window and its live tmux client displays a live aca tmux pane.
pub fn verify_tern_tmux_block(block: &str) -> Res<(String, TmuxTarget, Run)> {
    // Skip Tern and extra tmux subprocesses on plain shell tabs when no tmux client is attached.
    let clients = backend::tmux::try_live_clients()?;
    if clients.is_empty() {
        return Err(t!("没有正在连接的 tmux 客户端", "no live tmux clients").into());
    }
    let world = backend::tern::try_world()?;
    check_front_tern_block(&world, block)?;
    let pids = backend::tern::block_pids(block)?;
    let tmux_server = backend::tmux::try_server()?;
    let panes = backend::tmux::try_panes()?;
    let mut kids = None;
    verify_tern_tmux_block_in(block, &world, &tmux_server, &panes, &clients, |pid| client_in_block(pids, pid, &mut kids), runtime::try_load)
}

/// Resolves `id`'s local ownership across tmux and Tern via [`backend::route::locate`].
///
/// Pure tmux sessions (`current == Tmux` and no Tern record) never invoke `tern`.
fn locate_local(id: &str, current: backend::Kind) -> Res<LocalSlot> {
    let target = backend::route::SessionRef::parse(id).ok_or_else(|| tr!("会话 id 无效:{id}", "invalid session id: {id}"))?;
    let tmux_panes = backend::tmux::try_panes()?;
    let run = runtime::try_load(id)?;
    let probe_tern = current == backend::Kind::Tern || run.backend.as_ref().is_some_and(|b| b.kind == backend::tern::KIND);
    let tern_snap = if probe_tern {
        let server = backend::tern::server();
        let world = backend::tern::try_world()?;
        let marks = backend::tern::marks();
        let mut panes = backend::tern::panes_in(&world, &marks, &backend::tern::alive);
        let my_marks: Vec<&runtime::BackendState> = marks.iter().filter(|(mid, _)| mid == id).map(|(_, m)| m).collect();
        if my_marks.len() > 1 {
            return Err(location_conflict(id));
        }
        if let Some(m) = my_marks.first().copied() {
            if marks.iter().filter(|(_, x)| x.pane == m.pane).count() > 1 {
                return Err(location_conflict(id));
            }
            let blocks: Vec<&backend::tern::TernBlock> = tern_blocks(&world).filter(|b| b.id.to_string() == m.pane).collect();
            match blocks.as_slice() {
                [] => {}
                [block] => {
                    let verified_pid = verify_tern_block(id, block, m)?;
                    let p = panes.iter_mut().find(|p| p.pane == m.pane && p.id == id).ok_or_else(|| location_conflict(id))?;
                    p.pid = verified_pid.unwrap_or(0);
                    p.dead = verified_pid.is_none();
                }
                _ => return Err(location_conflict(id)),
            }
        }
        Some((server, panes))
    } else {
        None
    };
    let has_live_tmux = tmux_panes.iter().any(|p| p.id == id && !p.dead);
    let recorded = match run.backend.clone() {
        None => None,
        Some(b) if b.kind == backend::Kind::Tmux.as_str() => Some(b),
        Some(b) if b.kind == backend::tern::KIND => {
            let same_server =
                tern_snap.as_ref().is_some_and(|(sv, _)| b.server.as_deref().is_none_or(|v| !v.trim().is_empty()) && &b.server == sv);
            let block_in_world = tern_snap.as_ref().is_some_and(|(_, ps)| ps.iter().any(|p| p.pane == b.pane));
            if same_server && !block_in_world && !has_live_tmux {
                let runner = b.runner_pid.map_or(PidCheck::Stale, |p| check_tern_runner(id, p));
                let agent = if b.runner_pid.is_none() {
                    b.agent_pid.map_or(PidCheck::Stale, |p| check_adopted_agent(&proc::fg_kids(), p))
                } else {
                    PidCheck::Stale
                };
                match (runner, agent) {
                    (PidCheck::Stale, PidCheck::Stale) => Some(runtime::BackendState { runner_pid: None, agent_pid: None, ..b }),
                    (PidCheck::Matches, _) | (_, PidCheck::Matches) if current != backend::Kind::Tern => {
                        return Err(already_elsewhere(id, backend::tern::KIND));
                    }
                    _ => Some(b),
                }
            } else {
                Some(b)
            }
        }
        Some(b) if b.kind == backend::rex::KIND => {
            if let Some(kind) = elsewhere(id) {
                if has_live_tmux {
                    Some(b)
                } else {
                    return Err(already_elsewhere(id, &kind));
                }
            } else {
                let valid = !b.pane.trim().is_empty() && b.server.as_deref().is_none_or(|s| !s.trim().is_empty());
                if has_live_tmux || !valid { Some(b) } else { None }
            }
        }
        Some(b) => Some(b),
    };
    let owner = {
        let mut probes =
            vec![backend::route::Probe { host: target.host, kind: backend::Kind::Tmux.as_str(), server: None, panes: Some(&tmux_panes) }];
        if let Some((server, panes)) = &tern_snap {
            probes.push(backend::route::Probe {
                host: target.host,
                kind: backend::Kind::Tern.as_str(),
                server: server.as_deref(),
                panes: Some(panes),
            });
        }
        match backend::route::locate(target, recorded.as_ref(), &probes) {
            backend::route::Owner::Live(loc) => Some((loc.kind, loc.server.map(str::to_owned), loc.pane.to_owned())),
            backend::route::Owner::Stopped => None,
            backend::route::Owner::Unknown => return Err(location_conflict(id)),
        }
    };
    match owner {
        Some((kind, server, pane_id)) => {
            let source = match kind {
                backend::Kind::Tmux => tmux_panes,
                backend::Kind::Tern => tern_snap.map(|(_, p)| p).unwrap_or_default(),
                backend::Kind::Rex => return Err(location_conflict(id)),
            };
            let pane =
                source.into_iter().find(|p| p.id == id && p.agent && !p.dead && p.pane == pane_id).ok_or_else(|| location_conflict(id))?;
            Ok(LocalSlot::Live(LiveLoc { kind, server, pane }))
        }
        None => {
            let source = match current {
                backend::Kind::Tmux => tmux_panes,
                backend::Kind::Tern => tern_snap.map(|(_, p)| p).unwrap_or_default(),
                backend::Kind::Rex => Vec::new(),
            };
            let mut dead: Vec<Pane> = source.into_iter().filter(|p| p.id == id && p.agent && p.dead).collect();
            match dead.len() {
                0 => Ok(LocalSlot::Stopped(None)),
                1 => Ok(LocalSlot::Stopped(dead.pop())),
                _ => Err(location_conflict(id)),
            }
        }
    }
}

/// Returns `id`'s verified live owner across local backends (`Tmux` / `Tern`), or `None` when verified stopped.
pub fn locate_live(id: &str) -> Res<Option<(backend::Kind, Pane)>> {
    match local_kind() {
        Some(kind) => match locate_local(id, kind)? {
            LocalSlot::Live(loc) => Ok(Some((loc.kind, loc.pane))),
            LocalSlot::Stopped(_) => Ok(None),
        },
        None => Ok(backend::find(id).filter(|p| !p.dead).map(|p| (backend::current_kind(), p))),
    }
}

/// Returns `id`'s verified pane in `current` (live or unique dead pane); refuses if live elsewhere or conflicting.
pub(crate) fn locate_current(id: &str, current: backend::Kind) -> Res<Option<Pane>> {
    match locate_local(id, current)? {
        LocalSlot::Live(loc) if loc.kind == current => Ok(Some(loc.pane)),
        LocalSlot::Live(loc) => Err(already_elsewhere(id, loc.kind.as_str())),
        LocalSlot::Stopped(dead) => Ok(dead),
    }
}

/// Re-verifies exact backend kind, server, pane handle, session id, and pid before pasting and pressing Enter.
fn type_verified(id: &str, current: backend::Kind, expected: &LiveLoc, source: backend::Paste<'_>) -> Res<()> {
    let now = match locate_local(id, current)? {
        LocalSlot::Live(loc) => loc,
        LocalSlot::Stopped(_) => return Err(t!("会话未运行", "the session isn't running").into()),
    };
    let same = now.kind == expected.kind
        && now.server == expected.server
        && now.pane.pane == expected.pane.pane
        && now.pane.id == id
        && now.pane.agent
        && !now.pane.dead
        && now.pane.pid == expected.pane.pid
        && (now.kind != backend::Kind::Tern || now.pane.pid != 0);
    if !same {
        return Err(location_conflict(id));
    }
    backend::of(now.kind).paste_and_enter(&now.pane.pane, source)
}

fn is_router_shift(store: &Store, cfg: &Config, s: &Session) -> Res<bool> {
    Ok(agent::tool(cfg, &s.tool).is_some_and(|t| t.kind == "claude") && store.start_role(s)?.is_some())
}

/// Acquires the per-session lifecycle lock on canonical `s.id`, reloads the session inside the lock,
/// and reports whether it uses Claude router shifts without re-acquiring the lock.
fn lock_session(store: &Store, cfg: &Config, key: &str) -> Res<(std::fs::File, Session, bool)> {
    let (guard, mut s) = lock_registered(store, key)?;
    if reconcile_start(store, &s.id)? {
        // A rollback can have restored the previous conversation.
        s = store.get(&s.id)?;
    }
    let router_shift = is_router_shift(store, cfg, &s)?;
    Ok((guard, s, router_shift))
}

fn lock_registered(store: &Store, key: &str) -> Res<(std::fs::File, Session)> {
    let old = store.get(key)?;
    runtime::check_id(&old.id)?;
    let guard = crate::router::lock_shift(&old.id)?;
    let s = store.get(&old.id)?;
    if s.id != old.id || s.created != old.created || !store.can_see_session_live(&s.id)? {
        return Err(location_conflict(&old.id));
    }
    Ok((guard, s))
}

/// Called with the lifecycle lock held. A late acknowledgement still owns its pending attempt.
fn reconcile_start(store: &Store, id: &str) -> Res<bool> {
    if let Some(p) = runtime::mounts_for_start(id)?.and_then(|r| r.pending) {
        p.reconcile(store, id, backend::find(id).as_ref())?;
        if p.attempt().confirmation(id)? == Confirmation::PendingUnconfirmed {
            return Err(unconfirmed(id));
        }
        return Ok(true);
    }
    Ok(false)
}

fn unconfirmed(id: &str) -> String {
    tr!("{id} 的启动尚未确认,请稍后查看状态", "launch of {id} is still unconfirmed, check its status later")
}

fn stage_run(r: &mut Run, s: &Session, rendered: &crate::launch::Rendered, reset: bool, generation: u64) {
    r.run_gen = generation;
    r.mounts.clone_from(&rendered.signature);
    r.queue_launch = rendered.launch.env.iter().rev().find(|(k, _)| k == "ACA_QUEUE_LAUNCH").map(|(_, v)| v.clone()).unwrap_or_default();
    r.queue_first_thread.clear();
    r.queue_binding = None;
    r.type_inflight = None;
    r.type_first_conv = None;
    r.type_pane = None;
    if let Some(text) = &rendered.launch.handoff {
        r.user_words = None;
        r.turn_via.clear();
        r.bell_via = None;
        r.router_input = Some((crate::inbox::input_hash(text), crate::inbox::opening_words(&rendered.mail)));
        r.opening_mail = Some(rendered.mail.iter().map(|m| m.id.clone()).collect());
        r.tools_listed = false;
        r.shift.clone_from(&s.conv);
        r.note_conv(&s.conv);
        r.transcript.clear();
        r.status = "idle".into();
        r.compacting = 0;
        r.bg = 0;
        r.started_file.clear();
        r.started_len = 0;
        r.turn = 0;
        r.done = 0;
        r.peer.clear();
        r.started = paths::now();
    } else {
        if reset {
            r.conv.clear();
            r.transcript.clear();
        }
        if !r.shift.is_empty() {
            r.shift.clear();
            r.router_input = None;
            r.bell_via = None;
            r.opening_mail = None;
            r.tools_listed = false;
            r.user_words = None;
        }
    }
    r.ps = None;
    r.codex_submit_pid = None;
    r.clear_error();
    r.clear_ask();
    r.bell = false;
    r.idle_stopped = 0;
    if r.status == "ended" {
        r.status = "idle".into();
    }
    if r.agy.take().is_some() {
        r.agy_quota = None;
        if matches!(r.status.as_str(), "running" | "waiting") {
            r.status = "idle".into();
        }
    }
}

/// Persist the undo data before either the registry or Run is changed. Neither lock escapes this function.
pub(crate) fn prepare_start(
    store: &Store,
    s: &Session,
    pane: Option<&Pane>,
    key: &Attempt,
    rendered: &crate::launch::Rendered,
    reset: bool,
    target: backend::Kind,
) -> Res<Run> {
    let id = &s.id;
    let backend = backend::of(target);
    let endpoint =
        if backend.kind() == "tmux" { std::env::var("ACA_TMUX_SOCKET").unwrap_or_default() } else { backend.server().unwrap_or_default() };
    let lock = runtime::MountLock::acquire(id)?;
    let mut record = runtime::mounts_for_start(id)?.unwrap_or(runtime::SessionMountRecord { version: 1, ..Default::default() });
    if record.pending.is_some() || record.committed.as_ref().is_some_and(|c| c.run_gen >= key.run_gen) {
        return Err(unconfirmed(id));
    }
    let conv = if reset || rendered.launch.handoff.is_some() { Some((store.get(id)?.conv, s.conv.clone())) } else { None };
    // A child can connect as soon as pending is visible, even if the launch later rolls back.
    store.forbid_v1(id)?;
    let was_legacy = record.committed.as_ref().is_some_and(|c| c.run_gen == 0);
    let prepared = runtime::try_update_with(id, |r| {
        if r.run_gen >= key.run_gen {
            return Err(unconfirmed(id));
        }
        crate::marks::migrate_run(id, r, pane)?;
        let old = r.clone();
        stage_run(r, s, rendered, reset, key.run_gen);
        record.pending = Some(runtime::PendingMount {
            attempt_id: key.id.clone(),
            run_gen: key.run_gen,
            instance_token: key.token.clone(),
            backend_kind: backend.kind().into(),
            backend_endpoint: endpoint,
            receipt: rendered.receipt.clone(),
            pre_start_fields: runtime::PreStartSnapshot::capture(&old, r, conv.clone()),
            prepared_at: paths::now(),
        });
        lock.save(&record)?;
        if conv.is_some() {
            store.set_conv(id, &s.conv)?;
        }
        Ok(())
    });
    drop(lock);
    if was_legacy {
        disconnect_legacy(id);
    }
    match prepared {
        Ok((_, after, ())) => Ok(after),
        Err(e) => {
            rollback_start(key, id, store)?;
            Err(e)
        }
    }
}

fn prepare_launch(
    store: &Store,
    cfg: &Config,
    s: &Session,
    pane: Option<&Pane>,
    how: &How,
    say: Option<&str>,
    reset: bool,
    target: backend::Kind,
) -> Res<(Attempt, agent::Launch, Run)> {
    reconcile_start(store, &s.id)?;
    let key = Attempt::next(&s.id)?;
    let mut rendered = crate::launch::render(cfg, s, how, say, target.as_str(), &key)?;
    let run = prepare_start(store, s, pane, &key, &rendered, reset, target)?;
    if target != backend::Kind::Tmux {
        rendered.launch.env.push(("ACA_ATTEMPT_ID".into(), key.id.clone()));
    }
    Ok((key, rendered.launch, run))
}

/// [`launch_on`], with the opening prompt. Returns whether the launch has already sent it.
fn launch_saying_on(
    store: &Store,
    cfg: &Config,
    s: &Session,
    pane: Option<&Pane>,
    how: How,
    say: Option<&str>,
    reset: bool,
    target: backend::Kind,
) -> Res<bool> {
    // Running under another backend (the registry is shared): not a second agent on the same conversation. Also with a pane
    // of it left here: tmux keeps the pane of one that stopped or exited, and starting in it is starting all the same
    if let Some(kind) = elsewhere_for(&s.id, target) {
        return Err(already_elsewhere(&s.id, &kind));
    }
    let b = backend::of(target);
    let held = match pane {
        Some(_) => None,
        None => {
            if out_of_sight_on(s, target) {
                return Err(tr!(
                    "{} 已在 Tern 的另一个窗口里运行,没有在这里再启动一份",
                    "{} already runs in another Tern window; not started here as well",
                    s.id
                ));
            }
            // Where the backend holds groups (Rex), in the one holding this session's group
            match b.holds_groups() {
                true => held_for_on(&Store::open()?, target, &s.group)?,
                false => None,
            }
        }
    };
    let (key, l, prepared) = prepare_launch(store, cfg, s, pane, &how, say, reset, target)?;
    let title = status::title(s, &prepared);
    let run = backend::Spawn { dir: &s.dir, env: &l.env, argv: &l.argv };
    let spawned = match pane {
        Some(p) => b.respawn_as(&p.pane, &backend::New { title: &title, id: &s.id, group: &s.group, run }),
        None => b.create_in(&backend::New { title: &title, id: &s.id, group: &s.group, run }, held.as_deref()).map(drop),
    };
    if let Err(e) = spawned {
        rollback_start(&key, &s.id, store)?;
        return Err(e);
    }
    let result = if b.kind() == "tmux" { commit_start(&key, &s.id, target)? } else { key.confirmation(&s.id)? };
    match result {
        Confirmation::Committed => started_on(store, cfg, s, &how, target, key.run_gen)?,
        Confirmation::PendingUnconfirmed => return Err(unconfirmed(&s.id)),
        Confirmation::RolledBack => return Err(tr!("无法启动 {} 的 agent", "couldn't start the agent for {}", s.id)),
        Confirmation::Ignored => return Err(tr!("{} 的启动命令已过期", "launch command for {} is obsolete", s.id)),
    }
    if pane.is_none() {
        b.ensure_keys(&crate::plugin::hotkey_binds);
    }
    if let Some(text) = l.handoff {
        submit_handoff_on(cfg, s, &text, target, key.run_gen)?;
        return Ok(true);
    }
    Ok(l.said)
}

/// A runner starting without a parent owns the lifecycle lock through the handoff.
pub(crate) struct Recovery {
    cfg: Config,
    pub session: Session,
    how: How,
    pub launch: agent::Launch,
    guard: std::fs::File,
}

pub(crate) fn relaunch(cfg: &Config, store: &Store, id: &str) -> Res<Recovery> {
    let (guard, s, router) = lock_session(store, cfg, id)?;
    if s.id != id {
        return Err(location_conflict(id));
    }
    let (how, conv) = if router { (How::Fresh, agent::of(cfg, &s)?.0.new_conv()) } else { how_to_resume(cfg, &s, &runtime::try_load(id)?) };
    let session = Session { conv, ..s };
    let (_, launch, _) = prepare_launch(store, cfg, &session, None, &how, None, false, backend::current_kind())?;
    Ok(Recovery { cfg: cfg.clone(), session, how, launch, guard })
}

pub(crate) fn run_prepared(
    term: &crate::relay::Term,
    cmd: std::process::Command,
    id: &str,
    stop: &std::sync::atomic::AtomicBool,
    env: &[(String, String)],
    store: &Store,
    recovery: Option<Recovery>,
) -> Res<crate::relay::Ran> {
    let Some(key) = Attempt::from_env(env) else {
        if env.iter().any(|(name, _)| name == "ACA_ATTEMPT_ID") {
            return Err(unconfirmed(id));
        }
        return Ok(term.run(cmd, id, Some(stop)));
    };
    if key.confirmation(id)? != Confirmation::PendingUnconfirmed {
        return Err(tr!("已忽略过期的启动命令 {id}", "ignored obsolete launch command for {id}"));
    }
    let report = |spawned: bool| -> Res<()> {
        if !spawned {
            rollback_start(&key, id, store)?;
        } else if commit_start(&key, id, backend::current_kind())? == Confirmation::Committed
            && let Some(recovery) = recovery
        {
            let Recovery { cfg, session, how, launch, guard } = recovery;
            started_on(store, &cfg, &session, &how, backend::current_kind(), key.run_gen)?;
            if let Some(text) = launch.handoff {
                // The relay must pump the new PTY while the router draws its prompt and receives the paste.
                std::thread::spawn(move || {
                    let _guard = guard;
                    if let Err(e) = submit_handoff_on(&cfg, &session, &text, backend::current_kind(), key.run_gen) {
                        eprintln!("aca: {e}");
                    }
                });
            }
        }
        Ok(())
    };
    Ok(term.run_with_confirm(cmd, id, Some(stop), |spawned| {
        if let Err(e) = report(spawned) {
            eprintln!("aca: {e}");
        }
    }))
}

/// The bookkeeping of a start: the state of this run, messages waiting, the trust question, the event
fn started_on(store: &Store, cfg: &Config, s: &Session, how: &How, target: backend::Kind, generation: u64) -> Res<()> {
    let now = paths::now();
    let launched_type_pane = if agent::of(cfg, s).is_ok_and(|(a, _)| a.delivery() == agent::Delivery::Type) {
        backend::find_in(target, &s.id).filter(|p| !p.dead).map(|p| (p.pane, p.pid))
    } else {
        None
    };
    let (_, current) = runtime::try_update(&s.id, |r| {
        if r.run_gen != generation {
            return;
        }
        r.mark_started(now);
        // tmux tracks sessions via native marks; drop any stale record left by a previous backend.
        if target == backend::Kind::Tmux {
            r.backend = None;
        }
        if let Some(tp) = &launched_type_pane {
            r.type_pane = Some(tp.clone());
        }
        // A fast router may already have connected its bell or reported a question.
        if r.shift == s.conv && !r.shift.is_empty() {
            return;
        }
        // Stale ask/error/bell were already cleared in prepare_start before spawn so early hooks from this run are kept.
        r.started = now;
        // Record how long the record is now: anything scheduled this time only gets written after it (see schedule::due)
        r.started_file = r.transcript.clone();
        r.started_len = std::fs::metadata(&r.transcript).map_or(0, |m| m.len());
    })?;
    if current.run_gen != generation {
        return Err(unconfirmed(&s.id));
    }
    if s.history > 0 {
        store.set_history(&s.id, 0)?;
        event::emit("session.restored", &s.id, json!({}));
    }
    crate::inbox::launched(cfg, s);
    // The first time in a directory it asks whether to trust it first: if the setting is on, answer for you
    crate::trust::spawn(cfg, &s.id);
    let how = match how {
        How::Fresh => "fresh",
        How::Resume(_) => "resume",
        How::Fork(_) => "fork",
    };
    event::emit("session.started", &s.id, json!({ "how": how }));
    Ok(())
}

/// The caller owns the shift lock until Enter. The MCP writer takes only the runtime lock.
fn submit_handoff_on(cfg: &Config, s: &Session, text: &str, target: backend::Kind, generation: u64) -> Res<()> {
    let start = Instant::now();
    let listed = loop {
        let r = runtime::try_load(&s.id)?;
        if r.shift != s.conv || r.run_gen != generation {
            return Err(unconfirmed(&s.id));
        }
        if r.tools_listed {
            break true;
        }
        if start.elapsed() >= Duration::from_secs(15) {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let outcome = if listed { "ready" } else { "timeout" };
    crate::plugin::log_line("aca.router", &format!("{} {} tools/list {outcome} after {} ms", s.id, s.conv, start.elapsed().as_millis()));
    let file = paths::state_dir().join("opening").join(&s.id);
    let sent = paths::write_private(&file, text)
        .map_err(|e| e.to_string())
        .and_then(|()| send_when_ready_on(cfg, s, backend::Paste::File(&file), Duration::from_secs(60), target));
    let _ = std::fs::remove_file(file);
    if let Err(e) = sent {
        runtime::update(&s.id, |r| {
            if r.shift == s.conv && r.run_gen == generation {
                r.opening_mail = None;
                r.router_input = None;
            }
        });
        return Err(e);
    }
    Ok(())
}

/// Start one new conversation in the existing registration. The caller holds the shift lock.
fn new_shift_on(store: &Store, cfg: &Config, s: &Session, pane: Option<&Pane>, target: backend::Kind) -> Res<()> {
    let conv = agent::of(cfg, s)?.0.new_conv();
    launch_on(store, cfg, &Session { conv, ..s.clone() }, pane, How::Fresh, target)
}

/// A delivery holds the shift lock through the paste and Enter in the new pane.
pub(crate) fn wake_shift(store: &Store, cfg: &Config, s: &Session, pane: Option<&Pane>) -> Res<bool> {
    let target = backend::current_kind();
    let checked;
    let pane = match local_kind() {
        Some(kind) => {
            checked = locate_current(&s.id, kind)?;
            checked.as_ref()
        }
        None => pane,
    };
    if let Some(p) = pane.filter(|p| !p.dead) {
        let Some(idle) = expired_shift(cfg, s) else { return Ok(false) };
        halt_on(target, p);
        event::emit("session.stopped", &s.id, json!({ "idle": idle }));
    }
    new_shift_on(store, cfg, s, pane, target)?;
    Ok(true)
}

/// Starts it if not running on `target`; returns what was done.
pub fn start_on(store: &Store, cfg: &Config, key: &str, target: backend::Kind) -> Res<&'static str> {
    let (_guard, s, router_shift) = lock_session(store, cfg, key)?;
    let pane = match target {
        backend::Kind::Tmux | backend::Kind::Tern => match locate_local(&s.id, target)? {
            LocalSlot::Live(loc) if loc.kind == target => return Ok(t!("已在运行", "already running")),
            LocalSlot::Live(loc) => return Err(already_elsewhere(&s.id, loc.kind.as_str())),
            LocalSlot::Stopped(dead) => dead,
        },
        backend::Kind::Rex => {
            let pane = backend::find_in(target, &s.id);
            if pane.as_ref().is_some_and(|p| !p.dead) {
                return Ok(t!("已在运行", "already running"));
            }
            pane
        }
    };
    if router_shift {
        new_shift_on(store, cfg, &s, pane.as_ref(), target)?;
        return Ok(t!("已启动,开始新对话", "started, with a new conversation"));
    }
    let (how, conv) = how_to_resume(cfg, &s, &runtime::load(&s.id));
    let said = match how {
        How::Resume(_) => t!("已启动,继续原对话", "started, resuming the conversation"),
        How::Fork(_) => t!(
            "已启动,从原对话重新分叉(分叉后尚未对话)",
            "started, forked again from the original conversation (the fork hadn't talked yet)"
        ),
        How::Fresh => t!("已启动,开始新对话", "started, with a new conversation"),
    };
    launch_on(store, cfg, &Session { conv, ..s }, pane.as_ref(), how, target)?;
    Ok(said)
}

/// Starts it if not running; returns what was done
pub fn start(store: &Store, cfg: &Config, key: &str) -> Res<&'static str> {
    start_on(store, cfg, key, backend::current_kind())
}

/// Waits for `gone` to become true, at most 3 seconds; still not true by then = false
fn wait_gone(gone: impl Fn() -> bool) -> bool {
    let t = Instant::now();
    while !gone() {
        if t.elapsed() > Duration::from_secs(3) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Has the agent exit by itself on `kind` (politely first, forcefully if it hasn't gone in 3 seconds). The pane stays
fn halt_on(kind: backend::Kind, p: &Pane) {
    if p.dead || p.pid == 0 {
        return;
    }
    let b = backend::of(kind);
    let kill = |pid: u32, sig: libc::c_int| unsafe { libc::kill(pid as i32, sig) };
    let dead = || !b.pane(&p.pane).is_ok_and(|x| !x.dead);
    // In an adopted session the agent isn't the pane's root process (wrapped in a shell, or started by hand in a shell):
    // first have the agent exit cleanly, then reap the outer layer. Killing only the outer layer frees the pane, but the
    // agent may still be wrapping up, and one started in place right after would collide with it on the same conversation
    let inner = proc::agent_at(&proc::fg_kids(), p.pid).map(|a| a.1).filter(|pid| *pid != p.pid);
    if let Some(pid) = inner {
        kill(pid, libc::SIGTERM);
        if !wait_gone(|| !proc::alive(pid) || dead()) {
            kill(pid, libc::SIGKILL);
        }
        if dead() {
            return;
        }
    }
    // An interactive shell ignores SIGTERM and only goes away on hangup (the terminal is gone)
    kill(p.pid, if inner.is_some() { libc::SIGHUP } else { libc::SIGTERM });
    if !wait_gone(dead) {
        kill(p.pid, libc::SIGKILL);
    }
}

/// The conversation id goes by what the hook reported, written back to the registry (the interface and exports read the
/// registry)
fn try_sync_conv(store: &Store, s: &Session) -> Res<()> {
    let r = runtime::try_load(&s.id)?;
    if !r.conv.is_empty() && r.conv != s.conv {
        store.set_conv(&s.id, &r.conv)?;
    }
    Ok(())
}

fn halt_confirmed(kind: backend::Kind, p: &Pane) -> Res<()> {
    if p.dead {
        return Ok(());
    }
    if p.pid <= 1 || p.pid > i32::MAX as u32 {
        return Err(location_conflict(&p.id));
    }
    let inner = proc::agent_at(&proc::fg_kids(), p.pid).map(|a| a.1);
    halt_on(kind, p);
    if !wait_gone(|| !proc::alive(p.pid) && !inner.is_some_and(proc::alive)) {
        return Err(tr!("无法确认 {} 的进程已停止", "can't confirm the process for {} has stopped", p.id));
    }
    Ok(())
}

fn record_stop(store: &Store, s: &Session, idle: Option<u64>) -> Res<()> {
    revoke_mount(&s.id)?;
    let now = paths::now();
    runtime::try_update(&s.id, |r| {
        r.status = "ended".into();
        r.stopped_at = now;
        r.idle_stopped = if idle.is_some() { now } else { 0 };
    })?;
    try_sync_conv(store, s)?;
    event::emit("session.stopped", &s.id, idle.map_or_else(|| json!({}), |secs| json!({ "idle": secs })));
    Ok(())
}

pub fn stop(store: &Store, key: &str) -> Res<()> {
    let cfg = crate::config::load();
    let (_guard, s, _) = lock_session(store, &cfg, key)?;
    let (kind, p) = match local_kind() {
        Some(kind) => match locate_local(&s.id, kind)? {
            LocalSlot::Live(loc) => (loc.kind, loc.pane),
            LocalSlot::Stopped(Some(dead)) => (kind, dead),
            LocalSlot::Stopped(None) => return Err(t!("未运行", "not running").into()),
        },
        None => (backend::current_kind(), backend::find(&s.id).ok_or(t!("未运行", "not running"))?),
    };
    halt_confirmed(kind, &p)?;
    record_stop(store, &s, None)
}

fn has_unsent_draft(agent: &dyn agent::Agent, ansi_lines: &[String]) -> bool {
    agent.prompt_mark().is_some() && agent.composer_draft(ansi_lines) == Some(true)
}

fn composer_is_empty(agent: &dyn agent::Agent, ansi_lines: &[String]) -> bool {
    agent.prompt_mark().is_none_or(|_| agent.composer_draft(ansi_lines) == Some(false))
}

fn check_compact_composer(agent: &dyn agent::Agent, ansi_lines: &[String]) -> Res<()> {
    if agent.prompt_mark().is_some() {
        match agent.composer_draft(ansi_lines) {
            Some(false) => {}
            Some(true) => return Err(t!("输入框中有未发送的内容,未压缩", "its input box has text not sent yet; not compacted").into()),
            None => return Err(t!("屏幕上找不到它的输入框,未压缩", "can't find its input box on screen; not compacted").into()),
        }
    }
    Ok(())
}

/// Why session `s`, whose agent runs in pane `p` on `kind`, can't be handed to another backend right now; None when it can.
fn unsettled_on(store: &Store, cfg: &Config, s: &Session, kind: backend::Kind, p: &Pane) -> Option<String> {
    let b = backend::of(kind);
    let r = runtime::load(&s.id);
    let now = paths::now();
    let row = status::one_in(cfg, s, b, Some(p), true);
    let why = match row.state {
        State::Running => Some(t!("这一轮还没做完", "its turn isn't finished")),
        State::Ask => Some(t!("在等你回答", "it's waiting for your answer")),
        _ if compacting(&r, now) || compact_pending(&r, now) => Some(t!("正在压缩上下文", "it's compacting its context")),
        _ if row.bg > 0 => Some(t!("有后台任务在跑", "it has background tasks running")),
        _ if crate::schedule::pending(&r, now) => {
            Some(t!("它给自己排了定时任务,停掉就没了", "it has tasks scheduled for itself, lost if it stops"))
        }
        _ => None,
    };
    if let Some(why) = why {
        return Some(why.into());
    }
    if let Ok((agent, _)) = agent::of(cfg, s)
        && has_unsent_draft(&*agent, &backend::capture_ansi_in(kind, &p.pane))
    {
        return Some(t!("输入框里有没发出去的字", "there's unsent text in its input box").into());
    }
    let panes = b.panes();
    let open = |id: &str| backend::agent_pane(&panes, id).is_some_and(|p| !p.dead);
    let kids = store.raw_sessions(false).unwrap_or_default().into_iter().filter(|k| k.parent == s.id && open(&k.id)).count();
    (kids > 0).then(|| tr!("它派出去的 {kids} 个会话还开着", "{kids} sessions it sent out are still open"))
}

/// Stops session `key` on `kind` so that another backend can take it, refusing when stopping would lose something.
fn hand_over_on(store: &Store, cfg: &Config, key: &str, kind: backend::Kind) -> Res<()> {
    let (_guard, s, _) = lock_session(store, cfg, key)?;
    let Some(p) = (match kind {
        backend::Kind::Tmux | backend::Kind::Tern => locate_current(&s.id, kind)?,
        backend::Kind::Rex => backend::find_in(kind, &s.id),
    }) else {
        return Ok(());
    };
    if !p.dead {
        if let Some(why) = unsettled_on(store, cfg, &s, kind, &p) {
            return Err(why);
        }
        halt_confirmed(kind, &p)?;
        record_stop(store, &s, None)?;
    }
    let _ = backend::of(kind).kill_pane(&p.pane);
    Ok(())
}

/// Stops session `key` here so that another backend can take it ([`take`], which runs this under the backend the session
/// is in): only when nothing is lost by stopping ([`unsettled_on`] says what would be), and its pane goes too, so nothing of
/// it is left here to be started again by mistake. One that isn't running here has nothing to let go of. Its state says
/// `ended`, as after [`stop`]
pub fn hand_over(store: &Store, cfg: &Config, key: &str) -> Res<()> {
    hand_over_on(store, cfg, key, backend::current_kind())
}

/// Migrates session `key` to local backend `to` (handing over cleanly if live on another backend, or starting on `to` if stopped).
pub fn hop(store: &Store, cfg: &Config, key: &str, to: backend::Kind) -> Res<&'static str> {
    let s = store.get(key)?;
    let Some(kind_name) = elsewhere_for(&s.id, to) else {
        return start_on(store, cfg, key, to);
    };
    if store.router_role(&s.id)?.is_some() {
        return Err(tr!(
            "留在 {kind_name}:路由会话不转,在这里启动会开新的一班",
            "stays in {kind_name}: a router isn't brought over, starting it here would begin a new shift"
        ));
    }
    if crate::sandbox::of_session(cfg, &s).is_some() {
        return Err(tr!(
            "留在 {kind_name}:沙箱里的会话不转,还没在这边验过",
            "stays in {kind_name}: a sandboxed session isn't brought over, untested here"
        ));
    }
    backend::of(to).reachable()?;
    if how_to_resume(cfg, &s, &runtime::load(&s.id)).0 == How::Fresh {
        return Err(tr!(
            "留在 {kind_name}:没有可以接着的对话(终端,或还没说过话),要用就新建一个",
            "stays in {kind_name}: no conversation to resume (a terminal, or never spoken to); make a new one instead"
        ));
    }
    match backend::Kind::parse(&kind_name) {
        Some(from @ (backend::Kind::Tmux | backend::Kind::Tern)) => {
            hand_over_on(store, cfg, &s.id, from).map_err(|why| tr!("留在 {kind_name}:{why}", "stays in {kind_name}: {why}"))?;
        }
        _ => {
            let out = std::process::Command::new(agent::self_exe())
                .args(["stop", "--hand-over", s.id.as_str()])
                .env("ACA_BACKEND", &kind_name)
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(tr!("留在 {kind_name}:{why}", "stays in {kind_name}: {why}"));
            }
        }
    }
    start_on(store, cfg, key, to).map_err(|e| {
        tr!(
            "{} 已在 {kind_name} 那边停下,但没能在这里启动:{e}。对话还在,aca start {} 再启动",
            "{} was stopped in {kind_name} but didn't start here: {e}. Its conversation is intact: aca start {} starts it",
            s.id,
            s.id
        )
    })
}

/// Brings session `key` to the backend in use and starts it here.
pub fn take(store: &Store, cfg: &Config, key: &str) -> Res<&'static str> {
    hop(store, cfg, key, backend::current_kind())
}

/// One session stopped for sitting idle
#[derive(Clone, Debug, PartialEq)]
pub struct Idled {
    pub id: String,
    pub title: String,
    /// How many seconds it was idle before being stopped
    pub idle: u64,
}

/// Stops sessions idle for `after` seconds or more (`[idle] stop_after`: run on a timer while the interface is open;
/// `aca stop --idle`). Like [`stop`], the agent exits and the pane and registration remain; it's also recorded as stopped
/// for sitting idle (the list draws ☾; stopped by a person draws ■), and starting it again resumes the conversation as
/// usual. Better not to stop than to stop halfway: sessions that are unread, need you, have an error, have someone
/// attached, have background tasks, have delegated sessions still open (stopped, it would miss their notices), are
/// compacting the conversation, or couldn't resume it on restart (shell, tools that can't resume, ones never spoken to)
/// are not stopped; each one is looked at again from scratch before stopping (see [`idle_for`]). `spare`: ones the
/// caller also wants kept
pub fn stop_idle(store: &Store, cfg: &Config, after: Option<u64>, spare: &dyn Fn(&str) -> bool) -> Res<Vec<Idled>> {
    let rows = status::collect(store, cfg, true)?;
    let routers: HashSet<String> = store.routers()?.into_iter().map(|(_, id)| id).collect();
    let mut out = vec![];
    for (row, after) in candidates(&rows, paths::now(), after, &routers, cfg) {
        let Ok(s) = store.get(&row.id) else { continue };
        let _guard = crate::router::lock_shift(&s.id)?;
        let Ok(s) = store.get(&s.id) else { continue };
        if s.id != row.id || s.archived != 0 || s.history != 0 {
            continue;
        }
        let router_shift = is_router_shift(store, cfg, &s)?;
        if spare(&s.id)
            || crate::marks::pinned_or_noted(&s.id)
            || history::has_live_children(store, &s).unwrap_or(true)
            || !router_shift && how_to_resume(cfg, &s, &runtime::load(&s.id)).0 == How::Fresh
        {
            continue;
        }
        let Some(idle) = idle_for(cfg, &s, after, router_shift) else { continue };
        if router_shift && crate::inbox::wants_wake(&s.id) {
            continue;
        }
        let Some(p) = (match local_kind() {
            Some(kind) => match locate_local(&s.id, kind) {
                Ok(LocalSlot::Live(loc)) if loc.kind == kind => Some(loc.pane),
                _ => None,
            },
            None => backend::find(&s.id).filter(|p| !p.dead),
        }) else {
            continue;
        };
        halt_confirmed(backend::current_kind(), &p)?;
        record_stop(store, &s, Some(idle))?;
        out.push(Idled { id: s.id.clone(), title: row.title.clone(), idle });
    }
    Ok(out)
}

/// Rows in the list that look stoppable (they still have to pass [`idle_for`]): idle, nobody attached, no background
/// tasks, no delegated sessions open, and last touched / last hook event `after` seconds or more ago (the real "how long
/// nothing has happened" also counts screen output and the conversation record, in [`idle_for`]). Claude routers have their own timeout.
fn candidates<'a>(
    rows: &'a [status::Row],
    now: u64,
    after: Option<u64>,
    routers: &HashSet<String>,
    cfg: &Config,
) -> Vec<(&'a status::Row, u64)> {
    if !paths::clock_sane(now, rows.iter().map(|r| r.active).max().unwrap_or(0)) {
        return vec![];
    }
    let open_kids: HashSet<&str> =
        rows.iter().filter(|r| !matches!(r.state, State::Exited | State::Stopped)).map(|r| r.parent.as_str()).collect();
    rows.iter()
        .filter_map(|r| {
            let router = routers.contains(&r.id);
            let limit = if router {
                agent::tool(cfg, &r.tool).filter(|t| t.kind == "claude")?;
                cfg.router.idle()?
            } else {
                if open_kids.contains(r.id.as_str()) {
                    return None;
                }
                after?
            };
            (quiet(r, router) && now.saturating_sub(r.active) >= limit).then_some((r, limit))
        })
        .collect()
}

/// The state read from the screen is idle (not running, not asking, no error), nobody is attached, no background tasks
fn quiet(r: &status::Row, router: bool) -> bool {
    (r.state == State::Idle || (router && r.state == State::Unread)) && r.attached == 0 && r.bg == 0
}

/// How many seconds it has been idle; None if under `after`, or if any one thing makes it unclear it's really idle. Read
/// fresh just before stopping, and all of these must hold:
/// - The state read from the screen is idle ([`quiet`])
/// - The hook also says the turn is finished. Only the start reported (running), or waiting for a confirmation, doesn't
///   count — even if the screen is misread, it won't stop halfway. The cost: a Claude interrupted with Esc reports no
///   event and counts as running, so it's only stopped after its next turn finishes
/// - The input box is recognized and holds no unsent text of yours
/// - The last time anything happened (see [`stirred`]) is `after` seconds or more ago
/// - It has nothing scheduled for itself that's still due (Claude's CronCreate, the next `/loop`, see
///   [`crate::schedule`]): those live only in its process and would be lost on stop
/// - Ordinary sessions have no future inbox message ([`crate::inbox::scheduled`]); Claude routers can restart when it is due
/// - It isn't compacting the conversation ([`compacting`]). An idle Claude compacts by itself after nearly an hour (before
///   the prompt cache expires), and then the hook state is still "finished"
fn idle_for(cfg: &Config, s: &Session, after: u64, router: bool) -> Option<u64> {
    let p = backend::find(&s.id).filter(|p| !p.dead)?;
    let r = runtime::load(&s.id);
    if paths::now().saturating_sub(r.started.max(r.hook_at()).max(s.created)) < after
        || !matches!(r.status.as_str(), "" | "idle" | "done")
        || compacting(&r, paths::now())
        || compact_pending(&r, paths::now())
        || !quiet(&status::one(cfg, s, true), router)
    {
        return None;
    }
    let (agent, _) = agent::of(cfg, s).ok()?;
    if !composer_is_empty(&*agent, &backend::capture_ansi(&p.pane)) {
        return None;
    }
    let now = paths::now();
    let idle = now.saturating_sub(stirred(&p, &r, s.created, now));
    (idle >= after && !crate::schedule::pending(&r, now) && (router || crate::inbox::scheduled(&s.id).is_empty())).then_some(idle)
}

fn expired_shift(cfg: &Config, s: &Session) -> Option<u64> {
    idle_for(cfg, s, cfg.router.idle()?, true)
}

/// After a PreCompact with no finish ever seen (compaction failed, the process is gone), stop treating it as compacting
/// after this long. A real compaction mostly takes one to four minutes
const COMPACT_LONGEST: u64 = 30 * 60;

/// Compacting the conversation: start reported (PreCompact), finish not reported yet, started less than
/// [`COMPACT_LONGEST`] ago
fn compacting(r: &Run, now: u64) -> bool {
    r.compacting != 0 && now.saturating_sub(r.compacting) < COMPACT_LONGEST
}

/// A compaction set on its way ([`Run::compact_pending`]) counts for this long at most before its PreCompact. The longest
/// legitimate wait: [`START_READY`] for a stopped one to come up, [`START_IDLE`] for it to go idle, [`COMPACT_START`] for it
/// to start; for the one left for after the turn, `AFTER_TURN_WAIT` plus `COMPACT_START`
const COMPACT_PENDING: u64 = 180;

pub(crate) fn compact_pending(r: &Run, now: u64) -> bool {
    r.compact_pending != 0 && now.saturating_sub(r.compact_pending) < COMPACT_PENDING
}

/// Why messages for it wait for a compaction, by its state alone ([`compaction_hold`])
pub(crate) const HELD_COMPACTING: Tr = Tr::new("它正在压缩上下文:压完再送达", "it's compacting its context: delivered once that's done");
/// Why messages wait while a compaction is left for after its turn ([`Run::compact_after`])
pub(crate) const HELD_AFTER_TURN: Tr =
    Tr::new("它这一轮结束后要压缩上下文:压完再送达", "it compacts its context once this turn ends: delivered after that");

/// Messages for it wait: it's compacting ([`compacting`]), or a compaction is on its way ([`compact_pending`]). `until` = the
/// moment this stops holding them even if no hook ever says it's over (a compaction that failed reports nothing): its start
/// plus [`COMPACT_LONGEST`], or the moment it was set on its way plus [`COMPACT_PENDING`]
pub(crate) fn compaction_hold(r: &Run, now: u64) -> Option<(&'static str, u64)> {
    if compacting(r, now) {
        return Some((HELD_COMPACTING.get(), r.compacting + COMPACT_LONGEST));
    }
    compact_pending(r, now).then(|| (HELD_COMPACTING.get(), r.compact_pending + COMPACT_PENDING))
}

/// A compaction set on its way won't come after all (`aca compact` gave up, or it's left for after the turn now): messages
/// held for it go now
fn not_on_its_way(id: &str) {
    let (before, _) = runtime::update(id, |r| r.compact_pending = 0);
    if before.compact_pending != 0 {
        crate::inbox::deliver_soon(id);
    }
}

/// For sessions whose hooks have reported events, screen output and record writes only count as activity within this long
/// of now (see [`stirred`])
const FRESH: u64 = 60;

/// The last time anything happened, the latest of: someone attached / pressed a key, this start, registration, the turn
/// start / finish the hook reported ([`Run::hook_at`]), the last write to a subagent's record (Claude; background
/// subagents keep writing after the main thread finishes). Screen output and record writes: for sessions whose hooks never
/// reported anything (shell, tools that don't report) these two are all there is; for those that did, only within
/// [`FRESH`] counts — constant refreshing most likely means working (a turn the hook didn't report, a spinner reading the
/// screen didn't recognize), while an older blip is most likely an idle Claude changing settings, a redraw after a window
/// resize, or a few lines appended to the record, and counting those would mean it never stops. Only used when the hook
/// says the turn is finished (see [`idle_for`])
fn stirred(p: &Pane, r: &Run, created: u64, now: u64) -> u64 {
    let (main, subs) = written(r);
    let screen = p.seen.output.max(main);
    let screen = if r.hook_at() == 0 || now.saturating_sub(screen) < FRESH { screen } else { 0 };
    [r.hook_at(), screen, p.seen.touched, p.seen.last_attached, r.started, created, subs].into_iter().max().unwrap_or(0)
}

/// When the conversation record, and the subagents' records in `subagents/` next to it (Claude), were each last written;
/// 0 if missing
fn written(r: &Run) -> (u64, u64) {
    if r.transcript.is_empty() {
        return (0, 0);
    }
    let t = Path::new(&r.transcript);
    let now = paths::now();
    let at = |p: &Path| {
        let t = p.metadata().and_then(|m| m.modified()).ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok());
        paths::not_future(t.map_or(0, |d| d.as_secs()), now)
    };
    let subs = std::fs::read_dir(t.with_extension("").join("subagents")).into_iter().flatten().flatten().map(|e| at(&e.path()));
    (at(t), subs.max().unwrap_or(0))
}

/// Restarts in place, resuming the old conversation; `fresh` = start a new one
pub fn restart(store: &Store, cfg: &Config, key: &str, fresh: bool) -> Res<()> {
    let (_guard, s, router_shift) = lock_session(store, cfg, key)?;
    let (target, pane) = match local_kind() {
        Some(kind) => match locate_local(&s.id, kind)? {
            LocalSlot::Live(loc) => (loc.kind, Some(loc.pane)),
            LocalSlot::Stopped(dead) => (kind, dead),
        },
        None => (backend::current_kind(), backend::find(&s.id)),
    };
    // Where the backend can, the pane waits for the agent started next (Rex, Tern: the same block, the runner kept)
    if let Some(p) = &pane
        && !backend::of(target).pause(&p.pane)?
    {
        halt_on(target, p);
    }
    if router_shift {
        return new_shift_on(store, cfg, &s, pane.as_ref(), target);
    }
    let (how, conv) = how_to_resume(cfg, &s, &runtime::load(&s.id));
    let (how, conv) = if fresh { (How::Fresh, agent::of(cfg, &s)?.0.new_conv()) } else { (how, conv) };
    launch_saying_on(store, cfg, &Session { conv, ..s }, pane.as_ref(), how, None, fresh, target).map(drop)
}

/// What switching accounts and carrying on ([`rehome`]) did
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rehomed {
    /// The "tool:account" now
    pub to: String,
    /// How many files were copied over (conversation record, subagents' records…); 0 = nothing to copy (never spoken to, or
    /// both accounts use the same directory)
    pub copied: usize,
    /// What changed in the arguments (for Codex, carrying the old model over), for people to read; empty = nothing changed
    pub note: String,
}

/// Turns what `--as` says into "tool:account": with a colon, as written; a single word is first taken as an account of
/// this session's tool (registered, or written as a directory), and otherwise as a tool name (with its default account)
fn rehome_spec(cfg: &Config, s: &Session, to: &str) -> String {
    let kind = agent::of(cfg, s).map(|(a, _)| a.name().to_string()).unwrap_or_default();
    match to.contains(':') || (cfg.account(&kind, to).is_none() && !agent::is_dir(to)) {
        true => to.to_string(),
        false => format!("{}:{to}", s.tool),
    }
}

/// Switching accounts and carrying on: switches to another account of the same tool (`to` is "tool:account", or just the
/// account), restarts in place and resumes this conversation. For when one account's limits run out with the work
/// unfinished: the context comes along as is, and the row, tmux session, title and note stay. The conversation record is
/// copied from the old account's config directory to the same place in the new one (what's copied: see
/// [`agent::Agent::conv_files`]); a tool that won't take another account's conversation as its own carries on in a copy of
/// it there ([`agent::Agent::rehome_in_copy`]). The old account keeps its copy (billing for the earlier turns still counts against
/// it, see [`Run::moves`]). Only within the same tool: two tools' conversation records don't mix, so switching tools
/// means handing off with `H` in the interface. The turn running now is interrupted (as with a restart); a session never
/// spoken to is just restarted on the other account
pub fn rehome(store: &Store, cfg: &Config, key: &str, to: &str) -> Res<Rehomed> {
    let (_guard, s, router_shift) = lock_session(store, cfg, key)?;
    let (agent, _) = agent::of(cfg, &s)?;
    let p = agent::pick(cfg, &rehome_spec(cfg, &s, to))?;
    if p.agent.name() != agent.name() {
        return Err(tr!(
            "{} 不属于 {}:只能在同一工具的账号之间切换(不同工具的对话记录不互通),跨工具请用界面中的 H 交接",
            "{} isn't a {} tool: accounts can only be switched within one family (their conversations don't mix); use H in the UI to hand off",
            p.tool,
            agent.name()
        ));
    }
    let label = |tool: &str, account: &str| if account.is_empty() { tool.to_string() } else { format!("{tool}:{account}") };
    let target = label(&p.tool, &p.account);
    if p.tool == s.tool && p.account == s.account {
        return Err(tr!("已是 {target}", "it's already on {target}"));
    }
    for (tool, account) in [(&s.tool, &s.account), (&p.tool, &p.account)] {
        if let Some((name, _)) = agent::resolve(cfg, tool).ok().and_then(|(a, _)| crate::sandbox::cage_of(cfg, a.name(), account)) {
            return Err(tr!(
                "账号 {account} 只在沙箱 {name} 中使用,沙箱是封闭的:对话不能换到别的账号,也不能从别的账号换进来",
                "account {account} is only used inside sandbox {name}, which is closed: its conversations don't move to another account, nor others' into it"
            ));
        }
    }
    let (from, dest) = (agent::home(cfg, &s.tool, &s.account)?, agent::home(cfg, &p.tool, &p.account)?);
    let r = runtime::load(&s.id);
    let (how, conv) = if router_shift { (How::Fresh, String::new()) } else { how_to_resume(cfg, &s, &r) };
    let carry = match &how {
        How::Resume(c) | How::Fork(c) => c.clone(),
        How::Fresh => String::new(),
    };
    // What has to move: the two accounts' config directories differ, and this conversation has a record
    let moving = match (&from, &dest) {
        (Some(a), Some(b)) if !carry.is_empty() => (!same_dir(a, b)).then(|| (a.clone(), b.clone())),
        _ => None,
    };
    // A tool that carries on in a copy ([`agent::Agent::rehome_in_copy`]): the copy's id is fixed now, the same way a fork's is
    let in_copy = moving.is_some() && agent.rehome_in_copy() && matches!(how, How::Resume(_));
    let (how, conv) = if in_copy { (How::Fork(carry.clone()), agent.new_conv()) } else { (how, conv) };
    let files = match &moving {
        Some((a, _)) => {
            let f = agent.conv_files(a, &carry);
            if f.is_empty() {
                return Err(tr!(
                    "{} 中找不到对话 {carry} 的记录,无法继续",
                    "can't find the record of conversation {carry} under {}, so it can't move",
                    a.display()
                ));
            }
            f
        }
        None => vec![],
    };
    let fixed: Vec<String> = p.def.args.iter().chain(&agent::account(cfg, &*p.agent, &p.account)?.args).cloned().collect();
    let (args, note) = match &moving {
        Some((a, b)) => agent.rehome_args(&s.args, &a.join(&files[0]), a, b, &fixed),
        None => (s.args.clone(), String::new()),
    };
    // Stop first (so the record stops changing), then copy; if copying fails, stop here: the registration is still on the
    // old account, and ⏎ starts it as before
    let (target_kind, pane) = match local_kind() {
        Some(kind) => match locate_local(&s.id, kind)? {
            LocalSlot::Live(loc) => (loc.kind, Some(loc.pane)),
            LocalSlot::Stopped(dead) => (kind, dead),
        },
        None => (backend::current_kind(), backend::find(&s.id)),
    };
    // Where the backend can, the pane waits for the agent on the new account (Rex, Tern: the same block, the runner kept)
    if let Some(x) = &pane
        && !backend::of(target_kind).pause(&x.pane)?
    {
        halt_on(target_kind, x);
    }
    let mut copied = 0;
    if let Some((a, b)) = &moving {
        for rel in &files {
            copied += copy_over(&a.join(rel), &b.join(rel))
                .map_err(|e| tr!("对话记录复制失败({}):{e}", "couldn't copy the conversation ({}): {e}", rel.display()))?;
        }
    }
    store.set_account(&s.id, &p.tool, &p.account)?;
    if args != s.args {
        store.set_args(&s.id, &args)?;
    }
    if in_copy {
        store.set_conv(&s.id, &conv)?;
    }
    if let Some((a, b)) = &moving {
        let move_ = runtime::Move { at: paths::now(), conv: carry.clone(), from: a.display().to_string(), to: b.display().to_string() };
        runtime::update(&s.id, |r| {
            // Point the record at the new account's copy (same content): until the hook reports, the interface and handoffs read it
            // too
            if let Ok(rest) = Path::new(&r.transcript).strip_prefix(a) {
                r.transcript = b.join(rest).display().to_string();
            }
            r.moves.push(move_);
            // The copy has no record until its first turn: a start before that forks from the carried conversation again, as a
            // fork does (see the agent's `resume`)
            if in_copy {
                r.note_conv(&conv);
                r.fork_from = carry.clone();
            }
        });
    }
    event::emit("session.rehomed", &s.id, json!({ "tool": p.tool, "account": p.account, "from": label(&s.tool, &s.account) }));
    if in_copy {
        event::emit("conversation.changed", &s.id, json!({ "conv": conv, "from": carry }));
    }
    let moved = Session { tool: p.tool, account: p.account, args, conv, ..s };
    if router_shift {
        new_shift_on(store, cfg, &moved, pane.as_ref(), target_kind)?;
    } else {
        launch_on(store, cfg, &moved, pane.as_ref(), how, target_kind)?;
    }
    Ok(Rehomed { to: target, copied, note })
}

/// Whether two directories are the same (written differently or reached through a link counts too)
fn same_dir(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    real(a) == real(b)
}

/// Copies `from` (a file or directory) to `to`, directories recursively, overwriting same names; returns how many files
/// were copied. For append-only files like conversation records: if the other side already has one that isn't the
/// beginning of this side's (not copied over from here earlier), keep a `.bak-<time>` first, then overwrite
fn copy_over(from: &Path, to: &Path) -> std::io::Result<usize> {
    if from.is_dir() {
        std::fs::create_dir_all(to)?;
        let mut n = 0;
        for e in std::fs::read_dir(from)?.flatten() {
            n += copy_over(&e.path(), &to.join(e.file_name()))?;
        }
        return Ok(n);
    }
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if to.is_file() && !is_prefix(to, from)? {
        let mut bak = to.as_os_str().to_owned();
        bak.push(format!(".bak-{}", paths::now()));
        std::fs::rename(to, bak)?;
    }
    // Copy next to it first, then swap it in: copying halfway never leaves half a file
    let mut tmp = to.as_os_str().to_owned();
    tmp.push(".aca-tmp");
    std::fs::copy(from, &tmp)?;
    std::fs::rename(&tmp, to)?;
    Ok(1)
}

/// Whether `a`'s content is the beginning of `b` (identical counts too)
fn is_prefix(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (la, lb) = (std::fs::metadata(a)?.len(), std::fs::metadata(b)?.len());
    if la > lb {
        return Ok(false);
    }
    let (mut fa, mut fb) = (std::io::BufReader::new(std::fs::File::open(a)?), std::io::BufReader::new(std::fs::File::open(b)?).take(la));
    let (mut x, mut y) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = fa.read(&mut x)?;
        if n == 0 {
            return Ok(true);
        }
        fb.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

/// Branches a new session off this session's current conversation. It's another path you continue yourself, not delegated
/// by the original: no `parent` (notices, answering for it and the status bar all identify workers by `parent`); where it
/// was forked from goes in `fork_of`; it's a sibling of the original, placed right after it
pub fn fork(store: &Store, cfg: &Config, key: &str, title: &str) -> Res<Session> {
    fork_on(store, cfg, key, title, None)
}

/// [`fork`] targeting an explicit backend (or the source session's live backend when `target` is `None`).
pub fn fork_on(store: &Store, cfg: &Config, key: &str, title: &str, target: Option<backend::Kind>) -> Res<Session> {
    let from = store.get(key)?;
    let target_kind = match target {
        Some(k) => k,
        None => locate_live(&from.id).ok().flatten().map_or_else(backend::current_kind, |(k, _)| k),
    };
    // The original sits under another session: place it after the topmost one (a family stays together in the list, see the
    // interface's `link_parents`)
    let mut after = from.clone();
    for _ in 0..32 {
        match store.get(&after.parent) {
            Ok(up) if up.id != after.id && up.group == after.group => after = up,
            _ => break,
        }
    }
    let r = runtime::load(&from.id);
    let (agent, _) = agent::of(cfg, &from)?;
    let conv = if r.conv.is_empty() { from.conv.clone() } else { r.conv.clone() };
    if !agent.can_fork() || conv.is_empty() {
        return Err(t!("该会话没有可分叉的对话", "this session has no conversation to fork").into());
    }
    let s = Session {
        id: fresh_id(store),
        title: if title.trim().is_empty() { tr!("{} (分叉)", "{} (fork)", status::title(&from, &r)) } else { title.trim().to_string() },
        title_locked: !title.trim().is_empty(),
        order: store.next_order(&from.group),
        conv: agent.new_conv(),
        parent: String::new(),
        fork_of: from.id.clone(),
        created: paths::now(),
        archived: 0,
        history: 0,
        ..from
    };
    // Lock the canonical id before registration is visible so concurrent `start` calls cannot double-launch it.
    let _guard = crate::router::lock_shift(&s.id)?;
    store.insert(&s)?;
    // If placing fails it doesn't matter: it stays at the end of the group and starts all the same
    let _ = store.place_after(&s.id, &after.id);
    runtime::update(&s.id, |r| {
        r.locked = s.title_locked;
        r.fork_from = conv.clone();
    });
    event::emit(
        "session.created",
        &s.id,
        json!({
            "title": s.title, "tool": s.tool, "account": s.account, "dir": s.dir, "group": s.group,
            "parent": s.parent, "fork": true, "fork_of": s.fork_of
        }),
    );
    launch_on(store, cfg, &s, None, How::Fork(conv), target_kind)?;
    Ok(s)
}

/// Rename: the registry, the tmux session name and the window name change together; it no longer follows the agent's own
/// title
pub fn rename(store: &Store, key: &str, title: &str) -> Res<String> {
    let title = title.trim();
    if title.is_empty() {
        return Err(t!("名称不能为空", "the name can't be empty").into());
    }
    let s = store.get(key)?;
    store.set_title(&s.id, title, true)?;
    runtime::update(&s.id, |r| {
        r.locked = true;
        if r.agy.is_some() {
            r.named = title.to_string();
        }
    });
    let kind = locate_live(&s.id).ok().flatten().map_or_else(backend::current_kind, |(k, _)| k);
    let name = backend::of(kind).rename(&s.id, title).unwrap_or_default();
    event::emit("session.renamed", &s.id, json!({ "title": title, "tmux": name }));
    Ok(name)
}

/// Releases the rename lock: the title follows the agent's own again
pub fn unlock(store: &Store, key: &str) -> Res<()> {
    let s = store.get(key)?;
    store.set_title(&s.id, &s.title, false)?;
    let (_, r) = runtime::update(&s.id, |r| r.locked = false);
    if !r.auto_title.is_empty() {
        let kind = locate_live(&s.id).ok().flatten().map_or_else(backend::current_kind, |(k, _)| k);
        backend::of(kind).rename(&s.id, &r.auto_title);
    }
    Ok(())
}

/// Moves it to another group (created if missing); `.` means the group picked from its directory (see [`BY_DIR`]).
/// Returns which group it went into
pub fn move_to(store: &Store, key: &str, group: &str) -> Res<String> {
    let s = store.get(key)?;
    let preview = preview_group(store, &s, group)?;
    if s.group != preview {
        store.can_move_session(&s.group, &preview)?;
    }
    let group = group_named(store, &s, group)?;
    place(store, &s, &group, "")?;
    Ok(group)
}

fn preview_group(store: &Store, s: &Session, group: &str) -> Res<String> {
    Ok(match group.trim_matches('/') {
        BY_DIR => store.dir_group(&s.dir)?.0,
        g => g.to_string(),
    })
}

/// The group `aca move` names for this session: as written, or the one its directory decides
fn group_named(store: &Store, s: &Session, group: &str) -> Res<String> {
    Ok(match group.trim_matches('/') {
        BY_DIR => store.group_claim(&s.dir)?.0,
        g => g.to_string(),
    })
}

/// Puts the session last in `group` and says so in the event stream: where it was, and which session's command moved it
/// (`by`; empty = nobody's, you did)
fn place(store: &Store, s: &Session, group: &str, by: &str) -> Res<()> {
    store.set_group(&s.id, group)?;
    if s.group != group {
        notify_mount_change(MountChange::GroupChanged { group: group.into() });
    }
    let by = if by.is_empty() { serde_json::Value::Null } else { json!(by) };
    event::emit("session.moved", &s.id, json!({ "group": group, "from": s.group, "by": by }));
    // Its tab goes along where the backend holds groups' tabs (Rex: to the group's Rex session, still running)
    if s.group != group && backend::get().holds_groups() {
        held_for(store, group)
            .and_then(|to| backend::get().regroup(&s.id, to.as_deref()))
            .map_err(|e| tr!("已移到分组 {group},但标签页没有跟过去:{e}", "moved to group {group}, but its tab didn't follow: {e}"))?;
    }
    Ok(())
}

/// Moves several sessions to another group (`aca move a b c GROUP`), in the order given. `tree`: what each one sent out
/// goes along, however many levels down, parents first — the ones that share its group, that is: one already somewhere
/// else was put there on purpose. One already in the group stays where it is in it. A key that finds no session moves
/// nothing at all. `by`: the session the command was run in (empty = none). Returns each session looked at with the group
/// it is in now
pub fn move_all(store: &Store, keys: &[String], group: &str, tree: bool, by: &str) -> Res<Vec<(String, String)>> {
    let heads: Vec<Session> = keys.iter().map(|k| store.get(k)).collect::<Res<_>>()?;
    let all = if tree { store.sessions(true)? } else { vec![] };
    // Validate every planned move before creating any target group or mutating any session.
    let mut planned: Vec<(Session, Vec<Session>)> = Vec::with_capacity(heads.len());
    for head in heads {
        let preview = preview_group(store, &head, group)?;
        let mut batch = vec![head.clone()];
        let mut i = 0;
        while i < batch.len() {
            let up = batch[i].id.clone();
            let kids = all.iter().filter(|k| k.parent == up && k.group == head.group && !batch.iter().any(|b| b.id == k.id));
            batch.extend(kids.cloned().collect::<Vec<_>>());
            i += 1;
        }
        for s in &batch {
            if s.group != preview {
                store.can_move_session(&s.group, &preview)?;
            }
        }
        planned.push((head, batch));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = vec![];
    for (head, batch) in planned {
        let to = group_named(store, &head, group)?;
        for s in batch {
            if !seen.insert(s.id.clone()) {
                continue;
            }
            if s.group != to {
                place(store, &s, &to, by)?;
            }
            out.push((s.id, to.clone()));
        }
    }
    Ok(out)
}

fn kill_live(kind: backend::Kind, p: &Pane) {
    halt_on(kind, p);
    let _ = backend::of(kind).kill_session(&p.sid);
}

/// Archive: closes the tmux session, keeps the registration (`unarchive` + `start` brings it back, with the conversation
/// intact)
pub fn archive(store: &Store, key: &str, on: bool) -> Res<()> {
    let (_guard, s) = lock_registered(store, key)?;
    if on {
        if s.history != 0 {
            return Err(tr!("{} 已在历史中", "{} is already in history", s.id));
        }
        store.may_detach(&s.id)?;
        let live = match local_kind() {
            Some(kind) => match locate_local(&s.id, kind)? {
                LocalSlot::Live(loc) => Some((loc.kind, loc.pane)),
                LocalSlot::Stopped(Some(dead)) => Some((kind, dead)),
                LocalSlot::Stopped(None) => {
                    if out_of_sight_on(&s, backend::Kind::Tern) {
                        return Err(t!("会话仍在另一个 Tern 窗口运行", "session is still open in another Tern window").into());
                    }
                    None
                }
            },
            None => {
                if let Some(kind) = elsewhere(&s.id) {
                    return Err(tr!("{} 仍在 {kind} 运行，请先在那边停止", "{} still runs in {kind}, stop it there first", s.id));
                }
                backend::find(&s.id).map(|p| (backend::current_kind(), p))
            }
        };
        try_sync_conv(store, &s)?;
        if let Some((kind, p)) = live {
            kill_live(kind, &p);
        }
        revoke_mount(&s.id)?;
    }
    store.set_archived(&s.id, if on { paths::now() } else { 0 })?;
    if on {
        disconnect_legacy(&s.id);
        event::emit("session.archived", &s.id, json!({}));
    } else {
        runtime::update(&s.id, |r| r.restored = paths::now());
    }
    Ok(())
}

/// Remove a session, keeping its working directory even if it looks like an ACA worktree.
pub fn remove(store: &Store, key: &str) -> Res<(String, Option<String>)> {
    remove_all(store, &[key.to_owned()]).pop().expect("one result per key")
}

/// The caller holds the lifecycle lock and has already stopped the pane, or never started one.
fn remove_resolved(store: &Store, s: Session) -> Res<(String, Option<String>)> {
    let title = status::title(&s, &runtime::load(&s.id));
    revoke_mount(&s.id)?;
    disconnect_legacy(&s.id);
    crate::gateway::clear_off(&s.id)?;
    store.edit(|| {
        let current = store.get(&s.id)?;
        if current.id != s.id
            || current.created != s.created
            || current.history != s.history
            || current.archived != s.archived
            || !store.can_see_session_live(&s.id)?
        {
            return Err(location_conflict(&s.id));
        }
        store.may_detach(&s.id)?;
        store.remove(&s.id)
    })?;
    runtime::remove_mount_record(&s.id)?;
    runtime::remove(&s.id);
    crate::inbox::remove(&s.id);
    event::emit("session.removed", &s.id, json!({ "title": title }));
    let worktree = crate::worktree::note(Path::new(&s.dir)).map(|note| tr!("已保留 {note}", "kept {note}"));
    Ok((title, worktree))
}

/// Deletes several (`aca rm a b c`), each as [`remove`] does, in the order given. The running ones' agents are stopped side
/// by side first: each may take up to 6 seconds to go, so a batch takes about as long as its slowest one instead of the sum
/// (Rex ends a palette action after 30 seconds). One that can't be deleted (no such session) gets its error in its place;
/// the rest go on
pub fn remove_all(store: &Store, keys: &[String]) -> Vec<Res<(String, Option<String>)>> {
    // Resolve every key before the first side effect. A name may stop being ambiguous after a deletion,
    // and a repeated id could then resolve to another session whose title happens to be that id.
    let targets = match store.resolve_batch(keys) {
        Ok(targets) => targets,
        Err(e) => return vec![Err(e); keys.len()],
    };
    // Lock in canonical order even when two clients request overlapping batches in opposite orders.
    let ids: BTreeSet<_> = targets.iter().flatten().map(|s| s.id.clone()).collect();
    let mut locks: HashMap<_, _> = ids.into_iter().map(|id| (id.clone(), crate::router::lock_shift(&id))).collect();
    let found: Vec<Res<_>> = targets
        .into_iter()
        .map(|target| {
            let old = target?;
            let guard = locks.remove(&old.id).ok_or_else(|| tr!("重复的会话 {}", "duplicate session {}", old.id))??;
            let s = store.get(&old.id)?;
            if s.id != old.id || s.created != old.created {
                return Err(location_conflict(&old.id));
            }
            store.may_detach(&s.id)?;
            let pane = match local_kind() {
                Some(kind) => match locate_local(&s.id, kind)? {
                    LocalSlot::Live(loc) => Some((loc.kind, loc.pane)),
                    LocalSlot::Stopped(Some(dead)) => Some((kind, dead)),
                    LocalSlot::Stopped(None) => None,
                },
                None => backend::find(&s.id).map(|p| (backend::current_kind(), p)),
            };
            Ok((guard, s, pane))
        })
        .collect();
    std::thread::scope(|sc| {
        for (kind, p) in found.iter().flatten().filter_map(|(_, _, pane)| pane.as_ref()) {
            let kind = *kind;
            sc.spawn(move || {
                kill_live(kind, p);
            });
        }
    });
    found.into_iter().map(|target| target.and_then(|(_guard, s, _)| remove_resolved(store, s))).collect()
}

/// Lets go (the reverse of [`crate::adopt`]): the registration is deleted, the tmux session stays as is with its processes
/// running, and becomes an ordinary tmux session again. The session name isn't changed back. Returns (displayed title,
/// tmux session name; empty if not running)
pub fn release(store: &Store, key: &str) -> Res<(String, String)> {
    let (_guard, s) = lock_registered(store, key)?;
    store.may_detach(&s.id)?;
    store.forbid_v1(&s.id)?;
    revoke_mount(&s.id)?;
    disconnect_legacy(&s.id);
    let title = status::title(&s, &runtime::load(&s.id));
    let mut name = String::new();
    if let Ok(Some((kind, p))) = locate_live(&s.id) {
        backend::of(kind).unmark(&p.sid, &p.pane, backend::Unmark::Release)?;
        name = p.session;
    } else if let Some(p) = backend::find(&s.id) {
        backend::get().unmark(&p.sid, &p.pane, backend::Unmark::Release)?;
        name = p.session;
    }
    crate::gateway::clear_off(&s.id)?;
    runtime::remove_mount_record(&s.id)?;
    runtime::remove(&s.id);
    store.remove(&s.id)?;
    event::emit("session.removed", &s.id, json!({ "title": title, "released": true }));
    Ok((title, name))
}

/// Sends text into the session's input box and presses Enter. `wait`: if it's still running / needs you, wait for it to
/// go idle first, up to this long. Without `wait`, if it's waiting for a confirmation: don't type (Enter might pick the
/// default option right away), return an error; to answer for it, use `aca answer`
pub fn send(store: &Store, cfg: &Config, key: &str, text: &str, wait: Option<Duration>) -> Res<()> {
    let s = store.get(key)?;
    let t = Instant::now();
    let Some(kind) = local_kind() else {
        let pane = loop {
            let row = status::one(cfg, &s, true);
            match (row.state, wait) {
                (State::Stopped | State::Exited, _) => return Err(t!("会话未运行", "the session isn't running").into()),
                (State::Running | State::Ask, Some(w)) if t.elapsed() < w => std::thread::sleep(Duration::from_millis(500)),
                (State::Running | State::Ask, Some(_)) => return Err(t!("会话一直未空闲,未发送", "it never went idle; not sent").into()),
                (State::Ask, None) => {
                    return Err(tr!(
                        "会话正在等待确认,未发送(输入后回车可能会直接选中默认选项);如需代为回答:aca answer {}",
                        "it's waiting for a confirmation; not sent (Enter might pick the default option); to answer for it: aca answer {}",
                        s.id
                    ));
                }
                _ => break row.pane,
            }
        };
        return backend::get().paste_and_enter(&pane, backend::Paste::Text(text));
    };
    let target = loop {
        let loc = match locate_local(&s.id, kind)? {
            LocalSlot::Live(loc) => loc,
            LocalSlot::Stopped(_) => return Err(t!("会话未运行", "the session isn't running").into()),
        };
        let row = status::one_in(cfg, &s, backend::of(loc.kind), Some(&loc.pane), true);
        match (row.state, wait) {
            (State::Stopped | State::Exited, _) => return Err(t!("会话未运行", "the session isn't running").into()),
            (State::Running | State::Ask, Some(w)) if t.elapsed() < w => std::thread::sleep(Duration::from_millis(500)),
            (State::Running | State::Ask, Some(_)) => return Err(t!("会话一直未空闲,未发送", "it never went idle; not sent").into()),
            (State::Ask, None) => {
                return Err(tr!(
                    "会话正在等待确认,未发送(输入后回车可能会直接选中默认选项);如需代为回答:aca answer {}",
                    "it's waiting for a confirmation; not sent (Enter might pick the default option); to answer for it: aca answer {}",
                    s.id
                ));
            }
            // A failed turn may be retried explicitly, still subject to the same composer check.
            (State::Idle | State::Unread | State::Error, _) => break loc,
            (State::Running, None) => return Err(t!("会话正在运行,未发送", "session busy, not sent").into()),
        }
    };
    let (agent, _) = agent::of(cfg, &s)?;
    if let Some(reason) = crate::inbox::input_blocked(&s, &*agent, backend::of(target.kind), &target.pane.pane) {
        return Err(reason.into());
    }
    type_verified(&s.id, kind, &target, backend::Paste::Text(text))
}

/// How long after typing the command it has to show it started compacting before [`compact`] says it didn't. Its PreCompact
/// hook comes as soon as the command runs
const COMPACT_START: Duration = Duration::from_secs(8);
/// A compaction left for after the turn: how long the detached `aca compact` waits for the agent to go idle once the turn
/// ended ([`compact_after_turn`])
const AFTER_TURN_WAIT: &str = "60";
/// `aca compact --done`: started per its hook, but the screen has shown it neither compacting nor running for this many
/// seconds with no finish reported. Claude reports nothing when a compaction fails
const COMPACT_STALLED: u32 = 15;

/// What [`compact`] did
#[derive(Debug, PartialEq)]
pub enum Compaction {
    /// Typed in, and it started compacting; [`compact_done`] waits for it to finish
    Started(Started),
    /// Busy, and it's the caller itself (a router compacting itself) or `after_turn` asked so: compacted once this turn ends
    AfterTurn,
    /// Running a turn or waiting for an answer, and not waited for: these words say what to do
    Busy(String),
}

/// A compaction [`compact`] started
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Started {
    /// Its last finish before the command was typed ([`Run::compacted`])
    before: u64,
    /// Its hook said it started; false = only the screen showed it (no hooks: adopted and not restarted yet, in a sandbox)
    hooked: bool,
}

/// `aca compact --start`: how long a stopped session it started has to come up with its input box empty
const START_READY: Duration = Duration::from_secs(60);
/// `aca compact --start`, once it's up: how long it has to go idle (resuming, it may run a moment)
const START_IDLE: Duration = Duration::from_secs(60);

/// `aca compact`: has the session compact its context, with `hint` for what the summary should keep (empty = none; runs of
/// whitespace, line breaks too, become one space). Typed into its input box only when you aren't typing in that pane and the
/// box has nothing unsent, then it has to show it started (its PreCompact hook, or the screen) within [`COMPACT_START`].
/// While it runs a turn or waits for an answer: with `wait`, waits that long for it to go idle; without, it's left for after
/// the turn when it's the caller itself or `after_turn` asks so (see [`compact_after_turn`]), and [`Compaction::Busy`] otherwise.
/// Stopped: refused, unless `start` says to start it first (resuming its conversation; see [`start_to_compact`]).
///
/// From the moment it's about to type (or to start it) until its PreCompact, the compaction is on its way
/// ([`Run::compact_pending`]) and messages for it wait; giving up anywhere after that lets them go ([`not_on_its_way`])
pub fn compact(
    store: &Store,
    cfg: &Config,
    key: &str,
    hint: &str,
    wait: Option<Duration>,
    after_turn: bool,
    start: bool,
) -> Res<Compaction> {
    let s = store.get(key)?;
    let got = compact_in(store, cfg, &s, hint, wait, after_turn, start);
    // Started on the screen alone (no hooks): no PreCompact will clear it, the screen tells delivery from here on
    if !matches!(got, Ok(Compaction::Started(Started { hooked: true, .. }))) {
        not_on_its_way(&s.id);
    }
    got
}

fn compact_in(
    store: &Store,
    cfg: &Config,
    s: &Session,
    hint: &str,
    mut wait: Option<Duration>,
    after_turn: bool,
    start: bool,
) -> Res<Compaction> {
    let (agent, _) = agent::of(cfg, s)?;
    let Some(how) = agent.compact() else {
        return Err(match agent.delivery() {
            agent::Delivery::Keep => tr!("{} 是 shell 会话,没有上下文可压缩", "{} is a shell session: there's no context to compact", s.id),
            _ => tr!("{} 不支持从外面压缩上下文", "{} can't have its context compacted from outside", agent.name()),
        });
    };
    let hint = hint.split_whitespace().collect::<Vec<_>>().join(" ");
    if !hint.is_empty() && !how.hint {
        return Err(tr!("{} 的 {} 不接受提示:去掉提示再试", "{}'s {} takes no hint: try again without one", agent.name(), how.command));
    }
    if s.history != 0 {
        return Err(tr!("{} 在历史中,请先恢复", "{} is in history, restore it first", s.id));
    }
    if s.archived != 0 {
        return Err(tr!("{} 已归档,未在运行:没有可压缩的上下文", "{} is archived and not running: there's nothing to compact", s.id));
    }
    if start && matches!(status::one(cfg, s, false).state, State::Stopped | State::Exited) {
        start_to_compact(store, cfg, s, &*agent)?;
        wait = Some(wait.unwrap_or(START_IDLE));
    }
    let me = store.caller_id() == Some(s.id.as_str()) || (store.is_owner() && std::env::var("ACA_SESSION_ID").is_ok_and(|id| id == s.id));
    let t = Instant::now();
    // Waited for: idle twice in a row, half a second apart (right after a turn ends the agent may still be finishing it)
    let mut idle_once = false;
    let pane = loop {
        let row = status::one(cfg, s, true);
        let busy = matches!(row.state, State::Running | State::Ask);
        match wait {
            _ if matches!(row.state, State::Stopped | State::Exited) => {
                return Err(tr!(
                    "{} 未在运行:先 aca start {} 再压缩(或加 --start,先启动再压缩)",
                    "{} isn't running: aca start {} first, then compact it (or add --start to have it started first)",
                    s.id,
                    s.id
                ));
            }
            Some(w) if busy && t.elapsed() < w => idle_once = false,
            Some(_) if busy => return Err(t!("会话一直未空闲,未压缩", "it never went idle; not compacted").into()),
            Some(_) if !idle_once => idle_once = true,
            None if busy && (me || after_turn) => {
                runtime::update(&s.id, |r| r.compact_after = Some(hint.clone()));
                return Ok(Compaction::AfterTurn);
            }
            None if row.state == State::Ask => {
                return Ok(Compaction::Busy(tr!(
                    "{} 正在等待回应:回答后(aca answer {})、这一轮结束后再压缩",
                    "{} is waiting for an answer: compact it once that's answered (aca answer {}) and the turn ends",
                    s.id,
                    s.id
                )));
            }
            None if busy => {
                return Ok(Compaction::Busy(tr!(
                    "{} 正在运行:这一轮结束后再压缩(或加 --wait <秒> 等它空闲)",
                    "{} is running a turn: compact it once the turn ends (or add --wait <secs> to wait for that)",
                    s.id
                )));
            }
            _ => break row.pane,
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let r = runtime::load(&s.id);
    if compacting(&r, paths::now()) || agent.compacting(&backend::capture(&pane)) {
        return Err(tr!("{} 正在压缩上下文", "{} is compacting its context already", s.id));
    }
    if backend::typing(&pane, crate::inbox::TYPING_SECS) {
        return Err(t!("你正在该窗格中输入,未压缩", "you're typing in that pane; not compacted").into());
    }
    check_compact_composer(&*agent, &backend::capture_ansi(&pane))?;
    let text = if hint.is_empty() { how.command.to_string() } else { format!("{} {hint}", how.command) };
    let (before, since) = (r.compacted, paths::now());
    // From here until its PreCompact, nothing else is typed in ahead of it
    runtime::update(&s.id, |r| r.compact_pending = since);
    type_in(&s.id, &pane, backend::Paste::Text(&text))?;
    let t = Instant::now();
    loop {
        let r = runtime::load(&s.id);
        // Its PreCompact came, or it's over already
        let hooked = r.compacting >= since || r.compacted > before;
        let Some(p) = backend::find(&s.id).filter(|p| !p.dead) else {
            return Err(tr!("已输入 {text},但 {} 随后退出了", "typed {text}, but {} exited", s.id));
        };
        if hooked || agent.compacting(&backend::capture(&p.pane)) {
            return Ok(Compaction::Started(Started { before, hooked }));
        }
        if t.elapsed() > COMPACT_START {
            return Err(tr!(
                "已输入 {text},但 {} 秒内没有开始压缩(看看屏幕:aca screen {})",
                "typed {text}, but it didn't start compacting within {} seconds (look at its screen: aca screen {})",
                COMPACT_START.as_secs(),
                s.id
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `aca compact --start` on one that isn't running: starts it resuming its conversation (as `aca start` does), and waits
/// for it to come up idle with its input box empty, [`START_READY`] at most. The compaction is on its way from before the
/// start, so what's sent to it meanwhile waits for it (its startup's own delivery included). Refused for a router (it starts a
/// new conversation each shift) and for one that has never said anything: there's nothing to compact
fn start_to_compact(store: &Store, cfg: &Config, s: &Session, agent: &dyn agent::Agent) -> Res<()> {
    if crate::router::shift_lock(store, cfg, s)?.is_some() {
        return Err(tr!(
            "{} 是 router,每次启动都是新对话:没有可压缩的上下文",
            "{} is a router, which starts a new conversation each time: there's nothing to compact",
            s.id
        ));
    }
    if how_to_resume(cfg, s, &runtime::load(&s.id)).0 == How::Fresh {
        return Err(tr!("{} 还没有对话:没有可压缩的上下文", "{} has no conversation yet: there's nothing to compact", s.id));
    }
    runtime::update(&s.id, |r| r.compact_pending = paths::now());
    start(store, cfg, &s.id)?;
    let t = Instant::now();
    let mut last: Vec<String> = vec![];
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let p = backend::find(&s.id).filter(|p| !p.dead).ok_or_else(|| tr!("{} 启动后退出了", "{} exited after starting", s.id))?;
        let now = backend::capture(&p.pane);
        let settled = now.iter().any(|l| !l.trim().is_empty()) && now == last;
        let idle = !matches!(status::one(cfg, s, true).state, State::Running | State::Ask);
        let empty = composer_is_empty(agent, &backend::capture_ansi(&p.pane));
        if settled && idle && empty {
            return Ok(());
        }
        if t.elapsed() > START_READY {
            return Err(tr!(
                "已启动 {},但 {} 秒内没有空闲下来、出现空的输入框,未压缩(看看屏幕:aca screen {})",
                "started {}, but it didn't come up idle with an empty input box within {} seconds; not compacted (look at its screen: aca screen {})",
                s.id,
                START_READY.as_secs(),
                s.id
            ));
        }
        last = now;
    }
}

/// `aca compact --done`: waits for the compaction [`compact`] started to finish. Done once PostCompact comes; when only the
/// screen showed it start (no hooks), once the screen no longer shows it. Started per its hook, but neither compacting nor
/// running on screen for [`COMPACT_STALLED`] seconds with no finish reported: it stopped without finishing
pub fn compact_done(store: &Store, cfg: &Config, key: &str, started: Started) -> Res<()> {
    let s = store.get(key)?;
    let (agent, _) = agent::of(cfg, &s)?;
    let t = Instant::now();
    let mut still = 0;
    loop {
        if runtime::load(&s.id).compacted > started.before {
            return Ok(());
        }
        let Some(p) = backend::find(&s.id).filter(|p| !p.dead) else {
            return Err(tr!("{} 在压缩时退出了", "{} exited while compacting", s.id));
        };
        let busy = agent.compacting(&backend::capture(&p.pane)) || status::one(cfg, &s, true).state == State::Running;
        still = if busy { 0 } else { still + 1 };
        if !started.hooked && still >= 2 {
            return Ok(());
        }
        if still >= COMPACT_STALLED {
            return Err(tr!(
                "{} 已停下,但没有报告压缩完成:可能失败了(看看屏幕:aca screen {})",
                "{} stopped without reporting the compaction finished: it may have failed (look at its screen: aca screen {})",
                s.id,
                s.id
            ));
        }
        if t.elapsed().as_secs() > COMPACT_LONGEST {
            return Err(tr!("等了 {} 分钟,{} 仍未压缩完", "waited {} minutes and {} still hasn't finished compacting", COMPACT_LONGEST / 60, s.id));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Its turn ended (Stop, StopFailure, Interrupt): a compaction asked for while it ran ([`Run::compact_after`]) is typed in now,
/// by a detached `aca compact … --wait` (a hook doesn't wait, and the agent is still finishing its turn). Run as the session
/// itself, so one that has started another turn by then is left for after that one
pub(crate) fn compact_after_turn(id: &str) {
    let mut hint = None;
    // Taken off the turn and put on its way in one go: a delivery looking in between sees one or the other, never neither
    runtime::update(id, |r| {
        hint = r.compact_after.take();
        if hint.is_some() {
            r.compact_pending = paths::now();
        }
    });
    let Some(hint) = hint else { return };
    let mut c = std::process::Command::new(agent::self_exe());
    c.args(["compact", id]);
    if !hint.is_empty() {
        c.arg(&hint);
    }
    c.args(["--wait", AFTER_TURN_WAIT]);
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    // In unit tests this program is the test binary
    if !cfg!(test) {
        let _ = proc::detach(&mut c);
    }
}

/// Why [`say`] didn't type it in: the interface words it, with the key to press next
#[derive(Debug, PartialEq)]
pub enum Unsent {
    /// It's waiting for a confirmation: Enter might pick the default option
    Asking,
    /// Its agent isn't running
    Stopped,
    Failed(String),
}

/// What a person wrote in the interface. Connected Claude sessions use inbox delivery so a busy pane or a draft gets
/// the doorbell. For direct typing, check again in case a confirmation appeared while the user wrote the reply.
pub fn say(store: &Store, cfg: &Config, key: &str, text: &str) -> Result<(), Unsent> {
    let s = store.get(key).map_err(Unsent::Failed)?;
    let shift = crate::router::shift_lock(store, cfg, &s).map_err(Unsent::Failed)?;
    let Some(kind) = local_kind() else {
        let row = status::one(cfg, &s, true);
        let stopped = matches!(row.state, State::Stopped | State::Exited);
        let bell = !stopped && crate::inbox::connected_bell(cfg, &s);
        return match row.state {
            State::Ask if !bell => Err(Unsent::Asking),
            _ if bell
                || (shift.is_some() && (stopped || expired_shift(cfg, &s).is_some() || runtime::load(&s.id).opening_mail.is_some())) =>
            {
                drop(shift);
                crate::inbox::send_as(store, cfg, None, &s.id, text, 0, "").map(drop).map_err(Unsent::Failed)
            }
            State::Stopped | State::Exited => Err(Unsent::Stopped),
            _ => backend::get().paste_and_enter(&row.pane, backend::Paste::Text(text)).map_err(Unsent::Failed),
        };
    };
    let live = match locate_local(&s.id, kind).map_err(Unsent::Failed)? {
        LocalSlot::Live(loc) => Some(loc),
        LocalSlot::Stopped(_) => None,
    };
    let row = match &live {
        Some(loc) => status::one_in(cfg, &s, backend::of(loc.kind), Some(&loc.pane), true),
        None => status::one_in(cfg, &s, backend::of(kind), None, false),
    };
    let stopped = live.is_none() || matches!(row.state, State::Stopped | State::Exited);
    let bell = !stopped && crate::inbox::connected_bell(cfg, &s);
    match row.state {
        State::Ask if !bell && !stopped => Err(Unsent::Asking),
        _ if bell || (shift.is_some() && (stopped || expired_shift(cfg, &s).is_some() || runtime::load(&s.id).opening_mail.is_some())) => {
            drop(shift);
            crate::inbox::send_as(store, cfg, None, &s.id, text, 0, "").map(drop).map_err(Unsent::Failed)
        }
        _ if stopped => Err(Unsent::Stopped),
        _ => {
            let loc = live.ok_or(Unsent::Stopped)?;
            type_verified(&s.id, kind, &loc, backend::Paste::Text(text)).map_err(Unsent::Failed)
        }
    }
}

fn paste_err(e: backend::PasteError) -> String {
    match e {
        backend::PasteError::InMode => t!("窗格处于 tmux 模式", "the pane is in a tmux mode").into(),
        backend::PasteError::Failed(e) => e,
    }
}

enum VerifiedPaste {
    Local { id: String, kind: backend::Kind, loc: Box<LiveLoc> },
    Fallback(String),
}

fn verify_paste_target(store: &Store, cfg: &Config, key: &str) -> Result<VerifiedPaste, Unsent> {
    let s = store.get(key).map_err(Unsent::Failed)?;
    if let Some((name, _)) = crate::sandbox::cage_of_session(cfg, &s) {
        return Err(Unsent::Failed(tr!(
            "目标会话 {} 在封闭沙箱 {name} 中,禁止本机上下文交接",
            "target session {} is inside closed sandbox {name}; local context handoff is refused",
            s.id
        )));
    }
    let (ag, _) = agent::of(cfg, &s).map_err(Unsent::Failed)?;
    if ag.name() == "shell" {
        return Err(Unsent::Failed(tr!(
            "{} 是 shell 会话,不能直接粘贴交接材料",
            "{} is a shell session; cannot paste handoff context",
            s.id
        )));
    }
    let Some(kind) = local_kind() else {
        let row = status::one(cfg, &s, true);
        return match row.state {
            State::Ask => Err(Unsent::Asking),
            State::Stopped | State::Exited => Err(Unsent::Stopped),
            _ => Ok(VerifiedPaste::Fallback(row.pane)),
        };
    };
    let loc = match locate_local(&s.id, kind).map_err(Unsent::Failed)? {
        LocalSlot::Live(loc) => loc,
        LocalSlot::Stopped(_) => return Err(Unsent::Stopped),
    };
    let row = status::one_in(cfg, &s, backend::of(loc.kind), Some(&loc.pane), true);
    match row.state {
        State::Ask => Err(Unsent::Asking),
        State::Stopped | State::Exited => Err(Unsent::Stopped),
        _ => Ok(VerifiedPaste::Local { id: s.id, kind: loc.kind, loc: Box::new(loc) }),
    }
}

/// Checks live ACL, sandbox, agent type, and running/idle state before writing a handoff file to paste.
pub fn can_paste_verified(store: &Store, cfg: &Config, key: &str) -> Result<(), Unsent> {
    verify_paste_target(store, cfg, key).map(drop)
}

/// Pastes `text` into a verified registered session's input box without sending Enter.
pub fn paste_verified(store: &Store, cfg: &Config, key: &str, text: &str) -> Result<(), Unsent> {
    let (id, kind, expected) = match verify_paste_target(store, cfg, key)? {
        VerifiedPaste::Fallback(pane) => return backend::paste(&pane, backend::Paste::Text(text)).map_err(Unsent::Failed),
        VerifiedPaste::Local { id, kind, loc } => (id, kind, loc),
    };
    let now = match locate_local(&id, kind).map_err(Unsent::Failed)? {
        LocalSlot::Live(loc) => loc,
        LocalSlot::Stopped(_) => return Err(Unsent::Stopped),
    };
    let same = now.kind == expected.kind
        && now.server == expected.server
        && now.pane.pane == expected.pane.pane
        && now.pane.id == id
        && now.pane.agent
        && !now.pane.dead
        && now.pane.pid == expected.pane.pid
        && (now.kind != backend::Kind::Tern || now.pane.pid != 0);
    if !same {
        return Err(Unsent::Failed(location_conflict(&id)));
    }
    backend::of(now.kind).paste(&now.pane.pane, backend::Paste::Text(text)).map_err(|e| Unsent::Failed(paste_err(e)))
}

/// Pastes into the input box on `target`, then presses Enter ([`backend::Backend::paste_and_enter`])
fn type_in_on(id: &str, pane: &str, source: backend::Paste<'_>, target: backend::Kind) -> Res<()> {
    if matches!(target, backend::Kind::Tmux | backend::Kind::Tern) {
        let now = match locate_local(id, target)? {
            LocalSlot::Live(loc) => loc,
            LocalSlot::Stopped(_) => return Err(t!("会话未运行", "the session isn't running").into()),
        };
        if now.kind != target
            || now.pane.pane != pane
            || now.pane.id != id
            || !now.pane.agent
            || now.pane.dead
            || (now.kind == backend::Kind::Tern && now.pane.pid == 0)
        {
            return Err(location_conflict(id));
        }
        return backend::of(now.kind).paste_and_enter(&now.pane.pane, source);
    }
    backend::of(target).paste_and_enter(pane, source)
}

/// Pastes into the input box, then presses Enter ([`backend::Backend::paste_and_enter`])
fn type_in(id: &str, pane: &str, source: backend::Paste<'_>) -> Res<()> {
    type_in_on(id, pane, source, backend::current_kind())
}

/// Types into a freshly started session (handoffs, remote jobs; `aca new --say` only comes here when the tool can't take
/// the prompt as a launch argument): waits until it has drawn a stable interface (text on the screen, unchanged half a
/// second later) **and** is idle, then pastes and presses Enter. Waits at most `wait` in all. Both must hold together: the
/// startup gates (trust the folder, review hooks) count as "needs you", and right after someone answers one it's no
/// longer asking but the interface isn't up yet, so anything typed then reaches no one
pub fn send_fresh(store: &Store, cfg: &Config, key: &str, text: &str, wait: Duration) -> Res<()> {
    send_fresh_on(store, cfg, key, text, wait, backend::current_kind())
}

/// Like [`send_fresh`], explicitly targeting `target` instead of [`backend::current_kind`].
pub fn send_fresh_on(store: &Store, cfg: &Config, key: &str, text: &str, wait: Duration, target: backend::Kind) -> Res<()> {
    let s = store.get(key)?;
    send_when_ready_on(cfg, &s, backend::Paste::Text(text), wait, target)
}

fn send_when_ready_on(cfg: &Config, s: &Session, source: backend::Paste<'_>, wait: Duration, target: backend::Kind) -> Res<()> {
    let t = Instant::now();
    let mut last: Vec<String> = vec![];
    // A pane that shows something before the agent does (Rex: the tab's shell and the runner's command line): a screen that
    // stopped changing isn't the agent's yet. There it's up once its own empty input box is drawn, or, for an agent without
    // one, once the screen has changed since the first look
    let b = backend::of(target);
    let before = b.screen_before_agent();
    let agent = agent::of(cfg, s).ok().map(|(a, _)| a);
    let mut first: Option<Vec<String>> = None;
    let pane = loop {
        let p = match target {
            backend::Kind::Tmux | backend::Kind::Tern => match locate_local(&s.id, target)? {
                LocalSlot::Live(loc) if loc.kind == target => loc.pane,
                LocalSlot::Live(loc) => return Err(already_elsewhere(&s.id, loc.kind.as_str())),
                LocalSlot::Stopped(_) => return Err(t!("会话未运行", "the session isn't running").into()),
            },
            backend::Kind::Rex => {
                backend::find_in(target, &s.id).filter(|p| !p.dead).ok_or(t!("会话未运行", "the session isn't running"))?
            }
        };
        let now = backend::capture_in(target, &p.pane);
        let drawn = !before
            || match &agent {
                Some(a) if a.prompt_mark().is_some() => a.composer_draft(&backend::capture_ansi_in(target, &p.pane)) == Some(false),
                _ => *first.get_or_insert_with(|| now.clone()) != now,
            };
        let settled = now.iter().any(|l| !l.trim().is_empty()) && now == last && drawn;
        let busy = matches!(status::state_on_screen(cfg, s, &p, &now), State::Running | State::Ask);
        if settled
            && !busy
            && (!matches!(source, backend::Paste::File(_)) || crate::inbox::draft('❯', &backend::capture_ansi_in(target, &p.pane)) == Some(false))
        {
            break p.pane;
        }
        if t.elapsed() > wait {
            return Err(if settled {
                t!("会话一直未空闲,未发送", "it never went idle; not sent").into()
            } else {
                t!("会话一直未启动完成,未发送", "it never came up; not sent").into()
            });
        }
        last = now;
        std::thread::sleep(Duration::from_millis(500));
    };
    type_in_on(&s.id, &pane, source, target)
}

// Groups the backend holds in sessions of its own (Rex: a Rex session per group, see `backend::rex::group`): which one
// holds which group is recorded in the registry (`groups.rex_session`), read and written only here

/// The backend's session holding group `group` (empty: none, None): the recorded one while the backend has it, else a new one,
/// recorded. None too where the backend doesn't hold groups
fn held_for(store: &Store, group: &str) -> Res<Option<String>> {
    held_for_on(store, backend::current_kind(), group)
}

fn held_for_on(store: &Store, target: backend::Kind, group: &str) -> Res<Option<String>> {
    if group.is_empty() || !backend::of(target).holds_groups() {
        return Ok(None);
    }
    hold_group_on(store, target, group, "").map(Some)
}

/// The group of where this command is run from: the one the backend's session of this terminal holds (Rex: the Rex session
/// of `$REX_BLOCK`). Empty: none, and none is made
fn group_here(store: &Store) -> String {
    let Some(held) = backend::get().held_here() else { return String::new() };
    store.group_of_rex(&held).ok().flatten().unwrap_or_default()
}

/// Makes sure the backend holds group `group` and records which of its sessions does (`aca group rex`); a new one gets a
/// shell in `dir` (empty: none). Its handle
pub fn hold_group(store: &Store, group: &str, dir: &str) -> Res<String> {
    hold_group_on(store, backend::current_kind(), group, dir)
}

fn hold_group_on(store: &Store, target: backend::Kind, group: &str, dir: &str) -> Res<String> {
    let b = backend::of(target);
    if !b.holds_groups() {
        return Err(backend::unsupported(b.kind()));
    }
    let group = group.trim_matches('/');
    if group.is_empty() {
        return Err(t!("需要一个分组", "needs a group").into());
    }
    let recorded = store.group_rex(group)?;
    let held = b.hold_group(group, &recorded, dir)?;
    if held != recorded {
        store.group_set_rex(group, &held)?;
        // Its letter for jumping on its name (Rex), once it's recorded as the group's. Not having it is no reason to fail
        let _ = b.show_letters();
    }
    Ok(held)
}

fn has_tern_sessions_under(store: &Store, top: &str) -> bool {
    let marks = backend::tern::marks();
    if marks.is_empty() {
        return false;
    }
    let ids: std::collections::HashSet<&str> = marks.iter().map(|(id, _)| id.as_str()).collect();
    store
        .sessions(true)
        .unwrap_or_default()
        .into_iter()
        .any(|s| ids.contains(s.id.as_str()) && (s.group == top || s.group.strip_prefix(top).is_some_and(|r| r.starts_with('/'))))
}

/// Group `from` was just renamed to `to`, its subgroups with it: the backend's sessions holding them take the new names
pub fn groups_renamed(store: &Store, from: &str, to: &str) -> Res<()> {
    let (from, to) = (from.trim_matches('/'), to.trim_matches('/'));
    notify_mount_change(MountChange::GroupChanged { group: to.into() });
    if backend::get().holds_groups() {
        let under = |p: &str| p == to || p.strip_prefix(to).is_some_and(|rest| rest.starts_with('/'));
        for (path, held) in store.groups_rex()?.into_iter().filter(|(p, _)| under(p)) {
            backend::get().rename_held(&held, &path)?;
        }
        // The letters again: the new names may give the groups other ones
        let _ = backend::get().show_letters();
    }
    let cur = backend::current_kind();
    if store.is_disk()
        && !from.is_empty()
        && !to.is_empty()
        && from != to
        && (cur == backend::Kind::Tern || (cur == backend::Kind::Tmux && has_tern_sessions_under(store, to)))
    {
        backend::tern::rename_groups(from, to)?;
    }
    Ok(())
}

/// Marks it as read
pub fn seen(store: &Store, key: &str) -> Res<()> {
    let s = store.get(key)?;
    crate::marks::manual(&s.id, Some(crate::marks::Mark::Read(paths::now())))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tern_focus_verification_checks_front_instance_block_and_ownership() {
        use crate::backend::tern;
        let state = runtime::BackendState {
            kind: tern::KIND.into(),
            pane: "20".into(),
            runner_pid: Some(4242),
            agent_pid: None,
            server: Some("/tmp/lab.sock".into()),
        };
        let run = runtime::Run { backend: Some(state.clone()), ..Default::default() };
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
        let ok_proc = |_: &tern::TernBlock, _: &runtime::BackendState| Ok(Some(4242));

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
    fn tern_tmux_verification_requires_front_block_live_client_and_exact_agent_pane() {
        use crate::backend::{tern, tmux::LiveClient};
        let mut world = tern::World {
            sessions: vec![tern::TernSession {
                id: 1,
                name: Some("mix".into()),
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
        let panes = vec![
            Pane { id: "tmux0001".into(), agent: true, sid: "$1".into(), pane: "%1".into(), pid: 500, ..Default::default() },
            Pane { id: "tmux0001".into(), agent: false, sid: "$1".into(), pane: "%2".into(), pid: 501, ..Default::default() },
            Pane { id: "tmux0002".into(), agent: true, sid: "$2".into(), pane: "%3".into(), pid: 502, ..Default::default() },
        ];
        let run = runtime::Run::default();
        let expected = verify_tmux_in("tmux0001", "99:1700", &panes, &run).unwrap();
        assert_eq!((expected.sid.as_str(), expected.pane.as_str()), ("$1", "%1"));

        // Conflicting Tern backend record rejects tmux ownership.
        let conflict = runtime::Run {
            backend: Some(runtime::BackendState { kind: tern::KIND.into(), pane: "10".into(), ..Default::default() }),
            ..Default::default()
        };
        assert!(verify_tmux_in("tmux0001", "99:1700", &panes, &conflict).is_err());

        let on_agent = [LiveClient { pid: 700, name: "/dev/ttys001".into(), session: "$1".into(), pane: "%1".into() }];
        let on_other_pane = [LiveClient { pid: 700, name: "/dev/ttys001".into(), session: "$1".into(), pane: "%2".into() }];
        let on_other_sess = [LiveClient { pid: 700, name: "/dev/ttys001".into(), session: "$2".into(), pane: "%3".into() }];

        // Viewer block not in front fails immediately.
        assert!(
            verify_tern_tmux_arrival_in("tmux0001", "20", None, &expected, &world, "99:1700", &panes, &run, &on_agent, |p| p == 700)
                .is_err()
        );
        assert!(verify_tern_tmux_block_in("20", &world, "99:1700", &panes, &on_agent, |p| p == 700, |_| Ok(run.clone())).is_err());

        // Bring viewer block to front: missing client waits (`Ok(None)`), wrong pane/session fails, exact target arrives.
        world.sessions[0].tabs[0].shown = false;
        world.sessions[0].tabs[1].shown = true;
        assert_eq!(
            verify_tern_tmux_arrival_in("tmux0001", "20", None, &expected, &world, "99:1700", &panes, &run, &[], |p| p == 700),
            Ok(None)
        );
        assert!(
            verify_tern_tmux_arrival_in("tmux0001", "20", None, &expected, &world, "99:1700", &panes, &run, &on_other_pane, |p| p == 700)
                .is_err()
        );
        assert!(
            verify_tern_tmux_arrival_in("tmux0001", "20", None, &expected, &world, "99:1700", &panes, &run, &on_other_sess, |p| p == 700)
                .is_err()
        );
        assert!(
            verify_tern_tmux_arrival_in(
                "tmux0001",
                "20",
                Some("/dev/ttys001"),
                &expected,
                &world,
                "99:1700",
                &panes,
                &run,
                &on_agent,
                |p| p == 700
            )
            .unwrap()
            .is_some()
        );

        // Passive `--visit` block verification accepts only the live agent pane, rejecting non-agent windows of the same session.
        assert!(verify_tern_tmux_block_in("20", &world, "99:1700", &panes, &on_other_pane, |p| p == 700, |_| Ok(run.clone())).is_err());
        let (found_id, found_target, _) =
            verify_tern_tmux_block_in("20", &world, "99:1700", &panes, &on_agent, |p| p == 700, |_| Ok(run.clone())).unwrap();
        assert_eq!((found_id.as_str(), found_target), ("tmux0001", expected));
    }

    /// Messages wait while it compacts and while a compaction is on its way, each with the moment the hold runs out even if no
    /// hook ever says it's over; past that, or with neither, they don't
    #[test]
    fn a_compaction_holds_messages_until_its_hooks_say_so_or_its_limit() {
        let now = 1_000_000;
        assert_eq!(compaction_hold(&Run::default(), now), None);
        let compacting = Run { compacting: now - 60, ..Default::default() };
        assert_eq!(compaction_hold(&compacting, now).map(|h| h.1), Some(now - 60 + COMPACT_LONGEST));
        assert_eq!(compaction_hold(&Run { compacting: now - COMPACT_LONGEST, ..Default::default() }, now), None);
        let pending = Run { compact_pending: now - 10, ..Default::default() };
        assert_eq!(compaction_hold(&pending, now).map(|h| h.1), Some(now - 10 + COMPACT_PENDING));
        assert_eq!(compaction_hold(&Run { compact_pending: now - COMPACT_PENDING, ..Default::default() }, now), None);
        crate::i18n::with(crate::i18n::Lang::Zh, || {
            assert_eq!(compaction_hold(&pending, now).map(|h| h.0), Some("它正在压缩上下文:压完再送达"));
        });
    }
    use crate::backend::Attention;

    #[test]
    fn the_conversation_to_resume_is_the_one_the_hook_last_reported() {
        let cfg = Config::default();
        let cx = Session { tool: "codex".into(), conv: String::new(), ..Default::default() };
        assert_eq!(how_to_resume(&cfg, &cx, &Run { conv: "th".into(), ..Default::default() }), (How::Resume("th".into()), "th".into()));
        assert_eq!(how_to_resume(&cfg, &cx, &Run::default()), (How::Fresh, String::new()));
        // The tool was deleted from the config: can only start fresh
        let gone = Session { tool: "ccx".into(), conv: "c1".into(), ..Default::default() };
        assert_eq!(how_to_resume(&cfg, &gone, &Run::default()), (How::Fresh, "c1".into()));
    }

    #[test]
    fn only_quiet_sessions_nobody_watches_and_nothing_waits_on_are_candidates() {
        let row = |id: &str, state: State, active: u64| status::Row {
            id: id.into(),
            title: id.into(),
            state,
            tool: "claude".into(),
            account: String::new(),
            group: String::new(),
            dir: String::new(),
            parent: String::new(),
            fork_of: String::new(),
            tmux: id.into(),
            pane: String::new(),
            attached: 0,
            conv: String::new(),
            ask: String::new(),
            ran: 0,
            active,
            bg: 0,
            locked: false,
            created: 0,
            order: 0,
            tokens: Default::default(),
            idle_stopped: 0,
            context: None,
        };
        let now = 100_000;
        let mut rows = vec![
            row("old", State::Idle, now - 4000),
            row("new", State::Idle, now - 100),
            row("unread", State::Unread, now - 9000),
            row("asks", State::Ask, now - 9000),
            row("runs", State::Running, now - 9000),
            row("err", State::Error, now - 9000),
            row("off", State::Exited, now - 9000),
            row("watched", State::Idle, now - 9000),
            row("bg", State::Idle, now - 9000),
            // Delegated one that's still running and one that's stopped
            row("boss", State::Idle, now - 9000),
            row("worker", State::Running, now),
            row("boss2", State::Idle, now - 9000),
            row("done", State::Exited, now - 9000),
        ];
        rows[7].attached = 1;
        rows[8].bg = 2;
        rows[10].parent = "boss".into();
        rows[12].parent = "boss2".into();
        let none = HashSet::new();
        let cfg = crate::config::parse("[router]\nidle='never'");
        let ids = |after, keep: &HashSet<String>| {
            candidates(&rows, now, Some(after), keep, &cfg).iter().map(|(r, _)| r.id.clone()).collect::<Vec<_>>()
        };
        assert_eq!(ids(3600, &none), ["old", "boss2"]);
        assert_eq!(ids(60, &none), ["old", "new", "boss2"]);
        // An explicit never keeps a router up regardless of the ordinary timeout.
        assert_eq!(ids(3600, &HashSet::from(["old".to_string()])), ["boss2"]);
        let routers = ["old", "new", "asks", "watched", "boss2"].map(String::from).into_iter().collect();
        rows[11].tool = "codex".into();
        let shifts = candidates(&rows, now, None, &routers, &Config::default());
        assert_eq!(shifts.iter().map(|(r, limit)| (r.id.as_str(), *limit)).collect::<Vec<_>>(), [("old", 3600)]);
        // The clock jumped 73 years ahead (2026-11-24): every session looks idle that long, so none is taken
        let ahead = now + 2_303_683_200;
        assert!(candidates(&rows, ahead, Some(60), &none, &cfg).is_empty());
        assert!(candidates(&rows, ahead, None, &routers, &Config::default()).is_empty());
    }

    #[test]
    fn an_agent_that_reported_counts_from_its_hooks_not_from_an_old_redraw() {
        // Started at 700, finished at 900, 960 is the reminder after idling a while; nobody touched it since (attached at 800,
        // key at 850), redrawn once at 15000
        let p = Pane { seen: Attention { touched: 850, last_attached: 800, output: 15_000, ..Default::default() }, ..Default::default() };
        let done = Run { status: "done".into(), ts: 960, turn: 700, done: 900, started: 100, ..Default::default() };
        assert_eq!(stirred(&p, &done, 500, 20_000), 900);
        // The screen was refreshing just now: it may be working (a turn the hook didn't report), so count it for now
        assert_eq!(stirred(&p, &done, 500, 15_030), 15_000);
        // Someone attached and pressed a key: counts
        assert_eq!(stirred(&Pane { seen: Attention { touched: 2000, ..p.seen }, ..p.clone() }, &done, 500, 20_000), 2000);
        // The hook never reported anything (shell, tools that don't report): only the screen to go by, however long ago
        assert_eq!(stirred(&p, &Run { started: 100, ..Default::default() }, 500, 20_000), 15_000);
    }

    #[test]
    fn a_compaction_counts_until_it_reports_done_or_half_an_hour_has_gone() {
        let at = |compacting| Run { compacting, ..Default::default() };
        assert!(!compacting(&at(0), 10_000));
        assert!(compacting(&at(10_000), 10_000));
        assert!(compacting(&at(10_000), 10_000 + 29 * 60));
        // Never saw compaction finish (failed, the process is gone): stops counting after half an hour
        assert!(!compacting(&at(10_000), 10_000 + 30 * 60));
    }

    #[test]
    fn a_transcript_counts_only_fresh_once_hooks_report_and_its_subagents_always() {
        let dir = std::env::temp_dir().join(format!("aca-written-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("c1/subagents")).unwrap();
        let t = dir.join("c1.jsonl");
        std::fs::write(&t, "{}\n").unwrap();
        let now = paths::now();
        let transcript = t.to_string_lossy().into_owned();
        let hooked = Run { status: "done".into(), ts: 1000, done: 1000, transcript: transcript.clone(), ..Default::default() };
        let unhooked = Run { transcript, ..Default::default() };
        let p = Pane::default();
        // An idle Claude appended a few lines to the record: for one that has reported events it stops counting after a while;
        // for one that never has, it always counts
        assert!((now..=now + 1).contains(&written(&hooked).0));
        assert!(stirred(&p, &hooked, 500, now) >= now);
        assert_eq!(stirred(&p, &hooked, 500, now + 120), 1000);
        assert!(stirred(&p, &unhooked, 500, now + 120) >= now);
        // Background subagents keep writing after the main thread finishes: always counts
        std::fs::write(dir.join("c1/subagents/agent-a1.jsonl"), "{}\n").unwrap();
        assert!(stirred(&p, &hooked, 500, now + 120) >= now);
        assert_eq!(written(&Run::default()), (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_start_keeps_typing_fields_a_hook_already_took_over() {
        let store = Store::memory();
        let id = format!("typing-takeover-{}", paths::short_id());
        let sess = Session {
            id: id.clone(),
            title: "typing".into(),
            tool: "agy".into(),
            conv: "conv-before".into(),
            ..Default::default()
        };
        store.insert(&sess).unwrap();

        let old_inflight = runtime::TypeInflight {
            pane: "%3".into(),
            pid: 310,
            ts_ms: 1_700_000_123,
            conv: "conv-before".into(),
        };
        let old_first = ("%3".to_string(), 310, "conv-first-old".to_string());
        let old_pane = ("%3".to_string(), 310);
        runtime::try_update(&id, |run| {
            run.run_gen = 1;
            run.status = "done".into();
            run.conv = "conv-before".into();
            run.type_inflight = Some(old_inflight.clone());
            run.type_first_conv = Some(old_first.clone());
            run.type_pane = Some(old_pane.clone());
        })
        .unwrap();

        let rendered = crate::launch::Rendered {
            launch: agent::Launch::default(),
            receipt: runtime::MountReceipt { version: 1, state: runtime::MountState::Committed, ..Default::default() },
            signature: "sig-next".into(),
            mail: vec![],
        };

        let first_try = Attempt::next(&id).unwrap();
        assert_eq!(first_try.run_gen, 2);
        let staged = prepare_start(&store, &sess, None, &first_try, &rendered, false, backend::Kind::Tmux).unwrap();
        assert_eq!(staged.run_gen, 2);
        assert_eq!((staged.type_inflight, staged.type_first_conv, staged.type_pane), (None, None, None));

        // A hook arriving mid-spawn takes over `type_first_conv`; the untouched typing fields must roll back.
        let hook_first = ("%4".to_string(), 420, "conv-from-hook".to_string());
        runtime::try_update(&id, |run| {
            run.type_first_conv = Some(hook_first.clone());
        })
        .unwrap();
        rollback_start(&first_try, &id, &store).unwrap();
        let after_first = runtime::try_load(&id).unwrap();
        assert_eq!(after_first.run_gen, 1);
        assert_eq!(after_first.type_inflight.as_ref(), Some(&old_inflight));
        assert_eq!(after_first.type_pane.as_ref(), Some(&old_pane));
        assert_eq!(after_first.type_first_conv.as_ref(), Some(&hook_first));

        // Second failed attempt: hook takes over `type_inflight` and `type_pane`, while `type_first_conv` rolls back.
        let second_try = Attempt::next(&id).unwrap();
        assert_eq!(second_try.run_gen, 2);
        prepare_start(&store, &sess, None, &second_try, &rendered, false, backend::Kind::Tmux).unwrap();
        let hook_inflight = runtime::TypeInflight {
            pane: "%5".into(),
            pid: 530,
            ts_ms: 1_700_000_999,
            conv: "conv-from-hook".into(),
        };
        let hook_pane = ("%5".to_string(), 530);
        runtime::try_update(&id, |run| {
            run.type_inflight = Some(hook_inflight.clone());
            run.type_pane = Some(hook_pane.clone());
        })
        .unwrap();
        rollback_start(&second_try, &id, &store).unwrap();
        let after_second = runtime::try_load(&id).unwrap();
        assert_eq!(after_second.type_inflight.as_ref(), Some(&hook_inflight));
        assert_eq!(after_second.type_pane.as_ref(), Some(&hook_pane));
        assert_eq!(after_second.type_first_conv.as_ref(), Some(&hook_first));

        // Once a newer generation commits, a late rollback from an older attempt must never overwrite the new generation.
        let third_try = Attempt::next(&id).unwrap();
        prepare_start(&store, &sess, None, &third_try, &rendered, false, backend::Kind::Tmux).unwrap();
        assert_eq!(commit_start(&third_try, &id, backend::Kind::Tmux).unwrap(), Confirmation::Committed);
        let live_pane = ("%8".to_string(), 880);
        runtime::try_update(&id, |run| {
            run.type_pane = Some(live_pane.clone());
        })
        .unwrap();
        assert_eq!(second_try.rollback_start(&id, &store).unwrap(), Confirmation::Ignored);
        let after_commit = runtime::try_load(&id).unwrap();
        assert_eq!(after_commit.run_gen, third_try.run_gen);
        assert_eq!(after_commit.type_inflight, None);
        assert_eq!(after_commit.type_first_conv, None);
        assert_eq!(after_commit.type_pane.as_ref(), Some(&live_pane));

        runtime::remove(&id);
        let _ = runtime::remove_mount_record(&id);
    }

    #[test]
    fn an_old_pending_record_without_typing_fields_still_loads_and_rolls_back() {
        let store = Store::memory();
        let id = format!("legacy-pending-{}", paths::short_id());
        let before_sess = Session {
            id: id.clone(),
            title: "legacy".into(),
            tool: "agy".into(),
            conv: "conv-before".into(),
            ..Default::default()
        };
        store.insert(&before_sess).unwrap();
        runtime::try_update(&id, |run| {
            run.run_gen = 4;
            run.status = "done".into();
            run.conv = "conv-before".into();
        })
        .unwrap();

        let next_sess = Session { conv: "conv-next".into(), ..before_sess.clone() };
        let rendered = crate::launch::Rendered {
            launch: agent::Launch::default(),
            receipt: runtime::MountReceipt { version: 1, state: runtime::MountState::Committed, ..Default::default() },
            signature: "sig-legacy".into(),
            mail: vec![],
        };
        let attempt = Attempt::next(&id).unwrap();
        assert_eq!(attempt.run_gen, 5);
        prepare_start(&store, &next_sess, None, &attempt, &rendered, true, backend::Kind::Tmux).unwrap();
        assert_eq!(store.get(&id).unwrap().conv, "conv-next");

        // Strip the three newer typing fields from the serialized sidecar to simulate an older pending record.
        let sidecar = paths::state_dir().join("mounts").join(format!("{id}.json"));
        let mut raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        let fields = raw["pending"]["pre_start_fields"].as_object_mut().unwrap();
        for key in ["type_inflight", "type_first_conv", "type_pane"] {
            assert!(fields.remove(key).is_some(), "missing {key} in PreStartSnapshot JSON");
        }
        let stripped = serde_json::to_vec(&raw).unwrap();
        let stripped_text = String::from_utf8_lossy(&stripped);
        assert!(
            !stripped_text.contains("type_inflight")
                && !stripped_text.contains("type_first_conv")
                && !stripped_text.contains("type_pane")
        );
        std::fs::write(&sidecar, stripped).unwrap();

        let loaded = runtime::load_mount_record(&id).unwrap().expect("older pending record should load");
        let pending = loaded.pending.expect("pending mount present");
        assert_eq!(
            (
                &pending.pre_start_fields.type_inflight,
                &pending.pre_start_fields.type_first_conv,
                &pending.pre_start_fields.type_pane,
            ),
            (&(None, None), &(None, None), &(None, None))
        );

        let hook_pane = ("%7".to_string(), 770);
        runtime::try_update(&id, |run| {
            run.type_pane = Some(hook_pane.clone());
        })
        .unwrap();
        assert_eq!(attempt.rollback_start(&id, &store).unwrap(), Confirmation::RolledBack);
        assert!(runtime::load_mount_record(&id).unwrap().unwrap().pending.is_none());
        assert_eq!(store.get(&id).unwrap().conv, "conv-before");
        let rolled_back = runtime::try_load(&id).unwrap();
        assert_eq!(rolled_back.run_gen, 4);
        assert_eq!(rolled_back.status, "done");
        assert_eq!(rolled_back.conv, "conv-before");
        assert_eq!(rolled_back.type_inflight, None);
        assert_eq!(rolled_back.type_first_conv, None);
        assert_eq!(rolled_back.type_pane.as_ref(), Some(&hook_pane));

        runtime::remove(&id);
        let _ = runtime::remove_mount_record(&id);
    }

    #[test]
    fn a_multiline_agy_draft_also_blocks_stopping_and_compacting() {
        let l = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let agy = agent::builtin("agy").expect("builtin agy");
        let claude = agent::builtin("claude").expect("builtin claude");
        let top = "\x1b[90m────────────────────────────────────────────────────────────────────────────────";
        let ctx0 = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──";
        let footer = "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)";

        // Multi-line agy drafts (with trailing `>`, indented second line, or unpainted hint text)
        // must block transfer/stop (`has_unsent_draft`), idle-stop (`composer_is_empty`), and compacting (`check_compact_composer`).
        for draft_screen in [
            l(&[top, "> first line", "second line", ">", footer]),
            l(&[top, "\x1b[94m>\x1b[39m", "  second line only", ctx0, footer]),
            l(&[top, "> line 1", "---", "line 3", ">", "? for shortcuts"]),
            l(&[top, "\x1b[94m>\x1b[39m Auto mode: edits & safe commands auto-approved (shift+tab to cycle)", ctx0, footer]),
            l(&[top, "\x1b[94m>\x1b[39m \x1b[90mcustom gray draft\x1b[39m", ctx0, footer]),
        ] {
            assert!(has_unsent_draft(agy, &draft_screen), "must block stop/transfer: {draft_screen:?}");
            assert!(!composer_is_empty(agy, &draft_screen), "must block idle-stop: {draft_screen:?}");
            assert!(check_compact_composer(agy, &draft_screen).is_err(), "must block compact: {draft_screen:?}");
        }

        // Unrecognized screen without composer blocks idle-stop and compacting cleanly.
        let loading = l(&["Loading…"]);
        assert!(!has_unsent_draft(agy, &loading));
        assert!(!composer_is_empty(agy, &loading));
        assert!(check_compact_composer(agy, &loading).is_err());

        // Empty prompt and styled (SGR 90, 24-bit, wrapped) mode hints allow stopping and compacting.
        for ready_screen in [
            l(&[top, "\x1b[94m>\x1b[39m", ctx0, footer]),
            l(&[
                top,
                "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m",
                ctx0,
                footer,
            ]),
            l(&[
                top,
                "\x1b[0;38;2;126;86;12m>\x1b[m \x1b[0;38;2;78;101;86mPlan mode: research & plan only (shift+tab to cycle)\x1b[m",
                ctx0,
                "? for shortcuts        plan · Gemini",
            ]),
            l(&[
                top,
                "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-",
                "approved (shift+tab to cycle)\x1b[39m",
                ctx0,
                footer,
            ]),
        ] {
            assert!(!has_unsent_draft(agy, &ready_screen), "must allow stop/transfer: {ready_screen:?}");
            assert!(composer_is_empty(agy, &ready_screen), "must allow idle-stop: {ready_screen:?}");
            assert!(check_compact_composer(agy, &ready_screen).is_ok(), "must allow compact: {ready_screen:?}");
        }

        // Other tools (e.g. Claude) retain the dim-only single-line draft rule through `agent.composer_draft`.
        assert!(composer_is_empty(claude, &l(&["❯ previous", "❯ \x1b[2mTry \"fix\"\x1b[0m"])));
        assert!(has_unsent_draft(claude, &l(&["❯ \x1b[90mgray text not dim\x1b[39m"])));
    }
}
