//! Pure parser for Codex rollout dialog entries (messages, compaction summaries, and patched files).

use serde_json::Value;

/// What Codex injects for you at the start of each turn (AGENTS.md, environment, skill instructions...), not said by a person.
const INJECTED_PREFIXES: [&str; 7] = [
    "<environment_context>",
    "# AGENTS.md",
    "<user_instructions>",
    "<skill>",
    "<recommended_plugins>",
    "<codex_internal_context",
    "<turn_aborted>",
];

/// Speaker of a Codex dialog passage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogRole {
    User,
    Assistant,
    Summary,
}

/// One file change extracted from a Codex patch or `FileChange` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileChange<'a> {
    pub path: &'a str,
    pub deleted: bool,
}

/// One dialog-relevant item extracted from a parsed Codex rollout JSON line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogEntry<'a> {
    Message { role: DialogRole, text: String },
    Changes(Vec<FileChange<'a>>),
}

/// Codex: user / assistant messages in `response_item` (developer ones are system instructions, dropped), `compacted` from
/// compaction; changed files come from a successful apply_patch's `patch_apply_end`, newer versions also record a
/// `FileChange` (same paths, merged).
pub fn parse_dialog_line(v: &Value) -> Option<DialogEntry<'_>> {
    let p = &v["payload"];
    match (v["type"].as_str().unwrap_or(""), p["type"].as_str().unwrap_or("")) {
        ("response_item", "message") => {
            let role = match p["role"].as_str() {
                Some("user") => DialogRole::User,
                Some("assistant") => DialogRole::Assistant,
                _ => return None,
            };
            let parts: Vec<&str> = p["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| b["text"].as_str())
                .filter(|t| !INJECTED_PREFIXES.iter().any(|x| t.trim_start().starts_with(x)))
                .collect();
            let text = parts.join("\n");
            let text = text.trim();
            (!text.is_empty()).then(|| DialogEntry::Message { role, text: text.to_string() })
        }
        ("compacted", _) => {
            let text = p["message"].as_str().unwrap_or("").trim();
            (!text.is_empty()).then(|| DialogEntry::Message { role: DialogRole::Summary, text: text.to_string() })
        }
        ("event_msg", "patch_apply_end") if p["success"] == true => {
            let changes = parse_changes(&p["changes"]);
            (!changes.is_empty()).then_some(DialogEntry::Changes(changes))
        }
        ("event_msg", "item_completed") if p["item"]["type"] == "FileChange" && p["item"]["status"] == "completed" => {
            let changes = parse_changes(&p["item"]["changes"]);
            (!changes.is_empty()).then_some(DialogEntry::Changes(changes))
        }
        _ => None,
    }
}

/// `changes`: path → {type: add / update / delete, move_path}
fn parse_changes(c: &Value) -> Vec<FileChange<'_>> {
    let mut out = Vec::new();
    for (path, ch) in c.as_object().into_iter().flatten() {
        match ch["move_path"].as_str() {
            Some(to) => {
                out.push(FileChange { path, deleted: true });
                out.push(FileChange { path: to, deleted: false });
            }
            None => out.push(FileChange { path, deleted: ch["type"] == "delete" }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Option<DialogEntry<'static>> {
        let v: Value = serde_json::from_str(s).unwrap();
        match parse_dialog_line(&v)? {
            DialogEntry::Message { role, text } => Some(DialogEntry::Message { role, text }),
            DialogEntry::Changes(_) => unreachable!(),
        }
    }

    #[test]
    fn filters_injected_blocks_and_extracts_messages_and_file_changes() {
        assert_eq!(
            parse(
                r##"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions\n…"}]}}"##
            ),
            None
        );
        assert_eq!(
            parse(
                r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"sys"}]}}"#
            ),
            None
        );
        assert_eq!(
            parse(
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>…</environment_context>"},{"type":"input_text","text":"hi"}]}}"#
            ),
            Some(DialogEntry::Message { role: DialogRole::User, text: "hi".into() })
        );
        assert_eq!(
            parse(r#"{"type":"compacted","payload":{"message":"summary"}}"#),
            Some(DialogEntry::Message { role: DialogRole::Summary, text: "summary".into() })
        );
        assert_eq!(parse(r#"{"type":"compacted","payload":{"message":"  "}}"#), None);

        let moved: Value = serde_json::from_str(
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"FileChange","status":"completed","changes":{"/r/old.rs":{"type":"update","move_path":"/r/new.rs"},"/r/tmp.txt":{"type":"delete"}}}}}"#,
        )
        .unwrap();
        assert_eq!(
            parse_dialog_line(&moved),
            Some(DialogEntry::Changes(vec![
                FileChange { path: "/r/old.rs", deleted: true },
                FileChange { path: "/r/new.rs", deleted: false },
                FileChange { path: "/r/tmp.txt", deleted: true },
            ]))
        );

        let failed: Value = serde_json::from_str(
            r#"{"type":"event_msg","payload":{"type":"patch_apply_end","success":false,"changes":{"/r/a.rs":{"type":"update"}}}}"#,
        )
        .unwrap();
        assert_eq!(parse_dialog_line(&failed), None);
    }
}
