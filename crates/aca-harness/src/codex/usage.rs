//! Pure decoders for Codex rollout usage and rate-limit records.

use serde::{Deserialize, Deserializer, Serialize};

/// null counts as 0 (some fields are written as null).
fn num<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(Option::<u64>::deserialize(d)?.unwrap_or(0))
}

fn numf<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    Ok(Option::<f64>::deserialize(d)?.unwrap_or(0.0))
}

#[derive(Deserialize)]
struct XLine {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<XPayload>,
}

#[derive(Deserialize)]
struct XPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    parent_thread_id: Option<String>,
    forked_from_id: Option<String>,
    /// "cli" / {"subagent": {"thread_spawn": {"parent_thread_id"}}}
    source: Option<serde_json::Value>,
    history_base: Option<serde_json::Value>,
    cwd: Option<String>,
    model: Option<String>,
    info: Option<XInfo>,
    rate_limits: Option<Box<XRate>>,
    thread_settings: Option<XSettings>,
}

#[derive(Deserialize)]
struct XSettings {
    model: Option<String>,
}

#[derive(Deserialize)]
struct RateLine {
    timestamp: Option<String>,
    payload: Option<RatePayload>,
}

#[derive(Deserialize)]
struct RatePayload {
    rate_limits: Option<XRate>,
}

/// token_count usage (the session record, `trace_codex`, reads it the same way and gets the same numbers).
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct XInfo {
    pub total_token_usage: Option<XUsage>,
    pub last_token_usage: Option<XUsage>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct XUsage {
    #[serde(deserialize_with = "num")]
    pub input_tokens: u64,
    #[serde(deserialize_with = "num")]
    pub cached_input_tokens: u64,
    #[serde(deserialize_with = "num")]
    pub cache_write_input_tokens: u64,
    #[serde(deserialize_with = "num")]
    pub output_tokens: u64,
    #[serde(deserialize_with = "num")]
    pub reasoning_output_tokens: u64,
    #[serde(deserialize_with = "num")]
    pub total_tokens: u64,
}

impl XUsage {
    /// Split Codex's inclusive `input_tokens` into `[uncached_input, cache_write, 0, cache_read, output]`.
    pub fn split_tokens(&self) -> [u64; 5] {
        let cached = self.cached_input_tokens.min(self.input_tokens);
        let write = self.cache_write_input_tokens.min(self.input_tokens - cached);
        [self.input_tokens - cached - write, write, 0, cached, self.output_tokens]
    }
}

/// Quota recorded by Codex.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct XRate {
    pub primary: Option<XWin>,
    pub secondary: Option<XWin>,
    pub plan_type: Option<String>,
    pub credits: Option<XCredits>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct XWin {
    #[serde(default, deserialize_with = "numf")]
    pub used_percent: f64,
    pub window_minutes: Option<u64>,
    pub resets_at: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct XCredits {
    #[serde(default)]
    pub has_credits: bool,
    #[serde(default)]
    pub unlimited: bool,
    pub balance: Option<serde_json::Value>,
}

/// One usage- or quota-relevant record decoded from a Codex rollout JSONL line.
#[derive(Clone, Debug, PartialEq)]
pub enum UsageLine {
    /// `session_meta`: raw timestamp, parent thread id (if subagent), whether parent history was copied, and cwd.
    SessionMeta { timestamp: String, parent: Option<String>, copied_history: bool, cwd: String },
    /// `turn_context` or `event_msg/thread_settings_applied`: non-empty model name.
    Model(String),
    /// `event_msg/token_count`: raw timestamp, token usage info, and rate-limit snapshot.
    TokenCount { timestamp: String, info: Option<XInfo>, rate_limits: Option<Box<XRate>> },
}

/// Decode one pre-filtered Codex rollout JSONL line into a [`UsageLine`].
pub fn parse_usage_line(line: &[u8]) -> Option<UsageLine> {
    let l = serde_json::from_slice::<XLine>(line).ok()?;
    let p = l.payload?;
    match l.kind.as_deref() {
        Some("session_meta") => {
            let spawn = p
                .source
                .as_ref()
                .and_then(|v| v.pointer("/subagent/thread_spawn/parent_thread_id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let parent = p.parent_thread_id.filter(|x| !x.is_empty()).or(spawn.filter(|x| !x.is_empty()));
            // Child threads and forked threads without `history_base` start with a copy of the parent's history.
            let copied_history = (parent.is_some() || p.forked_from_id.is_some()) && p.history_base.is_none();
            Some(UsageLine::SessionMeta {
                timestamp: l.timestamp.unwrap_or_default(),
                parent,
                copied_history,
                cwd: p.cwd.unwrap_or_default(),
            })
        }
        Some("turn_context") => p.model.filter(|m| !m.is_empty()).map(UsageLine::Model),
        // Threads without a turn_context (subagents and such) write the model here, often after the first token_count.
        Some("event_msg") if p.kind.as_deref() == Some("thread_settings_applied") => {
            p.thread_settings.and_then(|t| t.model).filter(|m| !m.is_empty()).map(UsageLine::Model)
        }
        Some("event_msg") if p.kind.as_deref() == Some("token_count") => {
            Some(UsageLine::TokenCount { timestamp: l.timestamp.unwrap_or_default(), info: p.info, rate_limits: p.rate_limits })
        }
        _ => None,
    }
}

/// Decode one Codex rollout line that carries a string `timestamp` and non-null `payload.rate_limits`.
pub fn parse_rate_line(line: &[u8]) -> Option<(String, XRate)> {
    let l: RateLine = serde_json::from_slice(line).ok()?;
    Some((l.timestamp?, l.payload?.rate_limits?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_session_meta_model_token_count_and_rate_lines() {
        let meta = br#"{"timestamp":"2026-09-28T00:00:00Z","type":"session_meta","payload":{"id":"k","cwd":"/w","source":{"subagent":{"thread_spawn":{"parent_thread_id":"p1"}}}}}"#;
        assert_eq!(
            parse_usage_line(meta),
            Some(UsageLine::SessionMeta {
                timestamp: "2026-09-28T00:00:00Z".into(),
                parent: Some("p1".into()),
                copied_history: true,
                cwd: "/w".into(),
            })
        );

        let paged = br#"{"timestamp":"2026-09-28T00:00:00Z","type":"session_meta","payload":{"id":"f","cwd":"/w","forked_from_id":"p1","history_base":{"thread_id":"p1"}}}"#;
        assert_eq!(
            parse_usage_line(paged),
            Some(UsageLine::SessionMeta {
                timestamp: "2026-09-28T00:00:00Z".into(),
                parent: None,
                copied_history: false,
                cwd: "/w".into(),
            })
        );

        let settings = br#"{"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"model":"gpt-5.6-sol"}}}"#;
        assert_eq!(parse_usage_line(settings), Some(UsageLine::Model("gpt-5.6-sol".into())));

        let tc = br#"{"timestamp":"2026-09-28T00:00:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":1000},"last_token_usage":{"input_tokens":900,"cached_input_tokens":800,"cache_write_input_tokens":null,"output_tokens":100,"total_tokens":1000}},"rate_limits":{"primary":{"used_percent":null,"window_minutes":300},"plan_type":"plus"}}}"#;
        let Some(UsageLine::TokenCount { timestamp, info, rate_limits }) = parse_usage_line(tc) else {
            panic!("expected token_count");
        };
        assert_eq!(timestamp, "2026-09-28T00:00:05Z");
        assert_eq!(info.unwrap().last_token_usage.unwrap().split_tokens(), [100, 0, 0, 800, 100]);
        assert_eq!(rate_limits.as_ref().unwrap().plan_type.as_deref(), Some("plus"));
        assert_eq!(rate_limits.unwrap().primary.unwrap().used_percent, 0.0);

        let (ts, rate) = parse_rate_line(tc).unwrap();
        assert_eq!((ts.as_str(), rate.plan_type.as_deref()), ("2026-09-28T00:00:05Z", Some("plus")));
        assert_eq!(parse_rate_line(br#"{"payload":{"rate_limits":null}}"#), None);
        assert_eq!(parse_usage_line(b"not json"), None);
    }
}
