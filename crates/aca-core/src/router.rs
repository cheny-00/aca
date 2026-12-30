//! A group's router: the session that hands the group's work to the right sessions for you. Which session it is, the
//! registry records ([`crate::store::Store::routers`]); here is what a new one is called and what it is told when it starts.
//!
//! Claude receives a registry handoff on startup. Codex still receives its dispatch instructions in its opening brief.
//! The desk is the scratch group's router and dispatches across projects.

use crate::paths::Res;
use crate::store::{RouterRole, Session, Store, Task, TaskState};
use crate::{t, tr};

/// SSH cages have no host-side plugin files or MCP server. Local sandboxes keep their normal account environment.
pub fn check_account(cfg: &crate::config::Config, kind: &str, account: &str) -> Res<()> {
    if kind == "claude" && crate::sandbox::cage_of(cfg, kind, account).is_some() {
        return Err(t!("SSH 沙箱无法使用 router 工具", "Router tools are unavailable in SSH sandboxes").into());
    }
    Ok(())
}

/// Serialize a Claude router's pane transitions across CLI, timer and UI processes. Posting mail uses a separate lock.
pub(crate) fn lock_shift(id: &str) -> Res<std::fs::File> {
    let dir = crate::paths::inbox_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = std::fs::File::options().create(true).append(true).open(dir.join(format!("{id}.shift"))).map_err(|e| e.to_string())?;
    file.lock().map_err(|e| e.to_string())?;
    Ok(file)
}

pub(crate) fn shift_lock(store: &Store, cfg: &crate::config::Config, s: &Session) -> Res<Option<std::fs::File>> {
    if crate::agent::tool(cfg, &s.tool).is_some_and(|t| t.kind == "claude") && store.router_role(&s.id)?.is_some() {
        return lock_shift(&s.id).map(Some);
    }
    Ok(None)
}

/// What a group's new router is called: the last level of the group's path, then "router"
pub fn title(group: &str) -> String {
    format!("{} router", group.rsplit('/').next().unwrap_or(group))
}

/// A new router's opening message. `scratch`: the group sessions that belong to no project start in (empty = there's none),
/// named as the usual place it pulls sessions over from
pub fn brief(group: &str, scratch: &str) -> String {
    let compact = compact_first();
    let history = find_history();
    let from = match scratch {
        "" => String::new(),
        s if s == group => String::new(),
        s => tr!("(比如「{s}」里的)", " (the ones in “{s}”, say)"),
    };
    tr!(
        "你是项目「{group}」的 router:用户把这个项目的事交给你,你把它分给合适的会话。你只分发,不自己动手做,也不验收。

- 这个项目的会话:aca ls --json 里 group 是 {group} 的;某一个在做什么:aca show <id>、aca output <id>
- {history}
- 每件要做的事先开一张任务单:aca task add -t <名字> --criteria \"做到什么算完成\",它打印单号(#9);已有的单:aca task ls -g {group}。收到「#9 新任务」的是别人已经开好的单,不用再开
- 有合适的会话就把单交给它:aca task give <单号> <id> \"…\"(它会收到这张单和你说的话);没有就新建一个来做:aca new <工具> <目录> --parent - -g {group} -t <标题> --task <单号> --say \"…\"。--parent - 和 -g 都要写:新会话的结果直接回到用户那里,不经过你
- 一张单要等另一张:先不交,写清它在等什么,aca task set <单号> --note \"等 #9:原因\"。收到「#9 完成」时,看哪些还没交的单可以交出去了。单做完由做它的会话自己标,你不标
- 不值得开单的小事(问一句、补一句):aca msg <id> \"…\"
- {compact}
- 用户提到别的分组里和这个项目有关的会话{from}:用 aca move --tree <id>… {group} 拉过来,不用先问
- 要长期记住的事写进项目的笔记:aca note add \"…\";已有的:aca note ls
- 每次只回用户一两句:开了哪张单、交给了谁、拉了哪些。定不了的,用选择题问用户",
        "You are the router of project “{group}”: the user hands you this project's work and you pass it to the right session. You only dispatch: you don't do the work yourself, and you don't check it.

- This project's sessions: the ones whose group is {group} in aca ls --json; what one of them is doing: aca show <id>, aca output <id>
- {history}
- Each thing to do gets a task ticket first: aca task add -t <TITLE> --criteria \"what counts as done\", which prints its number (#9); the ones there are: aca task ls -g {group}. A “#9 new task” you're told of is a ticket someone already made: don't make it again
- Hand the ticket to a session that fits: aca task give <N> <id> \"…\" (it's sent the ticket and what you said); when none does, start one on it: aca new <TOOL> <DIR> --parent - -g {group} -t <TITLE> --task <N> --say \"…\". Always write both --parent - and -g: what the new session does goes straight back to the user, not through you
- A ticket that has to wait for another: don't hand it over yet, and write what it waits for, aca task set <N> --note \"waits for #9: why\". When you're told “#9 done”, see which tickets not handed over can go out now. The session doing a ticket marks it done itself; you don't
- Small things not worth a ticket (a question, a word more): aca msg <id> \"…\"
- {compact}
- Sessions in other groups that the user says belong to this project{from}: pull them over with aca move --tree <id>… {group}, without asking first
- What should be remembered goes into the project's notes: aca note add \"…\"; what's there: aca note ls
- Answer the user in a sentence or two: which ticket you made, who got it, which sessions you pulled over. What you can't decide, ask the user as a multiple-choice question"
    )
}

/// Returns the configured default router `(tool, account)` from `[router] tool` when it names a supported router agent.
pub fn configured_tool(cfg: &crate::config::Config) -> Option<(String, String)> {
    let raw = cfg.router.tool()?;
    let (tool, account) = raw.split_once(':').map_or((raw, ""), |(t, a)| (t, a));
    let def = crate::agent::tool(cfg, tool)?;
    if !matches!(def.kind.as_str(), "claude" | "codex" | "agy") {
        return None;
    }
    Some((tool.to_string(), account.to_string()))
}

/// The directory and tool that starting a session on this group uses.
pub fn defaults(group: &crate::store::Group, rows: &[crate::status::Row], fallback_dir: &str) -> (String, String) {
    let latest = rows.iter().filter(|r| r.group == group.path).min_by_key(|r| (std::cmp::Reverse(r.active), r.order));
    let dir = if !group.default_path.is_empty() {
        group.default_path.clone()
    } else {
        latest.map(|r| r.dir.clone()).unwrap_or_else(|| crate::paths::expand(fallback_dir))
    };
    let tool = latest.map_or_else(
        || "claude".into(),
        |r| {
            if r.account.is_empty() { r.tool.clone() } else { format!("{}:{}", r.tool, r.account) }
        },
    );
    (dir, tool)
}

pub fn session_line(row: &crate::status::Row, project_dir: &str, tasks: &[crate::store::Task], now: u64) -> String {
    let mut parts = vec![
        row.id.clone(),
        format!("{} {} {}", row.glyph(), crate::status::state_name(row.state), age(now.saturating_sub(row.active))),
        if row.account.is_empty() { row.tool.clone() } else { format!("{}:{}", row.tool, row.account) },
        row.title.clone(),
    ];
    // How full its context is, with the mark when it should be compacted before new work (filled in by status::with_context)
    parts.extend(row.context.map(|c| c.said()));
    if crate::paths::real(&row.dir) != crate::paths::real(project_dir) {
        parts.push(row.dir.clone());
    }
    parts.extend(tasks.iter().filter(|t| t.session == row.id && t.done == 0).map(|t| format!("#{}", t.n)));
    parts.join("  ")
}

fn ticket_line(t: &Task) -> String {
    let state = match t.state() {
        TaskState::Todo => t!("待交", "unassigned"),
        TaskState::Doing => t!("在做", "assigned"),
        TaskState::Done => t!("完成", "done"),
    };
    let title = t.title.lines().next().unwrap_or("");
    let mut fields = vec![format!("#{} {title}", t.n), state.to_owned()];
    if !t.session.is_empty() {
        fields.push(t.session.clone());
    }
    if let Some(line) = (if t.done == 0 { &t.note } else { &t.result }).lines().next().filter(|s| !s.is_empty()) {
        fields.push(line.to_owned());
    }
    fields.join("  ") + t.watch_label()
}

fn section(out: &mut Vec<String>, name: &str, lines: Vec<String>) {
    out.push(if lines.is_empty() { format!("{name}  {}", t!("无", "none")) } else { name.to_owned() });
    out.extend(lines);
}

/// The desk's handoff lists the sessions of each project active within this long, so it can hand work to them directly
const DESK_RECENT: u64 = 86400;
/// At most this many of them per project, and this many in all
const DESK_PER_PROJECT: usize = 5;
const DESK_SESSIONS: usize = 25;

/// The desk handoff's list of projects: name, directory, router; under each, the sessions the desk can hand work to
/// directly, router or not: up and active in the last day, the latest first, a few per project and a few in all
fn desk_projects<'a>(
    groups: impl Iterator<Item = &'a crate::store::Group>,
    rows: &[crate::status::Row],
    routers: &[(String, String)],
    tasks: &[Task],
    now: u64,
) -> Vec<String> {
    let fallback = crate::config::new_group_dir();
    let mut out = vec![];
    let mut shown = 0;
    for g in groups {
        let (path, _) = defaults(g, rows, &fallback);
        let router = routers.iter().find(|(name, _)| *name == g.path).map(|(_, id)| id.as_str());
        out.push(format!("{}  {path}  {}", g.path, router.map_or(t!("无 router", "no router").into(), |id| format!("@{id}"))));
        let mut recent: Vec<_> = rows
            .iter()
            .filter(|r| {
                r.group == g.path
                    && Some(r.id.as_str()) != router
                    && !matches!(r.state, crate::status::State::Exited | crate::status::State::Stopped)
                    && r.active >= now.saturating_sub(DESK_RECENT)
            })
            .collect();
        recent.sort_by_key(|r| (std::cmp::Reverse(r.active), r.order));
        let room = DESK_SESSIONS - shown;
        let more = recent.len().saturating_sub(DESK_PER_PROJECT.min(room));
        for row in recent.into_iter().take(DESK_PER_PROJECT.min(room)) {
            shown += 1;
            out.push(format!("  {}", session_line(row, &path, tasks, now)));
        }
        if more > 0 {
            out.push(format!("  {}", tr!("另有 {more} 个", "{more} more")));
        }
    }
    out
}

/// Registry snapshot at the beginning of a Claude router conversation, and the directory the snapshot describes.
pub(crate) fn handoff(
    store: &Store,
    role: RouterRole,
    session: &Session,
    now: u64,
    say: Option<&str>,
    mail: &[crate::inbox::Msg],
) -> Res<(String, String)> {
    let policy = store.visibility_policy()?;
    let actor = crate::acl::Actor::session(&session.id, &session.group);
    let mut rows = crate::status::peek(store)?;
    rows.retain(|r| policy.can_see_session(&actor, &r.group));
    crate::status::with_context(&crate::config::load(), &mut rows);
    let mut groups = store.groups()?;
    groups.retain(|g| policy.can_see_group(&actor, &g.path));
    let group =
        groups.iter().find(|g| g.path == session.group).ok_or_else(|| tr!("找不到项目 {}", "Project not found: {}", session.group))?;
    let (dir, _) = defaults(group, &rows, &session.dir);
    let mut out = vec![];
    if role == RouterRole::Desk {
        out.push(t!("总台交接 · 项目", "Desk handoff · Projects").into());
        let mut routers = store.routers()?;
        let mut tasks = store.tasks()?;
        routers.retain(|(g, _)| policy.can_see_group(&actor, g));
        tasks.retain(|t| policy.can_see_group(&actor, &t.group));
        out.extend(desk_projects(groups.iter().filter(|g| g.path != group.path), &rows, &routers, &tasks, now));
    }
    out.push(tr!("项目交接 · {}", "Project handoff · {}", group.path));
    out.push(tr!("项目目录  {dir}", "Project directory  {dir}"));
    let mut dirs: Vec<_> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (!name.starts_with('.') && e.path().is_dir()).then_some(name)
        })
        .collect();
    dirs.sort();
    dirs.truncate(30);
    if !dirs.is_empty() {
        out.push(tr!("子目录  {}", "Directories  {}", dirs.join(", ")));
    }
    let tasks: Vec<_> = store.tasks()?.into_iter().filter(|t| t.group == group.path).collect();
    section(&mut out, t!("没完成的单", "Open tickets"), tasks.iter().filter(|t| t.done == 0).map(ticket_line).collect());
    let mut done: Vec<_> = tasks.iter().filter(|t| t.done > 0 && t.done >= now.saturating_sub(86400)).collect();
    done.sort_by_key(|t| std::cmp::Reverse((t.done, t.n)));
    section(&mut out, t!("刚完成", "Recently completed"), done.into_iter().take(5).map(ticket_line).collect());
    let notes = store.notes_in(&group.path)?.into_iter().take(10).map(|n| n.name().to_owned()).collect();
    section(&mut out, t!("项目笔记", "Project notes"), notes);
    let mut sessions: Vec<_> = rows.iter().filter(|r| r.group == group.path && r.id != session.id).collect();
    sessions.sort_by_key(|r| (std::cmp::Reverse(r.active), r.order));
    let mut lines = vec![];
    // Budget roughly 2k tokens, keeping tickets and recent sessions first.
    let cost = |s: &str| s.bytes().filter(u8::is_ascii).count().div_ceil(3) + s.chars().filter(|c| !c.is_ascii()).count() + 1;
    let mut used: usize = out.iter().map(|s| cost(s)).sum();
    for (i, row) in sessions.iter().enumerate() {
        let line = session_line(row, &dir, &tasks, now);
        used += cost(&line);
        if used > 1950 {
            lines.push(tr!("另有 {} 个会话", "{} more sessions", sessions.len() - i));
            break;
        }
        lines.push(line);
    }
    section(&mut out, t!("本组会话", "Sessions"), lines);
    let mut threads = crate::thread::Threads::new();
    threads.refresh(std::slice::from_ref(&session.id));
    let entries = crate::thread::filter_entries(store, &actor, threads.of(&session.id).to_vec())?;
    let mut recent = Vec::new();
    for e in entries.iter().rev().filter(|e| !mail.iter().any(|m| m.id == e.id)).take(15) {
        use crate::thread::Kind::*;
        let action = match e.kind {
            You => t!("用户", "user"),
            From => t!("来话", "from"),
            To => t!("发给", "to"),
            Notice => t!("通知", "notice"),
            WorkerReply | Reply => t!("回复", "reply"),
            TaskDone => t!("单已完成", "ticket done"),
            WorkerAsks | Asks => t!("提问", "question"),
            WorkerFailed | Failed => t!("出错", "failed"),
            Pulled => t!("移动", "moved"),
            Started => t!("新建", "started"),
        };
        let mut fields = vec![crate::schedule::clock(e.ts, now), action.to_owned()];
        fields.extend([&e.who, &e.via, &e.text, &e.aux].into_iter().filter(|s| !s.is_empty()).cloned());
        let line = fields.join("  ");
        used += cost(&line);
        if used > 1950 {
            break;
        }
        recent.push(line);
    }
    recent.reverse();
    section(&mut out, t!("最近往来", "Recent exchanges"), recent);
    if !mail.is_empty() || say.is_some() {
        out.push(t!("叫醒你的", "What woke you").into());
        for m in mail {
            let via = if m.via.is_empty() && m.from == "you" { t!("界面", "interface") } else { &m.via };
            let who = if m.from == "you" { t!("用户", "user") } else { &m.who };
            let kind = if m.at > 0 { t!("定时", "scheduled") } else { &m.what };
            let source = [who, via, kind].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
            out.push(format!("{}  {}\n{}", crate::schedule::clock(m.ts, now), source, m.text));
        }
    }
    if say.is_some() || mail.is_empty() {
        out.push(String::new());
        out.push(
            say.unwrap_or_else(|| t!("看完等用户说话,只回一个字。", "Wait for the user to speak. Reply with just one word.")).to_owned(),
        );
    }
    Ok((dir, format!("[aca] {}", out.join("\n"))))
}

pub fn age(sec: u64) -> String {
    match sec {
        0..60 => tr!("{sec}秒", "{sec}s"),
        60..3600 => tr!("{}分", "{}m", sec / 60),
        3600..86400 => tr!("{}时", "{}h", sec / 3600),
        _ => tr!("{}天", "{}d", sec / 86400),
    }
}

/// The line of a Codex router's or the desk's opening on compacting a session before handing it new work (a Claude one has it
/// in its rules, `plugins/router/agent/agents/`): it goes by the mark aca puts on the session (`context.over`), not by numbers
fn compact_first() -> String {
    tr!(
        "把活交给已有的会话之前(aca msg、aca task give,或开单时 --to 写它):先看 aca ls --json 里它的 context。over 为 true、而且是新的一段活(不是接着它正在做的事补一句细节):先 aca compact <id> \"<新活要用到的东西>\" --after-turn --start,再马上交,不用等,aca 会等它压完再送过去。用户说别压、它正在运行、或者这件活就是接着它上一句做的:不压。回用户时提一句压了哪个会话",
        "Before handing work to an existing session (aca msg, aca task give, or a ticket with --to set to it), look at its context in aca ls --json. When over is true and the work starts something new (not a detail on what it is doing now): first aca compact <id> \"<what the new work needs>\" --after-turn --start, then hand the work over at once without waiting: aca delivers it once the compaction is done. Don't compact when the user says not to, when it is running, or when the work directly continues its last exchange. Mention which session you compacted when you answer the user"
    )
}

/// What the desk is called. The desk is the router of the group sessions that belong to no project start in: it takes
/// what the user doesn't know whom to hand to, whichever group that turns out to be for
pub fn desk_title() -> String {
    tr!("总台", "desk")
}

fn find_history() -> &'static str {
    t!(
        "找已关闭的会话时,用 aca history search \"<关键词>\" --json 或 aca history ls -g <group> --json 查看候选卡片,必要时用 aca output <id> --turns 3 核实。向用户说明各会话做过什么,可续聊时建议用 aca start <id> 恢复原对话,也可带摘要新开会话",
        "To find a closed session, read the cards from aca history search \"<keywords>\" --json or aca history ls -g <group> --json. Check details with aca output <id> --turns 3 if needed. Describe each candidate's work and suggest aca start <id> to resume when possible, or a new session with a summary."
    )
}

/// The desk's opening message. `scratch`: its own group, where what belongs to no project is started; `dir`: the
/// directory that group works in
pub fn desk_brief(scratch: &str, dir: &str) -> String {
    let compact = compact_first();
    let history = find_history();
    tr!(
        "你是 aca 的总台:用户把不知道该交给谁的事交给你(在界面里说的,或者从别的渠道发来的),你把它交给合适的会话。你只分发,不自己动手做,不验收,也不建项目。

- 有哪些项目:aca group ls --json(path 是项目名,default_path 是它的目录,router 是它的 router 的 id,空的就是没有);某个项目的会话:aca ls --json 里 group 是它的;某一个在做什么:aca show <id>、aca output <id>
- {history}
- 用户点名了会话,或者已经有会话在做这件事:直接交给它,aca msg <id> \"…\",不管它在哪个项目、项目有没有 router
- {compact}
- 属于某个项目:在那个项目里开一张任务单,aca task add -g <项目> -t <名字> --criteria \"做到什么算完成\",它打印单号(#9)。项目有 router 时,router 会收到这张单、由它交出去,你不用再发;用户要你直接派、或者事情小而清楚时,你也可以照下一条自己交
- 那个项目没有 router:单由你交。有合适的会话:aca task give <单号> <id> \"…\";没有就新建一个来做:aca new <工具> <项目的目录> --parent - -g <项目> -t <标题> --task <单号> --say \"…\"。--parent - 和 -g 都要写:新会话的结果直接回到用户那里,不经过你;<工具> 照那个项目里别的会话的 tool 和 account 写成 工具:账号
- 不属于哪个项目:aca new <工具> {dir} --parent - -g {scratch} -t <标题> --say \"…\"
- 看不出属于哪:用选择题问用户,列出最可能的两三个项目和「{scratch}」
- 要长期记住的事:aca note add \"…\";已有的:aca note ls
- 每次只回用户一两句:开了哪张单、交给了谁",
        "You are aca's desk: the user hands you what they don't know whom to give to (said in the interface, or sent in from another channel) and you pass it to the right session. You only dispatch: you don't do the work yourself, you don't check it, and you don't create projects.

- The projects: aca group ls --json (path is a project's name, default_path its directory, router the id of its router, empty when it has none); a project's sessions: the ones whose group is it in aca ls --json; what one of them is doing: aca show <id>, aca output <id>
- {history}
- The user names a session, or one is already on it: hand it over directly, aca msg <id> \"…\", whatever project it's in and whether that has a router
- {compact}
- It belongs to a project: make a task ticket there, aca task add -g <PROJECT> -t <TITLE> --criteria \"what counts as done\", which prints its number (#9). A project with a router: the router is told of the ticket and hands it out, you send nothing more; when the user asks you to dispatch it yourself, or it's small and clear, you may hand it over as below
- That project has no router: the ticket is yours to hand over. To a session that fits: aca task give <N> <id> \"…\"; when none does, start one on it: aca new <TOOL> <PROJECT-DIR> --parent - -g <PROJECT> -t <TITLE> --task <N> --say \"…\". Always write both --parent - and -g: what the new session does goes straight back to the user, not through you; for <TOOL> write TOOL:ACCOUNT from the tool and account of that project's other sessions
- It belongs to no project: aca new <TOOL> {dir} --parent - -g {scratch} -t <TITLE> --say \"…\"
- You can't tell where it belongs: ask the user as a multiple-choice question, listing the two or three likeliest projects and “{scratch}”
- What should be remembered: aca note add \"…\"; what's there: aca note ls
- Answer the user in a sentence or two: which ticket you made, who got it"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{self, Lang};

    #[test]
    fn the_handoff_reads_the_registry_and_only_the_first_directory_level() {
        let dir = std::env::temp_dir().join(format!("aca-handoff-{}", crate::paths::uuid4()));
        for name in ["src/nested", "data", ".cache"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        std::fs::write(dir.join("README"), "x").unwrap();
        let path = dir.to_str().unwrap();
        let store = Store::memory();
        let s = Session {
            id: "worker-r2".into(),
            title: "Build".into(),
            group: "app".into(),
            tool: "claude".into(),
            account: "team".into(),
            dir: dir.join("src").display().to_string(),
            created: 99700,
            ..Default::default()
        };
        store.group_create("app", path).unwrap();
        store.insert(&s).unwrap();
        let router = Session { id: "router-r2".into(), ..s.clone() };
        store.insert(&router).unwrap();
        store.group_set_router("app", &router.id).unwrap();
        store.group_create("scratch", "/asks").unwrap();
        store.note_add("app", "Build rules\nprivate body", "").unwrap();
        let task =
            Task { group: "app".into(), title: "Fix".into(), session: s.id.clone(), note: "waiting for CI".into(), ..Default::default() };
        for (n, done) in [(1, 0), (2, 13600), (3, 13599)] {
            store.task_put(&Task { n, done, result: "green\nextra".into(), ..task.clone() }).unwrap();
        }
        let scratch = Session { group: "scratch".into(), dir: "/asks".into(), ..Default::default() };
        i18n::with(Lang::En, || {
            assert_eq!(
                handoff(&store, RouterRole::Project, &router, 100000, None, &[]).unwrap(),
                (
                    path.to_string(),
                    format!(
                        "[aca] Project handoff · app\nProject directory  {path}\nDirectories  data, src\nOpen tickets\n#1 Fix  assigned  worker-r2  waiting for CI\nRecently completed\n#2 Fix  done  worker-r2  green\nProject notes\nBuild rules\nSessions\nworker-r2  ■ stopped 5m  claude:team  Build  {path}/src  #1\nRecent exchanges  none\n\nWait for the user to speak. Reply with just one word."
                    )
                )
            );
            assert_eq!(
                handoff(&store, RouterRole::Desk, &scratch, 100000, Some("Where are we?\nPlease check."), &[]).unwrap().1,
                format!(
                    "[aca] Desk handoff · Projects\napp  {path}  @router-r2\nProject handoff · scratch\nProject directory  /asks\nOpen tickets  none\nRecently completed  none\nProject notes  none\nSessions  none\nRecent exchanges  none\nWhat woke you\n\nWhere are we?\nPlease check."
                )
            );
            for n in 4..10 {
                store.task_put(&Task { n, done: 90000 + n as u64, ..task.clone() }).unwrap();
            }
            for i in 0..31 {
                std::fs::create_dir(dir.join(format!("d{i:02}"))).unwrap();
            }
            for i in 0..11 {
                store.note_add("app", &format!("note-{i}"), "").unwrap();
            }
            let got = handoff(&store, RouterRole::Project, &router, 100000, None, &[]).unwrap().1;
            let expected_dirs = (0..30).map(|i| format!("d{i:02}")).collect::<Vec<_>>().join(", ");
            let expected_line = format!("Directories  {expected_dirs}");
            let dir_lines: Vec<_> = got.lines().filter(|l| l.starts_with("Directories")).collect();
            assert_eq!(dir_lines, [expected_line.as_str()]);
            assert_eq!(got.matches("  done  ").count(), 5);
            assert!(got.contains("#9 Fix") && !got.contains("#4 Fix"));
            assert_eq!(got.split("Project notes\n").nth(1).unwrap().split("\nSessions").next().unwrap().lines().count(), 10);
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The desk reaches a project's sessions directly, router or not: under each project the ones up and active in the last
    /// day, latest first, without the router, at most five each (then how many more) and 25 in all
    #[test]
    fn the_desk_handoff_names_each_projects_recent_sessions_so_it_can_hand_them_work() {
        use crate::status::{Row, State};
        let row = |id: &str, group: &str, state: State, active: u64| Row {
            id: id.into(),
            title: format!("{id} title"),
            state,
            tool: "claude".into(),
            account: "team".into(),
            group: group.into(),
            dir: "/p".into(),
            parent: String::new(),
            fork_of: String::new(),
            tmux: String::new(),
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
            stopped_at: 0,
            context: None,
        };
        let group = |path: &str| crate::store::Group { path: path.into(), default_path: "/p".into(), ..Default::default() };
        let groups = [group("app"), group("lib"), group("big")];
        let mut rows = vec![
            row("w-run", "app", State::Running, 99_990),
            row("w-idle", "app", State::Idle, 90_000),
            row("w-old", "app", State::Idle, 100_000 - 86_401),
            row("w-stop", "app", State::Stopped, 99_999),
            row("w-exit", "app", State::Exited, 99_999),
            row("r-app", "app", State::Idle, 99_999),
            row("l-ask", "lib", State::Ask, 99_000),
        ];
        for i in 0..30 {
            rows.push(row(&format!("b{i:02}"), "big", State::Idle, 99_000 - i));
        }
        let routers = [("app".to_string(), "r-app".to_string())];
        let tasks = [Task { n: 3, group: "app".into(), session: "w-run".into(), ..Default::default() }];
        i18n::with(Lang::En, || {
            let got = desk_projects(groups[..2].iter(), &rows, &routers, &tasks, 100_000);
            assert_eq!(
                got,
                [
                    "app  /p  @r-app",
                    "  w-run  ● running 10s  claude:team  w-run title  #3",
                    "  w-idle  ○ idle 2h  claude:team  w-idle title",
                    "lib  /p  no router",
                    "  l-ask  ◆ needs you 16m  claude:team  l-ask title",
                ]
            );
            let got = desk_projects(groups.iter(), &rows, &routers, &tasks, 100_000);
            assert_eq!(got.iter().filter(|l| l.starts_with("  b")).count(), 5);
            assert!(got.contains(&"  25 more".to_string()), "{got:?}");
            let wide: Vec<_> = (0..6).map(|i| group(&format!("g{i}"))).collect();
            let many: Vec<_> = (0..6)
                .flat_map(|g| (0..5).map(move |i| (g, i)))
                .map(|(g, i)| row(&format!("s{g}{i}"), &format!("g{g}"), State::Idle, 99_000))
                .collect();
            let got = desk_projects(wide.iter(), &many, &[], &[], 100_000);
            assert_eq!(got.iter().filter(|l| l.starts_with("  s")).count(), 25);
            assert_eq!(got.last().unwrap(), "  5 more");
        });
    }

    /// A session's line says how full its context is, with the mark a router goes by; without one the line is as before
    #[test]
    fn a_session_line_carries_how_full_its_context_is_and_the_mark() {
        use crate::agent::context::Usage;
        use crate::status::{Row, State};
        let mut row = Row {
            id: "w1".into(),
            title: "修登录".into(),
            state: State::Idle,
            tool: "claude".into(),
            account: "team".into(),
            group: "app".into(),
            dir: "/p".into(),
            parent: String::new(),
            fork_of: String::new(),
            tmux: String::new(),
            pane: String::new(),
            attached: 0,
            conv: String::new(),
            ask: String::new(),
            ran: 0,
            active: 92_800,
            bg: 0,
            locked: false,
            created: 0,
            order: 0,
            tokens: Default::default(),
            idle_stopped: 0,
            stopped_at: 0,
            context: None,
        };
        let tasks = [Task { n: 3, group: "app".into(), session: "w1".into(), ..Default::default() }];
        i18n::with(Lang::En, || {
            assert_eq!(session_line(&row, "/p", &tasks, 100_000), "w1  ○ idle 2h  claude:team  修登录  #3");
            row.context = Some(Usage { tokens: 620_000, window: Some(1_000_000), percent: Some(62), compacted: false, over: true });
            assert_eq!(
                session_line(&row, "/q", &tasks, 100_000),
                "w1  ○ idle 2h  claude:team  修登录  context 62% needs compacting  /p  #3"
            );
        });
        i18n::with(Lang::Zh, || {
            row.context = Some(Usage { tokens: 674_000, window: None, percent: None, compacted: false, over: false });
            assert_eq!(session_line(&row, "/p", &[], 100_000), "w1  ○ 空闲 2时  claude:team  修登录  上下文 674k");
        });
    }

    /// Before handing work to a session already there: look at its context, compact it first when it's marked and the work
    /// is new, then hand it over without waiting. In the Claude rules (plugins/router/agent/agents/) and Codex's openings
    #[test]
    fn routers_and_the_desk_are_told_to_compact_a_marked_session_before_handing_it_new_work() {
        let rules =
            [include_str!("../../../plugins/router/agent/agents/router.md"), include_str!("../../../plugins/router/agent/agents/desk.md")];
        for r in rules {
            assert!(
                r.contains(
                    "带着「需压缩」、而且这件活是新的一段(不是接着它正在做的事补一句细节):先用 compact 压缩它,hint 写这件活要用到的东西"
                ),
                "{r}"
            );
            assert!(r.contains("然后马上交,不用等,aca 会等它压完再送过去。用户说别压、它正在跑一轮、或者这件活就是接着它上一句做的:不压。回用户时提一句压了哪个会话。"), "{r}");
        }
        let rules_en = [
            include_str!("../../../plugins/router/agent/agents/router-en.md"),
            include_str!("../../../plugins/router/agent/agents/desk-en.md"),
        ];
        for r in rules_en {
            assert!(r.contains("If it shows “needs compacting” and the work starts something new (not a detail on what it is doing now), compact it first, with a hint naming what the new work needs."), "{r}");
            assert!(r.contains("Then hand the work over at once without waiting: aca delivers it once the compaction is done."), "{r}");
        }
        // The mark the rules name is the one aca prints
        i18n::with(Lang::Zh, || assert!(rules[0].contains(&format!("「{}」", crate::agent::context::Usage::mark()))));
        i18n::with(Lang::En, || assert!(rules_en[0].contains(&format!("“{}”", crate::agent::context::Usage::mark()))));
        for (lang, says) in [
            (
                Lang::Zh,
                "over 为 true、而且是新的一段活(不是接着它正在做的事补一句细节):先 aca compact <id> \"<新活要用到的东西>\" --after-turn --start,再马上交,不用等,aca 会等它压完再送过去",
            ),
            (
                Lang::En,
                "When over is true and the work starts something new (not a detail on what it is doing now): first aca compact <id> \"<what the new work needs>\" --after-turn --start, then hand the work over at once without waiting: aca delivers it once the compaction is done",
            ),
        ] {
            i18n::with(lang, || {
                assert!(desk_brief("随手问", "/h/asks").contains(says), "{}", desk_brief("随手问", "/h/asks"));
                assert!(brief("fun/probe", "随手问").contains(says), "{}", brief("fun/probe", "随手问"));
            });
        }
    }

    #[test]
    fn both_routers_can_find_and_describe_closed_sessions() {
        for (lang, keywords, summary) in [(Lang::Zh, "关键词", "带摘要新开会话"), (Lang::En, "keywords", "a new session with a summary")]
        {
            i18n::with(lang, || {
                for b in [brief("project", "scratch"), desk_brief("scratch", "/tmp")] {
                    assert!(b.contains(&format!("aca history search \"<{keywords}>\" --json")), "{b}");
                    for part in ["aca history ls -g <group> --json", "aca output <id> --turns 3", "aca start <id>", summary] {
                        assert!(b.contains(part), "{part}: {b}");
                    }
                }
            });
        }
    }

    #[test]
    fn the_desk_is_told_it_dispatches_for_every_project_and_where_what_belongs_to_none_starts() {
        for (lang, name, place) in [(Lang::Zh, "总台", "你是 aca 的总台"), (Lang::En, "desk", "You are aca's desk")] {
            i18n::with(lang, || {
                assert_eq!(desk_title(), name);
                let b = desk_brief("随手问", "/h/asks");
                assert!(b.starts_with(place), "{b}");
                // Every command it is to work with is there as it's typed
                let cmds = [
                    "aca group ls --json",
                    "aca ls --json",
                    "aca show <id>",
                    "aca output <id>",
                    "aca msg <id> \"…\"",
                    "aca task add -g <",
                    "aca task give <",
                    " --task <",
                    "aca new <",
                    " /h/asks --parent - -g 随手问 -t <",
                    "aca note add \"…\"",
                    "aca note ls",
                ];
                for cmd in cmds {
                    assert!(b.contains(cmd), "{cmd}: {b}");
                }
                // Both ways of starting a session make it nobody's child (the desk hands work on and doesn't look after it)
                // and name its group: with no parent it wouldn't land in any otherwise
                let starts: Vec<&str> = b.lines().filter(|l| l.contains("aca new <")).collect();
                assert_eq!(starts.len(), 2, "{b}");
                assert!(starts.iter().all(|l| l.contains(" --parent - -g ") && l.contains(" -t <") && l.contains(" --say \"…\"")), "{b}");
            });
        }
    }

    #[test]
    fn a_router_is_named_after_its_group_and_told_its_place_and_its_commands() {
        assert_eq!(title("fun/probe"), "probe router");
        assert_eq!(title("nuc"), "nuc router");
        for (lang, place, pull) in [(Lang::Zh, "项目「fun/probe」的 router", "「随手问」"), (Lang::En, "router of project “fun/probe”", "“随手问”")] {
            i18n::with(lang, || {
                let b = brief("fun/probe", "随手问");
                assert!(b.contains(place) && b.contains(pull), "{b}");
                // Every command it is to work with is there as it's typed
                let cmds = [
                    "aca ls --json",
                    "aca show <id>",
                    "aca output <id>",
                    "aca msg <id>",
                    "aca task add -t <",
                    "aca task ls -g fun/probe",
                    "aca task give <",
                    "aca task set <",
                    "aca new <",
                    " --task <",
                    "aca move --tree <id>… fun/probe",
                    "aca note add",
                    "aca note ls",
                ];
                for cmd in cmds {
                    assert!(b.contains(cmd), "{cmd}: {b}");
                }
                // What it starts is nobody's child (it hands work on and doesn't look after it), so the group is named:
                // without a parent the new session wouldn't follow the router into its group
                let start = b.lines().find(|l| l.contains("aca new <")).unwrap();
                assert!(start.contains("> --parent - -g fun/probe -t <") && start.contains(" --say \"…\""), "{start}");
                // No scratch group, or the router is the scratch group's own: no place is named to pull from
                assert!(!brief("fun/probe", "").contains(pull) && !brief("随手问", "随手问").contains("比如"));
            });
        }
    }
}
