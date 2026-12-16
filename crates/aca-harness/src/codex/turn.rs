//! Pure parsers for Codex rollout replies and terminal turn events.

use serde_json::{Value, json};

/// The reply that comes with the record's last finished turn (`last_agent_message` of `task_complete`).
pub fn last_reply(text: &str) -> Option<String> {
    text.lines().rev().filter(|l| l.contains("\"task_complete\"")).find_map(|l| {
        let v: Value = serde_json::from_str(l).ok()?;
        let reply = v["payload"]["last_agent_message"].as_str()?;
        (!reply.trim().is_empty()).then(|| reply.to_string())
    })
}

/// Classify a Codex `codex_error_info` key and optional HTTP status code into aca's error kind.
/// Returns `None` when the key is missing or `"other"` so the caller can fall back to generic error-text classification.
fn classify_error(key: &str, status: Option<u64>) -> Option<&'static str> {
    match (key, status) {
        (_, Some(401 | 403)) => Some("account"),
        (_, Some(408 | 429)) => Some("transient"),
        (_, Some(400..=499)) => Some("fatal"),
        (
            "rate_limit_exceeded"
            | "server_overloaded"
            | "flex_unavailable"
            | "http_connection_failed"
            | "response_stream_connection_failed"
            | "response_stream_disconnected"
            | "response_too_many_failed_attempts"
            | "internal_server_error",
            _,
        ) => Some("transient"),
        ("usage_limit_exceeded" | "unauthorized" | "session_budget_exceeded", _) => Some("account"),
        ("" | "other", _) => None,
        _ => Some("fatal"),
    }
}

/// If the record's last turn has already ended: the event to fill in for it, with the end time `at`. Still running or
/// interrupted is None.
/// - Ended with `error`: `StopFailure` (the raw text and its kind)
/// - Ended normally: `Stop` (the last reply). Not filled in without an end time: can't tell it isn't the previous turn's
///
/// `since` = when the hook recorded this turn starting: anything that ended earlier is the previous turn's (the new turn
/// just started and isn't in the record yet), and doesn't count.
/// Uses `fallback_kind` when `codex_error_info` is missing or `"other"`.
pub fn last_turn_end(text: &str, since: u64, fallback_kind: impl FnOnce(&str) -> &'static str) -> Option<Value> {
    let ends = |l: &&str| ["\"task_started\"", "\"task_complete\"", "\"turn_aborted\""].iter().any(|k| l.contains(k));
    let last: Value = text.lines().rev().filter(ends).find_map(|l| serde_json::from_str(l).ok())?;
    let p = &last["payload"];
    let at = p["completed_at"].as_u64();
    if p["type"] != "task_complete" || at.is_some_and(|t| t < since) {
        return None;
    }
    if p["error"].is_null() {
        let reply = p["last_agent_message"].as_str().unwrap_or("");
        return Some(json!({ "hook_event_name": "Stop", "last_assistant_message": reply, "at": at?, "turn_id": p["turn_id"] }));
    }
    let message = p["error"]["message"].as_str().filter(|m| !m.trim().is_empty()).unwrap_or("本轮出错");
    // Kind: without data it's a string ("server_overloaded"), with data an object with a single key
    // ({"http_connection_failed": {…}})
    let info = &p["error"]["codex_error_info"];
    let key = info.as_str().map(str::to_string).or_else(|| info.as_object()?.keys().next().cloned()).unwrap_or_default();
    // The connection and stream error kinds carry an HTTP status code: go by the code (a misspelled model name is 404, and
    // retrying won't change that)
    let status = info[key.as_str()]["http_status_code"].as_u64();
    let kind = classify_error(&key, status).unwrap_or_else(|| fallback_kind(message));
    Some(
        json!({ "hook_event_name": "StopFailure", "error": message, "error_kind": kind, "codex_error": key, "at": at, "turn_id": p["turn_id"] }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_last_reply_and_terminal_turn_events() {
        let started = r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"t2"}}"#;
        let ok = r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"t2","completed_at":200,"last_agent_message":"ok","error":null}}"#;
        let failed = r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"t2","completed_at":200,"error":{"message":"rate limit","codex_error_info":"other"}}}"#;
        let log = format!("{started}\n{ok}");
        assert_eq!(last_reply(&log).as_deref(), Some("ok"));
        assert_eq!(last_reply(&format!("{ok}\n{started}\n{failed}")).as_deref(), Some("ok"));

        let stop = last_turn_end(&log, 100, |_| "fatal").unwrap();
        assert_eq!(
            (stop["hook_event_name"].as_str(), stop["last_assistant_message"].as_str(), stop["at"].as_u64(), stop["turn_id"].as_str()),
            (Some("Stop"), Some("ok"), Some(200), Some("t2"))
        );
        assert_eq!(last_turn_end(&log, 300, |_| "fatal"), None);

        let fallback = last_turn_end(failed, 100, |m| if m.contains("rate") { "transient" } else { "fatal" }).unwrap();
        assert_eq!(
            (fallback["hook_event_name"].as_str(), fallback["error_kind"].as_str(), fallback["codex_error"].as_str()),
            (Some("StopFailure"), Some("transient"), Some("other"))
        );
        assert_eq!(classify_error("http_connection_failed", Some(404)), Some("fatal"));
        assert_eq!(classify_error("http_connection_failed", Some(401)), Some("account"));
        assert_eq!(classify_error("http_connection_failed", Some(502)), Some("transient"));
        assert_eq!(classify_error("other", None), None);
    }
}
