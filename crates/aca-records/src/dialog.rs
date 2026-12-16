//! The text version of a conversation: what both sides said, reports handed back by subagents, and at the end the files it
//! changed, extracted from a conversation record that easily runs to tens of MB (mostly tool output).
//!
//! `aca output <id> --turns N` prints the last N turns; `aca output <id> --file` writes all of it to
//! `~/.local/state/aca/ui/handoff/<conversation id>.md` (ones older than 30 days are deleted along the way), the same file the
//! interface's `H` hands a new session. Both start with one line on where the session is now (state, agent, directory,
//! branch), so the reference `B` copies carries nothing that goes stale.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;

use aca_core::config::Config;
use aca_core::store;
use aca_core::{t, tr};

use crate::agent::Agent;
use crate::transcript::{is_plain_name, verify_file_within};
use crate::workdir::Where;

/// How long text versions are kept
const KEEP: Duration = Duration::from_secs(30 * 86400);

#[derive(Clone, Debug, PartialEq)]
enum Who {
    User,
    Agent,
    /// The summary written when compacting the context (the earlier conversation compressed into it)
    Summary,
    /// A report handed back by a subagent; the field is the description written when sending it out
    Sub(String),
    /// A message another Claude session sent it natively (`SendMessage`); the field is the sender's name. Antigravity: a
    /// message from another of its conversations (the one that started it as a subagent, say), named by that id's first 8
    Peer(String),
    /// A reminder it set itself coming due (Antigravity's `schedule`): what it wrote then for itself to do
    Timer,
}

/// One passage: who said it, when (seconds, 0 = unknown), what was said
#[derive(Debug, PartialEq)]
struct Said {
    who: Who,
    at: i64,
    text: String,
}

/// A file it changed: path, time of the last change, whether it was deleted (moved away counts as deleted)
#[derive(Debug, PartialEq)]
struct Touched {
    path: String,
    at: i64,
    gone: bool,
}

/// What's extracted from the conversation record
#[derive(Debug, Default, PartialEq)]
pub struct Dialog {
    said: Vec<Said>,
    files: Vec<Touched>,
}

impl Dialog {
    /// Consecutive passages from the same side merge into one (Claude records one reply as several lines, one per content
    /// block); summaries and subagent reports stay separate
    fn say(&mut self, s: Option<Said>) {
        let Some(s) = s else { return };
        match self.said.last_mut() {
            Some(last) if last.who == s.who && matches!(s.who, Who::User | Who::Agent) => {
                last.text.push_str("\n\n");
                last.text.push_str(&s.text);
            }
            _ => self.said.push(s),
        }
    }

    /// Keep only the last change of each file (a subagent's record is read after its parent's, so an older change can come
    /// later)
    fn touch(&mut self, path: &str, at: i64, gone: bool) {
        if path.is_empty() || self.files.iter().any(|f| f.path == path && f.at > at) {
            return;
        }
        self.files.retain(|f| f.path != path);
        self.files.push(Touched { path: path.to_string(), at, gone });
    }
}

/// Conversation record → what was said (in order) and the files changed (by time of last change)
pub fn dialog(log: &Path, agent: Agent) -> Result<Dialog, String> {
    parse_dialog(log, agent, true)
}

/// Conversation record → only what was said (in order), without reading sibling subagent edit logs.
pub fn dialog_turns_only(log: &Path, agent: Agent) -> Result<Dialog, String> {
    parse_dialog(log, agent, false)
}

fn parse_dialog(log: &Path, agent: Agent, scan_subagents: bool) -> Result<Dialog, String> {
    let mut d = Dialog::default();
    if agent == Agent::Codex {
        each_line(log, |v| codex_line(v, &mut d))?;
    } else if agent == Agent::Agy {
        agy_dialog(log, &mut d)?;
    } else {
        let mut agents = HashMap::new();
        each_line(log, |v| claude_line(v, &mut d, &mut agents))?;
        if scan_subagents {
            // Subagents' own records are under <conversation id>/subagents/; only look at which files they changed
            let subs = log.canonicalize().unwrap_or_else(|_| log.to_owned()).with_extension("").join("subagents");
            for f in subs
                .canonicalize()
                .ok()
                .filter(|p| p == &subs)
                .and_then(|p| std::fs::read_dir(p).ok())
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
            {
                if let Ok(path) = verify_file_within(&f, &subs) {
                    let _ = each_line(&path, |v| claude_edits(v, &mut d));
                }
            }
        }
    }
    if d.said.is_empty() {
        return Err(t!("对话记录为空", "nothing has been said in the conversation yet").into());
    }
    d.files.sort_by_key(|f| f.at);
    Ok(d)
}

fn each_line(p: &Path, mut f: impl FnMut(&Value)) -> Result<(), String> {
    scan_lines(p, false, |v| {
        f(v);
        ControlFlow::Continue(())
    })
    .map(drop)
}

fn scan_lines(p: &Path, strict: bool, mut f: impl FnMut(&Value) -> ControlFlow<()>) -> Result<ControlFlow<()>, String> {
    let read_error = |e| tr!("无法读取对话记录({e})", "can't read the conversation record ({e})");
    let file = std::fs::File::open(p).map_err(read_error)?;
    for line in BufReader::new(file).split(b'\n') {
        let line = match line {
            Ok(line) => line,
            Err(e) if strict => return Err(read_error(e)),
            Err(_) => break,
        };
        match serde_json::from_slice::<Value>(&line) {
            Ok(v) if f(&v).is_break() => return Ok(ControlFlow::Break(())),
            Ok(_) => {}
            Err(_) if strict && !line.iter().all(u8::is_ascii_whitespace) => {
                return Err(t!("对话记录损坏", "invalid conversation record").into());
            }
            Err(_) => {}
        }
    }
    Ok(ControlFlow::Continue(()))
}

/// A single turn of user and assistant text. Peer messages and timers start turns but are not user text.
#[derive(Default)]
pub(crate) struct Turn {
    pub number: usize,
    pub prompt: String,
    pub reply: String,
    pub files: Vec<String>,
}

/// Keep one turn and one decoded line. Never follow subagent logs for history.
pub(crate) fn stream_turns(log: &Path, agent: Agent, mut on_turn: impl FnMut(&Turn) -> ControlFlow<()>) -> Result<(), String> {
    let mut agents = HashMap::new();
    let mut agy = AgyRead::new(log);
    let mut line = Dialog::default();
    let mut turn = Turn::default();
    let mut last_user = false;
    let flow = scan_lines(log, true, |v| {
        match agent {
            Agent::Claude => claude_line(v, &mut line, &mut agents),
            Agent::Codex => codex_line(v, &mut line),
            Agent::Agy => agy_line(v, &mut line, &mut agy),
            _ => return ControlFlow::Break(()),
        }
        for s in line.said.drain(..) {
            let user = s.who == Who::User;
            if starts_turn(&s) && !(user && last_user) {
                if turn.number > 0 {
                    on_turn(&turn)?;
                    turn.prompt.clear();
                    turn.reply.clear();
                    turn.files.clear();
                }
                turn.number += 1;
            }
            last_user = user;
            let text = match s.who {
                Who::User => &mut turn.prompt,
                Who::Agent => &mut turn.reply,
                _ => continue,
            };
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&s.text);
        }
        turn.files.extend(line.files.drain(..).map(|f| f.path));
        ControlFlow::Continue(())
    })?;
    if flow.is_continue() && turn.number > 0 {
        let _ = on_turn(&turn);
    }
    Ok(())
}

/// Claude's and Codex's `timestamp`, Antigravity's `created_at`
fn at(v: &Value) -> i64 {
    crate::usage::parse_ts(v["timestamp"].as_str().or(v["created_at"].as_str()).unwrap_or(""))
}

fn said(who: Who, v: &Value, text: &str) -> Option<Said> {
    let text = text.trim();
    (!text.is_empty()).then(|| Said { who, at: at(v), text: text.to_string() })
}

/// The text in content: a string as is; from an array only `text` blocks (no thinking, tool calls, tool results, images)
fn texts(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// Files Claude changed: when an edit tool (Edit / Write) succeeded, its result has `filePath` (failed ones don't);
/// newer Claude Code's Bash results also have `bashEditDiff`: which files the command line changed
fn claude_edits(v: &Value, d: &mut Dialog) {
    let r = &v["toolUseResult"];
    if let Some(p) = r["filePath"].as_str() {
        d.touch(p, at(v), false);
    }
    for p in r["bashEditDiff"]["changedFiles"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        d.touch(p, at(v), false);
    }
}

/// Claude: text blocks of `user` / `assistant`, plus subagent reports; not subagents' own (isSidechain) or what Claude Code
/// injects (isMeta).
/// agents: id of the call that sent out a subagent → its description, used when its report comes back
fn claude_line(v: &Value, d: &mut Dialog, agents: &mut HashMap<String, String>) {
    claude_edits(v, d);
    if v["isSidechain"] == true {
        return;
    }
    // A message from another Claude session is injected (isMeta) with a structured origin: on the user message that starts a
    // turn when it arrives idle, on an attachment when it's taken in mid-turn (seen on 2.1.316)
    let origin = if v["type"] == "attachment" { &v["attachment"]["origin"] } else { &v["origin"] };
    if origin["kind"] == "peer" {
        let name = origin["name"].as_str().unwrap_or("");
        return d.say(said(Who::Peer(name.to_string()), v, origin["body"].as_str().unwrap_or("")));
    }
    if v["isMeta"] == true {
        return;
    }
    let content = &v["message"]["content"];
    match v["type"].as_str() {
        Some("assistant") => {
            for b in content.as_array().into_iter().flatten() {
                if b["type"] == "tool_use"
                    && matches!(b["name"].as_str(), Some("Agent" | "Task"))
                    && let Some(id) = b["id"].as_str()
                {
                    agents.insert(id.to_string(), b["input"]["description"].as_str().unwrap_or("").to_string());
                }
            }
            d.say(said(Who::Agent, v, &texts(content)));
        }
        Some("user") => {
            // For a foreground subagent the report is the tool result; for a background one (newer versions' default) this is
            // just a line saying it launched in the background, and the report comes in a later notification
            for b in content.as_array().into_iter().flatten().filter(|b| b["type"] == "tool_result") {
                if let Some(desc) = b["tool_use_id"].as_str().and_then(|id| agents.get(id))
                    && v["toolUseResult"]["status"] != "async_launched"
                {
                    d.say(said(Who::Sub(desc.clone()), v, &texts(&b["content"])));
                }
            }
            let text = texts(content);
            if v["isCompactSummary"] == true {
                return d.say(said(Who::Summary, v, &text));
            }
            if let Some((desc, report)) = sub_report(&text) {
                return d.say(said(Who::Sub(desc), v, &report));
            }
            if let Some(t) = claude_user_text(&text) {
                d.say(said(Who::User, v, &t));
            }
        }
        _ => {}
    }
}

/// The notification that a background subagent finished: `<summary>Agent "DESCRIPTION" completed</summary>` and
/// `<result>REPORT</result>`. Notifications of other background tasks (commands, MCP) don't count
fn sub_report(t: &str) -> Option<(String, String)> {
    let s = t.trim_start();
    if !s.starts_with("<task-notification>") {
        return None;
    }
    let desc = tag(s, "summary")?.strip_prefix("Agent \"")?.split('"').next()?.to_string();
    Some((desc, tag(s, "result")?.to_string()))
}

/// The user's side is mixed with what Claude Code injects itself: a slash command becomes one line "/command args"; command
/// output and background task notifications are dropped
fn claude_user_text(t: &str) -> Option<String> {
    let s = t.trim_start();
    if ["<local-command-stdout>", "<local-command-stderr>", "<local-command-caveat>", "<task-notification>"]
        .iter()
        .any(|x| s.starts_with(x))
    {
        return None;
    }
    if let Some(name) = tag(s, "command-name") {
        return Some(format!("{name} {}", tag(s, "command-args").unwrap_or("")).trim_end().to_string());
    }
    Some(t.to_string())
}

/// What's inside `<name>…</name>`
fn tag<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let i = s.find(&open)? + open.len();
    let j = s[i..].find(&format!("</{name}>"))? + i;
    Some(s[i..j].trim())
}

/// Codex: user / assistant messages in `response_item` (developer ones are system instructions, dropped), `compacted` from
/// compaction; changed files come from a successful apply_patch's `patch_apply_end`, newer versions also record a
/// `FileChange` (same paths, merged)
fn codex_line(v: &Value, d: &mut Dialog) {
    use aca_harness::codex::{DialogEntry, DialogRole, parse_dialog_line};
    match parse_dialog_line(v) {
        Some(DialogEntry::Message { role, text }) => {
            let who = match role {
                DialogRole::User => Who::User,
                DialogRole::Assistant => Who::Agent,
                DialogRole::Summary => Who::Summary,
            };
            d.say(Some(Said { who, at: at(v), text }));
        }
        Some(DialogEntry::Changes(changes)) => {
            let ts = at(v);
            for ch in changes {
                d.touch(ch.path, ts, ch.deleted);
            }
        }
        None => {}
    }
}

/// Reading Antigravity's record (`brain/<conversation id>/.system_generated/logs/transcript_full.jsonl`, one step a line)
#[derive(Default)]
struct AgyRead {
    /// This conversation's id: the directory its record is under
    own: String,
    /// The tool calls of the last response still waiting for their results: each gets one `GENERIC` step, in order
    pending: VecDeque<AgyCall>,
    /// A subagent's conversation id → the role it was given
    subs: HashMap<String, String>,
    /// Tasks `schedule` set: when one comes due its prompt arrives as a message from `<own id>/<task>`
    timers: HashSet<String>,
}

/// A tool call whose result matters: edit_file / write_file (the path), invoke_subagent (the role), schedule
enum AgyCall {
    Edit(String),
    Spawn(String),
    Timer,
    Other,
}

impl AgyRead {
    fn new(log: &Path) -> Self {
        let own = log.ancestors().nth(3).and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Self { own, ..Default::default() }
    }
}

/// Also collect edits in the subagents' records under the same brain directory.
fn agy_dialog(log: &Path, d: &mut Dialog) -> Result<(), String> {
    let mut st = AgyRead::new(log);
    each_line(log, |v| agy_line(v, d, &mut st))?;
    let Some(brain) = log.ancestors().nth(4).and_then(|b| b.canonicalize().ok()) else { return Ok(()) };
    for sub in st.subs.keys().filter(|s| is_plain_name(s)) {
        let dir = brain.join(sub);
        let Ok(path) = verify_file_within(&dir.join(".system_generated/logs/transcript_full.jsonl"), &dir) else { continue };
        let (mut theirs, mut sst) = (Dialog::default(), AgyRead { own: sub.clone(), ..Default::default() });
        let _ = each_line(&path, |v| agy_line(v, &mut theirs, &mut sst));
        for f in theirs.files {
            d.touch(&f.path, f.at, f.gone);
        }
    }
    Ok(())
}

/// Antigravity: the text of `<USER_REQUEST>` in `USER_INPUT` (what's around it is injected: local time, setting changes),
/// `PLANNER_RESPONSE` text, `CHECKPOINT` (the summary it carries on from after compacting) and the messages in
/// `SYSTEM_MESSAGE` (see [`agy_message`]). Tool results (`GENERIC`) are left out; the successful edit_file / write_file
/// calls give the changed files
fn agy_line(v: &Value, d: &mut Dialog, st: &mut AgyRead) {
    let content = v["content"].as_str().unwrap_or("");
    let kind = v["type"].as_str().unwrap_or("");
    if kind != "GENERIC" {
        st.pending.clear();
    }
    match kind {
        "PLANNER_RESPONSE" => {
            for c in v["tool_calls"].as_array().into_iter().flatten() {
                let arg = |k: &str| c["args"][k].as_str().unwrap_or("").to_string();
                st.pending.push_back(match c["name"].as_str() {
                    Some("edit_file" | "write_file") => AgyCall::Edit(arg("Path")),
                    Some("invoke_subagent") => AgyCall::Spawn(arg("Role")),
                    Some("schedule") => AgyCall::Timer,
                    _ => AgyCall::Other,
                });
            }
            d.say(said(Who::Agent, v, content));
        }
        "GENERIC" => {
            let Some(call) = st.pending.pop_front() else { return };
            if v["status"] == "ERROR" {
                return;
            }
            match call {
                AgyCall::Edit(path) => d.touch(&path, at(v), false),
                // "Created the following subagent:\n{ "conversationId": "…", … }"
                AgyCall::Spawn(role) => {
                    if let Some(id) = content.split_once("\"conversationId\"").and_then(|(_, r)| r.split('"').nth(1)) {
                        st.subs.insert(id.to_string(), role);
                    }
                }
                // "Task logs are available at: file:///…/.system_generated/tasks/task-33.log"
                AgyCall::Timer => {
                    if let Some(task) = content.rsplit_once("/tasks/").and_then(|(_, r)| r.split_once(".log")) {
                        st.timers.insert(task.0.to_string());
                    }
                }
                AgyCall::Other => {}
            }
        }
        "USER_INPUT" => d.say(said(Who::User, v, tag(content, "USER_REQUEST").unwrap_or(content))),
        "CHECKPOINT" => d.say(said(Who::Summary, v, content)),
        "SYSTEM_MESSAGE" => {
            if let Some((who, body)) = agy_message(content, st) {
                d.say(said(who, v, body));
            }
        }
        _ => {}
    }
}

/// A `SYSTEM_MESSAGE` is "The following is a <SYSTEM_MESSAGE> not actually sent by the user…\n\n<SYSTEM_MESSAGE>\n…\n
/// </SYSTEM_MESSAGE>". Kept: a "[Message] timestamp=… sender=S priority=… content=BODY" from another conversation (a
/// subagent's report, its parent's orders) or from one of its own reminders coming due. Dropped: its own reminders to work
/// efficiently, notices from `sender=system`, and what its background commands return (tool output, like the rest)
fn agy_message<'a>(content: &'a str, st: &AgyRead) -> Option<(Who, &'a str)> {
    let inner = content.split_once("<SYSTEM_MESSAGE>\n")?.1.trim_end();
    let inner = inner.strip_suffix("</SYSTEM_MESSAGE>").unwrap_or(inner);
    let (head, body) = inner.strip_prefix("[Message] ")?.split_once(" content=")?;
    let sender = head.split(' ').find_map(|f| f.strip_prefix("sender="))?;
    let (conv, task) = sender.split_once('/').map_or((sender, None), |(c, t)| (c, Some(t)));
    let who = match task {
        Some(t) if conv == st.own => st.timers.contains(t).then_some(Who::Timer)?,
        _ if conv == "system" => return None,
        _ => match st.subs.get(conv) {
            Some(role) => Who::Sub(role.clone()),
            None => Who::Peer(conv.chars().take(8).collect()),
        },
    };
    Some((who, body))
}

/// The text version: first where the raw record is and what was left out, then passage by passage
/// "=== who · MM-DD HH:MM ===", finally the changed files
pub fn render(title: &str, log: &Path, agent: Agent, d: &Dialog, now: i64, off: i64) -> String {
    let mut o = tr!("# 「{}」的对话(文字版)\n\n", "# Conversation of “{}” (text version)\n\n", title);
    let _ = writeln!(o, "{}", tr!("- 原始记录:{}", "- Raw record: {}", log.display()));
    let _ = writeln!(o, "{}", tr!("- 抽出时间:{}", "- Extracted: {}", stamp(now, off)));
    o.push_str(t!("- 只留了双方说的话和子代理交回来的报告:工具调用、命令输出、思考过程都省了,要细节按时间去原始记录里找\n", "- Only what both sides said and the reports subagents handed back: tool calls, command output and thinking are left out; for details, look in the raw record by time\n"));
    o.push_str(t!("- 最后一节是它改过的文件\n", "- The last section lists the files it changed\n"));
    for s in &d.said {
        passage(&mut o, s, agent, off, &s.text);
    }
    o.push_str(t!("\n=== 它改过的文件 ===\n\n", "\n=== Files it changed ===\n\n"));
    o.push_str(t!(
        "按最后一次改的时间排,最近的在最后。只有记录里写明了的:",
        "Ordered by the time of the last change, newest last. Only what the record states: "
    ));
    o.push_str(match agent {
        Agent::Codex => t!("apply_patch 改的都在,用命令行改的(重定向、sed -i 之类)不在这里。\n\n", "everything changed by apply_patch is here; changes made on the command line (redirects, sed -i and the like) aren't.\n\n"),
        Agent::Agy => t!("edit_file、write_file 改的都在(子代理改的也算),用命令行改的(重定向、sed -i 之类)不在这里。\n\n", "everything changed by edit_file and write_file is here (subagents' too); changes made on the command line (redirects, sed -i and the like) aren't.\n\n"),
        _ => t!("编辑工具改的都在(子代理改的也算),用命令行改的(重定向、sed -i 之类)只有新版 Claude Code 才记。\n\n", "everything changed by the edit tools is here (subagents' too); changes made on the command line (redirects, sed -i and the like) are only recorded by newer Claude Code.\n\n"),
    });
    if d.files.is_empty() {
        o.push_str(t!("- 没有\n", "- none\n"));
    }
    for f in &d.files {
        let _ = writeln!(o, "- {} {}{}", stamp(f.at, off), f.path, if f.gone { t!("(删了)", " (deleted)") } else { "" });
    }
    o
}

/// One passage of the text version: "=== who · MM-DD HH:MM ===", a blank line, what was said
fn passage(o: &mut String, s: &Said, agent: Agent, off: i64, body: &str) {
    let who = match &s.who {
        Who::User => t!("用户", "User").to_string(),
        Who::Agent => crate::words::agent_label(agent, ""),
        Who::Summary => t!("压缩摘要", "Compaction summary").to_string(),
        Who::Sub(desc) if desc.is_empty() => t!("子代理报告", "Subagent report").to_string(),
        Who::Sub(desc) => tr!("子代理报告 · {desc}", "Subagent report · {desc}"),
        Who::Peer(name) if name.is_empty() => t!("别的会话发来", "From another session").to_string(),
        Who::Peer(name) => tr!("别的会话发来 · {name}", "From another session · {name}"),
        Who::Timer => t!("定时任务", "Scheduled task").to_string(),
    };
    let _ = write!(o, "\n=== {who} · {} ===\n\n{body}\n", stamp(s.at, off));
}

fn starts_turn(s: &Said) -> bool {
    matches!(s.who, Who::User | Who::Peer(_) | Who::Timer)
}

fn turn_starts(d: &Dialog) -> Vec<usize> {
    d.said.iter().enumerate().filter(|(_, s)| starts_turn(s)).map(|(i, _)| i).collect()
}

/// Where the last n turns start in `said`, and how many turns there are. A turn starts with something said to it (by the
/// user, by another session or by a reminder it set itself); a compaction summary or a subagent report belongs to the turn
/// it falls in; anything before the first turn goes with it
fn last_turns(d: &Dialog, n: usize) -> (usize, usize) {
    let starts = turn_starts(d);
    let total = starts.len();
    (if n >= total { 0 } else { starts[total - n] }, total)
}

/// Render a 1-based inclusive turn window (`start..=end`) from a parsed [`Dialog`].
/// Returns `(rendered_passages, total_turns)` and rejects empty or out-of-range windows.
pub fn render_turn_range(d: &Dialog, agent: Agent, start: usize, end: usize, off: i64) -> Result<(String, usize), String> {
    let starts = turn_starts(d);
    let total = starts.len();
    if total == 0 {
        return Err(t!("对话记录中没有可选择的轮次", "no selectable turns in the conversation record").into());
    }
    if start == 0 || end < start || end > total {
        return Err(tr!(
            "轮次范围 {start}..{end} 超出有效范围(共 {total} 轮)",
            "turn range {start}..{end} is out of bounds ({total} turns total)"
        ));
    }
    let from = if start == 1 { 0 } else { starts[start - 1] };
    let to = if end == total { d.said.len() } else { starts[end] };
    let mut out = String::new();
    for p in &d.said[from..to] {
        passage(&mut out, p, agent, off, &p.text);
    }
    Ok((out.trim_start_matches('\n').to_string(), total))
}

/// 1-based turn index and normalized single-line opening snippet for each selectable turn in `d`.
pub fn turn_snippets(d: &Dialog) -> Vec<(usize, String)> {
    turn_starts(d)
        .into_iter()
        .enumerate()
        .map(|(i, start)| {
            let line = d.said[start].text.split_whitespace().collect::<Vec<_>>().join(" ");
            (i + 1, line)
        })
        .collect()
}

pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// For `aca output` only: the current record and vendor, using what the hook last reported
/// (`run.transcript`, follows /clear and account switches), else looked up from the conversation id the way `H` does.
/// Only Claude's, Codex's and Antigravity's records can be read
fn record(cfg: &Config, s: &store::Session) -> Result<(Agent, PathBuf, String), String> {
    let agent = crate::agent::agent_of_tool(cfg, &s.tool);
    if !matches!(agent, Agent::Claude | Agent::Codex | Agent::Agy) {
        return Err(tr!(
            "{} 的对话记录读不了,只能看最后一条回复:aca output {}",
            "{}'s conversation record can't be read; only its last reply: aca output {}",
            s.tool,
            s.id
        ));
    }
    let r = aca_core::runtime::load(&s.id);
    let conv = if r.conv.is_empty() { s.conv.clone() } else { r.conv };
    let log = if !r.transcript.is_empty() && Path::new(&r.transcript).is_file() {
        PathBuf::from(r.transcript)
    } else if agent == Agent::Agy {
        aca_core::agent::agy_transcript(&conv).filter(|p| p.is_file()).ok_or(t!("找不到对话记录", "can't find its conversation record"))?
    } else {
        let conf = aca_core::agent::home(cfg, &s.tool, &s.account).ok().flatten().map(|p| p.display().to_string()).unwrap_or_default();
        let w = Where { dir: s.dir.clone(), pid: 0, agent, id: conv.clone() };
        crate::workdir::log_of(&w, &conf).ok_or(t!("找不到对话记录", "can't find its conversation record"))?
    };
    // The text version is named by conversation id, as `H` names it: Claude's record is named by it; Codex's is
    // rollout-<time>-<id>, Antigravity's sits in a directory named by it
    let sid = match agent {
        Agent::Claude => log.file_stem().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default(),
        _ => conv,
    };
    Ok((agent, log, sid))
}

/// The first line of `aca output --turns / --file`: where the session is now, read at this moment.
/// "179fbabb「研发进度会议」· Claude·sub · 空闲 12 分钟 · ~/code/app · 分支 main"
fn where_now(cfg: &Config, s: &store::Session, row: &aca_core::status::Row, agent: Agent, now: u64) -> String {
    let label = crate::words::agent_label(agent, &crate::agent::registered(cfg, s).1);
    let since = match row.state {
        aca_core::status::State::Running => row.ran,
        _ => now.saturating_sub(row.active),
    };
    let state = crate::words::state_name(row.state);
    // Under a minute (or never active) the state alone: "未读 刚刚" says nothing more
    let state =
        if since < 60 || (row.active == 0 && row.ran == 0) { state.to_string() } else { format!("{state} {}", crate::words::dur(since)) };
    let work = crate::workdir::work_dir(cfg, s);
    let mut line = tr!("{}「{}」· {label} · {state} · {}", "{} “{}” · {label} · {state} · {}", s.id, row.title, crate::words::tilde(&work));
    if let Some(b) = crate::statusline::branch_at(Path::new(&work)) {
        line += &tr!(" · 分支 {b}", " · branch {b}");
    }
    line
}

/// `aca output <id> --turns N`: where it is now, then its last N turns from the text version (compaction summaries and
/// subagent reports inside them included)
pub fn turns(cfg: &Config, s: &store::Session, n: usize) -> Result<String, String> {
    turns_view(cfg, s, n, false)
}

/// Read a turn window, optionally replacing each compaction body with its own expansion command.
pub fn turns_view(cfg: &Config, s: &store::Session, n: usize, fold_summaries: bool) -> Result<String, String> {
    let (agent, log, conv) = record(cfg, s)?;
    let d = dialog(&log, agent)?;
    let (from, total) = last_turns(&d, n);
    // The title as the list shows it (the agent's own once it has one), not the one it was registered with
    let row = aca_core::status::one(cfg, s, false);
    let mut o = where_now(cfg, s, &row, agent, unix_now() as u64);
    o.push('\n');
    o += &if from == 0 {
        tr!("全部 {total} 轮", "all {total} turns")
    } else {
        tr!("最近 {n} 轮(共 {total} 轮;整段:aca output {} --file)", "last {n} of {total} turns (all of it: aca output {} --file)", s.id)
    };
    o.push('\n');
    let off = crate::usage::local_offset();
    for (i, p) in d.said.iter().enumerate().skip(from) {
        let marker = (fold_summaries && p.who == Who::Summary).then(|| {
            let key = summary_key(&s.id, &log, &conv, i, p);
            let id = aca_core::agent::sh_quote(&s.id);
            tr!("展开旧摘要: aca output {id} --summary {key}", "Expand earlier summary: aca output {id} --summary {key}")
        });
        passage(&mut o, p, agent, off, marker.as_deref().unwrap_or(&p.text));
    }
    Ok(o)
}

/// Keep a reference valid across appends and window sizes; reject a different source or a rewritten passage.
fn summary_key(id: &str, log: &Path, conv: &str, i: usize, p: &Said) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for field in [id.as_bytes(), log.as_os_str().as_encoded_bytes(), conv.as_bytes(), &p.at.to_le_bytes(), p.text.as_bytes()] {
        for byte in field.iter().copied().chain([0]) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
    format!("{}-{hash:016x}", i + 1)
}

/// Open only the referenced compaction body, even if it has left the recent turn window.
pub fn summary(cfg: &Config, s: &store::Session, key: &str) -> Result<String, String> {
    let (agent, log, conv) = record(cfg, s)?;
    let d = dialog(&log, agent)?;
    if let Some((number, _)) = key.split_once('-')
        && let Some(i) = number.parse::<usize>().ok().and_then(|n| n.checked_sub(1))
        && let Some(p) = d.said.into_iter().nth(i)
        && p.who == Who::Summary
        && summary_key(&s.id, &log, &conv, i, &p) == key
    {
        return Ok(p.text);
    }
    Err(t!("这份对话记录里没有匹配的摘要,请重新读取折叠视图", "no matching summary in this record; read the folded view again").into())
}

/// `aca output <id> --file`: the whole text version written to a file (the one `H` hands a new session); where it is now,
/// then the file's path and line count
pub fn text_file(cfg: &Config, s: &store::Session) -> Result<String, String> {
    let (agent, log, sid) = record(cfg, s)?;
    let d = dialog(&log, agent)?;
    let row = aca_core::status::one(cfg, s, false);
    let text = render(&row.title, &log, agent, &d, unix_now(), crate::usage::local_offset());
    let path = save(&sid, &text).map_err(|e| tr!("无法写出文字版({e})", "can't write the text version ({e})"))?;
    let lines = text.lines().count();
    Ok(format!(
        "{}\n{}",
        where_now(cfg, s, &row, agent, unix_now() as u64),
        tr!(
            "文字版:{}(共 {lines} 行,越往后越新;长的话先从后往前读)",
            "Text version: {} ({lines} lines, newest last; if it's long, read it from the end backwards first)",
            path.display()
        )
    ))
}

/// Local time "09-30 14:05"
fn stamp(ts: i64, off: i64) -> String {
    if ts == 0 {
        return "?".into();
    }
    let t = ts + off;
    let (_, m, d) = crate::usage::civil_from_days(t.div_euclid(86400));
    format!("{m:02}-{d:02} {:02}:{:02}", t.rem_euclid(86400) / 3600, t.rem_euclid(3600) / 60)
}

/// Write to ~/.local/state/aca/ui/handoff/<conversation id>.md (handing off the same conversation again overwrites it),
/// deleting ones older than 30 days along the way
pub fn save(sid: &str, text: &str) -> std::io::Result<PathBuf> {
    let dir = crate::paths::state_file("handoff").ok_or_else(|| std::io::Error::other(t!("未设置 HOME", "no HOME")))?;
    let name = if sid.is_empty() || sid.contains(['/', '\\']) || sid.starts_with('.') { "dialog".to_string() } else { sid.to_string() };
    let path = dir.join(format!("{name}.md"));
    crate::paths::write_atomic(&path, text)?;
    prune(&dir, KEEP);
    Ok(path)
}

fn prune(dir: &Path, keep: Duration) {
    let now = SystemTime::now();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age > keep);
        if old && e.path().extension().is_some_and(|x| x == "md") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aca-ho-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn said_of(d: &Dialog) -> Vec<(Who, String)> {
        d.said.iter().map(|s| (s.who.clone(), s.text.clone())).collect()
    }

    fn files_of(d: &Dialog) -> Vec<(&str, bool)> {
        d.files.iter().map(|f| (f.path.as_str(), f.gone)).collect()
    }

    #[test]
    fn claude_keeps_what_was_said_and_what_subagents_reported() {
        let root = scratch("claude");
        let log = root.join("s-1.jsonl");
        let lines = [
            r#"{"type":"permission-mode","mode":"default"}"#,
            r#"{"type":"user","message":{"role":"user","content":"帮我修登录"},"timestamp":"2026-09-30T01:00:00Z"}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":"<local-command-caveat>x</local-command-caveat>"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"想"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"先看看"}]},"timestamp":"2026-09-30T01:00:05Z"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"一大堆输出"}]}}"#,
            // Foreground subagent: the report is the tool result
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"a1","name":"Agent","input":{"description":"查登录","prompt":"…"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a1","content":[{"type":"text","text":"cookie 过期了"}]}]},"toolUseResult":{"status":"completed"}}"#,
            // Background subagent: first a line saying it launched (dropped), the report is in the notification
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"a2","name":"Agent","input":{"description":"跑测试"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a2","content":"Async agent launched"}]},"toolUseResult":{"status":"async_launched"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"修好了"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"子代理说的"}]}}"#,
            r#"{"type":"user","message":{"content":"<task-notification>\n<task-id>b1</task-id>\n<summary>Background command \"sleep\" completed</summary>\n<result>不是子代理</result>\n</task-notification>"}}"#,
            r#"{"type":"user","message":{"content":"<task-notification>\n<task-id>a2</task-id>\n<status>completed</status>\n<summary>Agent \"跑测试\" completed</summary>\n<result>全过了</result>\n</task-notification>"}}"#,
            r#"{"type":"user","message":{"content":"<command-name>/compact</command-name>\n<command-message>compact</command-message>\n<command-args>留下登录</command-args>"}}"#,
            r#"{"type":"user","message":{"content":"<local-command-stdout>Compacted</local-command-stdout>"}}"#,
            r#"{"type":"user","isCompactSummary":true,"message":{"content":"This session is being continued…"}}"#,
            "不是 JSON",
            r#"{"type":"user","message":{"content":[{"type":"text","text":"再加个测试"}]}}"#,
        ];
        std::fs::write(&log, lines.join("\n")).unwrap();
        let d = dialog(&log, Agent::Claude).unwrap();
        assert_eq!(
            said_of(&d),
            vec![
                (Who::User, "帮我修登录".into()),
                (Who::Agent, "先看看".into()),
                (Who::Sub("查登录".into()), "cookie 过期了".into()),
                (Who::Agent, "修好了".into()),
                (Who::Sub("跑测试".into()), "全过了".into()),
                (Who::User, "/compact 留下登录".into()),
                (Who::Summary, "This session is being continued…".into()),
                (Who::User, "再加个测试".into()),
            ]
        );
        assert!(d.files.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A message from another Claude session (SendMessage) is injected as isMeta; its sender and body are taken from the
    /// structured origin, both when it arrives idle (on the user message) and mid-turn (on an attachment). Shapes as seen on
    /// 2.1.316
    #[test]
    fn claude_keeps_messages_other_sessions_sent_it() {
        let root = scratch("claude-peer");
        let log = root.join("s-1.jsonl");
        let lines = [
            r#"{"type":"queue-operation","operation":"enqueue","content":"<cross-session-message from=\"uds:/tmp/cc-socks/1.sock\" from-name=\"peer-a\">\nping\n</cross-session-message>"}"#,
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"Another Claude session sent a message:\n<cross-session-message …>"},"origin":{"kind":"peer","from":"uds:/tmp/cc-socks/1.sock","verifiedPeerPid":1,"msg_id":"m1","name":"peer-a","body":"ping"},"timestamp":"2026-11-02T08:29:36Z"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"收到"}]}}"#,
            r#"{"type":"user","message":{"content":"跑一下测试"},"origin":{"kind":"human"}}"#,
            r#"{"type":"attachment","attachment":{"type":"queued_command","prompt":"<cross-session-message …>","origin":{"kind":"peer","name":"peer-a","body":"中途插一句"},"isMeta":true},"timestamp":"2026-11-02T08:33:16Z"}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":"<task-notification>…</task-notification>"},"origin":{"kind":"task-notification"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"测试过了"}]}}"#,
        ];
        std::fs::write(&log, lines.join("\n")).unwrap();
        let d = dialog(&log, Agent::Claude).unwrap();
        assert_eq!(
            said_of(&d),
            vec![
                (Who::Peer("peer-a".into()), "ping".into()),
                (Who::Agent, "收到".into()),
                (Who::User, "跑一下测试".into()),
                (Who::Peer("peer-a".into()), "中途插一句".into()),
                (Who::Agent, "测试过了".into()),
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_last_turns_start_at_what_was_said_to_it() {
        let mut d = Dialog::default();
        for (who, text) in [
            (Who::Summary, "之前的摘要"),
            (Who::User, "一"),
            (Who::Agent, "答一"),
            (Who::Peer("p".into()), "二"),
            (Who::Sub("查".into()), "报告"),
            (Who::Agent, "答二"),
            (Who::User, "三"),
            (Who::Agent, "答三"),
        ] {
            d.say(Some(Said { who, at: 0, text: text.into() }));
        }
        // Turns start at 一 (1), 二 (3), 三 (6); the summary before the first turn goes with it
        assert_eq!(last_turns(&d, 1), (6, 3));
        assert_eq!(last_turns(&d, 2), (3, 3));
        assert_eq!((last_turns(&d, 3), last_turns(&d, 9)), ((0, 3), (0, 3)));
    }

    #[test]
    fn claude_lists_the_files_it_and_its_subagents_changed() {
        let root = scratch("claude-files");
        let log = root.join("s-1.jsonl");
        let lines = [
            r#"{"type":"user","message":{"content":"改一下"},"timestamp":"2026-09-30T01:00:00Z"}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result"}]},"toolUseResult":{"filePath":"/r/a.rs","oldString":"x"},"timestamp":"2026-09-30T01:01:00Z"}"#,
            // A failed Edit has no filePath; a Read's is inside file
            r#"{"type":"user","message":{"content":[{"type":"tool_result"}]},"toolUseResult":"Error: String to replace not found"}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result"}]},"toolUseResult":{"type":"text","file":{"filePath":"/r/read.rs"}}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result"}]},"toolUseResult":{"stdout":"","bashEditDiff":{"changedFiles":["/r/b.txt"]}},"timestamp":"2026-09-30T01:03:00Z"}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result"}]},"toolUseResult":{"type":"update","filePath":"/r/a.rs"},"timestamp":"2026-09-30T01:04:00Z"}"#,
        ];
        std::fs::write(&log, lines.join("\n")).unwrap();
        let subs = root.join("s-1/subagents");
        std::fs::create_dir_all(&subs).unwrap();
        std::fs::write(
            subs.join("agent-x.jsonl"),
            r#"{"type":"user","isSidechain":true,"toolUseResult":{"filePath":"/r/sub.rs"},"timestamp":"2026-09-30T01:02:00Z"}"#,
        )
        .unwrap();
        std::fs::write(subs.join("agent-x.meta.json"), r#"{"toolUseResult":{"filePath":"/r/no.rs"}}"#).unwrap();
        let d = dialog(&log, Agent::Claude).unwrap();
        // Ordered by time of last change, each file only once
        assert_eq!(files_of(&d), vec![("/r/sub.rs", false), ("/r/b.txt", false), ("/r/a.rs", false)]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn codex_drops_what_it_injects_itself_and_lists_patched_files() {
        let root = scratch("codex");
        let log = root.join("rollout-x-c-1.jsonl");
        let lines = [
            r#"{"type":"session_meta","payload":{"id":"c-1"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"系统说明"}]}}"#,
            r##"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions\n…"}]}}"##,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>…</environment_context>"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"配一下 6.1"}]},"timestamp":"2026-09-30T01:44:29.710Z"}"#,
            r#"{"type":"response_item","payload":{"type":"reasoning","summary":[]}}"#,
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch"}}"#,
            r#"{"type":"event_msg","payload":{"type":"patch_apply_end","success":true,"changes":{"/r/a.toml":{"type":"update","move_path":null}}},"timestamp":"2026-09-30T01:45:00Z"}"#,
            r#"{"type":"event_msg","payload":{"type":"patch_apply_end","success":false,"changes":{"/r/failed.toml":{"type":"update"}}}}"#,
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"FileChange","status":"completed","changes":{"/r/old.rs":{"type":"update","move_path":"/r/new.rs"},"/r/tmp.txt":{"type":"delete"}}}},"timestamp":"2026-09-30T01:46:00Z"}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"配好了"}]}}"#,
            r#"{"type":"compacted","payload":{"message":""}}"#,
            r#"{"type":"compacted","payload":{"message":"之前:配了 6.1"}}"#,
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"配好了"}}"#,
        ];
        std::fs::write(&log, lines.join("\n")).unwrap();
        let d = dialog(&log, Agent::Codex).unwrap();
        assert_eq!(
            said_of(&d),
            vec![(Who::User, "配一下 6.1".into()), (Who::Agent, "配好了".into()), (Who::Summary, "之前:配了 6.1".into())]
        );
        assert_eq!(files_of(&d), vec![("/r/a.toml", false), ("/r/old.rs", true), ("/r/new.rs", false), ("/r/tmp.txt", true)]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_empty_conversation_is_not_handed_off() {
        let root = scratch("empty");
        let log = root.join("s.jsonl");
        std::fs::write(&log, r#"{"type":"permission-mode"}"#).unwrap();
        assert_eq!(dialog(&log, Agent::Claude).unwrap_err(), "对话记录为空");
        assert!(dialog(&root.join("nope.jsonl"), Agent::Claude).unwrap_err().starts_with("无法读取对话记录"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn digest_heads_each_turn_with_who_and_local_time_and_ends_with_the_files() {
        let (title, log) = ("修登录", PathBuf::from("/c/p/s-1.jsonl"));
        let mut d = Dialog::default();
        d.say(Some(Said { who: Who::User, at: 1_790_730_000, text: "修登录".into() }));
        d.say(Some(Said { who: Who::Sub("查登录".into()), at: 1_790_730_060, text: "cookie 过期了".into() }));
        d.say(Some(Said { who: Who::Agent, at: 0, text: "好".into() }));
        d.say(Some(Said { who: Who::Peer("api-worker".into()), at: 1_790_730_120, text: "迁移跑完了".into() }));
        let t = render(title, &log, Agent::Claude, &d, 1_790_730_000, 8 * 3600);
        assert!(t.starts_with("# 「修登录」的对话(文字版)\n\n- 原始记录:/c/p/s-1.jsonl\n- 抽出时间:09-30 09:00\n"), "{t}");
        assert!(t.contains("\n=== 用户 · 09-30 09:00 ===\n\n修登录\n\n=== 子代理报告 · 查登录 · 09-30 09:01 ===\n\ncookie 过期了\n\n=== Claude · ? ===\n\n好\n\n=== 别的会话发来 · api-worker · 09-30 09:02 ===\n\n迁移跑完了\n"), "{t}");
        assert!(t.ends_with("\n=== 它改过的文件 ===\n\n按最后一次改的时间排,最近的在最后。只有记录里写明了的:编辑工具改的都在(子代理改的也算),用命令行改的(重定向、sed -i 之类)只有新版 Claude Code 才记。\n\n- 没有\n"), "{t}");
        d.touch("/r/a.rs", 1_790_730_120, false);
        d.touch("/r/b.rs", 1_790_730_180, true);
        let t = render("修登录", Path::new("/x.jsonl"), Agent::Codex, &d, 0, 8 * 3600);
        assert!(t.contains("=== Codex · ? ==="), "{t}");
        assert!(
            t.ends_with(
                "apply_patch 改的都在,用命令行改的(重定向、sed -i 之类)不在这里。\n\n- 09-30 09:02 /r/a.rs\n- 09-30 09:03 /r/b.rs(删了)\n"
            ),
            "{t}"
        );
    }

    #[test]
    fn prune_drops_only_old_digests() {
        let root = scratch("prune");
        std::fs::write(root.join("a.md"), "x").unwrap();
        std::fs::write(root.join("keep.txt"), "x").unwrap();
        prune(&root, Duration::from_secs(3600));
        assert!(root.join("a.md").exists());
        std::thread::sleep(Duration::from_millis(20));
        prune(&root, Duration::ZERO);
        assert!(!root.join("a.md").exists() && root.join("keep.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Shapes as seen in Antigravity 1.5.16's transcript_full.jsonl
    #[test]
    fn agy_keeps_what_was_said_reports_reminders_and_changed_files() {
        let root = scratch("agy");
        let record = |id: &str, lines: &[&str]| {
            let dir = root.join("brain").join(id).join(".system_generated/logs");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("transcript_full.jsonl"), lines.join("\n")).unwrap();
            dir.join("transcript_full.jsonl")
        };
        let wrap = |inner: &str| {
            serde_json::to_string(&format!("The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\n{inner}\n</SYSTEM_MESSAGE>")).unwrap()
        };
        let sys = |inner: &str| {
            format!(
                r#"{{"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-25T03:28:00Z","content":{}}}"#,
                wrap(inner)
            )
        };
        let msg = |sender: &str, body: &str| {
            sys(&format!("[Message] timestamp=2026-11-25T03:28:00Z sender={sender} priority=MESSAGE_PRIORITY_HIGH content={body}"))
        };
        let (reminder, sub_said, command_done, timer, notice, parent) = (
            sys("Reminder: work efficiently. In this turn, issue in parallel every independent search."),
            msg("s-1", "cookie 过期了"),
            msg("c-1/task-9", "Task id \"c-1/task-9\" finished with result:\nCommand output"),
            msg("c-1/task-7", "看看子代理回了没"),
            msg("system", "[Notice] All your subagents and background tasks have been stopped due to server restart."),
            msg("p-1234567890", "接着做"),
        );
        let log = record(
            "c-1",
            &[
                r#"{"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-25T03:25:59Z","content":"<USER_REQUEST>\n看看登录\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-11-25T11:25:59+08:00.\n</ADDITIONAL_METADATA>"}"#,
                r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T03:26:00Z","content":"先看看","thinking":"想","tool_calls":[{"name":"edit_file","args":{"Path":"/r/a.rs","Target":"x","Replacement":"y"}},{"name":"edit_file","args":{"Path":"/r/bad.rs"}},{"name":"invoke_subagent","args":{"Role":"查登录","TypeName":"research","Prompt":"…"}},{"name":"schedule","args":{"DurationSeconds":60,"Prompt":"看看子代理回了没"}}]}"#,
                r#"{"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T03:26:01Z","content":"Made 1 replacement in /r/a.rs"}"#,
                r#"{"source":"MODEL","type":"GENERIC","status":"ERROR","created_at":"2026-11-25T03:26:01Z","content":"- edit 1: target content not found in the file"}"#,
                r#"{"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T03:26:02Z","content":"Created the following subagent:\n{\n  \"conversationId\": \"s-1\",\n  \"workspaceUris\": []\n}\nThe subagent will send you a message when it has completed its task."}"#,
                r#"{"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T03:26:02Z","content":"Scheduled.\nTask logs are available at: file:///h/brain/c-1/.system_generated/tasks/task-7.log"}"#,
                r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T03:26:59Z","tool_calls":[{"name":"edit_file","args":{"Path":"/r/a.rs"}}]}"#,
                r#"{"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T03:27:00Z","content":"Made 1 replacement in /r/a.rs"}"#,
                &reminder,
                &sub_said,
                &command_done,
                &timer,
                &notice,
                r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T03:29:00Z","content":"修好了"}"#,
                r##"{"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-11-25T03:30:00Z","content":"# Resuming from a compaction\n之前:修了登录"}"##,
                &parent,
                r#"{"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","error":"API error","created_at":"2026-11-25T03:31:00Z"}"#,
            ],
        );
        // The subagent's own record: only the files it changed count; its older change to a.rs doesn't override the newer one
        record(
            "s-1",
            &[
                r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T03:26:09Z","tool_calls":[{"name":"edit_file","args":{"Path":"/r/a.rs"}},{"name":"write_file","args":{"Path":"/r/sub.rs","Content":"x"}}]}"#,
                r#"{"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T03:26:10Z","content":"Made 1 replacement in /r/a.rs"}"#,
                r#"{"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T03:26:31Z","content":"Created file."}"#,
                r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T03:26:40Z","content":"子代理自己说的"}"#,
            ],
        );
        let d = dialog(&log, Agent::Agy).unwrap();
        assert_eq!(
            said_of(&d),
            vec![
                (Who::User, "看看登录".into()),
                (Who::Agent, "先看看".into()),
                (Who::Sub("查登录".into()), "cookie 过期了".into()),
                (Who::Timer, "看看子代理回了没".into()),
                (Who::Agent, "修好了".into()),
                (Who::Summary, "# Resuming from a compaction\n之前:修了登录".into()),
                (Who::Peer("p-123456".into()), "接着做".into()),
            ]
        );
        assert_eq!(d.said[0].at, crate::usage::parse_ts("2026-11-25T03:25:59Z"));
        assert_eq!(files_of(&d), vec![("/r/sub.rs", false), ("/r/a.rs", false)]);
        // A reminder coming due starts a turn, like something said to it
        assert_eq!(last_turns(&d, 2), (3, 3));
        let t = render("修登录", &log, Agent::Agy, &d, 0, 8 * 3600);
        assert!(t.contains("\n=== Antigravity · 11-25 11:26 ===\n\n先看看\n") && t.contains("\n=== 定时任务 · 11-25 11:28 ===\n"), "{t}");
        assert!(t.contains("edit_file、write_file 改的都在(子代理改的也算)"), "{t}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
