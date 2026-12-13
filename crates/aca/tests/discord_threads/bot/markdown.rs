//! What a session says, as Discord is sent it: its markdown turned into what Discord shows (a table a list, deep headings
//! bold lines…), cut into messages without breaking a code block, the mark on a line of its own before a block; and a
//! screen cleaned up before it's shown.
use super::*;

const PLUGIN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugins/discord");

/// The pure functions, by themselves (markdown.py): no bytecode is left next to the plugin
#[test]
fn the_markdown_screen_and_typed_answer_rules_hold_on_their_own() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/discord_threads/markdown.py");
    let out = std::process::Command::new("python3").args(["-B", script, PLUGIN]).output().unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!walk_has_pycache(std::path::Path::new(PLUGIN)), "bytecode written next to the plugin");
}

/// Every code block in it is closed
fn paired(text: &str) -> bool {
    let mut open: Option<String> = None;
    for line in text.lines() {
        let t = line.trim_start();
        let fence: String = t.chars().take_while(|c| *c == '`').collect();
        match &open {
            Some(f) if fence.len() >= f.len() && t[fence.len()..].trim().is_empty() => open = None,
            None if fence.len() >= 3 => open = Some(fence),
            _ => {}
        }
    }
    open.is_none()
}

/// A reply with a table, a deep heading, task boxes and a code block holding a table: turned into what Discord shows, the
/// code block as it was; starting with a heading, the mark has a line of its own. A 3000-character reply with a code block
/// across the 2000th: two messages, each with its code blocks closed. A long question: its buttons on the last message
#[test]
fn replies_are_sent_as_discord_shows_markdown_and_cut_without_breaking_code_blocks() {
    let Some(sb) = Sandbox::new("dmd-post") else { return };
    desk(&sb);
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "写报告", "--hold"]);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.setting("mention", ME);
    discord.emit("turn.done", &id, &["last=first"]);
    let thread = discord.thread(&id);
    let posted = format!("channels/{thread}/messages");
    discord.calls();

    let reply = [
        "## 结果",
        "| 项 | 状态 | 备注 |",
        "|---|:---:|---|",
        "| 构建 | 通过 | 12s |",
        "| 测试 | 失败 | 3 个 |",
        "#### 下一步",
        "- [ ] 修测试",
        "- [x] 写报告",
        "---",
        "```md",
        "| a | b |",
        "|---|---|",
        "```",
    ]
    .join("\n");
    discord.emit("turn.done", &id, &[&format!("last={reply}")]);
    let want = [
        "✓",
        "## 结果",
        "- **构建** · 状态: 通过 · 备注: 12s",
        "- **测试** · 状态: 失败 · 备注: 3 个",
        "**下一步**",
        "- ☐ 修测试",
        "- ☑ 写报告",
        "",
        "```md",
        "| a | b |",
        "|---|---|",
        "```",
    ]
    .join("\n");
    assert_eq!(discord.calls(), [json!(["POST", posted, line(&want)])]);
    // Not a block: the mark stays in front
    discord.emit("turn.done", &id, &["last=改好了"]);
    assert_eq!(discord.calls(), [json!(["POST", posted, line("✓ 改好了")])]);

    // 3000 characters, a code block from 600 to 2800: two messages, the block closed at the end of the first and opened again
    let code: String = (0..42).map(|n| format!("x = {n:04}  # {}\n", "z".repeat(40))).collect();
    let head = format!("说明\n{}\n", "字".repeat(595));
    let long = format!("{head}```py\n{code}```\n{}", "尾".repeat(3000 - 2 - head.chars().count() - code.chars().count() - 10));
    discord.emit("turn.done", &id, &[&format!("last={long}")]);
    let calls = discord.calls();
    let parts: Vec<&str> = calls.iter().map(|c| c[2]["content"].as_str().unwrap()).collect();
    assert_eq!(parts.len(), 2, "{parts:?}");
    assert!(parts.iter().all(|p| p.chars().count() <= 2000 && paired(p)), "{parts:?}");
    assert!(parts[0].starts_with("✓ 说明\n") && parts[0].ends_with("\n```") && parts[1].starts_with("```py\nx = "), "{parts:?}");

    // A question longer than a message: the @ on the first part, its buttons on the last
    let ask = format!("## 选哪个\n{}", format!("{}\n", "问".repeat(69)).repeat(30));
    discord.emit("agent.waiting", &id, &[&format!("ask={ask}"), "kind=choice", r#"options=["A","B"]"#]);
    let calls = discord.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0][2]["content"].as_str().unwrap().starts_with("? <@42>\n## 选哪个\n"), "{calls:?}");
    assert_eq!(calls[0][2]["allowed_mentions"], json!({"parse":[],"users":[ME]}));
    assert!(calls[0][2].get("components").is_none() && calls[1][2]["components"].is_array(), "{calls:?}");
    assert_eq!(calls[1][2]["allowed_mentions"], json!({"parse":[]}));
}

/// /aca show and a card quote the last reply as Discord shows it: a table there is a list too
#[test]
fn show_and_the_card_quote_the_last_reply_as_discord_shows_it() {
    let Some(sb) = Sandbox::new("dmd-show") else { return };
    desk(&sb);
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "表格"]);
    let pane = sb.pane(&id);
    sb.hook(&id, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"go"}"#);
    let stop = json!({"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"| 键 | 值 |\n|---|---|\n| port | 8080 |","background_tasks":[]});
    sb.hook(&id, &pane, &stop.to_string());
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.feed(&[slash(1, "111", "show", &[("session", json!(id))])]);
    let shown = said_back(&discord.calls());
    assert!(shown.ends_with("\n>>> - **port**: 8080"), "{shown}");
    discord.feed(&[click(2, "111", &format!("aca:card:{id}"), &[], json!({"id":"9001","channel_id":"111"}))]);
    let calls = discord.calls();
    let card = calls.iter().find(|c| c[1] == original(2)).unwrap()[2]["content"].as_str().unwrap().to_string();
    assert!(card.lines().any(|l| l == "> - **port**: 8080"), "{card}");
}

/// The screen: a rule 300 wide comes as 20, no line ends in spaces, blank lines don't pile up
#[test]
fn a_screen_is_shown_with_its_rules_shortened_and_its_line_ends_trimmed() {
    let Some(sb) = Sandbox::new("dmd-screen") else { return };
    sb.screen_tools();
    desk(&sb);
    let id = sb.aca(&["new", "scr", &sb.proj(), "-t", "宽屏"]);
    let pane = sb.pane(&id);
    sb.tmux(&["resize-window", "-t", &pane, "-x", "320", "-y", "30"]);
    let rule = "─".repeat(300);
    sb.set_screen(&id, &pane, &format!("顶上\n{rule}\n\n\n\n中间   \n{rule}\n❯ "));
    assert!(sb.wait_screen(&pane, "中间").contains(&rule));
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.feed(&[slash(1, "111", "screen", &[("session", json!(id))])]);
    let calls = discord.calls();
    let text = calls.iter().find(|c| c[1] == original(1)).unwrap()[2]["content"].as_str().unwrap().to_string();
    let inner: Vec<&str> = text.strip_prefix("```\n").unwrap().strip_suffix("\n```").unwrap().lines().collect();
    let short = "─".repeat(20);
    assert_eq!(inner, ["顶上", short.as_str(), "", "中间", short.as_str(), "❯"], "{text}");
}
