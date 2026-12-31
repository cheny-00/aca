//! `aca hook <built-in tool name | tool name>`: runs once for every event from the agent, with the event's JSON on stdin
//! (the hook protocol).
//!
//! What it does: updates the session's state file; renames the tmux session when the title changes; sends the event to
//! the interface and plugins; and both ends of passing messages between sessions ([`inbox`]): if this session was
//! delegated, it leaves a notice for the session that delegated it when it finishes, errors, exits or waits for a
//! confirmation; if its own inbox has undelivered messages, it starts a detached delivery process when the turn ends.
//! Which session it is comes from `ACA_SESSION_ID` in the environment (set when the session starts); without it, nothing
//! happens. How events become states and where titles come from is each agent's business (`agent/`); this only runs the
//! flow. A declared tool's forwarding script uses `"$ACA_BIN" hook "$ACA_TOOL"`: both are put in the environment when the
//! session starts.
//!
//! Rules: **always exit 0 and never write a byte to stdout** (output from permission hooks is taken as a decision), read
//! stdin to the end (otherwise the agent gets a broken pipe), and never wait on anything slow.

mod codex;
pub mod context;

pub use context::cmd as context_cmd;

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::agent::{self, Agent, Delivery, Events};
use crate::runtime::{CodexTurn, Program, Run, SourceGen};
use crate::store::{Session, Store};
use crate::backend;
use crate::{config, event, inbox, paths, proc, runtime};

/// Atomically updates `id`'s runtime state under its lock, verifying `source_gen` and (optionally) router shift.
///
/// Returns `Ok(Some((before, after, out)))` only after durable persistence; `Ok(None)` when rejected as stale;
/// `Err` on lock, corrupt-JSON, or write failure so callers never emit events, rename titles, or notify after a failed write.
fn commit<T>(id: &str, source_gen: SourceGen, check_shift: bool, f: impl FnOnce(&mut Run) -> T) -> paths::Res<Option<(Run, Run, T)>> {
    let (before, after, out) = runtime::try_update_with(id, |r| {
        if !source_gen.matches(r.run_gen) || (check_shift && !r.current_shift()) {
            return Ok(None);
        }
        Ok(Some(f(r)))
    })?;
    Ok(out.map(|v| (before, after, v)))
}

/// The turn is over (finished / interrupted): the title should be there by now, and check whether anyone is attached
fn turn_ended(v: &Value) -> bool {
    matches!(v["hook_event_name"].as_str(), Some("Stop" | "Interrupt"))
}

/// Hook events that conclude a typed turn (or session) and clear `Run::type_inflight`.
fn clears_type_inflight(v: &Value) -> bool {
    matches!(
        v["hook_event_name"].as_str(),
        Some("Stop" | "StopFailure" | "Interrupt" | "PostCompact" | "SessionEnd")
    )
}

/// Records the title the agent made up (`pick` says which one it is now); if the name isn't locked, renames the tmux
/// session to match. Returns the updated run and the events to send
pub(crate) fn retitle(id: &str, pick: impl FnOnce(&Run) -> Option<String>) -> (Run, Events) {
    retitle_gen(id, SourceGen::Legacy, false, pick).unwrap_or_else(|| (runtime::load(id), vec![]))
}

fn retitle_gen(id: &str, source_gen: SourceGen, check_shift: bool, pick: impl FnOnce(&Run) -> Option<String>) -> Option<(Run, Events)> {
    let (_, after, title) = commit(id, source_gen, check_shift, |r| {
        // A name set by a person is still recorded, just not used to rename the session (so it's ready the moment the lock is
        // released)
        if let Some(t) = pick(r).filter(|t| *t != r.auto_title) {
            r.auto_title = t.clone();
            return (!r.locked).then_some(t);
        }
        None
    })
    .ok()??;
    let events = match title {
        Some(t) => {
            let owner = after.backend.as_ref().and_then(|b| backend::Kind::parse(&b.kind)).unwrap_or_else(backend::current_kind);
            let name = backend::of(owner)
                .rename(id, &t)
                .or_else(|| (owner != backend::current_kind()).then(|| backend::get().rename(id, &t)).flatten())
                .unwrap_or_default();
            vec![("session.titled", json!({ "title": t, "tmux": name }))]
        }
        None => vec![],
    };
    Some((after, events))
}

pub fn run(tool: &str) -> i32 {
    handle(tool, None);
    0
}

type RecordLimits = fn(&str, &agent::AgyLimits) -> bool;

/// agy's title command must print one line, even when the input cannot be used.
pub fn title_cmd(tool: &str, record: RecordLimits) -> i32 {
    println!("{}", handle(tool, Some(record)).unwrap_or_default());
    0
}

/// Check the independent quota and lifecycle parts of a redraw before loading config or asking tmux.
fn redraw(input: &str, r: &Run, record: impl FnOnce(u64, &agent::AgyLimits)) -> Option<(runtime::AgyTitle, bool)> {
    let v: Value = serde_json::from_str(input).ok()?;
    let limits = agent::AgyLimits::from_title(&v);
    let snapshot: runtime::AgyTitle = serde_json::from_value(v).ok()?;
    if let Some(limits) = limits {
        let fingerprint = limits.fingerprint();
        if r.agy_quota != Some(fingerprint) {
            record(fingerprint, &limits);
        }
    }
    let changed = r.agy.as_ref() != Some(&snapshot);
    Some((snapshot, changed))
}

fn handle(tool: &str, record: Option<RecordLimits>) -> Option<String> {
    // Read it all, used or not
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let id = std::env::var("ACA_SESSION_ID").ok().filter(|s| !s.is_empty())?;
    let source_gen = SourceGen::from_env_for(&id);
    if source_gen == SourceGen::Invalid {
        return None;
    }
    // Claude's background sessions inherit the original pane's environment; they aren't this session itself
    if std::env::var_os("CLAUDE_JOB_DIR").is_some() {
        return None;
    }
    let title = record.is_some();
    let snapshot = if let Some(record) = record {
        if tool != "agy" {
            return None;
        }
        let r = runtime::try_load(&id).ok()?;
        if !source_gen.matches(r.run_gen) || !r.current_shift() {
            return None;
        }
        let (snapshot, changed) = redraw(&input, &r, |fingerprint, limits| {
            let _ = commit(&id, source_gen, true, |r| {
                if r.agy_quota != Some(fingerprint) && record(&id, limits) {
                    r.agy_quota = Some(fingerprint);
                }
            });
        })?;
        if !changed {
            return Some(snapshot.pane_title(&r));
        }
        Some(snapshot)
    } else {
        None
    };
    let cfg = config::load();
    let (agent, _) = agent::resolve(&cfg, tool).ok()?;
    let agent: &dyn Agent = &*agent;
    // To see what payloads look like: after `touch ~/.local/state/aca/hook-debug`, every event is logged verbatim to
    // hook-debug.log
    let debug = paths::state_dir().join("hook-debug");
    if debug.exists() {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(debug.with_extension("log")) {
            let _ = writeln!(f, "{id}\t{tool}\t{}", input.trim());
        }
    }
    let v = if title { Value::Null } else { serde_json::from_str::<Value>(&input).ok()? };
    let now = paths::now();
    let may_end = turn_ended(&v) || snapshot.as_ref().is_some_and(|s| s.agent_state == "idle");
    // One tmux query gets the current relay PID, attachment and title.
    let pane = backend::get().self_pane().unwrap_or_default();
    let (pid, attached, pane_title) = match !pane.is_empty() && (may_end || agent.title_in_pane()) {
        true => backend::get().pane(&pane).map(|p| (p.pid, p.seen.attached != 0, p.title)).unwrap_or_default(),
        false if agent.name() == "codex" => backend::find(&id).map(|p| (p.pid, p.seen.attached > 0, p.title)).unwrap_or_default(),
        false => Default::default(),
    };
    // Do not let another pane's inherited environment bind this session to its thread.
    let local_codex = agent.delivery() == Delivery::Queue
        && !pane.is_empty()
        && pid != 0
        && backend::find(&id).is_some_and(|p| !p.dead && p.pane == pane && p.pid == pid);
    if agent.delivery() == Delivery::Queue && !pane.is_empty() && !local_codex {
        return None;
    }
    // Claude hands every hook its own inbox socket (each session its own, never a parent's): kept so other sessions can be
    // told where to send to (`aca show --json`'s `peer`)
    let peer = std::env::var("CLAUDE_CODE_MESSAGING_SOCKET").ok().filter(|p| !p.is_empty() && agent.name() == "claude");
    let Ok(Some((before, after, Some(mut batch)))) = commit(&id, source_gen, true, |r| {
        if agent.delivery() == Delivery::Queue {
            if std::env::var("ACA_QUEUE_LAUNCH").is_ok_and(|launch| launch != r.queue_launch) {
                return None;
            }
            let thread = v["session_id"].as_str().unwrap_or("");
            if v["hook_event_name"] == "SessionStart" {
                r.queue_binding = (local_codex && !thread.trim().is_empty()).then(|| (thread.to_owned(), pane.clone(), pid));
            } else if v["hook_event_name"] == "SessionEnd"
                || r.queue_binding.as_ref().is_some_and(|(bound, _, _)| !thread.is_empty() && thread != bound)
            {
                r.queue_binding = None;
            }
        }
        let batch = match snapshot {
            Some(s) => {
                if r.agy.is_none() {
                    r.named = Store::open().and_then(|st| st.get(&id)).map(|s| s.title).unwrap_or_default();
                }
                s.apply(r, &paths::home(), now)
            }
            None => {
                let events = if agent.name() == "codex" { codex::hook(&id, agent, r, &v, pid, now) } else { agent.on_hook(r, &v, now) };
                vec![(v, events)]
            }
        };
        // Migrated sessions never auto-mark new events read from PTY attachment; pre-migration legacy state keeps old behavior.
        if !r.is_migrated() && attached && batch.iter().any(|(v, evs)| turn_ended(v) && !evs.is_empty()) {
            r.seen = now;
        }
        if batch.iter().any(|(v, _)| clears_type_inflight(v)) {
            r.type_inflight = None;
        }
        if let Some(p) = &peer {
            r.peer.clone_from(p);
        }
        Some(batch)
    }) else {
        return None;
    };
    if local_codex && after.queue_first_thread.is_empty() && after.queue_binding.is_some() && inbox::verified_pane(&id, &after).is_some() {
        let _ = commit(&id, source_gen, true, |r| {
            if r.queue_first_thread.is_empty() && r.queue_launch == after.queue_launch && r.queue_binding == after.queue_binding {
                r.queue_first_thread.clone_from(&after.conv);
            }
        });
    }
    if agent.delivery() == Delivery::Type
        && before.conv.is_empty()
        && before.convs.is_empty()
        && !after.conv.is_empty()
        && after.convs.len() == 1
        && after.type_first_conv.is_none()
        && let Some(live_pane) = backend::find(&id).filter(|p| !p.dead && (pane.is_empty() || p.pane == pane))
        && Store::open()
            .and_then(|st| st.raw_get_exact(&id))
            .ok()
            .flatten()
            .is_none_or(|s| s.conv.is_empty() || s.conv == after.conv)
    {
        let first_conv = after.conv.clone();
        let _ = commit(&id, source_gen, true, |r| {
            if r.type_first_conv.is_none() && r.conv == first_conv && r.convs.len() == 1 {
                r.type_first_conv = Some((live_pane.pane.clone(), live_pane.pid, first_conv.clone()));
            }
        });
    }
    let (titled, title_events) =
        retitle_gen(&id, source_gen, true, |r| agent.title(r, &pane_title)).unwrap_or_else(|| (after.clone(), vec![]));
    if let Some((_, events)) = batch.last_mut() {
        events.extend(title_events);
    } else {
        for (name, data) in title_events {
            event::emit(name, &id, data);
        }
    }
    if batch.iter().any(|(_, evs)| evs.iter().any(|(name, _)| matches!(*name, "turn.done" | "turn.failed"))) {
        take_in(&id, source_gen, agent, now);
    }
    let ended = batch.iter().any(|(v, evs)| turn_ended(v) && !evs.is_empty());
    // agy generates a title during the first turn, which can run for minutes without another redraw.
    let delay = if title && batch.iter().any(|(v, _)| v["hook_event_name"] == "UserPromptSubmit") {
        Some("8")
    } else if ended && !title {
        Some("3")
    } else {
        None
    };
    if let Some(secs) = delay.filter(|_| titled.auto_title.is_empty()) {
        let _ = proc::detach(
            Command::new(agent::self_exe())
                .args(["retitle", &id, tool, secs])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        );
    }
    // Codex has no status bar to go through: after a turn, leave a detached follow-up that checks whether its limits moved
    // (if they did, it writes limits.changed to the event stream)
    if ended && agent.name() == "codex" && !cfg!(test) {
        let _ = proc::detach(
            Command::new(agent::self_exe()).args(["limits", "--codex"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()),
        );
    }
    let confirmation = after.agy_confirmation != before.agy_confirmation;
    for (v, mut events) in batch {
        if confirmation {
            events.retain(|(name, data)| !(*name == "agent.waiting" && data["kind"] == "permission"));
        }
        settle(&cfg, &id, agent, &v, events, true);
    }
    if confirmation {
        let token = after.agy_confirmation;
        if pane.is_empty()
            || proc::detach(
                Command::new(agent::self_exe())
                    .args(["agy-question", &id, &pane, &token.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null()),
            )
            .is_err()
        {
            finish_agy_question(&id, source_gen, token, None);
        }
    }
    // Host-side hooks run outside Codex's bwrap sandbox: idempotently flush any sandbox-originated pending kicks.
    inbox::flush_pending_kicks();
    titled.agy.as_ref().map(|s| s.pane_title(&titled))
}

fn pending_agy_question(r: &Run, token: u64) -> bool {
    token != 0
        && r.agy_confirmation == token
        && r.status == "waiting"
        && r.ask_kind == "permission"
        && r.ask.is_empty()
        && r.agy.as_ref().is_some_and(|s| s.tool_confirmation_pending == Some(true))
}

fn command_hash(command: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    command.hash(&mut hasher);
    hasher.finish()
}

fn agy_question(r: &mut Run, token: u64, command: Option<&str>) -> Option<Value> {
    pending_agy_question(r, token).then(|| {
        if let Some(cmd) = command {
            r.agy_previous_command = command_hash(cmd);
        }
        json!({
            "hook_event_name":"Notification", "notification_type":"permission_prompt",
            "message":command.unwrap_or_else(|| crate::t!("Antigravity 请求操作许可", "Antigravity is requesting permission"))
        })
    })
}

fn finish_agy_question(id: &str, source_gen: SourceGen, token: u64, command: Option<&str>) {
    // Recheck under the run lock after capture: this box may already be answered or replaced.
    feed_if_gen(&config::load(), id, source_gen, &agent::agy::Agy, true, |r| agy_question(r, token, command));
}

/// agy can finish drawing the box after its title command exits. Only the detached reader waits for the screen.
pub fn agy_question_later(id: &str, pane: &str, token: u64) -> i32 {
    let source_gen = SourceGen::from_env_for(id);
    if source_gen == SourceGen::Invalid {
        return 0;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut cleared = false;
    while let Ok(r) = runtime::try_load(id) {
        if !source_gen.matches(r.run_gen) || !pending_agy_question(&r, token) {
            break;
        }
        if let Some(cmd) = drawn_agy_command(agent::agy::Agy.screen(&backend::capture(pane)), r.agy_previous_command, &mut cleared) {
            finish_agy_question(id, source_gen, token, Some(&cmd));
            break;
        }
        if Instant::now() >= deadline {
            finish_agy_question(id, source_gen, token, None);
            break;
        }
        std::thread::sleep(Duration::from_millis(75));
    }
    0
}

fn drawn_agy_command(seen: crate::screen::Seen, previous: u64, cleared: &mut bool) -> Option<String> {
    match seen {
        crate::screen::Seen::Ask(command) if !command.is_empty() => (*cleared || previous != command_hash(&command)).then_some(command),
        _ => {
            *cleared = true;
            None
        }
    }
}

/// A turn ended: what the conversation record says about it ([`Agent::turn_record`]). Messages other sessions passed it
/// through the agent's own channel go into its inbox as delivered; a turn opened by one of them or by a background task's
/// notice gets what you last said back as `prompt`. The first look starts from the current turn (a little before it, for the
/// message that opened it)
fn take_in(id: &str, source_gen: SourceGen, agent: &dyn Agent, now: u64) {
    let Ok(r) = runtime::try_load(id) else { return };
    if !source_gen.matches(r.run_gen) {
        return;
    }
    let since = match (r.native_seen, r.turn) {
        (0, 0) => now,
        (0, turn) => turn.saturating_sub(5),
        (seen, _) => seen,
    };
    let turn = agent.turn_record(&r, since);
    if commit(id, source_gen, true, |r| {
        if let Some(said) = &turn.said {
            r.prompt = runtime::clip(said, 400);
        }
        r.native_seen = now;
    })
    .ok()
    .flatten()
    .is_some()
    {
        inbox::native(id, turn.native);
    }
}

/// The second half of an event: inbox, event stream, notices
fn settle(cfg: &config::Config, id: &str, agent: &dyn Agent, v: &Value, events: Events, turn_bounded: bool) {
    // The receiving end: the text aca typed in is marked delivered; if the turn finished and there's still undelivered mail,
    // deliver it again
    let ev = v["hook_event_name"].as_str().unwrap_or("");
    let terminal_emitted = events.iter().any(|(name, _)| matches!(*name, "turn.done" | "turn.failed"));
    if !matches!(ev, "Stop" | "StopFailure") || terminal_emitted {
        let thread = (agent.delivery() == Delivery::Queue).then(|| v["session_id"].as_str()).flatten();
        inbox::on_hook(id, ev, v["prompt"].as_str().unwrap_or(""), agent.delivery() == Delivery::Bell, thread);
    }
    for (name, mut data) in events {
        if matches!(name, "turn.done" | "turn.failed" | "agent.waiting")
            && let Ok(routers) = Store::open().and_then(|st| st.task_routers(id, None))
            && !routers.is_empty()
        {
            data["routers"] = json!(routers);
        }
        event::emit(name, id, data);
        // Delegated: tell the session that delegated it
        inbox::notify_with_event(id, name, cfg, v, turn_bounded);
    }
    // A compaction asked for while the turn ran
    if ev == "Interrupt" || terminal_emitted {
        crate::session::compact_after_turn(id);
    }
}

/// An event aca fills in for the agent (one it doesn't report itself, e.g. a Codex turn that errored; see
/// [`Agent::unreported_end`]): it goes the same way as a real hook — state, event stream, the notice to the session that
/// delegated it, and inbox redelivery all the same. One with `at` is recorded as happening at that moment: when someone
/// looks only much later, "was it looked at after finishing" compares against when it really finished
pub fn feed(cfg: &config::Config, id: &str, agent: &dyn Agent, v: &Value) {
    feed_if(cfg, id, agent, |_| Some(v.clone()));
}

pub(crate) fn feed_if(cfg: &config::Config, id: &str, agent: &dyn Agent, pick: impl FnOnce(&mut Run) -> Option<Value>) -> Run {
    feed_if_gen(cfg, id, SourceGen::Legacy, agent, true, pick)
}

fn feed_if_gen(
    cfg: &config::Config,
    id: &str,
    source_gen: SourceGen,
    agent: &dyn Agent,
    turn_bounded: bool,
    pick: impl FnOnce(&mut Run) -> Option<Value>,
) -> Run {
    let Ok(Some((_, after, turn))) = commit(id, source_gen, false, |r| {
        let v = pick(r)?;
        let events = agent.on_hook(r, &v, v["at"].as_u64().unwrap_or_else(paths::now));
        if clears_type_inflight(&v) {
            r.type_inflight = None;
        }
        if let Some(ps) = r.ps.as_mut().filter(|p| p.state.is_empty() && p.codex_turn.is_some()) {
            ps.codex_turn = Some(if r.status == "done" { CodexTurn::Done } else { CodexTurn::Ready });
        }
        Some((v, events))
    }) else {
        return runtime::load(id);
    };
    if let Some((v, events)) = turn {
        settle(cfg, id, agent, &v, events, turn_bounded);
    }
    after
}

/// Records a root report and its local Codex turn under the same lock as hooks, validating `source_gen` inside the lock.
pub(crate) fn record_gen(id: &str, source_gen: SourceGen, mut ps: Program) {
    if source_gen == SourceGen::Invalid {
        return;
    }
    let cfg = config::load();
    let s = Store::open().and_then(|st| st.get(id)).ok();
    let agent = s.as_ref().and_then(|s| agent::of(&cfg, s).ok().map(|(a, _)| a));
    let caged = s.as_ref().is_some_and(|s| crate::sandbox::cage_of_session(&cfg, s).is_some());
    let local = agent.as_deref().filter(|a| !caged && a.name() == "codex");
    let Ok(Some((before, after, turn))) = commit(id, source_gen, false, |r| {
        let mut turn = None;
        if let Some(a) = local {
            let pane = backend::find(id).filter(|p| !p.dead && p.pid == ps.pid)?;
            turn = codex::report(id, a, r, &mut ps);
            if !r.is_migrated() && pane.seen.attached > 0 && turn.as_ref().is_some_and(|(v, evs)| turn_ended(v) && !evs.is_empty()) {
                r.seen = ps.at;
            }
        }
        r.ps = Some(ps);
        turn
    }) else {
        return;
    };
    if before.ps == after.ps {
        return;
    }
    // Done opening its conversation (no turn, so no hook): what was held while it looked busy goes now
    if let (Some(b), Some(a)) = (&before.ps, &after.ps)
        && b.pid == a.pid
        && b.codex_turn == Some(CodexTurn::Opening)
        && a.codex_turn == Some(CodexTurn::Ready)
    {
        inbox::deliver_soon(id);
    }
    let Some(ps) = after.ps else { return };
    event::emit("agent.status", id, json!({ "state": ps.state, "kind": ps.kind, "msg": ps.msg }));
    if let (Some(a), Some((v, events))) = (local, turn) {
        settle(&cfg, id, a, &v, events, true);
    } else if caged && let (Some(s), Some(a)) = (&s, &agent) {
        sandbox_report(&cfg, s, source_gen, &**a, &ps.state, &ps.kind, &ps.msg);
    } else if let Some(a) = agent.as_deref().filter(|a| !caged && a.asks_in_status()) {
        dialog_report(&cfg, id, source_gen, a, &ps.state, &ps.kind, &ps.msg);
    }
}

/// An agent whose dialogs only its status report shows ([`Agent::asks_in_status`]): `blocked` is it asking (permission or a
/// question), `working` right after is it going on. Its turns start and end through its hooks, so nothing else is filled in
fn dialog_report(cfg: &config::Config, id: &str, source_gen: SourceGen, agent: &dyn Agent, state: &str, kind: &str, msg: &str) {
    if matches!(state, "blocked" | "working") {
        feed_if_gen(cfg, id, source_gen, agent, true, |r| dialog_event(r, state, kind, msg));
    }
}

/// The hook event a report stands for in [`dialog_report`]: asking, or going on after asking; nothing else
fn dialog_event(r: &Run, state: &str, kind: &str, msg: &str) -> Option<Value> {
    match state {
        "blocked" => stands_for(r, state, kind, msg),
        "working" if r.status == "waiting" => stands_for(r, state, kind, msg),
        _ => None,
    }
}

/// Inside a sandbox, the relay also supplies the hook events that cannot leave it.
pub fn reported(id: &str, state: &str, kind: &str, msg: &str) {
    reported_gen(id, SourceGen::from_env_for(id), state, kind, msg);
}

pub(crate) fn reported_gen(id: &str, source_gen: SourceGen, state: &str, kind: &str, msg: &str) {
    if source_gen == SourceGen::Invalid {
        return;
    }
    let cfg = config::load();
    let Ok(s) = Store::open().and_then(|st| st.get(id)) else { return };
    if crate::sandbox::cage_of_session(&cfg, &s).is_none() {
        return;
    }
    let Ok((agent, _)) = agent::of(&cfg, &s) else { return };
    sandbox_report(&cfg, &s, source_gen, &*agent, state, kind, msg);
}

fn sandbox_report(cfg: &config::Config, s: &Session, source_gen: SourceGen, agent: &dyn Agent, state: &str, kind: &str, msg: &str) {
    let id = &s.id;
    let Ok(r) = runtime::try_load(id) else { return };
    if !source_gen.matches(r.run_gen) {
        return;
    }
    let Some(v) = stands_for(&r, state, kind, msg) else { return };
    let v = match v["hook_event_name"].as_str() {
        // The reply is in the conversation record, which only it writes: found in the sandbox's config directory
        Some("Stop") => {
            let r = crate::session::inside(cfg, s, &r);
            json!({ "hook_event_name": "Stop", "last_assistant_message": agent.last_reply(&r).unwrap_or_default() })
        }
        _ => v,
    };
    feed_if_gen(cfg, id, source_gen, agent, false, |r| stands_for(r, state, kind, msg).map(|_| v));
}

/// The hook event a report stands for, given the state the hook side has recorded so far ([`reported`]). Going by that state
/// rather than the previous report, a turn is opened and closed once even when the screen filled the end in first
fn stands_for(r: &Run, state: &str, kind: &str, msg: &str) -> Option<Value> {
    let open = matches!(r.status.as_str(), "running" | "waiting");
    Some(match state {
        // Approved: on with the same turn
        "working" if r.status == "waiting" => json!({ "hook_event_name": "PostToolUse" }),
        "working" if r.status != "running" => json!({ "hook_event_name": "UserPromptSubmit", "prompt": r.prompt }),
        "done" if open => json!({ "hook_event_name": "Stop" }),
        // Esc, or a permission refused (Codex's "idle" after a finished turn is only you typing)
        "idle" if open => json!({ "hook_event_name": "Interrupt" }),
        "blocked" if r.status != "waiting" => json!({
            "hook_event_name": "Notification",
            "notification_type": if kind == "permission" { "permission_prompt" } else { "elicitation_dialog" },
            "message": msg,
        }),
        "error" if r.status != "error" && msg.is_empty() => json!({ "hook_event_name": "StopFailure" }),
        "error" if r.status != "error" => json!({ "hook_event_name": "StopFailure", "error": msg }),
        "exited" if r.status != "ended" => json!({ "hook_event_name": "SessionEnd", "reason": "exit" }),
        _ => return None,
    })
}

/// `aca retitle <session> <tool> <secs>`: the follow-up a hook leaves. Waits a few seconds, then looks at the title again
pub fn retitle_later(id: &str, tool: &str, secs: u64) -> i32 {
    std::thread::sleep(std::time::Duration::from_secs(secs));
    let source_gen = SourceGen::from_env_for(id);
    let (Ok((agent, _)), Some(p)) = (agent::resolve(&config::load(), tool), backend::find(id)) else { return 0 };
    // Ask with the state exactly as it was after that event: Claude's title checks whether the last event was "finished"
    if let Some((_, events)) = retitle_gen(id, source_gen, true, |r| agent.title(r, &p.title)) {
        for (name, data) in events {
            event::emit(name, id, data);
        }
    }
    0
}

/// `aca hook-name`: runs alongside `aca hook` when Claude starts (SessionStart) and on each prompt you send
/// (UserPromptSubmit), handing the session's name to Claude as its own name (`sessionTitle`): the input box, the terminal
/// title, and ListAgents / SendMessage finding sessions by name all use it; without it Claude calls the session
/// `<dir name>-<number>`. Only this one writes to stdout (that one line of JSON), which is why it's separate from
/// `aca hook`.
///
/// Which name and when: see [`name_for`]. If the session can't be read or anything goes wrong, nothing is handed over;
/// the next prompt tries again
pub fn name_cmd() -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let Some(id) = std::env::var("ACA_SESSION_ID").ok().filter(|s| !s.is_empty()) else { return 0 };
    let source_gen = SourceGen::from_env_for(&id);
    if source_gen == SourceGen::Invalid {
        return 0;
    }
    // Claude's background sessions inherit the original pane's environment; they aren't this session itself
    if std::env::var_os("CLAUDE_JOB_DIR").is_some() {
        return 0;
    }
    let Ok(v) = serde_json::from_str::<Value>(&input) else { return 0 };
    let Some(ev) = v["hook_event_name"].as_str().filter(|e| matches!(*e, "SessionStart" | "UserPromptSubmit")) else { return 0 };
    let Ok(s) = Store::open().and_then(|st| st.get(&id)) else { return 0 };
    let has = v["session_title"].as_str().unwrap_or("").trim();
    let Ok(Some((_, _, Some(n)))) = commit(&id, source_gen, true, |r| {
        let give = name_for(&s, r, has);
        if let Some(n) = &give {
            r.named = n.clone();
        }
        give
    }) else {
        return 0;
    };
    println!("{}", json!({ "hookSpecificOutput": { "hookEventName": ev, "sessionTitle": n } }));
    0
}

/// The name handed to Claude; `has` is its current name (`session_title` in the hook payload, empty if there is none).
/// - Which: a name a person gave or changed (locked) is used as is; if not locked, Claude's own title is handed over
///   (only there after the first turn finishes; it keeps that name after /clear or a restart)
/// - When: it has no name yet; or it still has the name aca handed it last time and you renamed it in aca. A name set in
///   Claude with /rename is left alone
fn name_for(s: &Session, r: &Run, has: &str) -> Option<String> {
    let want: String = if s.title_locked { &s.title } else { &r.auto_title }.chars().filter(|c| !c.is_control()).collect();
    let want = want.trim();
    let follow = has.is_empty() || (s.title_locked && has == r.named);
    (!want.is_empty() && want != has && follow).then(|| want.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_redraw_checks_quota_and_lifecycle_independently() {
        let mut r = Run::default();
        let mut v = json!({"agent_state":"working","quota":{"gemini-5h":{
            "remaining_fraction":0.9871378, "reset_time":"2026-11-25T08:26:00Z", "reset_in_seconds":17716}}});
        let mut check = |v: &Value, expected| {
            let mut saved = None;
            let (title, lifecycle) = redraw(&v.to_string(), &r, |hash, _| saved = Some(hash)).unwrap();
            assert_eq!((lifecycle, saved.is_some()), expected);
            r.agy = Some(title);
            r.agy_quota = saved.or(r.agy_quota);
        };
        check(&v, (true, true));
        v["quota"]["gemini-5h"]["reset_in_seconds"] = json!(17000);
        check(&v, (false, false));
        v["quota"]["gemini-5h"]["remaining_fraction"] = json!(0.85);
        check(&v, (false, true));
        v["agent_state"] = json!("idle");
        v["quota"]["gemini-5h"]["remaining_fraction"] = json!(0.75);
        check(&v, (true, true));
        check(&v, (false, false));
    }

    #[test]
    fn a_delayed_command_belongs_to_one_permission_box_even_in_the_same_second() {
        let mut r = Run::default();
        let agy = agent::agy::Agy;
        let waiting = json!({"agent_state":"tool_use", "tool_confirmation_pending":true});
        let working = json!({"agent_state":"working"});
        agy.on_hook(&mut r, &waiting, 123);
        let first = r.agy_confirmation;
        let question = agy_question(&mut r, first, Some("pwd")).unwrap();
        assert_eq!(agy.on_hook(&mut r, &question, 123), [("agent.waiting", json!({"ask":"pwd", "kind":"permission", "options":[]}))]);
        assert_eq!(r.ask, "pwd");
        assert!(agy_question(&mut r, first, Some("pwd")).is_none());
        agy.on_hook(&mut r, &working, 123);
        assert!(agy_question(&mut r, first, None).is_none());
        agy.on_hook(&mut r, &waiting, 123);
        assert!(agy_question(&mut r, first, Some("pwd")).is_none());
        let second = r.agy_confirmation;
        let box_for = |cmd: &str| crate::screen::Seen::Ask(cmd.to_owned());
        let mut cleared = false;
        assert!(drawn_agy_command(box_for("pwd"), r.agy_previous_command, &mut cleared).is_none());
        let cmd = drawn_agy_command(box_for("rm notes.txt"), r.agy_previous_command, &mut cleared).unwrap();
        assert!(drawn_agy_command(crate::screen::Seen::Unsure, r.agy_previous_command, &mut cleared).is_none());
        assert_eq!(drawn_agy_command(box_for("pwd"), r.agy_previous_command, &mut cleared).as_deref(), Some("pwd"));
        let question = agy_question(&mut r, second, Some(&cmd)).unwrap();
        assert_eq!(agy.on_hook(&mut r, &question, 123)[0].1["ask"], "rm notes.txt");
        assert_eq!(r.ask, "rm notes.txt");
        agy.on_hook(&mut r, &working, 123);
        agy.on_hook(&mut r, &waiting, 123);
        let token = r.agy_confirmation;
        let timeout = agy_question(&mut r, token, None).unwrap();
        assert!(!agy.on_hook(&mut r, &timeout, 125)[0].1["ask"].as_str().unwrap().is_empty());
    }

    #[test]
    fn a_sandboxed_agents_own_reports_open_and_close_each_turn_once() {
        let at = |status: &str| Run { status: status.into(), prompt: "修登录".into(), ..Default::default() };
        let ev = |status: &str, state: &str, kind: &str, msg: &str| {
            stands_for(&at(status), state, kind, msg).map(|v| v["hook_event_name"].as_str().unwrap_or("").to_string())
        };
        let ev = |status: &str, state: &str| ev(status, state, "", "");
        // Started, idle: nothing; a turn opens once, an approval carries it on
        assert_eq!((ev("", "idle"), ev("", "done")), (None, None));
        assert_eq!(ev("idle", "working").as_deref(), Some("UserPromptSubmit"));
        assert_eq!(ev("done", "working").as_deref(), Some("UserPromptSubmit"));
        assert_eq!(ev("running", "working"), None);
        assert_eq!(ev("waiting", "working").as_deref(), Some("PostToolUse"));
        // It closes once: a turn the screen already closed isn't closed again; Codex's idle after done is you typing
        assert_eq!(ev("running", "done").as_deref(), Some("Stop"));
        assert_eq!(ev("waiting", "done").as_deref(), Some("Stop"));
        assert_eq!((ev("done", "done"), ev("done", "idle")), (None, None));
        assert_eq!(ev("running", "idle").as_deref(), Some("Interrupt"));
        assert_eq!((ev("running", "error").as_deref(), ev("error", "error")), (Some("StopFailure"), None));
        assert_eq!((ev("done", "exited").as_deref(), ev("ended", "exited")), (Some("SessionEnd"), None));
        // Asking: a permission prompt or a question to you, with its own line
        let v = stands_for(&at("running"), "blocked", "permission", "approve Bash: make").unwrap();
        assert_eq!((v["notification_type"].as_str(), v["message"].as_str()), (Some("permission_prompt"), Some("approve Bash: make")));
        let v = stands_for(&at("running"), "blocked", "question", "").unwrap();
        assert_eq!(v["notification_type"], "elicitation_dialog");
        assert_eq!(ev("waiting", "blocked"), None);
        // The prompt it was given stays the prompt
        assert_eq!(stands_for(&at("idle"), "working", "", "").unwrap()["prompt"], "修登录");
    }

    #[test]
    fn an_agent_asking_only_in_its_reports_gets_just_the_asking_from_them() {
        let at = |status: &str| Run { status: status.into(), ..Default::default() };
        let ev = |status: &str, state: &str| dialog_event(&at(status), state, "permission", "Allow tool: bash").map(|v| v["hook_event_name"].clone());
        // Asking, and going on once answered
        assert_eq!(ev("running", "blocked").unwrap(), "Notification");
        assert_eq!(ev("waiting", "working").unwrap(), "PostToolUse");
        // Turns start and end through its hooks: these reports add nothing
        assert_eq!((ev("idle", "working"), ev("running", "done"), ev("running", "idle"), ev("running", "error")), (None, None, None, None));
        assert_eq!(ev("waiting", "blocked"), None);
    }

    #[test]
    fn claude_is_named_after_the_session_once_and_follows_renames_made_in_aca_only() {
        let s = |title: &str, locked: bool| Session { title: title.into(), title_locked: locked, ..Default::default() };
        let r = |auto: &str, named: &str| Run { auto_title: auto.into(), named: named.into(), ..Default::default() };
        // A name you gave: handed over right at start
        assert_eq!(name_for(&s("修登录", true), &r("", ""), "").as_deref(), Some("修登录"));
        // No name given: wait until it makes up a title (after the first turn) before handing one over; the dir name from
        // registration doesn't count
        assert_eq!(name_for(&s("aca", false), &r("", ""), ""), None);
        assert_eq!(name_for(&s("aca", false), &r("Fix login\n", ""), "").as_deref(), Some("Fix login"));
        // Already called that: don't hand it over again
        assert_eq!(name_for(&s("修登录", true), &r("", "修登录"), "修登录"), None);
        // Renamed in aca: it still has the name handed over last time, so follow along
        assert_eq!(name_for(&s("修登录 2", true), &r("", "修登录"), "修登录").as_deref(), Some("修登录 2"));
        // Renamed with /rename in Claude: leave it alone
        assert_eq!(name_for(&s("修登录 2", true), &r("", "修登录"), "我起的"), None);
        assert_eq!(name_for(&s("aca", false), &r("Fix login", "Fix login"), "我起的"), None);
        // After /clear the new conversation has no name yet: it keeps the old one
        assert_eq!(name_for(&s("aca", false), &r("Fix login", "Fix login"), "").as_deref(), Some("Fix login"));
    }

    #[test]
    fn notify_fulltext_sandbox_report_excludes_cage_from_f10_snapshot() {
        let name = "hook::tests::notify_fulltext_sandbox_report_excludes_cage_from_f10_snapshot";
        if std::env::var_os("ACA_TEST_SANDBOX_F10").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-sb-f10-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env("ACA_TEST_SANDBOX_F10", "1")
                .env("HOME", &dir)
                .env("ACA_HOME", &dir)
                .env("ACA_TMUX_SOCKET", dir.file_name().unwrap())
                .env_remove("ACA_ROUTER_SHIFT")
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        struct LongReplyStub(String);
        impl Agent for LongReplyStub {
            fn name(&self) -> &str { "claude" }
            fn argv(&self, _: &config::Tool, _: &Session, _: &agent::How, _: &str) -> paths::Res<Vec<String>> { Ok(vec![]) }
            fn resume(&self, _: &str, _: &Run) -> agent::How { agent::How::Fresh }
            fn on_hook(&self, r: &mut Run, v: &Value, now: u64) -> Events { agent::lifecycle::apply(r, v, now) }
            fn last_reply(&self, _: &Run) -> Option<String> { Some(self.0.clone()) }
        }
        let ws = paths::home().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Store::open().unwrap();
        let parent = Session {
            id: "sbpar".into(),
            title: "parent".into(),
            group: "g".into(),
            tool: "claude".into(),
            dir: ws.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let worker = Session {
            id: "sbwrk".into(),
            title: "worker".into(),
            group: "g".into(),
            tool: "claude".into(),
            dir: ws.to_string_lossy().into_owned(),
            parent: "sbpar".into(),
            ..Default::default()
        };
        store.insert(&parent).unwrap();
        store.insert(&worker).unwrap();
        runtime::update(&worker.id, |r| {
            r.status = "running".into();
            r.notify = "all".into();
        });
        let cfg = config::load();
        let long_reply = "C".repeat(8_500);
        sandbox_report(&cfg, &worker, SourceGen::Legacy, &LongReplyStub(long_reply.clone()), "done", "", "");
        assert!(!runtime::load(&worker.id).last.is_empty(), "sandbox_report must keep r.last compatibility");
        let msgs = inbox::all(&parent.id).unwrap();
        assert_eq!(msgs.len(), 1, "expected 1 turn.done notice, got {msgs:?}");
        assert_eq!(msgs[0].what, "turn.done");
        assert!(!paths::notice_dir(&parent.id).exists(), "cage sandbox_report must NOT create F10 snapshot");
        assert!(
            !msgs[0].text.contains("sha256:") && !msgs[0].text.contains("全文:\n") && !msgs[0].text.contains("Full reply:\n"),
            "cage sandbox_report must NOT emit F10 fulltext: {}",
            msgs[0].text
        );
    }
}
