//! Actions on the selected session: `R` restart, `X` carry on under another account, `r` rename, `m` move to another group,
//! `⇧↑` `⇧↓` reorder, `f` / `F` fork, `H` hand off, `M` attach MCP, `d` move to History or remove a group,
//! `A` adopt, `s` send a reply, and `^Z` undo.
//! Stop and delete wait for the processes to exit cleanly (a few seconds at most), so the run loop runs them on a background
//! thread and the interface doesn't stall.

use aca_core::answer::Unanswered;
use aca_core::session::{self, HistoryMode, ToHistoryOutcome, Unsent};
use aca_core::store::{GroupMounts, Store};
use aca_core::{t, tr};

use crate::create::{NewReq, fzf_with};
use crate::handoff::Source;

/// The session to act on
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    /// The session's key (id for a registered one, session name for an ordinary tmux session)
    pub name: String,
    pub title: String,
    pub profile: String,
    /// Registered session id; empty = ordinary tmux session
    pub id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Job {
    /// force: unused for now (kept for the confirmation path)
    Restart { t: Target, force: bool },
    /// unlock: unlock the title afterwards (`^Z` back to a title that wasn't locked; renaming always locks)
    Rename { t: Target, to: String, unlock: bool },
    /// from: its current group (for `^Z` to move it back); groups: the existing groups (differing only in case counts as the
    /// same one); the target group is created if missing. home: the directory a group created here works in, made if missing
    /// (empty = none recorded; nothing to do with a group that's already there)
    Move { t: Target, from: String, to: String, groups: Vec<String>, home: String },
    /// U: reparent or detach a registered session, and/or change its notify rule without restarting.
    Parent { t: Target, to: String, notify: Option<String>, from_parent: String, from_notify: String },
    /// D: stop the agent (the pane stays with its last screen), the registration stays
    Stop { t: Target },
    /// D on a window / pane opened inside a session: stop only that pane (see park.rs)
    Park { t: Target, p: crate::park::Pane },
    /// ⏎ on such a stopped pane, ^Z undoing the above: start that pane again in place
    Respawn { t: Target, p: crate::park::Pane },
    /// s: send it a reply (pasted into the pane's input box, then Enter); key is its note's key, which holds the reply while it's
    /// written, deleted once sent. A registered one is looked at again right before (`session::say`); pane is for the others:
    /// unregistered sessions, and a window / split pane inside a session (its id is empty, so it never lands in the session's
    /// own pane)
    Send { t: Target, pane: String, text: String, key: String },
    /// s on a row waiting for you: answer it (an option's number, yes, no) — only while it still asks what the box showed
    /// (`answer::answer_for_you`)
    Answer { t: Target, reply: String, shown: aca_core::answer::Asking },
    /// f / F: fork a new session carrying the conversation. Empty title = the default "<title> (fork)", unlocked (Claude can
    /// still name it later); a given one is locked
    Fork { t: Target, title: Option<String>, backend: Option<aca_core::backend::Kind> },
    /// M: attach / detach project-level MCPs (writes .mcp.json under dir); dir is the registered directory, tidied up afterwards
    Mcp { t: Target, dir: String, on: Vec<String>, off: Vec<String> },
    GroupMounts { group: String, before: GroupMounts, after: GroupMounts },
    SessionMcpOff { session: String, server: String, off: bool },
    ToHistory { t: Target, mode: HistoryMode },
    AutoHistory { ts: Vec<Target>, after: u64 },
    FromHistory { entries: Vec<(Target, bool, String)> },
    GroupRestore(Box<crate::groups::Deleted>),
    /// d on a plain session or an extra window / split pane: close directly (see `create::remove`).
    Remove { t: Target, pane: Option<String> },
    /// ⇧↑ ⇧↓: move within the group to just before / just after (after) another session (whose id is by)
    Order { t: Target, by: String, after: bool },
    /// ⇧↑ ⇧↓ on a group: move the group (with its subgroups) to just before / after its sibling by. Not aimed at any session
    GroupOrder { group: String, by: String, after: bool },
    /// H: create a new session per req, send it from's handoff note (see `handoff`).
    Handoff { t: Target, from: Box<Source>, req: NewReq },
    /// An account picked in X's box: switch to it, restart in place, resume this conversation (see `session::rehome`).
    /// to is "tool:account", label is the name shown in the menu
    Rehome { t: Target, to: String, label: String },
    /// B: migrate a registered session between backends (Tern ↔ tmux, resuming its conversation on the target backend)
    Hop { t: Target, from: session::HopSource, to: aca_core::backend::Kind },
    /// A: adopt an ordinary tmux session (not started by aca), registering it as shown in the confirmation (see `aca_core::adopt`)
    Adopt { t: Target, plan: Box<aca_core::adopt::Plan> },
    /// `^Z`: undo a stop (start it again)
    Revive { t: Target },
    Start { id: String, title: String },
    /// Start a stopped main-list session directly from the History page.
    StartMain { id: String, title: String },
    PutBack { id: String, title: String },
    /// Retained for the deferred History permanent-removal flow (P3 session-erase).
    #[allow(dead_code)]
    DropHistory { id: String, title: String },
    /// Create, delete, edit a group (see groups.rs). Not aimed at any session
    Group(crate::groups::Act),
    /// Remote tasks: test the server (see hooks.rs). Not aimed at any session
    /// The L page: install / update / remove / enable or disable a plugin (see plugins.rs). Not aimed at any session
    Plugins(crate::plugins::Act),
    /// The tasks page: make a ticket, rewrite it, hand it over, mark it done, delete it. Not aimed at any session
    Task(TaskAct),
    /// X2 context staging basket: paste verified handoff into pinned target (no Enter) or create one new session. Not aimed at any session
    Basket(crate::basket::BasketAct),
    /// Done together after selecting several with v: the same job on several sessions (delete, stop, restart, move group; ^Z
    /// undoing them starts them again / moves them back), see `many`.
    /// Not aimed at any session
    Many(Vec<Job>),
}

/// What the tasks page does to a task ticket, all of it in your name (see `aca_core::task`)
#[derive(Clone, Debug, PartialEq)]
pub enum TaskAct {
    /// n: a new one in this group, with nobody on it yet
    Add { group: String, title: String, criteria: String },
    /// e: its title and what counts as done, rewritten
    Set { n: i64, title: String, criteria: String },
    /// m: hand it to this session (`to` its id, `name` its title); an empty `to` takes it back
    Give { n: i64, to: String, name: String },
    /// c: mark it done
    Done { n: i64 },
    /// d: delete it
    Remove { n: i64 },
}

impl TaskAct {
    fn doing(&self) -> String {
        match self {
            TaskAct::Add { title, .. } => tr!("正在新建任务「{}」…", "making task “{}”…", short(title)),
            TaskAct::Set { n, .. } => tr!("正在修改任务 #{n}…", "changing task #{n}…"),
            TaskAct::Give { n, to, .. } if to.is_empty() => tr!("正在取回任务 #{n}…", "taking task #{n} back…"),
            TaskAct::Give { n, name, .. } => tr!("正在将任务 #{n} 交给「{}」…", "handing task #{n} to “{}”…", short(name)),
            TaskAct::Done { n } => tr!("正在完成任务 #{n}…", "marking task #{n} done…"),
            TaskAct::Remove { n } => tr!("正在删除任务 #{n}…", "deleting task #{n}…"),
        }
    }

    fn run(&self, store: &Store, cfg: &aca_core::config::Config) -> Outcome {
        use aca_core::task;
        let me = store.caller_session();
        let me = me.as_ref();
        let r = match self {
            TaskAct::Add { group, title, criteria } => {
                let new = task::New { group: group.clone(), title: title.clone(), criteria: criteria.clone(), ..Default::default() };
                task::add(store, cfg, me, new).map(|t| tr!("已新建任务 #{}", "made task #{}", t.n))
            }
            TaskAct::Set { n, title, criteria } => {
                task::set(store, cfg, me, *n, task::Changes { title: Some(title), criteria: Some(criteria), ..Default::default() })
                    .map(|t| tr!("已修改任务 #{}", "changed task #{}", t.n))
            }
            TaskAct::Give { n, to, name } => task::give(store, cfg, me, *n, to, "", None).map(|t| match to.is_empty() {
                true => tr!("已取回任务 #{}", "took task #{} back", t.n),
                false => tr!("已将任务 #{} 交给「{}」", "handed task #{} to “{}”", t.n, short(name)),
            }),
            TaskAct::Done { n } => task::done(store, cfg, me, Some(*n), "").map(|t| tr!("任务 #{} 已完成", "task #{} is done", t.n)),
            TaskAct::Remove { n } => task::remove(store, cfg, me, *n).map(|t| tr!("已删除任务 #{}", "deleted task #{}", t.n)),
        };
        match r {
            Ok(msg) => Outcome::Done(msg),
            Err(e) => Outcome::Failed(e),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Done(String),
    /// Parent changed, but updating the notify rule afterwards failed.
    Partly(String),
    Failed(String),
    /// A new session was created (fork, handoff): the highlight follows. id is its session id
    Made {
        msg: String,
        id: String,
    },
    /// Handoff: the new session is created but the handoff note wasn't sent; it's left in its note (note)
    Handed {
        msg: String,
        id: String,
        note: String,
    },
    Historied {
        msg: String,
        moved: Vec<(Target, bool, String)>,
    },
    GroupDeleted {
        msg: String,
        snapshot: Box<crate::groups::Deleted>,
    },
    /// Independent results in job order. History moves instead return their successful subset together.
    Many(Vec<Outcome>),
}

impl Job {
    /// The session it's aimed at; reordering groups has none
    pub fn target(&self) -> Option<&Target> {
        Some(match self {
            Job::Restart { t, .. }
            | Job::Rename { t, .. }
            | Job::Move { t, .. }
            | Job::Parent { t, .. }
            | Job::Stop { t }
            | Job::Park { t, .. }
            | Job::Respawn { t, .. }
            | Job::Send { t, .. }
            | Job::Answer { t, .. }
            | Job::Fork { t, .. }
            | Job::Mcp { t, .. }
            | Job::ToHistory { t, .. }
            | Job::Remove { t, .. }
            | Job::Order { t, .. }
            | Job::Handoff { t, .. }
            | Job::Rehome { t, .. }
            | Job::Hop { t, .. }
            | Job::Adopt { t, .. }
            | Job::Revive { t, .. } => t,
            Job::GroupOrder { .. }
            | Job::AutoHistory { .. }
            | Job::FromHistory { .. }
            | Job::GroupRestore(_)
            | Job::Start { .. }
            | Job::StartMain { .. }
            | Job::PutBack { .. }
            | Job::DropHistory { .. }
            | Job::GroupMounts { .. }
            | Job::SessionMcpOff { .. }
            | Job::Group(_)
            | Job::Plugins(_)
            | Job::Task(_)
            | Job::Basket(_)
            | Job::Many(_) => {
                return None;
            }
        })
    }

    /// What the bottom bar shows while it runs
    pub fn doing(&self) -> String {
        match self {
            Job::Restart { t, .. } => tr!("正在重启「{}」…", "restarting “{}”…", short(&t.title)),
            Job::Rename { to, .. } => tr!("正在重命名为「{}」…", "renaming to “{}”…", short(to)),
            Job::Move { t, to, .. } => tr!("正在将「{}」移到 {to}…", "moving “{}” to {to}…", short(&t.title)),
            Job::Parent { t, to, from_parent, .. } if to == from_parent => {
                tr!("正在修改「{}」的通知设置…", "updating notify for “{}”…", short(&t.title))
            }
            Job::Parent { t, to, .. } if to.is_empty() => tr!("正在解绑「{}」的上层…", "detaching “{}”…", short(&t.title)),
            Job::Parent { t, .. } => tr!("正在改挂「{}」的上层…", "reparenting “{}”…", short(&t.title)),
            Job::Stop { t } => tr!("正在停止「{}」…", "stopping “{}”…", short(&t.title)),
            Job::Park { p, .. } => tr!("正在停止「{}」…", "stopping “{}”…", short(&p.label)),
            Job::Respawn { p, .. } => tr!("正在重启「{}」…", "restarting “{}”…", short(&p.label)),
            Job::Send { t, .. } => tr!("正在发送给「{}」…", "sending to “{}”…", short(&t.title)),
            Job::Answer { t, .. } => tr!("正在回答「{}」…", "answering “{}”…", short(&t.title)),
            Job::Fork { t, .. } => tr!("正在分叉「{}」…", "forking “{}”…", short(&t.title)),
            Job::Mcp { t, .. } => tr!("正在修改「{}」的 MCP…", "changing the MCPs of “{}”…", short(&t.title)),
            Job::AutoHistory { ts, .. } => tr!("正在将 {} 个会话移入历史…", "moving {} sessions to History…", ts.len()),
            Job::FromHistory { entries } => tr!("正在恢复 {} 个会话…", "restoring {} sessions…", entries.len()),
            Job::GroupRestore(snapshot) => tr!("正在恢复分组 {}…", "restoring group {}…", snapshot.group),
            Job::GroupMounts { group, .. } => tr!("正在修改分组 {group} 的挂载…", "changing mounts in {group}…"),
            Job::SessionMcpOff { server, .. } => tr!("正在修改会话 MCP {server}…", "changing session MCP {server}…"),
            Job::Remove { t, pane: Some(_) } => tr!("正在关闭「{}」…", "closing “{}”…", short(&t.title)),
            Job::ToHistory { t, .. } | Job::Remove { t, pane: None } => tr!("正在删除「{}」…", "deleting “{}”…", short(&t.title)),
            Job::Order { t, .. } => tr!("正在移动「{}」…", "moving “{}”…", short(&t.title)),
            Job::GroupOrder { group, .. } => tr!("正在移动分组 {}…", "moving group {}…", short(group)),
            Job::Handoff { t, .. } => tr!("正在交接「{}」…", "handing off “{}”…", short(&t.title)),
            Job::Rehome { t, label, .. } => tr!("正在将「{}」切换到 {label}…", "moving “{}” to {label}…", short(&t.title)),
            Job::Hop { t, to, .. } => tr!("正在将「{}」切到 {}…", "moving “{}” to {}…", short(&t.title), to.as_str()),
            Job::Adopt { t, .. } => tr!("正在接管「{}」…", "adopting “{}”…", short(&t.title)),
            Job::Revive { t, .. } => tr!("正在撤销「{}」…", "undoing “{}”…", short(&t.title)),
            Job::Start { title, .. } | Job::StartMain { title, .. } => tr!("正在启动「{title}」…", "starting “{title}”…"),
            Job::PutBack { title, .. } => tr!("正在恢复「{title}」…", "restoring “{title}”…"),
            Job::DropHistory { title, .. } => tr!("正在移除「{title}」的历史登记…", "removing “{title}” from History…"),
            Job::Group(a) => a.doing(),
            Job::Plugins(a) => a.doing(),
            Job::Task(a) => a.doing(),
            Job::Basket(a) => a.doing(),
            Job::Many(jobs) => {
                let n = jobs.len();
                match jobs.first() {
                    Some(Job::Plugins(a)) => a.doing(),
                    Some(Job::SessionMcpOff { .. }) => tr!("正在修改 MCP…", "changing MCPs…"),
                    Some(Job::ToHistory { .. } | Job::Remove { .. }) => tr!("正在删除 {n} 个…", "deleting {n}…"),
                    Some(Job::PutBack { .. }) => tr!("正在恢复 {n} 个…", "restoring {n}…"),
                    Some(Job::DropHistory { .. }) => tr!("正在移除 {n} 个历史登记…", "removing {n} from History…"),
                    Some(Job::Stop { .. }) => tr!("正在停止 {n} 个…", "stopping {n}…"),
                    Some(Job::Restart { .. }) => tr!("正在重启 {n} 个…", "restarting {n}…"),
                    Some(Job::Revive { .. }) => tr!("正在撤销停止 {n} 个…", "undoing the stop of {n}…"),
                    Some(Job::Move { to, .. }) if jobs.iter().all(|j| matches!(j, Job::Move { to: x, .. } if x == to)) => {
                        tr!("正在将 {n} 个移到 {to}…", "moving {n} to {to}…")
                    }
                    Some(Job::Parent { .. })
                        if jobs.iter().all(|j| matches!(j, Job::Parent { to, from_parent, .. } if to == from_parent)) =>
                    {
                        tr!("正在修改 {n} 个的通知设置…", "updating notify for {n}…")
                    }
                    Some(Job::Parent { .. }) if jobs.iter().all(|j| matches!(j, Job::Parent { to, .. } if to.is_empty())) => {
                        tr!("正在解绑 {n} 个的上层…", "detaching {n}…")
                    }
                    Some(Job::Parent { .. }) => tr!("正在改挂 {n} 个的上层…", "reparenting {n}…"),
                    _ => tr!("正在移动 {n} 个…", "moving {n}…"),
                }
            }
        }
    }
}

/// What to call several sessions together: one is "<title>", several are "<first>" and n-1 more. In Chinese no space goes
/// before it (「已删除{}」 (deleted {}))
pub fn named(first: &str, n: usize) -> String {
    aca_core::trash::named(first, n)
}

/// What the bottom bar says when `Job::Many` is done: how many worked, and why the first failed one didn't
pub fn many_msg(jobs: &[Job], outs: &[Outcome]) -> String {
    let ok = outs.iter().filter(|o| matches!(o, Outcome::Done(_) | Outcome::Partly(_))).count();
    let partly: Vec<&str> = outs
        .iter()
        .filter_map(|o| if let Outcome::Partly(m) = o { Some(m.as_str()) } else { None })
        .collect();
    let bad: Vec<&str> = outs.iter().filter_map(|o| if let Outcome::Failed(e) = o { Some(e.as_str()) } else { None }).collect();
    let n = bad.len();
    if ok == 0 {
        return match bad.first() {
            Some(e) if n > 1 => tr!("{n} 个均失败:{e}", "none of the {n} worked: {e}"),
            Some(e) => e.to_string(),
            None => String::new(),
        };
    }
    let mut msg = match jobs.first() {
        Some(Job::Plugins(crate::plugins::Act::Enable(_, on))) if n == 0 => return crate::channels::switched(*on),
        Some(Job::Plugins(_)) => tr!("已修改 {ok} 个插件", "changed {ok} plugins"),
        Some(Job::SessionMcpOff { .. }) => tr!("已修改 MCP · Codex 重启后生效", "MCPs changed · Codex picks it up after a restart"),
        Some(Job::Stop { .. }) => tr!("已停止 {ok} 个", "stopped {ok}"),
        Some(Job::PutBack { .. }) => tr!("已将 {ok} 个放回主列表", "restored {ok} to the main list"),
        Some(Job::DropHistory { .. }) => tr!("已移除 {ok} 个历史登记", "removed {ok} from History"),
        Some(Job::Restart { .. }) => tr!("已重启 {ok} 个", "restarted {ok}"),
        Some(Job::Revive { .. }) => tr!("已撤销停止:{ok} 个已重新启动", "undid the stop: {ok} started again"),
        Some(Job::Move { to, .. }) if jobs.iter().all(|j| matches!(j, Job::Move { to: x, .. } if x == to)) => {
            tr!("已将 {ok} 个移到 {to}", "moved {ok} to {to}")
        }
        Some(Job::Parent { .. }) if jobs.iter().all(|j| matches!(j, Job::Parent { to, from_parent, .. } if to == from_parent)) => {
            tr!("已修改 {ok} 个的通知设置", "updated notify for {ok}")
        }
        Some(Job::Parent { .. }) if jobs.iter().all(|j| matches!(j, Job::Parent { to, .. } if to.is_empty())) => {
            tr!("已解绑 {ok} 个的上层", "detached {ok}")
        }
        Some(Job::Parent { .. }) => tr!("已改挂 {ok} 个的上层", "reparented {ok}"),
        _ => tr!("已移动 {ok} 个", "moved {ok}"),
    };
    if let Some(p) = partly.first() {
        msg += &if partly.len() > 1 {
            tr!(" · {} 个通知未改:{p}", " · {} notify unchanged: {p}", partly.len())
        } else {
            format!(" · {p}")
        };
    }
    if let Some(e) = bad.first() {
        msg += &tr!(" · {n} 个失败:{e}", " · {n} failed: {e}");
    }
    msg
}

/// What the bottom bar says once answered: allowed / denied for a permission prompt, otherwise the option picked (`2 JSON 文件`
/// (2 JSON file))
pub fn answered_msg(title: &str, reply: &str, said: &str) -> String {
    match reply {
        "yes" => tr!("已允许「{}」", "allowed “{}”", short(title)),
        "no" => tr!("已拒绝「{}」", "denied “{}”", short(title)),
        _ => tr!("已回答「{}」:{said}", "answered “{}”: {said}", short(title)),
    }
}

/// The answer box (or the answer it sent) no longer matches what the session asks: nothing was pressed
pub fn changed_msg() -> String {
    t!("问题变了,没回答", "the question changed; nothing answered").into()
}

/// A reply not sent because it started asking you something: what to press to answer it
pub fn asking_msg() -> String {
    tr!("未发送:{} · s 回答", "not sent: {} · s answers it", t!("正在等待回应", "it's waiting for your choice"))
}

fn short(s: &str) -> String {
    let mut out: String = s.chars().take(16).collect();
    if s.chars().count() > 16 {
        out.push('…');
    }
    out
}

pub fn run(job: &Job) -> Outcome {
    let store = match Store::open_scoped() {
        Ok(s) => s,
        Err(e) => return Outcome::Failed(e),
    };
    let cfg = aca_core::config::load();
    match job {
        Job::Restart { t, .. } => match session::restart(&store, &cfg, &t.id, false) {
            Ok(()) => Outcome::Done(tr!("已重启「{}」", "restarted “{}”", short(&t.title))),
            Err(e) => Outcome::Failed(tr!("重启失败:{e}", "restart failed: {e}")),
        },
        Job::Rename { t, to, unlock } => {
            if t.id.is_empty() {
                return match crate::host::adapter_for_key(&t.name).rename_unregistered(&t.name, to) {
                    Ok(()) => Outcome::Done(tr!("已改名为「{}」", "renamed to “{}”", short(to))),
                    Err(e) => Outcome::Failed(tr!("改名失败:{e}", "rename failed: {e}")),
                };
            }
            match session::rename(&store, &t.id, to) {
                Ok(_) if *unlock => match session::unlock(&store, &t.id) {
                    Ok(()) => Outcome::Done(tr!("已改名为「{}」", "renamed to “{}”", short(to))),
                    Err(e) => Outcome::Failed(tr!("已重命名,但解锁失败:{e}", "renamed, but unlocking failed: {e}")),
                },
                Ok(_) => Outcome::Done(tr!("已改名为「{}」", "renamed to “{}”", short(to))),
                Err(e) => Outcome::Failed(tr!("改名失败:{e}", "rename failed: {e}")),
            }
        }
        Job::Move { t, to, groups, home, .. } => {
            // Differing only in case counts as the same: move into the existing one
            let (path, made) = match groups.iter().find(|g| g.eq_ignore_ascii_case(to)) {
                Some(g) => (g.clone(), false),
                None => (to.clone(), true),
            };
            if made
                && !home.is_empty()
                && let Err(e) = group_at_home(&store, &path, home)
            {
                return Outcome::Failed(tr!("移动分组失败:{e}", "moving group failed: {e}"));
            }
            match session::move_to(&store, &t.id, &path) {
                Ok(_) => Outcome::Done(tr!(
                    "已将「{}」移到{} {path}",
                    "moved “{}” to{} {path}",
                    short(&t.title),
                    if made { t!("新分组", " new group") } else { "" }
                )),
                Err(e) => Outcome::Failed(tr!("移动分组失败:{e}", "moving group failed: {e}")),
            }
        }
        Job::Parent { .. } => run_parent_job_in(&store, &cfg, job),
        Job::Stop { t } => match session::stop(&store, &t.id) {
            Ok(()) => Outcome::Done(tr!("已停止「{}」", "stopped “{}”", short(&t.title))),
            Err(e) => Outcome::Failed(tr!("停止失败:{e}", "stop failed: {e}")),
        },
        Job::Park { p, .. } => match crate::park::park(p) {
            Ok(()) => Outcome::Done(tr!("已停止「{}」", "stopped “{}”", short(&p.label))),
            Err(e) => Outcome::Failed(tr!("停止失败:{e}", "stop failed: {e}")),
        },
        Job::Respawn { p, .. } => match crate::park::respawn(p) {
            Ok(()) => Outcome::Done(tr!("已重启「{}」", "restarted “{}”", short(&p.label))),
            Err(e) => Outcome::Failed(tr!("重启失败:{e}", "restart failed: {e}")),
        },
        Job::Send { t, pane, text, .. } => {
            let sent = match t.id.as_str() {
                "" => {
                    let kind = crate::host::kind_for_target(&t.name, pane);
                    crate::data::send_into_on(kind, pane, text).map_err(String::from)
                }
                id => match session::say(&store, &cfg, id, text) {
                    Ok(()) => Ok(()),
                    Err(Unsent::Asking) => return Outcome::Failed(asking_msg()),
                    Err(Unsent::Stopped) => {
                        return Outcome::Failed(tr!("未发送:{}", "not sent: {}", t!("未运行 · ⏎ 启动", "not running · ⏎ starts it")));
                    }
                    Err(Unsent::Failed(e)) => Err(e),
                },
            };
            match sent {
                Ok(()) => Outcome::Done(tr!("已发给「{}」", "sent to “{}”", short(&t.title))),
                Err(e) => Outcome::Failed(tr!("发送失败:{e}", "not sent: {e}")),
            }
        }
        Job::Answer { t, reply, shown } => match aca_core::answer::answer_for_you(&store, &cfg, &t.id, reply, shown) {
            Ok(said) => Outcome::Done(answered_msg(&t.title, reply, &said)),
            Err(Unanswered::Changed) => Outcome::Failed(changed_msg()),
            Err(Unanswered::Failed(e)) => Outcome::Failed(tr!("未回答:{e}", "not answered: {e}")),
        },
        Job::Fork { t, title, backend } => {
            let target = crate::create::resolved_backend(*backend);
            match session::fork_on(&store, &cfg, &t.id, title.as_deref().unwrap_or(""), Some(target)) {
                Ok(s) => Outcome::Made { msg: tr!("已分叉「{}」", "forked “{}”", short(&s.title)), id: s.id },
                Err(e) => Outcome::Failed(tr!("分叉失败:{e}", "fork failed: {e}")),
            }
        }
        Job::Mcp { dir, on, off, .. } => crate::mcp::apply(dir, on, off),
        Job::GroupMounts { group, before, after } => match store.group_set_mounts(group, before, after) {
            Ok(()) => Outcome::Done(tr!("已修改分组 {group} 的挂载", "changed mounts in group {group}")),
            Err(e) => Outcome::Failed(e),
        },
        Job::SessionMcpOff { session, server, off } => match store.get(session).and_then(|s| {
            if s.id != *session {
                return Err(tr!("没有会话 {session}", "no session {session}"));
            }
            aca_core::gateway::set_session_off(session, server, *off)
        }) {
            Ok(was_off) if was_off == *off => Outcome::Done(String::new()),
            Ok(_) => Outcome::Done(tr!("已修改 · Codex 重启后生效", "changed · Codex picks it up after a restart")),
            Err(e) => Outcome::Failed(e),
        },
        Job::ToHistory { t, mode } => {
            let result = move_to_history(&store, &cfg, &t.id, *mode);
            history_result(*mode, [(t, result)])
        }
        Job::AutoHistory { ts, after } => {
            let mode = HistoryMode::Auto { min_stopped_secs: *after };
            history_result(mode, ts.iter().map(|t| (t, move_to_history(&store, &cfg, &t.id, mode))))
        }
        Job::FromHistory { entries } => {
            let mut back = 0;
            let mut problems = vec![];
            for (t, running, token) in entries {
                match session::from_history(&store, &t.id, Some(token)) {
                    Err(e) => problems.push(tr!("{} 恢复失败:{e}", "couldn't restore {}: {e}", t.title)),
                    Ok(()) => {
                        back += 1;
                        if *running && let Err(e) = crate::create::start(&t.id) {
                            problems.push(tr!("{} 启动失败:{e}", "couldn't start {}: {e}", t.title));
                        }
                    }
                }
            }
            if back == 0 {
                return Outcome::Failed(problems.join(" · "));
            }
            let mut msg = tr!("已恢复 {back} 个会话", "restored {back} sessions");
            for problem in problems {
                msg += &format!(" · {problem}");
            }
            Outcome::Done(msg)
        }
        Job::GroupRestore(snapshot) => match crate::groups::restore(&store, snapshot) {
            Ok(msg) => {
                if let Ok(path) = crate::groups::group_undo_path(&snapshot.undo_key) {
                    let _ = std::fs::remove_file(path);
                }
                Outcome::Done(msg)
            }
            Err(e) => Outcome::Failed(tr!("恢复失败:{e}", "restore failed: {e}")),
        },
        Job::Remove { t, pane } => match crate::create::remove(t, pane.as_deref()) {
            Ok(()) if pane.is_some() => Outcome::Done(tr!("已关闭「{}」", "closed “{}”", short(&t.title))),
            Ok(()) => Outcome::Done(tr!("已删除「{}」", "deleted “{}”", short(&t.title))),
            Err(e) if pane.is_some() => Outcome::Failed(tr!("关闭失败:{e}", "close failed: {e}")),
            Err(e) => Outcome::Failed(tr!("删除失败:{e}", "delete failed: {e}")),
        },
        Job::Order { t, by, after } => order(&store, t, by, *after),
        Job::GroupOrder { group, by, after } => group_order(&store, group, by, *after),
        Job::Handoff { from, req, .. } => crate::handoff::run_within(from, req, None),
        Job::Rehome { t, to, label } => match session::rehome(&store, &cfg, &t.id, to) {
            Ok(r) => {
                let mut msg = match r.copied {
                    0 => tr!("已切换到 {label}", "moved to {label}"),
                    _ => tr!("已切换到 {label} · 发送「继续」即可接着做", "moved to {label} · say “continue” to carry on"),
                };
                if !r.note.is_empty() {
                    msg = format!("{msg} · {}", r.note);
                }
                Outcome::Done(msg)
            }
            Err(e) => Outcome::Failed(tr!("换账号失败:{e}", "switching accounts failed: {e}")),
        },
        Job::Hop { t, from, to } => match session::hop_checked(&store, &cfg, &t.id, Some(from), *to) {
            Ok(_) => Outcome::Done(tr!("已将「{}」切到 {}", "moved “{}” to {}", short(&t.title), to.as_str())),
            Err(e) => Outcome::Failed(tr!("切换后端失败:{e}", "switching backend failed: {e}")),
        },
        Job::Adopt { plan, .. } => match aca_core::adopt::apply(&store, plan) {
            // The process was left alone and doesn't carry aca's hooks yet: only a restart gives it unread (finished, not seen)
            Ok((s, _)) => Outcome::Made {
                msg: tr!(
                    "已接管「{}」 · R 重启后才能识别任务完成",
                    "adopted “{}” · restart (R) so aca can tell when it finishes",
                    short(plan.title())
                ),
                id: s.id,
            },
            Err(e) => Outcome::Failed(tr!("接管失败:{e}", "adopt failed: {e}")),
        },
        Job::Revive { t } => match crate::create::start(&t.id) {
            Ok(()) => Outcome::Done(tr!("已撤销停止:「{}」已重新启动", "undid the stop: “{}” started again", short(&t.title))),
            Err(e) => Outcome::Failed(tr!("撤销失败:{e}", "undo failed: {e}")),
        },
        // Store keys can match prefixes and titles. A stale card must never start or restore another session.
        Job::Start { id, .. } | Job::PutBack { id, .. }
            if !store.get(id).is_ok_and(|s| s.id == *id && s.history != 0 && s.archived == 0) =>
        {
            Outcome::Failed(t!("会话已不在历史中", "session is no longer in History").into())
        }
        Job::Start { id, .. } => match session::start_on(&store, &cfg, id, crate::create::start_backend_for(id)) {
            Ok(msg) => Outcome::Done(msg.into()),
            Err(e) => Outcome::Failed(e),
        },
        Job::StartMain { id, .. }
            if !store.get(id).is_ok_and(|s| s.id == *id && s.history == 0 && s.archived == 0) =>
        {
            Outcome::Failed(t!("会话状态已变化", "session state changed").into())
        }
        Job::StartMain { id, .. } => match session::start_on(&store, &cfg, id, crate::create::start_backend_for(id)) {
            Ok(msg) => Outcome::Done(msg.into()),
            Err(e) => Outcome::Failed(e),
        },
        Job::PutBack { id, title } => match session::from_history(&store, id, None) {
            Ok(()) => Outcome::Done(tr!("已将「{title}」放回主列表", "restored “{title}” to the main list")),
            Err(e) => Outcome::Failed(e),
        },
        Job::DropHistory { id, title } => match session::drop_history(&store, &cfg, id) {
            Err(e) => Outcome::Failed(e),
            Ok((_, warning)) => {
                let mut msg = tr!("已移除「{title}」的历史登记", "removed “{title}” from History");
                if let Some(w) = warning {
                    msg += &format!(" · {w}");
                }
                if let Err(e) = aca_records::history::remove_card(id) {
                    msg += &format!(" · {e}");
                }
                Outcome::Done(msg)
            }
        },
        Job::Group(a) => crate::groups::job(a),
        Job::Plugins(a) => crate::plugins::job(a),
        Job::Task(a) => a.run(&store, &cfg),
        Job::Basket(a) => a.run(&store, &cfg),
        Job::Many(jobs) if !jobs.is_empty() && jobs.iter().all(|j| matches!(j, Job::Parent { .. })) => {
            run_parent_job_in(&store, &cfg, job)
        }
        Job::Many(jobs) => many(jobs),
    }
}

pub(crate) fn move_to_history(
    store: &Store,
    cfg: &aca_core::config::Config,
    id: &str,
    mode: HistoryMode,
) -> Result<ToHistoryOutcome, String> {
    if store.get(id)?.id != id {
        return Err(tr!("没有会话 {id}", "no session {id}"));
    }
    session::to_history(store, cfg, id, mode)
}

pub(crate) fn refresh_cards(ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    // Sidebar commands exit as soon as the result is printed. Let the card worker outlive the caller.
    use std::process::{Command, Stdio};
    if !cfg!(test)
        && let Some(me) = aca_core::agent::self_path()
    {
        let mut cmd = Command::new(me);
        cmd.args(["ui", "--refresh-history-cards"]).args(&ids).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if aca_core::proc::detach(&mut cmd).is_ok() {
            return;
        }
    }
    let _ = std::thread::Builder::new().spawn(move || refresh_now(&ids));
}

pub(crate) fn refresh_now(ids: &[String]) {
    let Ok(store) = Store::open_scoped() else { return };
    let cfg = aca_core::config::load();
    for id in ids {
        let _ = aca_records::history::refresh_card(&store, &cfg, id);
    }
}

fn history_result<'a>(mode: HistoryMode, results: impl IntoIterator<Item = (&'a Target, Result<ToHistoryOutcome, String>)>) -> Outcome {
    let mut moved = vec![];
    let mut errors = vec![];
    for (t, result) in results {
        match result {
            Ok(ToHistoryOutcome::Moved { was_running, token, .. }) => moved.push((t.clone(), was_running, token)),
            Ok(ToHistoryOutcome::Skipped) => {}
            Err(e) => errors.push(format!("{}: {e}", t.title)),
        }
    }
    let n = moved.len();
    let mut msg = match (mode, moved.first()) {
        (_, None) if !errors.is_empty() => return Outcome::Failed(errors.join(" · ")),
        (_, None) => String::new(),
        (HistoryMode::Manual, Some((t, ..))) => tr!("已将{}移入历史 · ^Z 撤销", "moved {} to History · ^Z undoes", named(&t.title, n)),
        (HistoryMode::Auto { .. }, _) => tr!("已自动收进历史 {n} 个会话 · ^Z 撤销", "{n} sessions moved to History · ^Z undoes"),
    };
    if !errors.is_empty() {
        msg += &tr!(" · {} 个失败:{}", " · {} failed: {}", errors.len(), errors.join(" · "));
    }
    refresh_cards(moved.iter().map(|(t, ..)| t.id.clone()).collect());
    Outcome::Historied { msg, moved }
}

fn many(jobs: &[Job]) -> Outcome {
    if !jobs.is_empty() && jobs.iter().all(|j| matches!(j, Job::ToHistory { mode: HistoryMode::Manual, .. })) {
        let cfg = aca_core::config::load();
        let results = std::thread::scope(|scope| {
            let workers: Vec<_> = jobs
                .iter()
                .filter_map(Job::target)
                .map(|t| {
                    let worker =
                        scope.spawn(|| Store::open_scoped().and_then(|store| move_to_history(&store, &cfg, &t.id, HistoryMode::Manual)));
                    (t, worker)
                })
                .collect();
            workers.into_iter().map(|(t, h)| (t, h.join().unwrap_or_else(|_| Err("panic".into())))).collect::<Vec<_>>()
        });
        return history_result(HistoryMode::Manual, results);
    }
    // Jobs that share the registry or plugins.toml must run sequentially in order.
    if runs_sequentially(jobs) {
        return Outcome::Many(jobs.iter().map(run).collect());
    }
    Outcome::Many(std::thread::scope(|sc| {
        let hs: Vec<_> = jobs.iter().map(|j| sc.spawn(move || run(j))).collect();
        hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Outcome::Failed("panic".into()))).collect()
    }))
}

/// Legacy note fixtures still exercise notebook recovery and scoped deletion.
#[cfg(test)]
fn restore(store: &Store, item: &aca_core::trash::Item, _start: &[String]) -> Outcome {
    if !item.visible_to(store).unwrap_or(false) {
        return Outcome::Failed(tr!("找不到{}", "can't find {}", item.name()));
    }
    let had: Vec<String> = store.groups().unwrap_or_default().into_iter().map(|g| g.path).collect();
    // A note deleted on its own: back in its notebook. Its group deleted meanwhile is recreated, as for a session (a note in a
    // group that isn't there shows nowhere, until a group of that name is made again)
    if let Some(n) = &item.note {
        let what = item.name();
        if store.note_unbin(&n.id).is_err() {
            return Outcome::Done(tr!("{what}已被永久删除,无法恢复", "{what} is gone for good; can't restore"));
        }
        if !n.group.is_empty() && !had.contains(&n.group) {
            let _ = store.group_create(&n.group, "");
        }
        return Outcome::Done(tr!("已恢复{what}", "restored {what}"));
    }
    let mut conflicts = vec![];
    if !item.groups.is_empty() {
        let groups: Vec<_> = item
            .groups
            .iter()
            .map(|g| aca_core::store::GroupRestoreSpec { path: g.path.clone(), order: g.order, dir: g.dir.clone(), mounts: g.mounts.clone() })
            .collect();
        match store.group_restore_atomic(item.op_id.as_deref().unwrap_or(&item.id), &groups) {
            Ok(report) => {
                conflicts = report.conflicts;
                if let Some(first) = item.groups.first() {
                    session::notify_mount_change(session::MountChange::GroupChanged { group: first.path.clone() });
                }
            }
            Err(e) => return Outcome::Failed(tr!("恢复分组失败：{e}", "group restore failed: {e}")),
        }
    }
    // The notes deleted along with it are back in their notebooks, beside any written there meanwhile. An entry from before
    // notebooks carries the group's one note as text: it becomes a note (once: bringing back may be tried again)
    if let Err(e) = store.notes_unbin_with(&item.id) {
        return Outcome::Failed(tr!("恢复笔记失败：{e}", "note restore failed: {e}"));
    }
    for g in item.groups.iter().filter(|g| !g.note.trim().is_empty()) {
        if !store.notes_in(&g.path).is_ok_and(|v| v.iter().any(|n| n.text == g.note)) {
            let _ = store.note_add(&g.path, &g.note, "");
        }
    }
    let mut msg = tr!("已恢复{}", "restored {}", item.name());
    if !conflicts.is_empty() {
        let names = conflicts.join(", ");
        msg += &tr!(" · 同名分组已存在，保留现有挂载：{names}", " · kept current mounts of recreated groups: {names}");
    }
    Outcome::Done(msg)
}

/// Renumber ids in the given order (1, 2, 3...): order within a group and the order of groups are both kept this way
fn renumber(ids: &[String], set: impl Fn(&str, i64) -> Result<(), String>) -> Result<(), String> {
    ids.iter().enumerate().try_for_each(|(i, id)| set(id, i as i64 + 1))
}

/// The order after moving `me` to just before / after `by`; either one missing = None
fn moved(mut v: Vec<String>, me: &str, by: &str, after: bool) -> Option<Vec<String>> {
    let at = v.iter().position(|x| x == me)?;
    let x = v.remove(at);
    let to = v.iter().position(|x| x == by)? + usize::from(after);
    v.insert(to, x);
    Some(v)
}

/// ⇧↑ ⇧↓: move to just before / after by and renumber the whole group (archived ones included, keeping their relative places).
/// Says nothing on success: the list has already moved
fn order(store: &Store, t: &Target, by: &str, after: bool) -> Outcome {
    let run = || -> Result<(), String> {
        let (me, it) = (store.get(&t.id)?, store.get(by)?);
        if me.group != it.group {
            return Err(t!("已不在同一分组", "they're no longer in the same group").into());
        }
        let mut all: Vec<_> = store.sessions(true)?.into_iter().filter(|s| s.group == me.group).collect();
        all.sort_by_key(|s| (s.order, s.created));
        let ids = moved(all.into_iter().map(|s| s.id).collect(), &me.id, &it.id, after)
            .ok_or(t!("找不到目标位置", "can't find where to move it"))?;
        renumber(&ids, |id, n| store.set_order(id, n))
    };
    match run() {
        Ok(()) => Outcome::Done(String::new()),
        Err(e) => Outcome::Failed(tr!("移动失败:{e}", "moving failed: {e}")),
    }
}

/// ⇧↑ ⇧↓ on a group: move to just before / after its sibling by; subgroups follow (where a subgroup sits depends only on its
/// parent). All siblings are renumbered; other levels keep their numbers (they only compare with their own siblings). Says
/// nothing on success
fn group_order(store: &Store, group: &str, by: &str, after: bool) -> Outcome {
    let Some(sibs) = crate::data::group_siblings(group) else {
        return Outcome::Failed(tr!("移动分组失败:分组 {group} 不存在", "moving group failed: no group {group}"));
    };
    let Some(ids) = moved(sibs, group, by, after) else {
        return Outcome::Failed(tr!(
            "移动分组失败:{by} 和 {group} 不在同一级",
            "moving group failed: {by} and {group} aren't on the same level"
        ));
    };
    match renumber(&ids, |g, n| store.group_order(g, n)) {
        Ok(()) => Outcome::Done(String::new()),
        Err(e) => Outcome::Failed(tr!("移动分组失败:{e}", "moving group failed: {e}")),
    }
}

/// Tidy a typed group name: trim / and whitespace at both ends, whitespace becomes - (a group name must be typeable as is on
/// the command line), empty levels go. Nothing left = None
pub fn clean_group(name: &str) -> Option<String> {
    let parts: Vec<String> =
        name.split('/').map(|p| p.split_whitespace().collect::<Vec<_>>().join("-")).filter(|p| !p.is_empty()).collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// A group `m` creates, working in `dir`: the directory is made if it's missing, then the group with it as its default.
/// A directory that can't be made, or that another group has, leaves no group behind
fn group_at_home(store: &Store, group: &str, dir: &str) -> Result<(), String> {
    let abs = aca_core::paths::expand(dir);
    std::fs::create_dir_all(&abs)
        .map_err(|e| tr!("无法创建目录 {}:{e}", "can't make directory {}: {e}", aca_records::words::tilde(&abs)))?;
    store.group_create_in(group, &aca_core::paths::real(&abs))
}

/// What a name typed into `m`'s list means
#[derive(Clone, Debug, PartialEq)]
pub enum Typed {
    /// A group that's already there, as it's written in the registry
    Existing(String),
    /// A group to create, and the directory it would work in (empty = none recorded)
    New { group: String, dir: String },
}

/// A name typed into `m`'s list (or the row picked there) → the group it means. The name of a group that's there, in any
/// case, is that group. Otherwise it's a new one: a bare name goes under the group being moved out of (`under`; empty when
/// the ones moved aren't in one group), a name with a `/` in it is the whole path from the top, so `/x` is `x` at the top.
/// A new group works in `<its parent's directory>/<its own name>`; no parent, or a parent with no directory = none.
/// `groups`: every group with where it works. Nothing left of the name once tidied = None
pub fn typed_group(typed: &str, under: &str, groups: &[(String, String)]) -> Option<Typed> {
    let name = clean_group(typed)?;
    let there = |path: &str| groups.iter().find(|(g, _)| g.eq_ignore_ascii_case(path)).map(|(g, _)| Typed::Existing(g.clone()));
    if let Some(t) = there(&name) {
        return Some(t);
    }
    let path = if typed.contains('/') || under.is_empty() { name } else { format!("{under}/{name}") };
    if let Some(t) = there(&path) {
        return Some(t);
    }
    let dir = path.rsplit_once('/').and_then(|(up, last)| {
        let (_, d) = groups.iter().find(|(g, d)| g == up && !d.is_empty())?;
        Some(format!("{}/{last}", d.trim_end_matches('/')))
    });
    Some(Typed::New { group: path, dir: dir.unwrap_or_default() })
}

/// A group in the `m` list
#[derive(Clone, Debug, PartialEq)]
pub struct GroupRow {
    pub group: String,
    /// Where this group works: its recorded default directory, else the directory most of its sessions are in; neither = empty
    pub dir: String,
    /// Same directory as the session being moved
    pub same: bool,
}

/// `m`: pick the group to move into with fzf. Moving changes only the group, the session keeps running in its directory, so
/// each row carries that group's directory and a mismatch shows at a glance.
/// Searches group names only (a typed new name won't get matched by another group's directory); when the typed name matches
/// nothing, Enter = create the group it means (`typed_group`). What that would be, and the directory it would work in, is
/// written above the header as the name is typed; Tab then asks for the directory before anything is created.
/// what: what is being moved (see `named`); here: its directory (empty when the several being moved aren't in one directory);
/// under, groups: as for `typed_group`.
/// Returns the row picked or the name typed, and whether it was Tab that ended it
pub fn pick_group(
    rows: &[GroupRow],
    what: &str,
    here: &str,
    under: &str,
    groups: &[(String, String)],
) -> Result<Option<(String, bool)>, String> {
    let head = if here.is_empty() {
        tr!("移动{what}", "move {what}")
    } else {
        tr!("移动{what} · 只换分组,目录不变:{}", "move {what} · only the group changes, it stays in {}", aca_records::words::tilde(here))
    };
    let header = format!("--header={head}");
    let mut args = vec![
        "--ansi",
        "--delimiter=\t",
        "--with-nth=2..",
        "--nth=1",
        "--accept-nth=1",
        t!("--prompt=移到 ", "--prompt=move to "),
        &header,
        "--bind=enter:accept-or-print-query",
    ];
    // The two bindings ask this program (see `typed_says`): only it knows what a typed name would make. If it can't say where it
    // is, the list works without them: nothing shown ahead, Tab steps through the candidates
    let mut env = vec![];
    if let Some(me) = std::env::current_exe().ok().and_then(|p| p.to_str().map(String::from)) {
        args.extend([
            r#"--bind=result:transform-header:"$ACA_SELF" ui --typed-group"#,
            r#"--bind=tab:transform:"$ACA_SELF" ui --typed-group tab"#,
        ]);
        let all: Vec<String> = groups.iter().map(|(g, d)| format!("{g}\x1f{d}")).collect();
        env = vec![("ACA_SELF", me), ("ACA_MOVE_HEAD", head), ("ACA_MOVE_UNDER", under.to_string()), ("ACA_MOVE_GROUPS", all.join("\x1e"))];
    }
    let got = fzf_with(&group_lines(rows), &args, &env)?;
    Ok(got.map(|out| match out.split_once('\n') {
        Some((TAB, name)) => (name.to_string(), true),
        _ => (out, false),
    }))
}

/// First line of what `m`'s fzf prints when Tab ended it; the typed name follows on the next line
const TAB: &str = "tab";

/// `aca ui --typed-group [tab]`: run by `m`'s fzf (see `pick_group`) each time its results change and when Tab is pressed, with
/// its query and match count in the environment
pub fn typed_says(tab: bool) -> String {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    let groups: Vec<(String, String)> =
        var("ACA_MOVE_GROUPS").split('\x1e').filter_map(|l| l.split_once('\x1f')).map(|(g, d)| (g.to_string(), d.to_string())).collect();
    let typed = if var("FZF_MATCH_COUNT") == "0" { typed_group(&var("FZF_QUERY"), &var("ACA_MOVE_UNDER"), &groups) } else { None };
    // The header starts two columns in
    let room = var("FZF_COLUMNS").parse::<usize>().map_or(usize::MAX, |c| c.saturating_sub(2));
    typed_answer(tab, typed.as_ref(), &var("ACA_MOVE_HEAD"), room)
}

/// What fzf is told. Tab: the action to take — on a name that would make a new group, end with that name for its directory to
/// be asked; otherwise step through the candidates as it always did. Not Tab: the header — on such a name, a line above the
/// usual one saying which group it makes and where it would work; when that doesn't fit in `room` columns, the directory
/// goes on a line of its own
fn typed_answer(tab: bool, typed: Option<&Typed>, head: &str, room: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let Some(Typed::New { group, dir }) = typed else {
        return if tab { "up".into() } else { head.into() };
    };
    if tab {
        return format!("become:printf '{TAB}\\n%s' {{q}}");
    }
    let (b, d, off) = ("\x1b[1m", "\x1b[2m", "\x1b[0m");
    let (what, key) = (t!("新分组", "new group"), t!("Tab 改目录", "Tab directory"));
    let dir = aca_records::words::tilde(dir);
    let width = format!("+ {group}  {what}  {dir}   {key}").width();
    match (dir.is_empty(), width <= room) {
        (true, _) => format!("+ {b}{group}{off}  {what}   {key}\n{head}"),
        (false, true) => format!("+ {b}{group}{off}  {what}  {d}{dir}{off}   {key}\n{head}"),
        (false, false) => format!("+ {b}{group}{off}  {what}   {key}\n  {d}{dir}{off}\n{head}"),
    }
}

/// Three fields per line, Tab-separated: the group name (printed when selected), the displayed name (padded to one width so
/// the Tab after it lines up), the directory
fn group_lines(rows: &[GroupRow]) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let w = rows.iter().map(|r| r.group.width()).max().unwrap_or(0);
    let (b, d, green, off) = ("\x1b[1m", "\x1b[2m", "\x1b[32m", "\x1b[0m");
    rows.iter()
        .map(|r| {
            let pad = " ".repeat(w - r.group.width());
            let dir = aca_records::words::tilde(&r.dir);
            let dir = match (r.dir.is_empty(), r.same) {
                (true, _) => String::new(),
                (false, true) => format!("{green}{dir}  {}{off}", t!("同目录", "same directory")),
                (false, false) => format!("{d}{dir}{off}"),
            };
            format!("{}\t{b}{}{off}{pad}  \t{dir}", r.group, r.group)
        })
        .collect()
}

fn notify_shown(n: &str) -> &str {
    if n.is_empty() { "default" } else { n }
}

pub(crate) fn runs_sequentially(jobs: &[Job]) -> bool {
    jobs.iter().any(|j| {
        matches!(
            j,
            Job::Move { .. }
                | Job::Parent { .. }
                | Job::Plugins(_)
                | Job::PutBack { .. }
                | Job::DropHistory { .. }
                | Job::SessionMcpOff { .. }
        )
    })
}

pub(crate) fn run_parent_job_in(store: &Store, cfg: &aca_core::config::Config, job: &Job) -> Outcome {
    match job {
        Job::Parent { t, to, notify, from_parent, .. } => run_parent(store, cfg, t, to, notify.as_deref(), from_parent),
        Job::Many(jobs) => {
            #[cfg(test)]
            assert!(runs_sequentially(jobs), "Job::Many(Parent) must run sequentially");
            let Some(Job::Parent { to, .. }) = jobs.first() else { return Outcome::Many(vec![]) };
            // Undo can restore different parents in ancestor order. A single destination is one registry edit.
            if !jobs.iter().all(|j| matches!(j, Job::Parent { to: dest, .. } if dest == to)) {
                return Outcome::Many(jobs.iter().map(|j| run_parent_job_in(store, cfg, j)).collect());
            }
            let ids: Vec<_> = jobs
                .iter()
                .filter_map(|j| match j {
                    Job::Parent { t, from_parent, .. } if from_parent != to => Some(t.id.clone()),
                    _ => None,
                })
                .collect();
            if !ids.is_empty()
                && let Err(e) = session::reparent_ids(store, cfg, &ids, to)
            {
                return Outcome::Many(jobs.iter().map(|_| parent_error(to, &e)).collect());
            }
            Outcome::Many(
                jobs.iter()
                    .map(|j| {
                        let Job::Parent { t, notify, from_parent, .. } = j else { unreachable!() };
                        finish_parent(store, t, to, notify.as_deref(), from_parent)
                    })
                    .collect(),
            )
        }
        other => panic!("expected Job::Parent or Job::Many(Parent), got {other:?}"),
    }
}

pub(crate) fn run_parent(
    store: &Store,
    cfg: &aca_core::config::Config,
    t: &Target,
    to: &str,
    notify: Option<&str>,
    from_parent: &str,
) -> Outcome {
    if to != from_parent
        && let Err(e) = session::reparent_ids(store, cfg, std::slice::from_ref(&t.id), to)
    {
        return parent_error(to, &e);
    }
    finish_parent(store, t, to, notify, from_parent)
}

fn parent_error(to: &str, e: &str) -> Outcome {
    Outcome::Failed(if to.is_empty() {
        tr!("解绑上层失败:{e}", "detach failed: {e}")
    } else {
        tr!("改挂上层失败:{e}", "reparent failed: {e}")
    })
}

fn finish_parent(store: &Store, t: &Target, to: &str, notify: Option<&str>, from_parent: &str) -> Outcome {
    if to == from_parent {
        let Some(n) = notify else {
            return Outcome::Done(String::new());
        };
        return match session::set_notify(store, &t.id, n) {
            Ok(_) => Outcome::Done(tr!(
                "已修改「{}」的通知为 {}",
                "updated notify of “{}” to {}",
                short(&t.title),
                notify_shown(n)
            )),
            Err(e) => Outcome::Failed(tr!("修改通知失败:{e}", "updating notify failed: {e}")),
        };
    }
    let base = if to.is_empty() {
        tr!("已解绑「{}」的上层", "detached “{}”", short(&t.title))
    } else {
        let parent_name = store.get(to).map(|s| s.title).unwrap_or_else(|_| to.to_string());
        tr!("已将「{}」挂到「{}」下", "reparented “{}” under “{}”", short(&t.title), short(&parent_name))
    };
    let Some(n) = notify else {
        return Outcome::Done(base);
    };
    match session::set_notify(store, &t.id, n) {
        Ok(_) => Outcome::Done(tr!("{base} · 通知:{}", "{base} · notify: {}", notify_shown(n))),
        Err(e) => Outcome::Partly(tr!("{base}，但通知未改:{e}", "{base}, but notify unchanged: {e}")),
    }
}

/// Candidate parent session in `U`'s fzf list (standalone row 0 is prepended by `parent_lines`).
#[derive(Clone, Debug, PartialEq)]
pub struct ParentRow {
    pub id: String,
    pub title: String,
    pub group: String,
    pub current: bool,
}

/// Result of picking a new parent in `U`'s fzf list.
#[derive(Clone, Debug, PartialEq)]
pub struct ParentChoice {
    /// Selected parent id; empty string means detach (standalone).
    pub to: String,
    /// True when confirmed with `→` to also edit `notify`.
    pub edit_notify: bool,
}

fn sanitize_fzf(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// Format candidates for `U`'s fzf list. Row 0 is always standalone (`-` in column 1);
/// column 1 is the id, and Tab / newlines / control chars in display fields are replaced with spaces.
pub fn parent_lines(rows: &[ParentRow], standalone_current: bool) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let standalone = t!("独立（无上层）", "Standalone (no parent)");
    let clean: Vec<(String, String, String, bool)> =
        rows.iter().map(|r| (sanitize_fzf(&r.id), sanitize_fzf(&r.title), sanitize_fzf(&r.group), r.current)).collect();
    let w = clean.iter().map(|(_, title, _, _)| title.width()).max().unwrap_or(0).max(standalone.width());
    let (b, d, off) = ("\x1b[1m", "\x1b[2m", "\x1b[0m");
    let cur_tag = t!("当前上层", "current parent");
    let mut lines = Vec::with_capacity(clean.len() + 1);
    let pad0 = " ".repeat(w.saturating_sub(standalone.width()));
    let tag0 = if standalone_current { format!("{d}{cur_tag}{off}") } else { String::new() };
    lines.push(format!("-\t{b}{standalone}{off}{pad0}  \t{tag0}"));
    for (id, title, group, current) in clean {
        let pad = " ".repeat(w.saturating_sub(title.width()));
        let mut meta = Vec::new();
        if !group.is_empty() {
            meta.push(group);
        }
        if current {
            meta.push(cur_tag.to_string());
        }
        let right = if meta.is_empty() { String::new() } else { format!("{d}{}{off}", meta.join(" · ")) };
        lines.push(format!("{id}\t{b}{title}{off}{pad}  \t{right}"));
    }
    lines
}

/// Parse `fzf --expect=right --accept-nth=1` output from `pick_parent`.
/// Maps `-` back to `""` (detach); empty selection or missing id becomes `None`.
pub fn parse_parent_pick(out: &str) -> Option<ParentChoice> {
    let (key, raw) = out.split_once('\n')?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let to = if raw == "-" { String::new() } else { raw.to_string() };
    Some(ParentChoice { to, edit_notify: key == "right" })
}

/// `U`: pick a new parent session (or standalone) with fzf. `Enter` reparents only; `→` also prompts for `notify`.
pub fn pick_parent(
    rows: &[ParentRow],
    what: &str,
    current: &str,
    standalone_current: bool,
) -> Result<Option<ParentChoice>, String> {
    let what = sanitize_fzf(what);
    let current = sanitize_fzf(current);
    let head = tr!(
        "改挂{what}的上层 · 当前:{current} · ⏎ 确定 · → 调整通知",
        "reparent {what} · current: {current} · ⏎ apply · → edit notify"
    );
    let header = format!("--header={head}");
    let args = [
        "--ansi",
        "--delimiter=\t",
        "--with-nth=2..",
        "--accept-nth=1",
        "--expect=right",
        t!("--prompt=上层 ", "--prompt=parent "),
        &header,
    ];
    let got = fzf_with(&parent_lines(rows, standalone_current), &args, &[])?;
    Ok(got.as_deref().and_then(parse_parent_pick))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_brought_back_has_its_notes_again_beside_any_written_meanwhile() {
        use aca_core::trash::{GroupRec, Item};
        let store = Store::memory();
        store.group_create("fun/x", "").unwrap();
        store.note_add("fun", "整体的想法", "").unwrap();
        let rec = |path: &str, note: &str| GroupRec {
            path: path.into(),
            order: 1,
            dir: String::new(),
            space: None,
            note: note.into(),
            mounts: Default::default(),
        };
        // The entry of an older version carries the one note a group had as text (here: fun/x's)
        let item =
            Item { id: "x1".into(), group: "fun".into(), groups: vec![rec("fun", ""), rec("fun/x", "旧版的便签")], ..Item::default() };
        store.notes_bin_group("fun", &item.id).unwrap();
        store.group_drop("fun").unwrap();
        // A fun made meanwhile got a note of its own
        store.group_create("fun", "").unwrap();
        store.note_add("fun", "新的", "").unwrap();
        let texts = |g: &str| {
            let mut v: Vec<String> = store.notes_in(g).unwrap().into_iter().map(|n| n.text).collect();
            v.sort();
            v
        };
        assert_eq!(texts("fun"), ["新的"]);
        assert!(matches!(restore(&store, &item, &[]), Outcome::Done(_)));
        assert_eq!(texts("fun"), ["整体的想法", "新的"]);
        assert_eq!(texts("fun/x"), ["旧版的便签"]);
        // Brought back once more (the first try stopped halfway): not a second copy
        restore(&store, &item, &[]);
        assert_eq!((texts("fun").len(), texts("fun/x").len()), (2, 1));
        // An entry deleted for good takes the notes deleted along with it, and no others
        store.notes_bin_group("fun/x", "x2").unwrap();
        aca_core::trash::drop_now(&store, &Item { id: "x2".into(), ..item.clone() });
        assert_eq!(store.notes().unwrap().len(), 2);
        assert_eq!(store.notes_unbin_with("x2").unwrap(), 0);
    }

    #[test]
    fn a_note_deleted_on_its_own_comes_back_and_its_group_too_if_that_went_meanwhile() {
        use aca_core::trash::Item;
        let store = Store::memory();
        store.group_create("fun", "").unwrap();
        let a = store.note_add("fun", "发版窗口\n周二", "").unwrap();
        let b = store.note_add("fun", "另一条", "").unwrap();
        store.note_bin(&a.id).unwrap();
        // `aca group rm` deletes the group's notes each on its own
        store.group_remove("fun").unwrap();
        let gone = store.notes_gone().unwrap();
        assert_eq!(gone.len(), 2);
        let item = |id: &str| Item::note(gone.iter().find(|n| n.id == id).unwrap());
        assert_eq!(item(&a.id).name(), "笔记「发版窗口」");
        assert_eq!(restore(&store, &item(&a.id), &[]), Outcome::Done("已恢复笔记「发版窗口」".into()));
        assert!(store.groups().unwrap().iter().any(|g| g.path == "fun"));
        assert_eq!(store.notes_in("fun").unwrap().into_iter().map(|n| n.id).collect::<Vec<_>>(), std::slice::from_ref(&a.id));
        // Deleted for good: only while it's still deleted
        aca_core::trash::drop_now(&store, &item(&a.id));
        assert_eq!(store.notes_in("fun").unwrap().len(), 1);
        aca_core::trash::drop_now(&store, &item(&b.id));
        assert!(store.notes_gone().unwrap().is_empty());
        assert_eq!(restore(&store, &item(&b.id), &[]), Outcome::Done("笔记「另一条」已被永久删除,无法恢复".into()));
    }

    #[test]
    fn a_batch_says_how_many_worked_and_why_the_first_failed_one_did_not() {
        let t = |s: &str| Target { name: s.into(), title: s.into(), profile: "default".into(), id: format!("id-{s}") };
        let stops = [Job::Stop { t: t("a") }, Job::Stop { t: t("b") }, Job::Stop { t: t("c") }];
        let ok = || Outcome::Done(String::new());
        let bad = |e: &str| Outcome::Failed(e.into());
        assert_eq!(many_msg(&stops, &[ok(), ok(), ok()]), "已停止 3 个");
        assert_eq!(many_msg(&stops, &[ok(), bad("停止失败:x"), bad("停止失败:y")]), "已停止 1 个 · 2 个失败:停止失败:x");
        assert_eq!(many_msg(&stops, &[bad("停止失败:x"), bad("停止失败:y"), bad("z")]), "3 个均失败:停止失败:x");
        assert_eq!(many_msg(&stops[..1], &[bad("停止失败:x")]), "停止失败:x");
        let mv = |s: &str, to: &str| Job::Move { t: t(s), from: "f".into(), to: to.into(), groups: vec![], home: String::new() };
        assert_eq!(many_msg(&[mv("a", "g"), mv("b", "g")], &[ok(), ok()]), "已将 2 个移到 g");
        assert_eq!(many_msg(&[mv("a", "g"), mv("b", "h")], &[ok(), ok()]), "已移动 2 个");
        assert_eq!(Job::Many(stops.to_vec()).doing(), "正在停止 3 个…");
        assert_eq!(named("一个很长很长很长很长很长很长的标题", 3), "「一个很长很长很长很长很长很长的标…」等 3 个");
        assert_eq!(named("a", 1), "「a」");
    }

    #[test]
    fn typed_group_names_are_tidied() {
        assert_eq!(clean_group(" fun/new thing "), Some("fun/new-thing".into()));
        assert_eq!(clean_group("/a//b/"), Some("a/b".into()));
        assert_eq!(clean_group("工作  台"), Some("工作-台".into()));
        assert_eq!(clean_group(" / "), None);
    }

    #[test]
    fn a_typed_name_is_a_group_thats_there_or_a_new_one_under_the_one_moved_out_of() {
        let groups: Vec<(String, String)> = [("fun", "/w/fun"), ("fun/manga", ""), ("Zeta", ""), ("home", "/h/")]
            .iter()
            .map(|(g, d)| (g.to_string(), d.to_string()))
            .collect();
        let new = |group: &str, dir: &str| Some(Typed::New { group: group.into(), dir: dir.into() });
        let there = |g: &str| Some(Typed::Existing(g.into()));
        let typed = |name: &str, under: &str| typed_group(name, under, &groups);
        // Bare: under the group moved out of, in a directory of that name under its directory
        assert_eq!(typed("rss", "home"), new("home/rss", "/h/rss"));
        assert_eq!(typed(" new  thing ", "fun"), new("fun/new-thing", "/w/fun/new-thing"));
        // Its parent has no directory, or there's nothing to go under: no directory
        assert_eq!(typed("x", "Zeta"), new("Zeta/x", ""));
        assert_eq!(typed("x", "fun/manga"), new("fun/manga/x", ""));
        assert_eq!(typed("x", ""), new("x", ""));
        // A / in it: the whole path from the top, wherever it's typed from
        assert_eq!(typed("fun/x", "home"), new("fun/x", "/w/fun/x"));
        assert_eq!(typed("/x", "home"), new("x", ""));
        assert_eq!(typed("a/b", "home"), new("a/b", ""));
        // A group that's there, written in any case, top level or under this one: that group, as the registry writes it
        assert_eq!(typed("zeta", "fun"), there("Zeta"));
        assert_eq!(typed("Manga", "fun"), there("fun/manga"));
        assert_eq!(typed("FUN/manga", ""), there("fun/manga"));
        assert_eq!(typed(" / ", "fun"), None);
    }

    #[test]
    fn ms_list_is_told_what_a_new_name_makes_and_tab_asks_its_directory_only_then() {
        let head = "移动「x」";
        let new = Typed::New { group: "home/rss".into(), dir: "/h/rss".into() };
        // The header: the new group's line above the usual one ("+ home/rss  新分组  /h/rss   Tab 改目录" is 39 columns)
        assert_eq!(
            typed_answer(false, Some(&new), head, 39),
            "+ \x1b[1mhome/rss\x1b[0m  新分组  \x1b[2m/h/rss\x1b[0m   Tab 改目录\n移动「x」"
        );
        // Too narrow for that: the directory on its own line
        assert_eq!(
            typed_answer(false, Some(&new), head, 38),
            "+ \x1b[1mhome/rss\x1b[0m  新分组   Tab 改目录\n  \x1b[2m/h/rss\x1b[0m\n移动「x」"
        );
        let bare = Typed::New { group: "rss".into(), dir: String::new() };
        assert_eq!(typed_answer(false, Some(&bare), head, 10), "+ \x1b[1mrss\x1b[0m  新分组   Tab 改目录\n移动「x」");
        // Tab: fzf ends with the mark and the name as typed
        assert_eq!(typed_answer(true, Some(&new), head, 80), "become:printf 'tab\\n%s' {q}");
        // Something matches, nothing typed, or the name is a group that's there: the usual header, and Tab steps as before
        for typed in [None, Some(Typed::Existing("fun".into()))] {
            assert_eq!(typed_answer(false, typed.as_ref(), head, 80), head);
            assert_eq!(typed_answer(true, typed.as_ref(), head, 80), "up");
        }
    }

    #[test]
    fn a_group_m_creates_gets_its_directory_made_and_none_is_left_when_it_cant_be() {
        let store = Store::memory();
        let root = std::env::temp_dir().join(format!("aca-ops-home-{}-{}", std::process::id(), aca_core::paths::short_id()));
        let dir = root.join("home/rss");
        let at = |p: &std::path::Path| p.to_string_lossy().into_owned();
        group_at_home(&store, "home/rss", &at(&dir)).unwrap();
        assert!(dir.is_dir());
        let default = |g: &str| store.groups().unwrap().into_iter().find(|x| x.path == g).map(|x| x.default_path);
        assert_eq!(default("home/rss"), Some(aca_core::paths::real(&at(&dir))));
        assert_eq!(default("home"), Some(String::new()));
        // The directory is another group's: no group
        assert!(group_at_home(&store, "feeds", &at(&dir)).unwrap_err().contains("home/rss"));
        assert_eq!(default("feeds"), None);
        // It can't be made (a file is in the way): no group either
        std::fs::write(root.join("file"), "").unwrap();
        assert!(group_at_home(&store, "blocked", &at(&root.join("file/sub"))).unwrap_err().starts_with("无法创建目录"));
        assert_eq!(default("blocked"), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn group_rows_show_the_name_padded_then_the_directory() {
        let row = |group: &str, dir: &str, same| GroupRow { group: group.into(), dir: dir.into(), same };
        let lines = group_lines(&[row("fun/aca", "/x/aca", true), row("w", "/x/w", false), row("空", "", false)]);
        assert_eq!(
            lines,
            [
                "fun/aca\t\x1b[1mfun/aca\x1b[0m  \t\x1b[32m/x/aca  同目录\x1b[0m",
                "w\t\x1b[1mw\x1b[0m        \t\x1b[2m/x/w\x1b[0m",
                // A Chinese character takes two columns: one space less padding
                "空\t\x1b[1m空\x1b[0m       \t",
            ]
        );
    }

    #[test]
    fn moving_takes_itself_out_first_then_lands_next_to_the_other() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        // a b S c d
        assert_eq!(moved(v("a b S c d"), "S", "b", false).unwrap(), v("a S b c d"));
        assert_eq!(moved(v("a b S c d"), "S", "a", false).unwrap(), v("S a b c d"));
        assert_eq!(moved(v("a b S c d"), "S", "c", true).unwrap(), v("a b c S d"));
        assert_eq!(moved(v("a b S c d"), "S", "d", true).unwrap(), v("a b c d S"));
        // Already there: unchanged
        assert_eq!(moved(v("a b S c d"), "S", "b", true).unwrap(), v("a b S c d"));
        assert_eq!(moved(v("a b S c d"), "S", "c", false).unwrap(), v("a b S c d"));
        assert!(moved(v("a b"), "x", "a", false).is_none());
        assert!(moved(v("a b"), "a", "x", false).is_none());
    }

    #[test]
    fn reordering_renumbers_a_group_and_leaves_other_groups_alone() {
        let store = Store::memory();
        let mk = |id: &str, group: &str, order: i64| aca_core::store::Session {
            id: id.into(),
            title: id.into(),
            tool: "shell".into(),
            group: group.into(),
            order,
            dir: "/".into(),
            created: 1,
            ..Default::default()
        };
        for s in [mk("a", "g", 5), mk("b", "g", 9), mk("c", "g", 12), mk("x", "other", 1)] {
            store.insert(&s).unwrap();
        }
        let t = Target { name: "c".into(), title: "c".into(), profile: "default".into(), id: "c".into() };
        assert_eq!(order(&store, &t, "a", false), Outcome::Done(String::new()));
        let got: Vec<(String, i64)> = ["c", "a", "b", "x"].iter().map(|id| (id.to_string(), store.get(id).unwrap().order)).collect();
        assert_eq!(got, [("c".to_string(), 1), ("a".to_string(), 2), ("b".to_string(), 3), ("x".to_string(), 1)]);
        // Not in the same group: no move
        assert_eq!(order(&store, &t, "x", false), Outcome::Failed("移动失败:已不在同一分组".into()));
    }
}

#[cfg(test)]
mod legacy_tests {
    use aca_core::store::Store;
    use aca_core::trash::*;
    use std::path::PathBuf;

    fn gone(id: &str, group: &str, archived: bool) -> Gone {
        Gone { id: id.into(), title: format!("标题{id}"), group: group.into(), archived }
    }

    fn item(id: &str, at: u64, group: &str, sessions: Vec<Gone>) -> Item {
        Item { id: id.into(), at, profile: "default".into(), group: group.into(), sessions, ..Default::default() }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aca-trash-{name}-{}-{}", std::process::id(), aca_core::paths::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn two_admins_share_it_and_only_expired_ones_are_due() {
        let dir = temp("share");
        let path = dir.join("deleted");
        let mut desk = Trash::open(Some(path.clone()));
        let mut phone = Trash::open(Some(path.clone()));
        desk.add(item("1", 100, "", vec![gone("a", "fun", false)])).unwrap();
        desk.add(item("2", 200, "work", vec![gone("b", "work", false), gone("c", "work/x", true)])).unwrap();
        phone.reload();
        assert!(phone.has("default", "a") && phone.has("default", "c") && !phone.has("work", "a"));
        assert_eq!(phone.ids().collect::<Vec<_>>(), ["a", "b", "c"]);
        // Newest deleted first; expired ones aren't listed
        assert_eq!(phone.items(150).iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["2", "1"]);
        assert_eq!(phone.items(100 + KEEP).iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["2"]);
        assert!(!phone.due(100 + KEEP - 1) && phone.due(100 + KEEP));
        assert_eq!(phone.take_due(100 + KEEP).unwrap().iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["1"]);
        desk.reload();
        assert!(!desk.has("default", "a"));
        // Restored
        desk.forget("2").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_lines_are_dropped_and_defaults_fill_in() {
        let dir = temp("bad");
        std::fs::write(
            dir.join("deleted"),
            "x\n{\"id\":\"1\",\"at\":5,\"profile\":\"default\",\"sessions\":[{\"id\":\"a\",\"title\":\"t\"}]}\n",
        )
        .unwrap();
        let t = Trash::open(Some(dir.join("deleted")));
        assert_eq!(t.items, [item("1", 5, "", vec![Gone { id: "a".into(), title: "t".into(), group: String::new(), archived: false }])]);
        // Writing back also writes only what's there
        let line = serde_json::to_string(&t.items[0]).unwrap();
        assert_eq!(line, r#"{"id":"1","at":5,"profile":"default","sessions":[{"id":"a","title":"t"}]}"#);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_old_trash_moves_over_once_its_admin_is_gone() {
        let dir = temp("legacy");
        let old = dir.join("trash");
        let store = Store::memory();
        let mk = |id: &str, archived: u64| aca_core::store::Session {
            id: id.into(),
            title: id.into(),
            tool: "shell".into(),
            group: "fun".into(),
            dir: "/".into(),
            archived,
            ..Default::default()
        };
        for (id, archived) in [("a", 9), ("b", 9), ("c", 0), ("d", 9)] {
            store.insert(&mk(id, archived)).unwrap();
        }
        // a: its interface exited; b: that interface (pid 42) is gone; c: unarchived meanwhile; d: that interface (pid 7) is still open
        std::fs::write(&old, "0\tdefault\ta\n42\tdefault\tb\n0\tdefault\tc\n7\tdefault\td\n").unwrap();
        let mut bin = Trash::default();
        legacy(&old, &mut bin, &store, |p| p == 7).unwrap();
        let moved: Vec<(&str, &str)> = bin.items.iter().map(|i| (i.sessions[0].id.as_str(), i.sessions[0].group.as_str())).collect();
        assert_eq!(moved, [("a", "fun"), ("b", "fun")]);
        assert!(bin.items.iter().all(|i| i.group.is_empty() && !i.sessions[0].archived));
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "7\tdefault\td\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropping_now_leaves_what_came_back_meanwhile() {
        // Deleting a session for good is an event: written to the events log and handed to the plugins
        crate::test_home();
        let store = Store::memory();
        let mk = |id: &str, archived: u64| aca_core::store::Session {
            id: id.into(),
            title: id.into(),
            tool: "shell".into(),
            dir: "/nowhere".into(),
            archived,
            ..Default::default()
        };
        store.insert(&mk("a", 9)).unwrap();
        store.insert(&mk("b", 0)).unwrap();
        assert_eq!(drop_now(&store, &item("1", 1, "g", vec![gone("a", "g", false), gone("b", "g", false), gone("zz", "g", false)])), 1);
        assert!(store.get("a").is_err() && store.get("b").is_ok());
    }
}
