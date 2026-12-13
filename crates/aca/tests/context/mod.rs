//! How full a session's context is, end to end: read off its record and shown in `aca ls` / `show`, the router's
//! `sessions` / `look` and the desk's handoff, with a mark at `[router] compact_at`; messages for a session
//! compacting (or about to) wait for it to finish, a compaction asked for mid-turn goes in ahead of a message sent after it,
//! and the router's `compact` starts a stopped session first.
use super::{Sandbox, add_config, router_tool, write};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const PRE: &str = r#"{"hook_event_name":"PreCompact","trigger":"manual","session_id":"c1"}"#;
const POST: &str = r#"{"hook_event_name":"PostCompact","trigger":"manual","session_id":"c1"}"#;
const SUBMIT: &str = r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"go"}"#;
const STOP: &str = r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"ok"}"#;
/// A Claude turn under way, as its screen shows it
const RUNNING: &str = "✻ Pondering… (3s · esc to interrupt)\n❯ ";

/// The catalog Claude Code keeps in an account's config directory, cut down to its shape
const CATALOG: &str = r#"{"version":2,"fetchedAt":1,"catalog":{"surface":"cc","config":{"id":"cc","models":[{"id":"claude-opus-5-5","runtime":{"max_input_tokens":1000000,"max_output_tokens":128000}},{"id":"claude-haiku-4-5-20251001","runtime":{"max_input_tokens":200000}}]}}}"#;

/// A Claude record: what the user said, then one reply per (input, cache creation, cache read)
fn claude_record(turns: &[(u64, u64, u64)]) -> String {
    let mut out = String::new();
    for (i, t) in turns.iter().enumerate() {
        out += &json!({"type":"user","isSidechain":false,"message":{"role":"user","content":format!("第 {i} 句")}}).to_string();
        out += "\n";
        let usage = json!({"input_tokens":t.0,"cache_creation_input_tokens":t.1,"cache_read_input_tokens":t.2,"output_tokens":50});
        let reply = json!({"role":"assistant","model":"claude-opus-5-5","content":[{"type":"text","text":"好"}],"usage":usage});
        out += &json!({"type":"assistant","isSidechain":false,"message":reply}).to_string();
        out += "\n";
    }
    out
}

/// A Codex rollout whose last request sent `input` into a window of `window`
fn codex_record(input: u64, window: u64) -> String {
    let meta = json!({"timestamp":"2026-11-29T04:49:46Z","type":"session_meta","payload":{"id":"x"}});
    let count = |n: u64| {
        json!({"timestamp":"2026-11-29T04:50:32Z","type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"input_tokens":n * 3,"cached_input_tokens":n,"output_tokens":9,"total_tokens":n * 3},
            "last_token_usage":{"input_tokens":n,"cached_input_tokens":n / 2,"output_tokens":9,"total_tokens":n},
            "model_context_window":window},"rate_limits":{"limit_id":"codex"}}})
    };
    let reply = json!({"timestamp":"2026-11-29T04:50:40Z","type":"response_item","payload":{"type":"message","role":"assistant"}});
    [meta, count(input / 2), count(input), reply].map(|v| v.to_string() + "\n").concat()
}

/// It has talked once and finished its turn, its record where its hooks say: `conv` names the record (as Claude's does), so
/// starting it again resumes it
fn talked(sb: &Sandbox, tool: &str, id: &str, conv: &str, record: &str) {
    let pane = sb.pane(id);
    let file = sb.home.join("records").join(format!("{conv}.jsonl"));
    write(&file, record);
    let common = format!("\"session_id\":\"{conv}\",\"transcript_path\":\"{}\"", file.display());
    for (ev, more) in [
        ("SessionStart", ",\"source\":\"startup\""),
        ("UserPromptSubmit", ",\"prompt\":\"在吗\""),
        ("Stop", ",\"last_assistant_message\":\"在\",\"background_tasks\":[]"),
    ] {
        sb.hook_as(tool, id, &pane, &format!("{{\"hook_event_name\":\"{ev}\",{common}{more}}}"));
    }
    sb.aca(&["seen", id]);
}

fn line_of<'a>(text: &'a str, id: &str) -> &'a str {
    text.lines().find(|l| l.contains(id)).unwrap_or_else(|| panic!("缺 {id}:\n{text}"))
}

/// Every place a router or a person reads sessions off says how full each one's context is: a share of its window
/// (Claude's from the catalog in its account's config directory, Codex's from its own record), with the mark at
/// `[router] compact_at` (50 by default); compacted with nothing sent since, "just compacted"; not Claude or Codex, nothing
#[test]
fn how_full_a_context_is_shows_wherever_sessions_are_read_with_a_mark_at_the_threshold() {
    let Some(sb) = Sandbox::new("ctx-show") else { return };
    sb.screen_tools();
    let cc = sb.home.join("cc");
    write(&cc.join("cache/model-catalog/org-user-cc.json"), CATALOG);
    let scratch = sb.home.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    add_config(&sb, &format!("[accounts.claude]\nt = {:?}\n[scratch]\ndir = {:?}\n", cc, scratch));
    let dir = sb.proj();
    sb.aca(&["group", "create", "p", &dir]);
    sb.aca(&["group", "create", "随手问", scratch.to_str().unwrap()]);
    let full = sb.aca(&["new", "scr:t", &dir, "-g", "p", "-t", "满的"]);
    let light = sb.aca(&["new", "scr:t", &dir, "-g", "p", "-t", "轻的"]);
    let cx = sb.aca(&["new", "fcx", &dir, "-g", "p", "-t", "codex的"]);
    let sh = sb.aca(&["new", "shell", &dir, "-g", "p", "-t", "终端"]);
    for (id, screen) in [(&full, "W1\n❯ "), (&light, "W2\n❯ "), (&cx, "W3\n› ")] {
        sb.set_screen(id, &sb.pane(id), screen);
    }
    // Two turns: the last one counts (620k of 1M), not the first
    talked(&sb, "claude", &full, "c-full", &claude_record(&[(10, 1_000, 99_000), (400, 19_600, 600_000)]));
    talked(&sb, "claude", &light, "c-light", &claude_record(&[(5, 5, 309_990)]));
    talked(&sb, "codex", &cx, "c-cx", &codex_record(49_630, 258_400));

    // aca ls, piped (the version scripts read): after how long idle
    let ls = sb.aca(&["ls"]);
    assert!(line_of(&ls, &full).ends_with("  上下文 62% 需压缩"), "{ls}");
    assert!(line_of(&ls, &light).ends_with("  上下文 31%"), "{ls}");
    assert!(line_of(&ls, &cx).ends_with("  上下文 19%"), "{ls}");
    assert!(!line_of(&ls, &sh).contains("上下文"), "{ls}");
    // --json: the numbers and the mark as fields; null where there's nothing to say
    let rows: Value = sb.json(&["ls", "--json"]);
    let ctx = |id: &str| rows.as_array().unwrap().iter().find(|r| r["id"] == id).unwrap()["context"].clone();
    assert_eq!(ctx(&full), json!({"tokens":620_000,"window":1_000_000,"percent":62,"compacted":false,"over":true}));
    assert_eq!(ctx(&light), json!({"tokens":310_000,"window":1_000_000,"percent":31,"compacted":false,"over":false}));
    assert_eq!(ctx(&cx), json!({"tokens":49_630,"window":258_400,"percent":19,"compacted":false,"over":false}));
    assert_eq!(ctx(&sh), Value::Null);
    // aca show, its --json and --summary (what the router's look prints first)
    assert!(line_of(&sb.aca(&["show", &full]), &full).ends_with("  上下文 62% 需压缩"));
    assert_eq!(sb.json(&["show", &full, "--json"])["context"], ctx(&full));
    assert_eq!(sb.aca(&["show", &light, "--summary"]), "○ 空闲  轻的  上下文 31%");
    assert!(!sb.aca(&["show", &sh, "--summary"]).contains("上下文"));

    // The router's sessions and look, which are those commands
    let router = sb.aca(&["new", "fake", &dir, "-g", "p", "-t", "router", "--hold"]);
    sb.aca(&["group", "router", "p", &router]);
    sb.aca(&["plugin", "install", "aca.router"]);
    let sessions = router_tool(&sb, &router, "sessions", json!({}));
    assert!(line_of(&sessions, &full).contains("  满的  上下文 62% 需压缩"), "{sessions}");
    assert!(line_of(&sessions, &cx).contains("  codex的  上下文 19%"), "{sessions}");
    let look = router_tool(&sb, &router, "look", json!({"id": full}));
    assert!(look.starts_with("○ 空闲  满的  上下文 62% 需压缩"), "{look}");
    // The desk's handoff names each project's recent sessions, with it
    let desk = sb.aca(&["new", "fake", scratch.to_str().unwrap(), "-g", "随手问", "-t", "总台", "--hold"]);
    sb.aca(&["group", "router", "随手问", &desk]);
    sb.aca(&["start", &desk]);
    let opening = sb.home.join(format!("open-{desk}"));
    assert!(sb.until(|| std::fs::read_to_string(&opening).is_ok_and(|s| s.contains("总台交接 · 项目"))));
    let opening = std::fs::read_to_string(&opening).unwrap();
    let handoff = opening.split("项目交接 · 随手问").next().unwrap();
    assert!(line_of(handoff, &full).ends_with("  满的  上下文 62% 需压缩"), "{handoff}");
    assert!(line_of(handoff, &light).ends_with("  轻的  上下文 31%"), "{handoff}");

    // Compacted with nothing sent since: no number from before it, and no mark
    let file = sb.home.join("records/c-full.jsonl");
    let boundary = r#"{"parentUuid":null,"isSidechain":false,"type":"system","subtype":"compact_boundary","content":"Conversation compacted","compactMetadata":{"trigger":"manual","preTokens":620400,"postTokens":18013}}"#;
    write(&file, &(std::fs::read_to_string(&file).unwrap() + boundary + "\n"));
    assert!(line_of(&sb.aca(&["ls"]), &full).ends_with("  上下文 刚压缩"));
    assert_eq!(
        sb.json(&["show", &full, "--json"])["context"],
        json!({"tokens":0,"window":null,"percent":null,"compacted":true,"over":false})
    );
    // The next request after it counts again
    write(&file, &(std::fs::read_to_string(&file).unwrap() + &claude_record(&[(3, 60_000, 8_000)])));
    assert!(line_of(&sb.aca(&["ls"]), &full).ends_with("  上下文 7%"));
}

/// `[router] compact_at` moves the mark, 0 takes it away; written wrong, 50 is used and commands say so
#[test]
fn compact_at_moves_the_mark_and_a_mistake_falls_back_to_50_and_is_said() {
    let Some(sb) = Sandbox::new("ctx-at") else { return };
    sb.screen_tools();
    let cc = sb.home.join("cc");
    write(&cc.join("cache/model-catalog/org-user-cc.json"), CATALOG);
    let base = std::fs::read_to_string(sb.home.join("config/config.toml")).unwrap() + &format!("[accounts.claude]\nt = {:?}\n", cc);
    write(&sb.home.join("config/config.toml"), &base);
    let id = sb.aca(&["new", "scr:t", &sb.proj(), "-t", "满的"]);
    sb.set_screen(&id, &sb.pane(&id), "W1\n❯ ");
    talked(&sb, "claude", &id, "c-at", &claude_record(&[(1, 0, 619_999)]));
    let over = |router: &str| {
        write(&sb.home.join("config/config.toml"), &format!("{base}[router]\n{router}\n"));
        let o = sb.run(&["show", &id, "--json"]);
        assert!(o.status.success(), "{o:?}");
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        (v["context"]["over"].as_bool().unwrap(), String::from_utf8_lossy(&o.stderr).into_owned())
    };
    assert_eq!(over("compact_at = 70"), (false, String::new()));
    assert_eq!(over("compact_at = 62"), (true, String::new()));
    assert_eq!(over("compact_at = 0"), (false, String::new()));
    let (marked, said) = over("compact_at = \"一半\"");
    assert!(marked && said.contains("compact_at") && said.contains("50"), "{said}");
    // Your own window for the tool wins over the catalog's
    write(&sb.home.join("config/config.toml"), &base.replace("[tools.scr]\n", "[tools.scr]\ncontext_window = 2000000\n"));
    let o = sb.json(&["show", &id, "--json"]);
    assert_eq!((o["context"]["window"].as_u64(), o["context"]["percent"].as_u64()), (Some(2_000_000), Some(31)));
}

/// While it compacts nothing is typed into it: the message waits, saying why, and goes in once PostCompact comes. Left for
/// after its turn: waits too, and goes in after the compaction that turn's end starts
#[test]
fn a_message_waits_while_the_session_compacts_and_goes_in_once_that_is_done() {
    let Some(sb) = Sandbox::new("ctx-hold") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "scr", &sb.proj()]);
    let pane = sb.pane(&id);
    let screen = || sb.tmux(&["capture-pane", "-p", "-t", &pane]);
    sb.set_screen(&id, &pane, "H1\n❯ ");
    sb.hook(&id, &pane, PRE);
    let said = sb.aca(&["msg", &id, "第一句话"]);
    assert!(said.ends_with("暂存:它正在压缩上下文:压完再送达"), "{said}");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!screen().contains("第一句话"), "{}", screen());
    sb.set_screen(&id, &pane, "H2\n❯ ");
    sb.hook(&id, &pane, POST);
    assert!(sb.until(|| screen().contains("第一句话")), "{}", screen());

    // A compaction left for after this turn: held too, through the compaction its end starts
    sb.set_screen(&id, &pane, &format!("H3\n{RUNNING}"));
    sb.hook(&id, &pane, SUBMIT);
    assert_eq!(sb.aca(&["compact", &id, "--after-turn"]), "这一轮结束后压缩");
    let said = sb.aca(&["msg", &id, "第二句话"]);
    assert!(said.ends_with("暂存:它这一轮结束后要压缩上下文:压完再送达"), "{said}");
    sb.set_screen(&id, &pane, "H4\n❯ ");
    sb.hook(&id, &pane, STOP);
    assert!(sb.until(|| screen().contains("/compact")), "{}", screen());
    assert!(!screen().contains("第二句话"), "{}", screen());
    sb.hook(&id, &pane, PRE);
    sb.set_screen(&id, &pane, "H5\n✻ Compacting conversation… (2s · esc to interrupt)\n❯ ");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!screen().contains("第二句话"), "{}", screen());
    sb.set_screen(&id, &pane, "H6\n❯ ");
    sb.hook(&id, &pane, POST);
    assert!(sb.until(|| screen().contains("第二句话")), "{}", screen());
}

/// The race at a turn's end: a router compacts a session mid-turn, then messages it at once. When the turn ends, `/compact`
/// goes in first; the message only after PostCompact
#[test]
fn compacted_mid_turn_then_messaged_the_compact_goes_in_first_and_the_message_after_it_is_done() {
    let Some(sb) = Sandbox::new("ctx-race") else { return };
    sb.screen_tools();
    let dir = sb.proj();
    sb.aca(&["group", "create", "p", &dir]);
    let router = sb.aca(&["new", "fake", &dir, "-g", "p", "-t", "router", "--hold"]);
    let worker = sb.aca(&["new", "scr", &dir, "-g", "p", "-t", "worker"]);
    sb.aca(&["group", "router", "p", &router]);
    sb.aca(&["plugin", "install", "aca.router"]);
    let pane = sb.pane(&worker);
    let screen = || sb.tmux(&["capture-pane", "-p", "-t", &pane]);
    sb.set_screen(&worker, &pane, &format!("R1\n{RUNNING}"));
    sb.hook(&worker, &pane, SUBMIT);
    assert_eq!(router_tool(&sb, &router, "compact", json!({"id": worker, "hint": "留下登录的讨论"})), "这一轮结束后压缩");
    let said = router_tool(&sb, &router, "message", json!({"to": worker, "text": "接着查支付"}));
    assert!(said.ends_with("暂存:它这一轮结束后要压缩上下文:压完再送达"), "{said}");
    sb.set_screen(&worker, &pane, "R2\n❯ ");
    sb.hook(&worker, &pane, STOP);
    assert!(sb.until(|| screen().contains("/compact 留下登录的讨论")), "{}", screen());
    // What the turn's end left to deliver one second later went nowhere: the compaction was on its way already
    std::thread::sleep(Duration::from_millis(2500));
    assert!(!screen().contains("接着查支付"), "{}", screen());
    sb.hook(&worker, &pane, PRE);
    sb.set_screen(&worker, &pane, "R3\n❯ ");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!screen().contains("接着查支付"), "{}", screen());
    sb.hook(&worker, &pane, POST);
    assert!(sb.until(|| screen().contains("接着查支付")), "{}", screen());
}

/// A compaction that never reports finishing (it failed: Claude says nothing) holds messages for 30 minutes after it
/// started at most, and one set on its way for 3; then they go in, without any hook. The clock is set back here instead of
/// waiting it out
#[test]
fn a_compaction_that_never_finishes_holds_messages_only_until_its_limit() {
    let Some(sb) = Sandbox::new("ctx-limit") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "scr", &sb.proj()]);
    let pane = sb.pane(&id);
    let screen = || sb.tmux(&["capture-pane", "-p", "-t", &pane]);
    sb.set_screen(&id, &pane, "L1\n❯ ");
    sb.hook(&id, &pane, PRE);
    let run = sb.home.join(format!("state/run/{id}.json"));
    let set = |key: &str, ago: u64| {
        let mut r: Value = serde_json::from_slice(&std::fs::read(&run).unwrap()).unwrap();
        r[key] = (aca_core::paths::now() - ago).into();
        write(&run, &r.to_string());
    };
    // Started 29 minutes 56 seconds ago: four seconds to go
    set("compacting", 30 * 60 - 4);
    let t = Instant::now();
    let said = sb.aca(&["msg", &id, "迟到的话"]);
    assert!(said.ends_with("暂存:它正在压缩上下文:压完再送达"), "{said}");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!screen().contains("迟到的话"), "{}", screen());
    assert!(sb.until(|| screen().contains("迟到的话")), "{}", screen());
    assert!(t.elapsed() >= Duration::from_secs(3), "{:?}", t.elapsed());
    // Set on its way and never started: 3 minutes at most
    sb.set_screen(&id, &pane, "L2\n❯ ");
    set("compacting", 3600);
    set("compact_pending", 180 - 4);
    let said = sb.aca(&["msg", &id, "又一句"]);
    assert!(said.ends_with("暂存:它正在压缩上下文:压完再送达"), "{said}");
    assert!(sb.until(|| screen().contains("又一句")), "{}", screen());
}

/// The router's compact tool on a stopped session (idle ones get stopped, by `[idle] stop_after` say): started first, resuming
/// its conversation, then compacted; what's sent to it meanwhile waits for the compaction. Archived, or never spoken to:
/// refused
#[test]
fn the_routers_compact_starts_a_stopped_session_first_and_messages_wait_for_the_compaction() {
    let Some(sb) = Sandbox::new("ctx-start") else { return };
    sb.screen_tools();
    let dir = sb.proj();
    sb.aca(&["group", "create", "p", &dir]);
    let router = sb.aca(&["new", "fake", &dir, "-g", "p", "-t", "router", "--hold"]);
    sb.aca(&["group", "router", "p", &router]);
    sb.aca(&["plugin", "install", "aca.router"]);
    let worker = sb.aca(&["new", "scr", &dir, "-g", "p", "-t", "worker"]);
    sb.set_screen(&worker, &sb.pane(&worker), "S1\n❯ ");
    talked(&sb, "claude", &worker, "c-stopped", &claude_record(&[(1, 1, 600_000)]));
    // Its hooks carry its own conversation: the one it resumes
    let pre = PRE.replace("\"c1\"", "\"c-stopped\"");
    let post = POST.replace("\"c1\"", "\"c-stopped\"");
    sb.aca(&["stop", &worker]);
    let state = || sb.json(&["show", &worker, "--json"]);
    assert!(sb.until(|| matches!(state()["state"].as_str(), Some("stopped" | "exited"))), "{}", state());
    // Without --start the command line still refuses, saying how
    let o = sb.run(&["compact", &worker]);
    assert!(o.status.code() == Some(1) && String::from_utf8_lossy(&o.stderr).contains("或加 --start"), "{o:?}");

    write(&sb.home.join("screens").join(&worker), "S2\n❯ ");
    // Its pane once started again
    let screen = || sb.tmux(&["capture-pane", "-p", "-t", &sb.pane(&worker)]);
    std::thread::scope(|s| {
        let call = s.spawn(|| router_tool(&sb, &router, "compact", json!({"id": worker, "hint": "留下支付"})));
        assert!(sb.until(|| state()["run"]["compact_pending"].as_u64().unwrap_or(0) > 0), "{}", state());
        let said = router_tool(&sb, &router, "message", json!({"to": worker, "text": "起来以后再说"}));
        assert!(said.ends_with("暂存:它正在压缩上下文:压完再送达"), "{said}");
        assert!(sb.until(|| screen().contains("/compact 留下支付")), "{}", screen());
        assert!(!screen().contains("起来以后再说"), "{}", screen());
        sb.hook(&worker, &sb.pane(&worker), &pre);
        assert_eq!(call.join().unwrap(), "已开始压缩");
        sb.set_screen(&worker, &sb.pane(&worker), "S3\n❯ ");
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!screen().contains("起来以后再说"), "{}", screen());
        sb.hook(&worker, &sb.pane(&worker), &post);
        assert!(sb.until(|| screen().contains("起来以后再说")), "{}", screen());
    });
    // It resumed its conversation rather than starting a new one
    assert_eq!(state()["conv"], "c-stopped");

    let fails = |id: &str, says: &str| {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"aca-router__compact","arguments":{"id": id}}});
        let out = sb.as_session(&router, &["plugin", "tools"], &format!("{req}\n"));
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
        assert!(reply["result"]["isError"] == true && text.contains(says), "{id}: {reply}");
    };
    let gone = sb.aca(&["new", "scr", &dir, "-g", "p", "--hold"]);
    sb.aca(&["archive", &gone]);
    fails(&gone, "已归档");
    let never = sb.aca(&["new", "scr", &dir, "-g", "p", "--hold"]);
    fails(&never, "还没有对话");
}
