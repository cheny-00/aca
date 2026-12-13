//! What you type where a session posts, while it waits for your answer, answers it: an option's number at the start picks
//! it (what follows goes to it after), other words close the question (Esc) and go to it, a permission box takes yes / no
//! in words and is denied otherwise. The question's message says so, its buttons gone.
use super::*;
use crate::add_config;

const CHOICE: &str = " ☐ 测试选择\n测试选哪个？\n❯ 1. A\n  2. B\n  3. C\n  4. D\nEnter to select · ↑/↓ to navigate · Esc to cancel";
const PERMISSION: &str = "要建文件\n────────────────────────────────────────\n Bash command\n touch x\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n Esc to cancel · Tab to amend";

/// It asks this (written into its run record as its hooks would, its screen showing the dialog)
fn waiting(sb: &Sandbox, id: &str, pane: &str, kind: &str, multi: bool) {
    let (screen, ask, opts) = if kind == "permission" {
        (PERMISSION, "Bash: touch x", json!([]))
    } else {
        (CHOICE, "测试选哪个？", json!(["A", "B", "C", "D"]))
    };
    sb.set_screen(id, pane, screen);
    report(sb, id, json!({"status":"waiting","ts":now(),"ask":ask,"ask_kind":kind,"ask_opts":opts,"ask_multi":multi}));
    assert_eq!(sb.json(&["show", id, "--json"])["state"], "ask");
}

/// The run record's status and question, as aca left them
fn run_of(sb: &Sandbox, id: &str) -> (String, String) {
    let run: Value = serde_json::from_str(&fs::read_to_string(sb.home.join(format!("state/run/{id}.json"))).unwrap()).unwrap();
    (run["status"].as_str().unwrap_or("").to_string(), run["ask"].as_str().unwrap_or("").to_string())
}

/// What each event of these names said, in order: (event, text or answer)
fn said_and_answered(sb: &Sandbox, id: &str) -> Vec<(String, String)> {
    sb.aca(&["events", "-n", "500"])
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["session"] == id && (e["event"] == "ask.answered" || e["event"] == "message.sent"))
        .map(|e| {
            let what = if e["event"] == "ask.answered" { &e["answer"] } else { &e["text"] };
            (e["event"].as_str().unwrap().to_string(), what.as_str().unwrap_or("").to_string())
        })
        .collect()
}

/// You saying these words in this channel or thread, as the gateway brings them (read from where it was last read)
struct Saying<'a> {
    discord: &'a Discord<'a>,
    place: String,
    last: u64,
}

impl Saying<'_> {
    fn say(&mut self, words: &str) -> Vec<Value> {
        let query = format!("channels/{}/messages?after={}&limit=100", self.place, self.last);
        self.last += 1;
        self.discord.answer("GET", &query, json!([msg(self.last, ME, words)]));
        let says = json!({"op":0,"t":"MESSAGE_CREATE","s":1,"d":{"id":self.last.to_string(),"channel_id":self.place,"author":{"id":ME,"bot":false},"content":words}});
        self.discord.feed(&[says]);
        self.discord.calls()
    }
}

/// A single choice: "1可以,然后…" picks 1, and then the whole of it goes to the session (after the answer); "1" alone only
/// picks. "12点开会" (with four options) and "v2" close the question (Esc), it stops and waits, and the words go to it.
/// Several questions at once: closed too. The question's message says what happened, its buttons gone
#[test]
fn typing_in_its_thread_answers_a_choice_or_closes_it() {
    let Some(sb) = Sandbox::new("dtyped") else { return };
    sb.screen_tools();
    desk(&sb);
    let w = sb.aca(&["new", "scr", &sb.proj(), "-t", "选择"]);
    let pane = sb.pane(&w);
    sb.set_screen(&w, &pane, "E0\n❯ ");
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.emit("turn.done", &w, &["last=x"]);
    let thread = discord.thread(&w);
    let posted = format!("channels/{thread}/messages");
    discord.answer("POST", &posted, json!({"id":"8100","channel_id":thread}));
    discord.calls();
    waiting(&sb, &w, &pane, "choice", false);
    discord.emit("agent.waiting", &w, &["ask=测试选哪个？", "kind=choice", r#"options=["A","B","C","D"]"#]);
    let question = discord.calls()[0][2]["content"].as_str().unwrap().to_string();
    let mut you = Saying { discord: &discord, last: thread.parse().unwrap(), place: thread.clone() };

    let words = "1可以,然后desk应该也可以自己做一些决定";
    let calls = you.say(words);
    assert_eq!(
        calls[1],
        json!(["PATCH", format!("{posted}/8100"), {"components":[],"content":format!("{question}\n✓ 你在这里回答了:1 A"),"allowed_mentions":{"parse":[]}}])
    );
    assert!(sb.wait_screen(&pane, "cancel\n1").contains("cancel\n1"));
    assert_eq!(said_and_answered(&sb, &w), [("ask.answered".into(), "1 A".into()), ("message.sent".into(), words.to_string())]);
    assert_eq!(sb.json(&["inbox", &w, "--json"]).as_array().unwrap().last().unwrap()["text"], words);

    // The number alone: only the answer; with no message holding its buttons now, a line says so
    waiting(&sb, &w, &pane, "choice", false);
    let calls = you.say("2。");
    assert_eq!(calls[1], json!(["POST", posted, line("✓ 你在这里回答了:2 B")]));
    assert_eq!(said_and_answered(&sb, &w).last().unwrap(), &("ask.answered".into(), "2 B".into()));

    // Not a number it has, or not one at the start: closed with Esc, then said
    for (n, words) in ["12点开会", "v2"].into_iter().enumerate() {
        sb.set_screen(&w, &pane, &format!("E{}\n❯ ", n + 1));
        waiting(&sb, &w, &pane, "choice", false);
        let calls = you.say(words);
        assert_eq!(calls[1], json!(["POST", posted, line("✓ 你在这里回了话,提问已关掉")]), "{words}");
        assert!(sb.wait_screen(&pane, "^[").contains("^["), "{words}: {}", sb.tmux(&["capture-pane", "-p", "-t", &pane]));
        let all = said_and_answered(&sb, &w);
        assert_eq!(all[all.len() - 2..], [("ask.answered".into(), "esc".into()), ("message.sent".into(), words.to_string())]);
        // It stops and waits for you: idle, nothing asked any more
        assert_eq!(run_of(&sb, &w), ("idle".to_string(), String::new()));
        sb.set_screen(&w, &pane, &format!("F{n}\n❯ "));
        assert_eq!(sb.json(&["show", &w, "--json"])["state"], "idle");
    }

    // Several questions at once: closed, whatever is said
    sb.set_screen(&w, &pane, "E9\n❯ ");
    waiting(&sb, &w, &pane, "choice", true);
    you.say("1");
    let all = said_and_answered(&sb, &w);
    assert_eq!(all[all.len() - 2..], [("ask.answered".into(), "esc".into()), ("message.sent".into(), "1".into())]);
}

/// A permission box: "允许" allows (Claude's 1), "不行" denies (Esc), anything else denies and goes to it as what to do
/// instead
#[test]
fn typing_in_its_thread_answers_a_permission_box() {
    let Some(sb) = Sandbox::new("dtyped-perm") else { return };
    sb.screen_tools();
    desk(&sb);
    let w = sb.aca(&["new", "scr", &sb.proj(), "-t", "权限"]);
    let pane = sb.pane(&w);
    sb.set_screen(&w, &pane, "E0\n❯ ");
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.emit("turn.done", &w, &["last=x"]);
    let thread = discord.thread(&w);
    let posted = format!("channels/{thread}/messages");
    discord.calls();
    let mut you = Saying { discord: &discord, last: thread.parse().unwrap(), place: thread.clone() };

    waiting(&sb, &w, &pane, "permission", false);
    assert_eq!(you.say("允许")[1], json!(["POST", posted, line("✓ 你在这里回答了:允许")]));
    assert!(sb.wait_screen(&pane, "amend\n1").contains("amend\n1"));
    sb.set_screen(&w, &pane, "E1\n❯ ");
    waiting(&sb, &w, &pane, "permission", false);
    assert_eq!(you.say("不行")[1], json!(["POST", posted, line("✓ 你在这里回答了:拒绝")]));
    assert!(sb.wait_screen(&pane, "^[").contains("^["));
    sb.set_screen(&w, &pane, "E2\n❯ ");
    waiting(&sb, &w, &pane, "permission", false);
    you.say("换个目录写");
    let answers: Vec<(String, String)> = said_and_answered(&sb, &w);
    assert_eq!(
        answers,
        [
            ("ask.answered".into(), "yes".into()),
            ("ask.answered".into(), "no".into()),
            ("ask.answered".into(), "no".into()),
            ("message.sent".into(), "换个目录写".into())
        ]
    );
    assert_eq!(run_of(&sb, &w).0, "idle");
}

/// The desk asking: "1" in the main channel answers it, with no line naming /aca ls's 1 for it; not asking, the line is
/// added as before
#[test]
fn a_number_in_the_main_channel_answers_the_desk_while_it_asks() {
    let Some(sb) = Sandbox::new("dtyped-desk") else { return };
    sb.screen_tools();
    add_config(&sb, &format!("[scratch]\ndir = {:?}\n", sb.proj()));
    let desk = sb.aca(&["new", "scr", &sb.proj(), "-g", "dispatch", "-t", "reception"]);
    sb.aca(&["group", "dir", "dispatch", &sb.proj()]);
    sb.aca(&["group", "router", "dispatch", &desk]);
    let pane = sb.pane(&desk);
    sb.set_screen(&desk, &pane, "E0\n❯ ");
    let other = sb.aca(&["new", "fake", &sb.proj(), "-t", "别的", "--hold"]);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    discord.answer("GET", "channels/111/messages?limit=1", json!([msg(100, ME, "old")]));
    discord.run(&["plugin", "run", "aca.discord.pull"]);
    discord.feed(&[slash(1, "111", "ls", &[("show", json!("all"))])]);
    let (lines, _) = ls_lines(&said_back(&discord.calls()));
    assert!(!lines.is_empty());
    let mut you = Saying { discord: &discord, last: 100, place: "111".into() };

    waiting(&sb, &desk, &pane, "choice", false);
    you.say("1");
    assert_eq!(said_and_answered(&sb, &desk), [("ask.answered".to_string(), "1 A".to_string())]);
    // Not asking: as before, a line naming the session for it
    sb.set_screen(&desk, &pane, "E1\n❯ ");
    report(&sb, &desk, json!({"status":"idle","ts":now(),"ask":"","ask_kind":"","ask_opts":[]}));
    you.say("1");
    let sent = said_and_answered(&sb, &desk).last().unwrap().1.clone();
    assert!(sent.starts_with("1\n(如果说的是 /aca ls 的编号:第 1 个 = "), "{sent}");
    assert!(session_events(&sb, &other, "message.sent").is_empty());
}

/// A tool not known to stop and wait once its question is closed (Codex): nothing pressed, why is said, the words wait in
/// its inbox as before
#[test]
fn a_question_that_cant_be_closed_is_left_and_the_words_wait() {
    let Some(sb) = Sandbox::new("dtyped-codex") else { return };
    sb.screen_tools();
    desk(&sb);
    let w = sb.aca(&["new", "fcx", &sb.proj(), "-t", "codex"]);
    let pane = sb.pane(&w);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.emit("turn.done", &w, &["last=x"]);
    let thread = discord.thread(&w);
    discord.calls();
    let mut you = Saying { discord: &discord, last: thread.parse().unwrap(), place: thread.clone() };
    waiting(&sb, &w, &pane, "choice", true);
    let calls = you.say("看看再说");
    let reason = calls[1][2]["content"].as_str().unwrap();
    assert_eq!(calls[1][1], format!("channels/{thread}/messages"));
    assert_eq!(reason, "✕ 尚不支持关掉该工具的提问:请在它的界面中回答", "{calls:?}");
    assert_eq!(said_and_answered(&sb, &w), [("message.sent".to_string(), "看看再说".to_string())]);
    assert_eq!(sb.json(&["inbox", &w, "--json"]).as_array().unwrap().last().unwrap()["text"], "看看再说");
}
