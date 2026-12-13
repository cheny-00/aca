//! /aca compact and a card's Compact: the session's own /compact typed in from Discord, a line in its thread when it starts
//! and one more once it's done; in the main channel without a session, the desk.
use super::*;
use crate::add_config;

const PRE: &str = r#"{"hook_event_name":"PreCompact","trigger":"manual","session_id":"c1"}"#;
const POST: &str = r#"{"hook_event_name":"PostCompact","trigger":"manual","session_id":"c1"}"#;
const SUBMIT: &str = r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"go"}"#;
const STOP: &str = r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"ok"}"#;
/// A Claude turn under way, as its screen shows it
const RUNNING: &str = "✻ Pondering… (3s · esc to interrupt)\n❯ ";

/// Hands these to the handler while `meanwhile` plays the session's part (the handler waits for the compaction it started to
/// finish before it's done); returns the calls it made
fn feeding(discord: &Discord, lines: &[Value], meanwhile: impl FnOnce()) -> Vec<Value> {
    std::thread::scope(|s| {
        let fed = s.spawn(|| discord.feed(lines));
        meanwhile();
        fed.join().unwrap();
    });
    discord.calls()
}

/// Until a call made so far (not taken yet) has this text in it
fn until_called(sb: &Sandbox, text: &str) -> bool {
    sb.until(|| fs::read_to_string(sb.home.join("calls")).unwrap_or_default().contains(text))
}

/// The custom_ids on the card's own (last) row, with the session id taken off
fn card_verbs(card: &Value, id: &str) -> Vec<String> {
    let rows = card["data"]["components"].as_array().unwrap();
    rows.last().unwrap()["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["custom_id"].as_str().unwrap().strip_suffix(&format!(":{id}")).unwrap().to_string())
        .collect()
}

/// /aca compact by number from the main channel (with a hint), in the session's thread with none given, and in the main
/// channel with none given (the desk, which has no thread): its /compact typed in, "🗜 已开始压缩" (compacting) where its
/// lines go, and once PostCompact comes "✓ 已压缩" (compacted) there too. Running a turn: compacted once the turn ends.
/// What aca refuses is said as it says it
#[test]
fn aca_compact_types_its_command_from_discord_and_says_in_its_thread_when_it_starts_and_when_its_done() {
    let Some(sb) = Sandbox::new("dcompact") else { return };
    sb.screen_tools();
    // The desk, in a pane that draws an input box (so it can be typed into)
    add_config(&sb, &format!("[scratch]\ndir = {:?}\n", sb.proj()));
    let desk = sb.aca(&["new", "scr", &sb.proj(), "-g", "dispatch", "-t", "reception"]);
    sb.aca(&["group", "dir", "dispatch", &sb.proj()]);
    sb.aca(&["group", "router", "dispatch", &desk]);
    let dpane = sb.pane(&desk);
    sb.set_screen(&desk, &dpane, "E0\n❯ ");
    let worker = sb.aca(&["new", "scr", &sb.proj(), "-t", "E1"]);
    let wpane = sb.pane(&worker);
    let screen = |pane: &str| sb.tmux(&["capture-pane", "-p", "-t", pane]);
    sb.set_screen(&worker, &wpane, "E1\n❯ ");
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.emit("turn.done", &worker, &["last=x"]);
    let thread = discord.thread(&worker);
    let there = format!("channels/{thread}/messages");
    discord.feed(&[slash(1, "111", "ls", &[("show", json!("all"))])]);
    let (lines, _) = ls_lines(&said_back(&discord.calls()));
    let n = lines.iter().position(|l| line_title(l) == "E1").unwrap() + 1;

    // By number from the main channel, with a hint: the line in its thread, the reply only you see linking there
    let calls = feeding(&discord, &[slash(2, "111", "compact", &[("session", json!(n.to_string())), ("hint", json!("留下登录"))])], || {
        assert!(sb.wait_screen(&wpane, "/compact 留下登录").contains("/compact 留下登录"), "{}", screen(&wpane));
        sb.hook(&worker, &wpane, PRE);
        assert!(until_called(&sb, "已开始压缩"));
        sb.hook(&worker, &wpane, POST);
    });
    assert_eq!(
        calls,
        [
            json!(["POST", back(2), {"type":5,"data":{"flags":64}}]),
            json!(["POST", there, line("🗜 已开始压缩")]),
            json!(["PATCH", original(2), edited(&format!("🗜 已开始压缩 · <#{thread}>"))]),
            json!(["POST", there, line("✓ 已压缩")]),
        ]
    );

    // In its thread, none given: that session, the reply in the thread itself
    sb.set_screen(&worker, &wpane, "E2\n❯ ");
    let calls = feeding(&discord, &[slash(3, &thread, "compact", &[])], || {
        assert!(sb.wait_screen(&wpane, "/compact").contains("/compact"), "{}", screen(&wpane));
        sb.hook(&worker, &wpane, PRE);
        assert!(until_called(&sb, "已开始压缩"));
        sb.hook(&worker, &wpane, POST);
    });
    assert_eq!(
        calls,
        [
            json!(["POST", back(3), {"type":5,"data":{}}]),
            json!(["PATCH", original(3), edited("🗜 已开始压缩")]),
            json!(["POST", there, line("✓ 已压缩")]),
        ]
    );

    // In the main channel, none given: the desk. The main channel is its place: both lines there, for all to see
    let calls = feeding(&discord, &[slash(4, "111", "compact", &[])], || {
        assert!(sb.wait_screen(&dpane, "/compact").contains("/compact"), "{}", screen(&dpane));
        sb.hook(&desk, &dpane, PRE);
        assert!(until_called(&sb, "已开始压缩"));
        sb.hook(&desk, &dpane, POST);
    });
    assert_eq!(
        calls,
        [
            json!(["POST", back(4), {"type":5,"data":{}}]),
            json!(["PATCH", original(4), edited("🗜 已开始压缩")]),
            json!(["POST", "channels/111/messages", line("✓ 已压缩")]),
        ]
    );

    // Running a turn: compacted once it ends
    sb.set_screen(&worker, &wpane, &format!("E3\n{RUNNING}"));
    sb.hook(&worker, &wpane, SUBMIT);
    discord.feed(&[slash(5, &thread, "compact", &[])]);
    assert_eq!(
        discord.calls(),
        [json!(["POST", back(5), {"type":5,"data":{}}]), json!(["PATCH", original(5), edited("🗜 这一轮结束后压缩")])]
    );
    assert!(!screen(&wpane).contains("/compact"), "{}", screen(&wpane));
    sb.set_screen(&worker, &wpane, "E4\n❯ ");
    sb.hook(&worker, &wpane, STOP);
    assert!(sb.until(|| screen(&wpane).contains("/compact")), "{}", screen(&wpane));
    sb.hook(&worker, &wpane, PRE);
    sb.hook(&worker, &wpane, POST);
    assert!(discord.calls().is_empty());

    // aca's refusal, as it words it: a draft in its input box
    sb.set_screen(&worker, &wpane, "❯ 草稿");
    discord.feed(&[slash(6, &thread, "compact", &[])]);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(6), {"type":5,"data":{}}]),
            json!(["PATCH", original(6), edited("✕ 输入框中有未发送的内容,未压缩")]),
        ]
    );
}

/// A card has Compact only while its session could be typed into (idle, finished, failed), not while it runs a turn, waits
/// for you or is stopped; pressed, it does what /aca compact does
#[test]
fn a_cards_compact_shows_only_while_it_could_be_typed_into_and_does_what_aca_compact_does() {
    let Some(sb) = Sandbox::new("dcompact-card") else { return };
    let made = every_kind(&sb);
    let worker = sb.aca(&["new", "scr", &sb.proj(), "-t", "F1"]);
    let wpane = sb.pane(&worker);
    sb.set_screen(&worker, &wpane, "F1\n❯ ");
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let from_ls = json!({"id":"9001","channel_id":"111","content":"ls"});
    // Deferred, then the card edited in: what it says, as {"data": …}
    let card = |n: u64, id: &str| -> Value {
        discord.feed(&[click(n, "111", &format!("aca:card:{id}"), &[], from_ls.clone())]);
        json!({ "data": discord.calls()[1][2] })
    };
    let compact = "aca:compact".to_string();
    for (n, title) in [(1, "闲着"), (2, "读我"), (3, "坏了")] {
        assert!(card_verbs(&card(n, &made[title]), &made[title]).contains(&compact), "{title}");
    }
    for (n, title) in [(4, "跑着"), (5, "问你"), (6, "停了")] {
        assert!(!card_verbs(&card(n, &made[title]), &made[title]).contains(&compact), "{title}");
    }
    let shown = card(7, &worker);
    assert_eq!(card_verbs(&shown, &worker), ["aca:open", "aca:scr", "aca:compact", "aca:stop"]);
    let label = shown["data"]["components"].as_array().unwrap().last().unwrap()["components"][2]["label"].clone();
    assert_eq!(label, "压缩");

    // Pressed: as /aca compact from the main channel (no thread yet: both lines only to you)
    let calls = feeding(&discord, &[click(8, "111", &format!("aca:compact:{worker}"), &[], from_ls.clone())], || {
        assert!(sb.wait_screen(&wpane, "/compact").contains("/compact"));
        sb.hook(&worker, &wpane, PRE);
        assert!(until_called(&sb, "已开始压缩"));
        sb.hook(&worker, &wpane, POST);
    });
    assert_eq!(
        calls,
        [
            json!(["POST", back(8), {"type":5,"data":{"flags":64}}]),
            json!(["PATCH", original(8), edited("🗜 已开始压缩")]),
            json!(["POST", "webhooks/900/tok8", {"content":"✓ 已压缩","allowed_mentions":{"parse":[]},"flags":64}]),
        ]
    );
    // Gone since: said so
    sb.aca(&["rm", &worker]);
    discord.feed(&[click(9, "111", &format!("aca:compact:{worker}"), &[], from_ls)]);
    assert_eq!(discord.calls(), [json!(["POST", back(9), only_you("这个会话已经不在了")])]);
}

/// /aca registers compact, its descriptions in simplified and traditional Chinese too, session completing and not required;
/// /aca help has its line, and says the main channel's compact is the desk's
#[test]
fn aca_compact_is_registered_with_chinese_descriptions_and_in_help() {
    let Some(sb) = Sandbox::new("dcompact-reg") else { return };
    desk(&sb);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    discord.answer("GET", "channels/111/messages?limit=1", json!([msg(100, ME, "old")]));
    discord.calls();
    discord.feed(&[serde_json::from_str(READY).unwrap()]);
    let calls = discord.calls();
    let put = calls.iter().find(|c| c[0] == "PUT").unwrap();
    let subs = put[2][0]["options"].as_array().unwrap();
    let names: Vec<&str> = subs.iter().map(|s| s["name"].as_str().unwrap()).collect();
    let at = names.iter().position(|n| *n == "compact").unwrap();
    assert_eq!(names[at - 1], "interrupt");
    let sub = &subs[at];
    assert_eq!((&sub["type"], &sub["description"]), (&json!(1), &json!("Compact its context (/compact)")));
    assert_eq!(sub["description_localizations"], json!({"zh-CN":"压缩它的上下文(/compact)","zh-TW":"壓縮它的上下文(/compact)"}));
    let opts = sub["options"].as_array().unwrap();
    assert_eq!(opts.iter().map(|o| o["name"].as_str().unwrap()).collect::<Vec<_>>(), ["session", "hint"]);
    assert_eq!((&opts[0]["autocomplete"], &opts[0]["required"], &opts[0]["type"]), (&json!(true), &json!(false), &json!(3)));
    assert_eq!(
        opts[0]["description_localizations"],
        json!({"zh-CN":"会话(/aca ls 的编号、标题或 id);在会话的串里默认是它,在主频道默认是总台",
               "zh-TW":"會話(/aca ls 的編號、標題或 id);在會話的串裡默認是它,在主頻道默認是總台"})
    );
    assert_eq!((&opts[1]["required"], &opts[1]["type"]), (&json!(false), &json!(3)));
    assert_eq!(
        opts[1]["description_localizations"],
        json!({"zh-CN":"摘要里要留下什么(只有 Claude 收)","zh-TW":"摘要裡要留下什麼(只有 Claude 收)"})
    );

    discord.feed(&[slash(2, "111", "help", &[])]);
    let help = said_back(&discord.calls());
    assert!(help.contains("\n`/aca compact [session] [hint]` 压缩它的上下文(/compact)\n"), "{help}");
    assert!(help.contains("\n在主频道里,/aca compact 不填 session 就是总台。\n"), "{help}");
}
