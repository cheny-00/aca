//! Reconcile a local Codex pane's root status with its optional hooks.

use serde_json::{Value, json};

use super::stands_for;
use crate::agent::{Agent, Events, lifecycle};
use crate::inbox;
use crate::runtime::{self, CodexTurn, Program, Run};

pub(super) fn hook(sid: &str, agent: &dyn Agent, r: &mut Run, v: &Value, pid: u32, now: u64) -> Events {
    let ev = v["hook_event_name"].as_str().unwrap_or("");
    let id = v["turn_id"].as_str().unwrap_or("");
    if ev == "Stop" && r.status == "done" && !id.is_empty() && id == r.prompt_id {
        lifecycle::reply(r, v);
        return lifecycle::metadata(r, v);
    }
    let native = r.codex_turn(pid);
    if let Some(turn) = native {
        if !id.is_empty() && r.ps.as_ref().is_some_and(|p| id == p.previous_turn_id) {
            return vec![];
        }
        let opening = matches!(turn, CodexTurn::Starting | CodexTurn::Opening);
        match ev {
            "SessionStart" if turn == CodexTurn::Working || opening || v["source"] == "compact" => return lifecycle::metadata(r, v),
            // Still opening its conversation and straight on with a prompt: the work the relay saw begin is this turn
            "UserPromptSubmit" if turn == CodexTurn::Opening => {
                if let Some(ps) = &mut r.ps {
                    ps.previous_turn_id.clone_from(&r.prompt_id);
                    ps.codex_turn = Some(CodexTurn::Working);
                }
                let events = agent.on_hook(r, v, now);
                r.prompt_id = id.into();
                r.last.clear();
                r.bg = 0;
                inbox::clear_pending_notice(sid);
                return events;
            }
            "UserPromptSubmit" if turn == CodexTurn::Working || (!id.is_empty() && id == r.prompt_id) => {
                r.prompt = runtime::clip(v["prompt"].as_str().unwrap_or(""), 400);
                r.prompt_id = id.into();
                inbox::clear_pending_notice(sid);
                return lifecycle::metadata(r, v);
            }
            "Stop" if r.ps.as_ref().is_some_and(|p| !p.state.is_empty()) => {
                if !id.is_empty() && !r.prompt_id.is_empty() && id != r.prompt_id {
                    return vec![];
                }
                if !id.is_empty() {
                    r.prompt_id = id.into();
                }
                lifecycle::reply(r, v);
                if let Some(text) = v["last_assistant_message"].as_str().filter(|t| !t.trim().is_empty()) {
                    inbox::save_pending_notice(sid, r.run_gen, r.turn, &r.prompt_id, text);
                }
                return lifecycle::metadata(r, v);
            }
            "Interrupt" if !matches!(r.status.as_str(), "running" | "waiting") => {
                inbox::clear_pending_notice(sid);
                return lifecycle::metadata(r, v);
            }
            _ => {}
        }
        if let Some(ps) = &mut r.ps {
            match ev {
                "UserPromptSubmit" => {
                    ps.previous_turn_id.clone_from(&r.prompt_id);
                    ps.codex_turn = Some(CodexTurn::Ready);
                }
                "Interrupt" | "SessionEnd" | "SessionStart" | "StopFailure" => ps.codex_turn = Some(CodexTurn::Ready),
                "Stop" => ps.codex_turn = Some(CodexTurn::Done),
                _ => {}
            }
        }
    } else if ev == "UserPromptSubmit" && pid != 0 && r.ps.as_ref().is_some_and(|p| p.pid != pid) {
        r.ps = None;
    }
    if matches!(ev, "UserPromptSubmit" | "Interrupt" | "SessionEnd" | "StopFailure") {
        inbox::clear_pending_notice(sid);
    }
    let events = agent.on_hook(r, v, now);
    if ev == "UserPromptSubmit" {
        r.codex_submit_pid = (pid != 0).then_some(pid);
        r.prompt_id = id.into();
        if native.is_some() {
            r.last.clear();
            r.bg = 0;
        }
    }
    events
}

/// Only working opens a terminal turn. In particular, a permission gate at startup can also say blocked. A new process's first
/// working is it opening its conversation ([`CodexTurn::Opening`]), unless a hook already started a turn for it
pub(super) fn report(sid: &str, agent: &dyn Agent, r: &mut Run, ps: &mut Program) -> Option<(Value, Events)> {
    use CodexTurn::{Done, Opening, Ready, Starting, Working};
    let previous = r.codex_turn(ps.pid);
    let turn = previous.unwrap_or(if r.codex_submit_pid == Some(ps.pid) { Ready } else { Starting });
    if previous.is_none() && ps.state.is_empty() {
        return None;
    }
    if previous.is_none() && r.codex_submit_pid == Some(ps.pid) && matches!(r.status.as_str(), "running" | "waiting") {
        r.last.clear();
        r.bg = 0;
    }
    if let Some(old) = r.ps.as_ref().filter(|p| p.pid == ps.pid) {
        ps.previous_turn_id.clone_from(&old.previous_turn_id);
        ps.opened = old.opened;
    }
    if r.ps.as_ref().is_some_and(|p| p.pid != ps.pid) {
        r.status = "idle".into();
        r.clear_ask();
        r.clear_error();
    }
    ps.codex_turn = Some(turn);
    let mut opened: Events = vec![];
    let v = match ps.state.as_str() {
        // Opening its conversation is no turn: nothing starts, and going idle after it interrupts nothing
        "working" if matches!(turn, Starting | Opening) => {
            if turn == Starting {
                ps.opened = ps.at;
            }
            ps.codex_turn = Some(Opening);
            return None;
        }
        "idle" if turn == Opening => {
            ps.codex_turn = Some(Ready);
            return None;
        }
        // Done with no hook saying a prompt went in (with one it would be Working): a prompt passed at startup ran straight on
        // from the opening, hooks off. That was a turn, begun when the opening did
        "done" if turn == Opening => {
            ps.previous_turn_id.clone_from(&r.prompt_id);
            r.last.clear();
            r.bg = 0;
            opened = lifecycle::apply_state(r, &json!({ "hook_event_name": "UserPromptSubmit" }), ps.opened);
            let stop = stands_for(r, "done", "", "")?;
            ps.codex_turn = Some(Done);
            stop
        }
        "working" if turn == Working && r.status == "waiting" => json!({ "hook_event_name": "PostToolUse" }),
        "working" if turn != Working => {
            ps.codex_turn = Some(Working);
            // A submit, or even its Stop, can beat the recorder thread on a fast first turn.
            if r.codex_submit_pid == Some(ps.pid) {
                r.codex_submit_pid = None;
                return None;
            }
            ps.previous_turn_id.clone_from(&r.prompt_id);
            r.last.clear();
            r.bg = 0;
            inbox::clear_pending_notice(sid);
            json!({ "hook_event_name": "UserPromptSubmit" })
        }
        "blocked" if turn == Working => stands_for(r, "blocked", &ps.kind, &ps.msg)?,
        "idle" if turn == Working => {
            ps.codex_turn = Some(Ready);
            inbox::clear_pending_notice(sid);
            stands_for(r, "idle", "", "")?
        }
        "done" if r.status == "done" && (turn == Working || r.codex_submit_pid == Some(ps.pid)) => {
            r.codex_submit_pid = None;
            ps.codex_turn = Some(Done);
            return None;
        }
        "done" if turn == Working => {
            ps.codex_turn = Some(Ready);
            let stop = stands_for(r, "done", "", "")?;
            ps.codex_turn = Some(Done);
            stop
        }
        "error" => {
            ps.codex_turn = Some(Ready);
            inbox::clear_pending_notice(sid);
            let mut failure = stands_for(r, "error", "", &ps.msg)?;
            if ps.msg.is_empty() {
                failure["error_kind"] = "".into();
            }
            failure
        }
        _ => return None,
    };
    // Only a record for this turn can supply its reply or error details. The terminal end stands on its own.
    let needs_details = ps.state == "error" || (ps.state == "done" && r.last.is_empty() && r.bg == 0);
    let record = (needs_details && !r.prompt_id.is_empty())
        .then(|| agent.unreported_end(r))
        .flatten()
        .filter(|end| end["turn_id"] == r.prompt_id && end["hook_event_name"] == v["hook_event_name"]);
    let (events, mut final_v) = if let Some(end) = record {
        inbox::clear_pending_notice(sid);
        let evs = agent.on_hook(r, &end, ps.at);
        (evs, end)
    } else {
        (lifecycle::apply_state(r, &v, ps.at), v)
    };
    if ps.state == "done"
        && final_v["last_assistant_message"].as_str().is_none_or(|t| t.trim().is_empty())
        && let Some(text) = inbox::take_pending_notice(sid, r.run_gen, r.turn, &r.prompt_id)
    {
        final_v["last_assistant_message"] = json!(text);
    }
    opened.extend(events);
    Some((final_v, opened))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent;

    fn terminal(r: &mut Run, pid: u32, state: &str, at: u64) -> Vec<&'static str> {
        let mut ps = Program { pid, state: state.into(), at, ..Default::default() };
        let events = report("codextest", agent::builtin("codex").unwrap(), r, &mut ps).map(|(_, ev)| ev).unwrap_or_default();
        r.ps = Some(ps);
        events.into_iter().map(|(name, _)| name).collect()
    }

    #[test]
    fn only_the_current_panes_working_turn_can_finish() {
        let mut r = Run::default();
        for state in ["blocked", "done", "idle", "working", "idle"] {
            assert!(terminal(&mut r, 1, state, 10).is_empty());
        }
        assert_eq!(terminal(&mut r, 1, "working", 11), ["turn.started"]);
        assert_eq!(terminal(&mut r, 1, "blocked", 12), ["agent.waiting"]);
        assert!(terminal(&mut r, 1, "working", 13).is_empty());
        assert_eq!((r.turn, r.status.as_str()), (11, "running"));
        assert_eq!(terminal(&mut r, 1, "idle", 14), ["turn.interrupted"]);
        assert!(terminal(&mut r, 1, "done", 15).is_empty());
        assert_eq!(terminal(&mut r, 1, "working", 16), ["turn.started"]);
        assert!(terminal(&mut r, 2, "done", 17).is_empty());
        assert_eq!(r.done, 0);
        assert!(terminal(&mut r, 2, "working", 17).is_empty());
        assert!(terminal(&mut r, 2, "idle", 17).is_empty());
        assert_eq!(terminal(&mut r, 2, "working", 18), ["turn.started"]);
        assert_eq!(terminal(&mut r, 2, "error", 19), ["turn.failed"]);
        assert!(terminal(&mut r, 2, "done", 20).is_empty());
        assert_eq!((r.turn, r.done, r.status.as_str()), (18, 19, "error"));
    }

    #[test]
    fn codex_hooks_fill_in_the_same_terminal_turn_in_either_order() {
        let mut r = Run::default();
        let a = agent::builtin("codex").unwrap();
        let submit = |id: &str| json!({ "hook_event_name": "UserPromptSubmit", "turn_id": id, "prompt": id });
        let stop = |id: &str| json!({ "hook_event_name": "Stop", "turn_id": id, "last_assistant_message": id, "background_tasks": [{}] });
        terminal(&mut r, 9, "idle", 10);
        assert_eq!(hook("codextest", a, &mut r, &submit("first"), 9, 11)[0].0, "turn.started");
        assert!(terminal(&mut r, 9, "working", 12).is_empty());
        assert!(hook("codextest", a, &mut r, &stop("first"), 9, 13).is_empty());
        assert_eq!(terminal(&mut r, 9, "done", 14), ["turn.done"]);
        assert_eq!((r.turn, r.done, r.last.as_str(), r.bg), (11, 14, "first", 1));
        assert!(terminal(&mut r, 9, "done", 15).is_empty());
        assert_eq!(terminal(&mut r, 9, "working", 16), ["turn.started"]);
        assert!(hook("codextest", a, &mut r, &stop("first"), 9, 16).is_empty());
        assert_eq!((r.prompt.as_str(), r.last.as_str(), r.bg), ("", "", 0));
        let started = json!({ "hook_event_name": "SessionStart", "session_id": "thread", "transcript_path": "/rollout" });
        assert!(hook("codextest", a, &mut r, &started, 9, 17).is_empty());
        assert!(hook("codextest", a, &mut r, &submit("second"), 9, 18).is_empty());
        assert!(hook("codextest", a, &mut r, &stop("first"), 9, 19).is_empty());
        assert_eq!(terminal(&mut r, 9, "done", 20), ["turn.done"]);
        assert!(r.last.is_empty());
        assert!(hook("codextest", a, &mut r, &stop("second"), 9, 21).is_empty());
        assert_eq!((r.turn, r.done, r.prompt.as_str(), r.last.as_str()), (16, 20, "second", "second"));
        assert_eq!((r.conv.as_str(), r.transcript.as_str()), ("thread", "/rollout"));
    }

    #[test]
    fn opening_the_conversation_at_startup_or_resume_is_not_a_turn() {
        // Started afresh: idle, then working while it opens the thread (MCP servers…), then idle. Nothing started, nothing
        // interrupted (an "Interrupt" would hold messages for it until a turn ends)
        let mut r = Run::default();
        for state in ["idle", "working", "idle"] {
            assert!(terminal(&mut r, 1, state, 10).is_empty(), "{state}");
        }
        assert_eq!((r.status.as_str(), r.event.as_str(), r.turn), ("", "", 0));
        assert_eq!(r.codex_turn(1), Some(CodexTurn::Ready));
        // Its turns after that are turns, an Esc is an interrupt
        assert_eq!(terminal(&mut r, 1, "working", 11), ["turn.started"]);
        assert_eq!(terminal(&mut r, 1, "idle", 12), ["turn.interrupted"]);
        // Resumed, its first report already working (after the update prompt), then idle
        let mut r = Run { status: "done".into(), event: "Stop".into(), ..Default::default() };
        assert!(terminal(&mut r, 2, "working", 20).is_empty());
        assert!(terminal(&mut r, 2, "idle", 21).is_empty());
        assert_eq!((r.status.as_str(), r.event.as_str()), ("done", "Stop"));
    }

    #[test]
    fn a_prompt_passed_at_startup_turns_the_opening_into_its_turn() {
        let mut r = Run::default();
        let a = agent::builtin("codex").unwrap();
        terminal(&mut r, 5, "idle", 10);
        assert!(terminal(&mut r, 5, "working", 11).is_empty());
        let started = json!({ "hook_event_name": "SessionStart", "session_id": "th", "source": "startup" });
        assert!(hook("codextest", a, &mut r, &started, 5, 12).is_empty());
        assert_eq!(r.codex_turn(5), Some(CodexTurn::Opening));
        let submit = json!({ "hook_event_name": "UserPromptSubmit", "turn_id": "t1", "prompt": "看 README" });
        assert_eq!(hook("codextest", a, &mut r, &submit, 5, 13)[0].0, "turn.started");
        assert_eq!((r.status.as_str(), r.prompt_id.as_str(), r.codex_turn(5)), ("running", "t1", Some(CodexTurn::Working)));
        let stop = json!({ "hook_event_name": "Stop", "turn_id": "t1", "last_assistant_message": "看完了" });
        assert!(hook("codextest", a, &mut r, &stop, 5, 14).is_empty());
        assert_eq!(terminal(&mut r, 5, "done", 15), ["turn.done"]);
        assert_eq!((r.turn, r.done, r.last.as_str()), (13, 15, "看完了"));
        // The next one is an ordinary turn
        assert_eq!(terminal(&mut r, 5, "working", 16), ["turn.started"]);

        // Hooks off: the opening runs on into the prompt's turn, asks along the way, and ends done. A turn begun with the opening
        let mut r = Run::default();
        terminal(&mut r, 6, "idle", 20);
        for (state, at) in [("working", 21), ("blocked", 25), ("working", 26)] {
            assert!(terminal(&mut r, 6, state, at).is_empty(), "{state}");
        }
        assert_eq!(terminal(&mut r, 6, "done", 30), ["turn.started", "turn.done"]);
        assert_eq!((r.turn, r.done, r.status.as_str(), r.codex_turn(6)), (21, 30, "done", Some(CodexTurn::Done)));
    }

    #[test]
    fn a_fast_hook_turn_is_not_replayed_when_the_recorder_catches_up() {
        let mut r = Run::default();
        let a = agent::builtin("codex").unwrap();
        let start = json!({ "hook_event_name": "UserPromptSubmit", "turn_id": "fast", "prompt": "first" });
        let stop = json!({ "hook_event_name": "Stop", "turn_id": "fast", "last_assistant_message": "answer" });
        assert_eq!(hook("codextest", a, &mut r, &start, 42, 10)[0].0, "turn.started");
        assert_eq!(hook("codextest", a, &mut r, &stop, 42, 11)[0].0, "turn.done");
        for state in ["idle", "working", "done"] {
            assert!(terminal(&mut r, 42, state, 12).is_empty());
        }
        assert_eq!((r.turn, r.done, r.last.as_str(), r.codex_turn(42)), (10, 11, "answer", Some(CodexTurn::Done)));
        assert_eq!(terminal(&mut r, 42, "working", 13), ["turn.started"]);
        assert_eq!(terminal(&mut r, 42, "done", 14), ["turn.done"]);
    }

    #[test]
    fn notify_fulltext_codex_relay_orderings() {
        let name = "hook::codex::tests::notify_fulltext_codex_relay_orderings";
        if std::env::var_os("ACA_TEST_CODEX_F10").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-codex-f10-{}", crate::paths::short_id()));
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env("ACA_TEST_CODEX_F10", "1")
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
        let sid = "codexf10";
        let a = agent::builtin("codex").unwrap();
        let long_a = "A".repeat(8_500);
        let long_b = "B".repeat(8_600);

        // Ordering 1: Stop arrives first while relay active -> saves .pending -> done consumes it into final_v.
        let mut r = Run { run_gen: 1, ..Default::default() };
        let mut ps_open = Program { pid: 7, state: "idle".into(), at: 10, ..Default::default() };
        assert!(report(sid, a, &mut r, &mut ps_open).is_none());
        r.ps = Some(ps_open);
        assert_eq!(hook(sid, a, &mut r, &json!({"hook_event_name":"UserPromptSubmit","turn_id":"t1","prompt":"go"}), 7, 11)[0].0, "turn.started");
        let mut ps_work = Program { pid: 7, state: "working".into(), at: 12, ..Default::default() };
        assert!(report(sid, a, &mut r, &mut ps_work).is_none());
        r.ps = Some(ps_work);
        assert!(hook(sid, a, &mut r, &json!({"hook_event_name":"Stop","turn_id":"t1","last_assistant_message":long_a}), 7, 13).is_empty());
        assert!(crate::paths::notice_pending_file(sid).is_file());
        let mut ps_done = Program { pid: 7, state: "done".into(), at: 14, ..Default::default() };
        let (final_v, evs) = report(sid, a, &mut r, &mut ps_done).unwrap();
        assert_eq!(evs[0].0, "turn.done");
        assert_eq!(final_v["last_assistant_message"].as_str(), Some(long_a.as_str()));
        assert!(!crate::paths::notice_pending_file(sid).exists());

        // Ordering 2: done arrives first with rollout record available -> returns record's full text in final_v.
        struct RolloutStub(String);
        impl Agent for RolloutStub {
            fn name(&self) -> &str { "codex" }
            fn argv(&self, _: &crate::config::Tool, _: &crate::store::Session, _: &agent::How, _: &str) -> crate::paths::Res<Vec<String>> {
                Ok(vec![])
            }
            fn resume(&self, _: &str, _: &Run) -> agent::How { agent::How::Fresh }
            fn on_hook(&self, r: &mut Run, v: &Value, now: u64) -> Events { lifecycle::apply(r, v, now) }
            fn unreported_end(&self, r: &Run) -> Option<Value> {
                Some(json!({"hook_event_name":"Stop","turn_id":r.prompt_id,"last_assistant_message":self.0}))
            }
        }
        let mut r2 = Run { run_gen: 1, ..Default::default() };
        let mut p2 = Program { pid: 8, state: "idle".into(), at: 20, ..Default::default() };
        assert!(report(sid, a, &mut r2, &mut p2).is_none());
        r2.ps = Some(p2);
        let _ = hook(sid, a, &mut r2, &json!({"hook_event_name":"UserPromptSubmit","turn_id":"t2","prompt":"go"}), 8, 21);
        let mut p2w = Program { pid: 8, state: "working".into(), at: 22, ..Default::default() };
        assert!(report(sid, a, &mut r2, &mut p2w).is_none());
        r2.ps = Some(p2w);
        let mut p2d = Program { pid: 8, state: "done".into(), at: 23, ..Default::default() };
        let (v2, evs2) = report(sid, &RolloutStub(long_b.clone()), &mut r2, &mut p2d).unwrap();
        assert_eq!(evs2[0].0, "turn.done");
        assert_eq!(v2["last_assistant_message"].as_str(), Some(long_b.as_str()));

        // Ordering 3: done arrives first without rollout -> empty final_v (short notice); late Stop does NOT re-emit turn.done or save .pending.
        let mut r3 = Run { run_gen: 1, ..Default::default() };
        let mut p3 = Program { pid: 9, state: "idle".into(), at: 30, ..Default::default() };
        assert!(report(sid, a, &mut r3, &mut p3).is_none());
        r3.ps = Some(p3);
        let _ = hook(sid, a, &mut r3, &json!({"hook_event_name":"UserPromptSubmit","turn_id":"t3","prompt":"go"}), 9, 31);
        let mut p3w = Program { pid: 9, state: "working".into(), at: 32, ..Default::default() };
        assert!(report(sid, a, &mut r3, &mut p3w).is_none());
        r3.ps = Some(p3w);
        let mut p3d = Program { pid: 9, state: "done".into(), at: 33, ..Default::default() };
        let (v3, evs3) = report(sid, a, &mut r3, &mut p3d).unwrap();
        r3.ps = Some(p3d);
        assert_eq!(evs3[0].0, "turn.done");
        assert!(v3.get("last_assistant_message").is_none());
        let late_evs = hook(sid, a, &mut r3, &json!({"hook_event_name":"Stop","turn_id":"t3","last_assistant_message":long_b}), 9, 34);
        assert!(late_evs.is_empty());
        assert!(!crate::paths::notice_pending_file(sid).exists());

        // New turn start clears any stale .pending-<sid>.json in both hook(UserPromptSubmit) and report(working).
        crate::inbox::save_pending_notice(sid, 1, 31, "t3", &long_b);
        assert!(crate::paths::notice_pending_file(sid).is_file());
        let _ = hook(sid, a, &mut r3, &json!({"hook_event_name":"UserPromptSubmit","turn_id":"t4","prompt":"next"}), 9, 35);
        assert!(!crate::paths::notice_pending_file(sid).exists(), "UserPromptSubmit must clear stale pending notice");

        crate::inbox::save_pending_notice(sid, 1, 35, "t4", &long_b);
        assert!(crate::paths::notice_pending_file(sid).is_file());
        let mut r4 = Run {
            run_gen: 1,
            ps: Some(Program { pid: 10, codex_turn: Some(CodexTurn::Ready), ..Default::default() }),
            ..Default::default()
        };
        let mut p4_work = Program { pid: 10, state: "working".into(), at: 41, ..Default::default() };
        let _ = report(sid, a, &mut r4, &mut p4_work);
        assert!(!crate::paths::notice_pending_file(sid).exists(), "report(working) new turn must clear stale pending notice");
    }
}
