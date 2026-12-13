//! `aca compact`: has a session compact its context from outside, by typing its own command into its input box, and makes
//! sure it started; a compaction asked for mid-turn (by the session itself, or with --after-turn) is typed once that turn
//! ends; and the router's tool for it.
use super::{Sandbox, add_config, router_tool, write};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

const PRE: &str = r#"{"hook_event_name":"PreCompact","trigger":"manual","session_id":"c1"}"#;
const POST: &str = r#"{"hook_event_name":"PostCompact","trigger":"manual","session_id":"c1"}"#;
const SUBMIT: &str = r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"go"}"#;
const STOP: &str = r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"ok"}"#;
const ASK: &str = r#"{"hook_event_name":"PreToolUse","session_id":"c1","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"A 还是 B?","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]}]}}"#;
/// A Claude turn under way, as its screen shows it
const RUNNING: &str = "✻ Pondering… (3s · esc to interrupt)\n❯ ";

fn spawn(sb: &Sandbox, args: &[&str]) -> Child {
    sb.cmd().args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Idle: `/compact` and the hint typed into its input box, returning once its PreCompact hook comes (`--done`: once its
/// PostCompact comes too). Running or waiting for an answer: refused with exit 2 and what to do, or with `--wait` typed
/// once the turn ends. Not typed over a draft; typed but never started: an error, not a quiet success
#[test]
fn compact_types_its_command_into_an_idle_session_and_returns_once_it_started() {
    let Some(sb) = Sandbox::new("compact") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "scr", &sb.proj()]);
    let pane = sb.pane(&id);
    let screen = || sb.tmux(&["capture-pane", "-p", "-t", &pane]);
    sb.set_screen(&id, &pane, "A1\n❯ ");
    // The hint's line break becomes a space
    let child = spawn(&sb, &["compact", &id, "留下登录\n的讨论"]);
    assert!(sb.wait_screen(&pane, "/compact 留下登录 的讨论").contains("/compact 留下登录 的讨论"), "{}", screen());
    sb.hook(&id, &pane, PRE);
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{o:?}");
    assert_eq!(out(&o), "已开始压缩\n");
    // Still compacting: not typed again
    let o = sb.run(&["compact", &id]);
    assert!(!o.status.success() && err(&o).contains("正在压缩上下文"), "{o:?}");
    sb.hook(&id, &pane, POST);

    // --done: the start first, the finish once PostCompact comes
    sb.set_screen(&id, &pane, "A2\n❯ ");
    let mut child = spawn(&sb, &["compact", &id, "--done", "--json"]);
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(sb.wait_screen(&pane, "/compact").contains("/compact"), "{}", screen());
    sb.hook(&id, &pane, PRE);
    assert_eq!(lines.next().unwrap().unwrap(), r#"{"compact":"started"}"#);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(child.try_wait().unwrap().is_none(), "--done returned before it finished");
    sb.hook(&id, &pane, POST);
    assert_eq!(lines.next().unwrap().unwrap(), r#"{"compact":"done"}"#);
    assert!(child.wait().unwrap().success());

    // Running a turn: nothing typed, exit 2, saying when; --wait waits for the turn to end, then types it
    sb.set_screen(&id, &pane, &format!("A3\n{RUNNING}"));
    sb.hook(&id, &pane, SUBMIT);
    let o = sb.run(&["compact", &id]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err(&o).contains("正在运行:这一轮结束后再压缩"), "{o:?}");
    let child = spawn(&sb, &["compact", &id, "--wait", "20"]);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!screen().contains("/compact"), "{}", screen());
    sb.set_screen(&id, &pane, "A4\n❯ ");
    sb.hook(&id, &pane, STOP);
    assert!(sb.wait_screen(&pane, "/compact").contains("/compact"), "{}", screen());
    sb.hook(&id, &pane, PRE);
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success() && out(&o) == "已开始压缩\n", "{o:?}");
    sb.hook(&id, &pane, POST);
    // Still busy when --wait runs out: not typed
    sb.set_screen(&id, &pane, &format!("A5\n{RUNNING}"));
    sb.hook(&id, &pane, SUBMIT);
    let o = sb.run(&["compact", &id, "--wait", "1"]);
    assert!(o.status.code() == Some(1) && err(&o).contains("会话一直未空闲,未压缩"), "{o:?}");

    // Waiting for an answer: exit 2, pointing at aca answer
    sb.set_screen(&id, &pane, " ☐ 选择\nA 还是 B?\n❯ 1. A\n  2. B\nEnter to select · ↑/↓ to navigate · Esc to cancel");
    sb.hook(&id, &pane, ASK);
    let o = sb.run(&["compact", &id]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err(&o).contains("正在等待回应") && err(&o).contains(&format!("aca answer {id}")), "{o:?}");
    sb.hook(&id, &pane, STOP);

    // Text not sent yet in its input box: not typed over
    sb.set_screen(&id, &pane, "❯ 我的草稿");
    let o = sb.run(&["compact", &id]);
    assert!(o.status.code() == Some(1) && err(&o).contains("输入框中有未发送的内容"), "{o:?}");
    assert!(!screen().contains("/compact"), "{}", screen());

    // Typed, but no sign of starting within 8 seconds
    sb.set_screen(&id, &pane, "A6\n❯ ");
    let t = Instant::now();
    let o = sb.run(&["compact", &id]);
    assert!(o.status.code() == Some(1) && err(&o).contains("8 秒内没有开始压缩"), "{o:?}");
    assert!(t.elapsed() >= Duration::from_secs(8) && screen().contains("/compact"), "{}", screen());
}

/// Not running, archived, a shell, a tool it has no way for, a hint to Codex, no desk: refused, saying why
#[test]
fn compact_refuses_what_it_cant_compact_and_says_why() {
    let Some(sb) = Sandbox::new("compact-no") else { return };
    sb.screen_tools();
    add_config(&sb, "[tools.pp]\nkind = \"pi\"\n");
    let fails = |args: &[&str], code: i32, says: &str| {
        let o = sb.run(args);
        assert_eq!(o.status.code(), Some(code), "{args:?}: {o:?}");
        assert!(err(&o).contains(says), "{args:?}: {}", err(&o));
    };
    let held = sb.aca(&["new", "scr", &sb.proj(), "--hold"]);
    fails(&["compact", &held], 1, &format!("{held} 未在运行:先 aca start {held} 再压缩"));
    let gone = sb.aca(&["new", "scr", &sb.proj(), "--hold"]);
    sb.aca(&["archive", &gone]);
    fails(&["compact", &gone], 1, "已归档");
    let sh = sb.aca(&["new", "shell", &sb.proj()]);
    fails(&["compact", &sh], 1, "是 shell 会话,没有上下文可压缩");
    let pi = sb.aca(&["new", "pp", &sb.proj(), "--hold"]);
    fails(&["compact", &pi], 1, "pi 不支持从外面压缩上下文");
    let cx = sb.aca(&["new", "fcx", &sb.proj(), "--hold"]);
    fails(&["compact", &cx, "留下登录"], 1, "codex 的 /compact 不接受提示");
    fails(&["compact", "desk"], 3, "还没有总台");
    fails(&["compact", &held, "--wait", "5", "--after-turn"], 1, "只能选一个");
    fails(&["compact"], 1, "缺少会话 id");
}

/// Without hooks (adopted and not restarted yet, in a sandbox) the screen tells it started and finished; Codex's /compact
/// goes in bare
#[test]
fn compact_goes_by_the_screen_where_no_hook_says_it_started() {
    let Some(sb) = Sandbox::new("compact-cx") else { return };
    sb.screen_tools();
    let cx = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&cx);
    let screen = || sb.tmux(&["capture-pane", "-p", "-t", &pane]);
    sb.set_screen(&cx, &pane, "B1\n› \x1b[2mAsk Codex to do anything\x1b[0m");
    let mut child = spawn(&sb, &["compact", &cx, "--done"]);
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(sb.wait_screen(&pane, "/compact").contains("/compact"), "{}", screen());
    assert!(!screen().contains("/compact "), "{}", screen());
    sb.set_screen(&cx, &pane, "B2\n• Compacting context (1s • esc to interrupt)\n› ");
    assert_eq!(lines.next().unwrap().unwrap(), "已开始压缩");
    std::thread::sleep(Duration::from_millis(2500));
    assert!(child.try_wait().unwrap().is_none(), "--done returned while the screen still showed it compacting");
    sb.set_screen(&cx, &pane, "B3\n• Context compacted\n› \x1b[2mAsk Codex to do anything\x1b[0m");
    assert_eq!(lines.next().unwrap().unwrap(), "已压缩");
    assert!(child.wait().unwrap().success());
}

/// Asked by the session itself while its turn runs (a router compacting itself), or with --after-turn: noted, returns at
/// once, and typed once the turn ends; a turn ending with nothing noted types nothing, and exiting drops what was noted
#[test]
fn a_compaction_asked_for_mid_turn_is_typed_once_the_turn_ends() {
    let Some(sb) = Sandbox::new("compact-later") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "scr", &sb.proj()]);
    let pane = sb.pane(&id);
    let screen = || sb.tmux(&["capture-pane", "-p", "-t", &pane]);
    let noted = || sb.json(&["show", &id, "--json"])["run"]["compact_after"].clone();
    sb.set_screen(&id, &pane, &format!("C1\n{RUNNING}"));
    sb.hook(&id, &pane, SUBMIT);
    let o = sb.as_session(&id, &["compact", &id, "留下 e2e"], "");
    assert!(o.status.success(), "{o:?}");
    assert_eq!(out(&o), "这一轮结束后压缩\n");
    assert_eq!(noted(), "留下 e2e");
    std::thread::sleep(Duration::from_secs(1));
    assert!(!screen().contains("/compact"), "{}", screen());
    sb.set_screen(&id, &pane, "C2\n❯ ");
    sb.hook(&id, &pane, STOP);
    assert!(sb.until(|| screen().contains("/compact 留下 e2e")), "{}", screen());
    assert_eq!(noted(), Value::Null);
    sb.hook(&id, &pane, PRE);
    sb.hook(&id, &pane, POST);

    // From outside with --after-turn: the same
    sb.set_screen(&id, &pane, &format!("C3\n{RUNNING}"));
    sb.hook(&id, &pane, SUBMIT);
    assert_eq!(sb.aca(&["compact", &id, "--after-turn"]), "这一轮结束后压缩");
    assert_eq!(noted(), "");
    sb.set_screen(&id, &pane, "C4\n❯ ");
    sb.hook(&id, &pane, STOP);
    assert!(sb.until(|| screen().contains("/compact")), "{}", screen());
    sb.hook(&id, &pane, PRE);
    sb.hook(&id, &pane, POST);
    // Another turn's end, nothing noted: nothing typed
    sb.set_screen(&id, &pane, &format!("C5\n{RUNNING}"));
    sb.hook(&id, &pane, SUBMIT);
    sb.set_screen(&id, &pane, "C6\n❯ ");
    sb.hook(&id, &pane, STOP);
    std::thread::sleep(Duration::from_secs(2));
    assert!(!screen().contains("/compact"), "{}", screen());
    // Exiting before the turn ends: dropped
    sb.set_screen(&id, &pane, &format!("C7\n{RUNNING}"));
    sb.hook(&id, &pane, SUBMIT);
    sb.aca(&["compact", &id, "--after-turn"]);
    sb.hook(&id, &pane, r#"{"hook_event_name":"SessionEnd","reason":"prompt_input_exit","session_id":"c1"}"#);
    assert_eq!(noted(), Value::Null);
}

/// The router's compact tool: another session at once, itself (id me) once its turn ends; it's in the router's tool list
#[test]
fn a_router_compacts_another_session_at_once_and_itself_once_its_turn_ends() {
    let Some(sb) = Sandbox::new("compact-router") else { return };
    sb.screen_tools();
    let dir = sb.proj();
    sb.aca(&["group", "create", "p", &dir]);
    let router = sb.aca(&["new", "scr", &dir, "-g", "p", "-t", "router", "--hold"]);
    let worker = sb.aca(&["new", "scr", &dir, "-g", "p", "-t", "worker"]);
    sb.aca(&["group", "router", "p", &router]);
    // Started as the router: a shift of its own, whose hooks are the ones that count; its opening is typed in once it's up
    write(&sb.home.join("screens").join(&router), "D0\n❯ ");
    sb.aca(&["start", &router]);
    let shift = sb.json(&["show", &router, "--json"])["run"]["shift"].as_str().unwrap().to_string();
    let hook = |payload: &str| {
        use std::io::Write;
        let mut child = sb
            .cmd()
            .args(["hook", "claude"])
            .env("ACA_SESSION_ID", &router)
            .env("TMUX_PANE", sb.pane(&router))
            .env("ACA_ROUTER_SHIFT", &shift)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
    };
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
    let o = sb.as_session(&router, &["plugin", "tools"], &format!("{list}\n"));
    let tools: Value = serde_json::from_slice(&o.stdout).unwrap();
    let names: Vec<&str> = tools["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"aca-router__compact"), "{names:?}");

    let wpane = sb.pane(&worker);
    sb.set_screen(&worker, &wpane, "D1\n❯ ");
    std::thread::scope(|s| {
        let call = s.spawn(|| router_tool(&sb, &router, "compact", json!({"id": worker, "hint": "留下测试"})));
        assert!(sb.wait_screen(&wpane, "/compact 留下测试").contains("/compact 留下测试"));
        sb.hook(&worker, &wpane, PRE);
        assert_eq!(call.join().unwrap(), "已开始压缩");
    });

    let rpane = sb.pane(&router);
    let screen = || sb.tmux(&["capture-pane", "-p", "-t", &rpane]);
    sb.set_screen(&router, &rpane, &format!("D2\n{RUNNING}"));
    hook(SUBMIT);
    assert_eq!(router_tool(&sb, &router, "compact", json!({"id": "me"})), "这一轮结束后压缩");
    std::thread::sleep(Duration::from_secs(1));
    assert!(!screen().contains("/compact"), "{}", screen());
    sb.set_screen(&router, &rpane, "D3\n❯ ");
    hook(STOP);
    assert!(sb.until(|| screen().contains("/compact")), "{}", screen());
    hook(PRE);
}
