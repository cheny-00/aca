//! `c` then a key: what to copy from the highlighted session. `c` the last reply and `b` a reference (see `data::reference`) are
//! the list's own; here are the rest: `i` aca id (for commands like `aca move <id>`), `s` session id (Claude's / Codex's own
//! conversation id, for `claude --resume`), `p` path (the session's directory), `a` all (structured session metadata plus recent
//! conversation or screen output, bounded to stay safe under OSC 52). One that's missing (a plain tmux session has no aca id; one
//! that hasn't talked yet has no conversation id) says why instead.

use aca_core::{t, tr};

/// Maximum byte budget for the conversation/screen section of `c -> a` so header + content stays below the 64 KiB OSC 52 cap.
pub const ALL_CONTENT_MAX: usize = 48 * 1024;

/// The keys after `c` that copy one of these, with their names as the bottom bar says them
pub fn names() -> [(char, &'static str); 4] {
    [('i', "aca id"), ('s', t!("对话 id", "session id")), ('p', t!("路径", "path")), ('a', t!("全部", "all"))]
}

/// Builds the never-truncated metadata header for `c -> a`: Title, ACA ID (when registered), and existing `info` lines
/// (`Path:`, `Started in:`, `Session:`, `Home:`, and History's `Tool:` / `Group:` / `Host:`).
pub fn build_header(title: &str, id: &str, info: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let has_title = !title.is_empty();
    if has_title {
        lines.push(format!("Title: {title}"));
    }
    let id = id.trim();
    let has_id = !id.is_empty();
    if has_id {
        lines.push(format!("ACA ID: {id}"));
    }
    for raw in info.lines() {
        let line = raw.trim_end();
        if line.is_empty() {
            continue;
        }
        if (has_title && line.starts_with("Title: ")) || (has_id && line.starts_with("ACA ID: ")) {
            continue;
        }
        lines.push(line.to_string());
    }
    lines.join("\n")
}

/// Keeps the newest UTF-8 tail within `max_bytes`, preferring a clean line boundary when one exists.
fn tail_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    if max_bytes == 0 {
        return "";
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    if let Some(nl) = s[start..].find('\n') {
        let after = start + nl + 1;
        if after < s.len() {
            return &s[after..];
        }
    }
    &s[start..]
}

/// Combines the full metadata `header` with an optional bounded `content` block.
/// When `content` exceeds `max_content_bytes`, keeps the newest UTF-8 tail and prepends a truncation notice.
pub fn pack_all(header: &str, section: &str, content: &str, max_content_bytes: usize, full_hint: Option<&str>) -> String {
    let header = header.trim();
    let content = content.trim();
    if content.is_empty() {
        return header.to_string();
    }
    let body = if content.len() <= max_content_bytes {
        content.to_string()
    } else {
        let notice = match full_hint.map(str::trim).filter(|h| !h.is_empty()) {
            Some(hint) => tr!(
                "[... 前文已截断，仅保留最近内容；完整记录请运行: {hint} ...]",
                "[... earlier content truncated, keeping latest tail; full record: {hint} ...]"
            ),
            None => t!(
                "[... 前文已截断，仅保留最近内容 ...]",
                "[... earlier content truncated, keeping latest tail ...]"
            )
            .to_string(),
        };
        let tail_budget = max_content_bytes.saturating_sub(notice.len() + 2);
        let tail = tail_utf8(content, tail_budget).trim_start_matches('\n');
        if tail.is_empty() { notice } else { format!("{notice}\n\n{tail}") }
    };
    let section = section.trim();
    let block = if section.is_empty() { body } else { format!("--- {section} ---\n{body}") };
    if header.is_empty() { block } else { format!("{header}\n\n{block}") }
}

/// `c` then key: Some(Ok(text to copy)), Some(Err(why it's missing)); None = not one of these keys.
/// id: aca's session id (not registered = empty); info: `data::copy_text` (`Path: …`, `Session: …`, one per line)
pub fn pick(key: char, id: &str, info: &str) -> Option<Result<String, String>> {
    let line = |k: &str| info.lines().find_map(|l| l.strip_prefix(k)).unwrap_or("").trim().to_string();
    let (value, none) = match key {
        'i' => (id.to_string(), t!("A 接管后可用", "only after adopting with A")),
        's' => (line("Session: "), t!("暂无对话", "no conversation yet")),
        'p' => (line("Path: "), t!("目录未知", "directory unknown")),
        'a' => (build_header("", id, info), t!("没有信息", "nothing known")),
        _ => return None,
    };
    let name = names().into_iter().find(|(k, _)| *k == key).map_or("", |(_, n)| n);
    Some(if value.is_empty() { Err(tr!("{name}:{none}", "{name}: {none}")) } else { Ok(value) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aca_core::i18n::{self, Lang};

    #[test]
    fn each_key_copies_its_one_thing_and_a_missing_one_says_why() {
        i18n::with(Lang::Zh, || {
            let info = "Path: /w/app\nSession: 5f0c-uuid";
            assert_eq!(pick('i', "3f2a9c1e", info), Some(Ok("3f2a9c1e".into())));
            assert_eq!(pick('s', "3f2a9c1e", info), Some(Ok("5f0c-uuid".into())));
            assert_eq!(pick('p', "3f2a9c1e", info), Some(Ok("/w/app".into())));
            assert_eq!(pick('a', "3f2a9c1e", info), Some(Ok("ACA ID: 3f2a9c1e\nPath: /w/app\nSession: 5f0c-uuid".into())));
            // Plain tmux session that hasn't talked yet: only the directory
            assert_eq!(pick('i', "", "Path: /w/x"), Some(Err("aca id:A 接管后可用".into())));
            assert_eq!(pick('s', "", "Path: /w/x"), Some(Err("对话 id:暂无对话".into())));
            assert_eq!(pick('a', "", "Path: /w/x"), Some(Ok("Path: /w/x".into())));
            assert_eq!(pick('x', "id", info), None);
        });
    }

    #[test]
    fn pack_all_builds_structured_header_and_preserves_utf8_tail_when_truncated() {
        i18n::with(Lang::Zh, || {
            let header = build_header("修\n登录", "14d72a31", "Path: /w/app\nStarted in: /w\nSession: conv-1\nHome: /h/.claude");
            assert_eq!(
                header,
                "Title: 修 登录\nACA ID: 14d72a31\nPath: /w/app\nStarted in: /w\nSession: conv-1\nHome: /h/.claude"
            );

            // Empty content outputs header only, with no dangling section divider.
            assert_eq!(pack_all(&header, "Conversation", "   ", ALL_CONTENT_MAX, None), header);

            // Unregistered session omits ACA ID.
            let plain = build_header("dev-shell", "", "Path: /w/app");
            assert_eq!(plain, "Title: dev-shell\nPath: /w/app");
            assert_eq!(
                pack_all(&plain, "Screen", "$ cargo test", ALL_CONTENT_MAX, None),
                "Title: dev-shell\nPath: /w/app\n\n--- Screen ---\n$ cargo test"
            );

            // Content exceeding budget keeps header intact and preserves newest tail lines with a full-record hint.
            let long: String = (1..=40).map(|i| format!("第 {i:02} 行：中文對話內容\n")).collect();
            let packed = pack_all(&header, "对话内容（最近 5 轮）", &long, 260, Some("aca output '14d72a31' --file"));
            assert!(packed.starts_with(&format!("{header}\n\n--- 对话内容（最近 5 轮） ---\n")), "{packed}");
            assert!(packed.contains("aca output '14d72a31' --file"), "{packed}");
            assert!(packed.contains("第 40 行：中文對話內容"), "{packed}");
            assert!(!packed.contains("第 01 行"), "{packed}");

            // Single multibyte line without newlines still slices cleanly on a UTF-8 boundary.
            let single = "漢".repeat(120);
            let tail = tail_utf8(&single, 10);
            assert!(tail.len() <= 10 && tail == "漢漢漢", "{tail:?}");
        });
    }
}
