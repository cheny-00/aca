//! Discord takes an interaction's first answer for 3 seconds only: every subcommand, button, menu and completion answers
//! (or defers) before it asks Discord anything else, and before it takes a lock another process may hold while it talks
//! to Discord; a question's button says at once that it's being answered. A late answer is said in the plugin log.
use super::*;

/// A session waiting on a single choice (A or B), as Claude shows it and its hook reports it
fn asking(sb: &Sandbox, title: &str) -> (String, String) {
    let id = sb.aca(&["new", "scr", &sb.proj(), "-t", title]);
    let pane = sb.pane(&id);
    sb.set_screen(&id, &pane, " ☐ 测试选择\n测试选 A 还是 B？\n❯ 1. A\n  2. B\nEnter to select · ↑/↓ to navigate · Esc to cancel");
    sb.hook(
        &id,
        &pane,
        r#"{"hook_event_name":"PreToolUse","session_id":"c1","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"测试选 A 还是 B？","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]}]}}"#,
    );
    (id, pane)
}

/// The custom_ids of a reply's (or message's) buttons and menus
fn custom_ids(components: &Value) -> Vec<String> {
    components
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|r| r["components"].as_array().cloned().unwrap_or_default())
        .map(|c| c["custom_id"].as_str().unwrap_or("").to_string())
        .collect()
}

/// The calls made so far, without taking them
fn so_far(sb: &Sandbox) -> String {
    fs::read_to_string(sb.home.join("calls")).unwrap_or_default()
}

/// Every subcommand, every kind of button, both menus and each completion: the first request is its callback. The project
/// has a router whose channel isn't made yet (making it would ask Discord first) and a session whose thread is still under
/// the desk channel (moving it would too)
#[test]
fn every_interaction_is_answered_before_anything_else_is_asked_of_discord() {
    let Some(sb) = Sandbox::new("dfirst") else { return };
    sb.screen_tools();
    desk(&sb);
    let router = sb.aca(&["new", "fake", &sb.proj(), "-g", "app", "-t", "app router", "--hold"]);
    sb.aca(&["group", "router", "app", &router]);
    let worker = sb.aca(&["new", "fake", &sb.proj(), "-g", "app", "-t", "app work"]);
    let spare = sb.aca(&["new", "fake", &sb.proj(), "-t", "spare"]);
    let (asker, _) = asking(&sb, "asker");
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.answer("GET", "channels/111", json!({"id":"111","guild_id":"222","parent_id":"500","permission_overwrites":[]}));
    discord.answer("GET", "guilds/222/threads/active", json!({"threads":[]}));
    write(&discord.record(&worker), "5600");
    discord.calls();
    let first = |n: u64, v: Value| {
        discord.feed_raw(std::slice::from_ref(&v));
        let calls = discord.calls();
        assert_eq!(calls.first().map(|c| c[1].clone()), Some(json!(back(n))), "{v}\n{calls:?}");
        calls
    };
    // The card's buttons for the asker, to press its answers
    let card = first(1, click(1, "111", &format!("aca:card:{asker}"), &[], json!({"id":"9001","channel_id":"111"})));
    // (Its buttons in the reply itself or in the edit that follows a defer)
    let answers: Vec<String> = card
        .iter()
        .filter(|c| c[1] == original(1) || c[1] == back(1))
        .flat_map(|c| custom_ids(if c[1] == back(1) { &c[2]["data"]["components"] } else { &c[2]["components"] }))
        .filter(|c| c.starts_with("aca:ans:"))
        .collect();
    assert_eq!(answers.len(), 2, "{card:?}");
    let menu = answers[0].rsplit_once(':').unwrap().0.to_string();

    let mut n = 2;
    let mut next = || {
        n += 1;
        n
    };
    let s = |id: &str| ("session", json!(id));
    for (sub, opts) in [
        ("ls", vec![("show", json!("all"))]),
        ("projects", vec![]),
        ("threads", vec![]),
        ("help", vec![]),
        ("show", vec![s(&worker)]),
        ("screen", vec![s(&asker)]),
        ("chat", vec![s(&worker)]),
        ("chat", vec![s(&router)]),
        ("interrupt", vec![s(&worker)]),
        ("rename", vec![("title", json!("新名")), s(&spare)]),
        ("restart", vec![s(&spare)]),
        ("stop", vec![s(&spare)]),
        // Stopped: refused at once (a live stand-in agent would never report its compaction)
        ("compact", vec![s(&spare)]),
        ("start", vec![s(&spare)]),
        ("answer", vec![("answer", json!("9")), s(&asker)]),
        ("new", vec![("prompt", json!("看看"))]),
        ("tidy", vec![]),
    ] {
        let id = next();
        first(id, slash(id, "111", sub, &opts));
    }
    // A card's buttons
    for (custom, target) in
        [("card", &worker), ("open", &worker), ("scr", &worker), ("int", &worker), ("stop", &spare), ("compact", &spare), ("start", &spare)]
    {
        let id = next();
        first(id, click(id, "111", &format!("aca:{custom}:{target}"), &[], json!({"id":"9001","channel_id":"111"})));
    }
    for (custom, values) in [("aca:card", vec![worker.as_str()]), ("aca:chat", vec![worker.as_str()]), ("aca:tidy", vec![])] {
        let id = next();
        first(id, click(id, "111", custom, &values, json!({"id":"9001","channel_id":"111","content":"x"})));
    }
    for (custom, values) in [(answers[1].as_str(), vec![]), (menu.as_str(), vec!["1"])] {
        let id = next();
        first(id, click(id, "111", custom, &values, json!({"id":"9002","channel_id":"111","content":"? 测试选 A 还是 B？"})));
    }
    for (sub, opts, focus) in [
        ("show", vec![("session", json!(""))], "session"),
        ("answer", vec![("answer", json!("")), s(&asker)], "answer"),
        ("ls", vec![("group", json!("a"))], "group"),
        ("new", vec![("prompt", json!("x")), ("tool", json!("fa"))], "tool"),
    ] {
        let id = next();
        let calls = first(id, typing_in(id, "111", sub, &opts, focus));
        assert_eq!(calls.len(), 1, "{calls:?}");
    }
    // Archiving last
    let id = next();
    first(id, slash(id, "111", "archive", &[s(&spare)]));
}

/// Takes the lock files named after the first two arguments (a file to make once they're held, how many seconds to hold
/// them), as the plugin's lock() takes one; that file + ".done" is made just before they're let go
const HOLD: &str = "import fcntl, sys, time\nfiles = [open(p, 'a') for p in sys.argv[3:]]\nfor f in files:\n    fcntl.flock(f, fcntl.LOCK_EX)\nopen(sys.argv[1], 'w').close()\ntime.sleep(float(sys.argv[2]))\nopen(sys.argv[1] + '.done', 'w').close()";

/// A lock held by another process (posting for that session, or making project channels) doesn't hold up the answer: it
/// comes at once, and the rest after the lock is let go
#[test]
fn the_answer_comes_at_once_while_another_process_holds_the_sessions_or_the_projects_lock() {
    let Some(sb) = Sandbox::new("dlocked") else { return };
    sb.screen_tools();
    desk(&sb);
    let router = sb.aca(&["new", "fake", &sb.proj(), "-g", "app", "-t", "app router", "--hold"]);
    sb.aca(&["group", "router", "app", &router]);
    let (asker, _) = asking(&sb, "asker");
    let spare = sb.aca(&["new", "fake", &sb.proj(), "-t", "spare"]);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.answer("GET", "channels/111", json!({"id":"111","guild_id":"222","parent_id":"500","permission_overwrites":[]}));
    discord.answer("POST", "channels/111/messages", json!({"id":"8002","channel_id":"111"}));
    discord.emit("agent.waiting", &asker, &["ask=测试选 A 还是 B？", "kind=choice", r#"options=["A","B"]"#]);
    let thread = discord.thread(&asker);
    let posted = discord.calls().into_iter().find(|c| c[1] == format!("channels/{thread}/messages")).unwrap();
    let press = custom_ids(&posted[2]["components"])[0].clone();
    // The project's channel, made and written down already
    discord.emit("turn.done", &router, &["last=hi"]);
    let chan = serde_json::from_str::<Value>(&fs::read_to_string(discord.file("projects-111")).unwrap()).unwrap();
    let chan = chan.as_object().unwrap().keys().next().unwrap().clone();
    discord.calls();

    let locks = discord.file("locks");
    fs::create_dir_all(&locks).unwrap();
    let ready = sb.home.join("held");
    // Another process holding them for 15 seconds, as post.sh does a session's while it posts
    let held = [format!("session-{asker}"), format!("session-{spare}"), "projects-111".to_string()];
    let holder = std::process::Command::new("python3")
        .args(["-c", HOLD])
        .arg(&ready)
        .arg("15")
        .args(held.iter().map(|n| locks.join(n)))
        .spawn()
        .unwrap();
    assert!(sb.until(|| ready.exists()));
    let mut here = slash(4, &chan, "ls", &[]);
    here["d"]["channel"]["parent_id"] = json!("500");
    let interactions = [
        (1, click(1, &thread, &press, &[], json!({"id":"8002","channel_id":thread,"content":"? 测试选 A 还是 B？"}))),
        (2, slash(2, "111", "stop", &[("session", json!(spare))])),
        (3, click(3, "111", &format!("aca:card:{asker}"), &[], json!({"id":"9001","channel_id":"111"}))),
        (4, here),
    ];
    std::thread::scope(|scope| {
        for (id, v) in &interactions {
            let start = time::Instant::now();
            scope.spawn(|| discord.feed_raw(std::slice::from_ref(v)));
            let answered = || so_far(&sb).contains(&format!("\"{}\"", back(*id)));
            assert!(sb.until(answered), "{id}: {}", so_far(&sb));
            // Answered while they're still held, and quickly
            assert!(!sb.home.join("held.done").exists(), "{id}: the locks were let go first");
            assert!(start.elapsed() < time::Duration::from_secs(6), "{id}: {:?}", start.elapsed());
        }
    });
    let mut holder = holder;
    holder.wait().unwrap();
    let calls = discord.calls();
    // The button's answer, the first thing about it: type 7, its buttons gone
    let pressed: Vec<&Value> = calls.iter().filter(|c| c[1] == back(1) || c[1] == original(1)).collect();
    assert_eq!(pressed[0][2]["type"], 7, "{calls:?}");
    assert_eq!(pressed[0][2]["data"]["components"], json!([]));
}

/// A question's button: the message says at once that it's being answered, without its buttons (type 7, before anything is
/// checked); answered, it says what; asked again once answered, it says the question changed; aca refusing it, the buttons
/// come back and only you are told why. On a card the card's own row stays
#[test]
fn a_questions_button_says_at_once_it_is_being_answered_then_what_came_of_it() {
    let Some(sb) = Sandbox::new("dpress") else { return };
    sb.screen_tools();
    desk(&sb);
    let (w, pane) = asking(&sb, "asker");
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.emit("turn.done", &w, &["last=before"]);
    let thread = discord.thread(&w);
    let posted = format!("channels/{thread}/messages");
    discord.answer("POST", &posted, json!({"id":"8002","channel_id":thread}));
    discord.calls();
    discord.emit("agent.waiting", &w, &["ask=测试选 A 还是 B？", "kind=choice", r#"options=["A","B"]"#]);
    let sent = discord.calls().remove(0);
    let components = sent[2]["components"].clone();
    let content = sent[2]["content"].as_str().unwrap().to_string();
    let ids = custom_ids(&components);
    let message = json!({"id":"8002","channel_id":thread,"content":content,"components":components});
    let says = |text: &str| format!("{content}\n{text}");

    discord.feed(&[click(1, &thread, &ids[1], &[], message.clone())]);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(1), {"type":7,"data":{"content":says("… 正在回答:2 B"),"components":[],"allowed_mentions":{"parse":[]}}}]),
            json!(["PATCH", original(1), {"content":says("✓ 已回答:2 B"),"allowed_mentions":{"parse":[]},"components":[]}]),
        ]
    );
    assert!(sb.wait_screen(&pane, "cancel\n2").ends_with("Esc to cancel\n2"));
    // Pressed again: no longer that question
    discord.feed(&[click(2, &thread, &ids[0], &[], message.clone())]);
    let calls = discord.calls();
    assert_eq!(calls[0][2]["type"], 7);
    assert_eq!(
        calls[1],
        json!(["PATCH", original(2), {"content":says("问题已变化,未回答"),"allowed_mentions":{"parse":[]},"components":[]}])
    );

    // Asked again; aca can't press it (an option it doesn't have): the buttons come back, the reason only to you
    sb.hook(
        &w,
        &pane,
        r#"{"hook_event_name":"PreToolUse","session_id":"c1","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"测试选 A 还是 B？","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]}]}}"#,
    );
    let seven = format!("{}:7", ids[0].rsplit_once(':').unwrap().0);
    discord.feed(&[click(3, &thread, &seven, &[], message.clone())]);
    let calls = discord.calls();
    assert_eq!(calls[0][2]["type"], 7, "{calls:?}");
    assert_eq!(calls[1], json!(["PATCH", original(3), {"content":content,"allowed_mentions":{"parse":[]},"components":components}]));
    assert_eq!(calls[2][1], "webhooks/900/tok3");
    assert!(calls[2][2]["content"].as_str().unwrap().starts_with("✕ ") && calls[2][2]["flags"] == 64, "{calls:?}");

    // On a card: its own row stays all along
    discord.feed(&[click(4, "111", &format!("aca:card:{w}"), &[], json!({"id":"9001","channel_id":"111"}))]);
    let card = discord.calls().into_iter().find(|c| c[1] == original(4)).unwrap()[2].clone();
    let own = card["components"].as_array().unwrap().last().unwrap().clone();
    let on_card = json!({"id":"9003","channel_id":"111","content":card["content"],"components":card["components"]});
    let first_answer = custom_ids(&card["components"])[0].clone();
    discord.feed(&[click(5, "111", &first_answer, &[], on_card)]);
    let calls = discord.calls();
    assert_eq!((&calls[0][2]["type"], &calls[0][2]["data"]["components"]), (&json!(7), &json!([own.clone()])), "{calls:?}");
    assert_eq!(calls[1][2]["components"], json!([own]));
    assert!(calls[1][2]["content"].as_str().unwrap().ends_with("\n✓ 已回答:1 A"), "{calls:?}");
}

/// A snowflake made `ago` seconds before now
fn made(ago: u64) -> u64 {
    ((now() - ago) * 1000 - 1_420_070_400_000) << 22
}

/// Discord no longer taking an interaction's answer (10062, after its 3 seconds): not said to be an unknown channel; the
/// plugin log says which it was and how late, once a minute at most. Answered already (40060): no error
#[test]
fn a_late_answer_is_said_in_the_log_with_which_interaction_and_how_late() {
    let Some(sb) = Sandbox::new("dlate") else { return };
    desk(&sb);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let id = made(5);
    let late = discord.answer("POST", &back(id), json!({"code":10062,"message":"Unknown interaction"}));
    write(&late.with_extension("status"), "404");
    let out = discord.feed_raw(&[slash(id, "111", "help", &[])]);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!said.contains("unknown Discord channel"), "{said}");
    let line = said.lines().find(|l| l.starts_with("aca.discord: 交互 /aca help 未能回应:创建后 ")).unwrap_or_else(|| panic!("{said}"));
    let secs: f64 = line.split("创建后 ").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
    assert!((5.0..15.0).contains(&secs) && line.ends_with("Discord 回:Unknown interaction (10062)"), "{line}");
    assert_eq!(discord.calls().len(), 1);
    // Again within the minute: not said again
    let again = made(6);
    let late = discord.answer("POST", &back(again), json!({"code":10062,"message":"Unknown interaction"}));
    write(&late.with_extension("status"), "404");
    let out = discord.feed_raw(&[slash(again, "111", "help", &[])]);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("未能回应"), "{out:?}");
    // A button's: its custom_id
    let pressed = made(4);
    let late = discord.answer("POST", &back(pressed), json!({"code":10062,"message":"Unknown interaction"}));
    write(&late.with_extension("status"), "404");
    let out = discord.feed_raw(&[click(pressed, "111", "aca:tidy", &[], json!({"id":"1","channel_id":"111"}))]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("交互 aca:tidy 未能回应"), "{out:?}");
    // Answered already: nothing to say
    let twice = discord.answer("POST", &back(30), json!({"code":40060,"message":"Interaction has already been acknowledged."}));
    write(&twice.with_extension("status"), "400");
    let out = discord.feed_raw(&[slash(30, "111", "help", &[])]);
    assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
}

/// The bot itself, against a stand-in discord module that dispatches each event as a task of its own as discord.py does:
/// four messages being taken in, slow enough to fill the pool, don't hold up the interaction that comes after them
#[test]
fn an_interaction_is_answered_at_once_while_slow_work_fills_the_bots_pool() {
    let Some(sb) = Sandbox::new("dqueue") else { return };
    desk(&sb);
    let ids: Vec<String> = (1..=4).map(|n| sb.aca(&["new", "fake", &sb.proj(), "-t", &format!("忙{n}"), "--hold"])).collect();
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let threads: Vec<String> = ids
        .iter()
        .map(|id| {
            discord.emit("turn.done", id, &["last=x"]);
            discord.thread(id)
        })
        .collect();
    // Reading a thread's new messages takes 8 seconds
    let fake = sb.home.join("fakebin");
    fs::rename(fake.join("curl"), fake.join("curl-real")).unwrap();
    write(
        &fake.join("curl"),
        "#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in *'/messages?after='*) sleep 8 ;; esac; done\nexec \"$(dirname \"$0\")/curl-real\" \"$@\"\n",
    );
    fs::set_permissions(fake.join("curl"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let (_, system_py) = fake_pythons(&sb);
    let source = r#"import asyncio, json, os, time
__version__ = os.environ.get("FAKE_DISCORD_VERSION", "PINNED")
log = os.environ["FAKE_DISCORD_LOG"]
class DiscordException(Exception): pass
class LoginFailure(DiscordException): pass
class PrivilegedIntentsRequired(DiscordException): pass
class Intents:
    @classmethod
    def none(cls): return cls()
class Client:
    def __init__(self, *, intents, **options):
        self.intents, self.options = intents, options
    async def setup_hook(self): pass
    def run(self, token, **kw):
        asyncio.run(self.feed())
    async def feed(self):
        await self.setup_hook()
        tasks = []
        with open(os.environ["FAKE_DISCORD_FEED"]) as feed:
            for line in feed:
                # As discord.py dispatches: each event a task of its own
                tasks.append(asyncio.ensure_future(self.on_socket_raw_receive(line.strip())))
                await asyncio.sleep(0.05)
        start = time.time()
        calls = os.path.join(os.environ["ACA_HOME"], "calls")
        while time.time() - start < 20:
            if os.path.exists(calls) and "callback" in open(calls).read():
                break
            await asyncio.sleep(0.05)
        with open(log + ".answered", "w") as f:
            f.write(str(time.time() - start))
        await asyncio.gather(*tasks)
        await self.on_disconnect()
"#;
    write(&sb.home.join("fakepy/discord/__init__.py"), &source.replace("PINNED", pinned()));
    let says = |n: u64, place: &str| json!({"op":0,"t":"MESSAGE_CREATE","s":n,"d":{"id":(n + 1).to_string(),"channel_id":place,"author":{"id":ME,"bot":false},"content":"…"}});
    let mut lines: Vec<Value> = threads.iter().enumerate().map(|(n, t)| says(n as u64 + 1, t)).collect();
    lines.push(slash(50, "111", "help", &[]));
    write(&sb.home.join("feed"), &lines.iter().map(|l| l.to_string() + "\n").collect::<String>());
    discord.calls();
    let out = discord.bot(&system_py, &[]);
    assert!(out.status.success(), "{out:?}");
    let answered: f64 = fs::read_to_string(sb.home.join("discord.log.answered")).unwrap().parse().unwrap();
    let urls = discord.urls();
    // Before any of the slow ones is done (the pool frees up only then), and well within their 8 seconds even on a busy
    // machine
    assert!(answered < 6.0 && urls[0] == format!("POST {}", back(50)), "answered after {answered}s: {urls:?}");
    assert_eq!(urls.iter().filter(|u| u.contains("/messages?after=")).count(), 4, "{urls:?}");
    assert!(urls.contains(&format!("POST {}", back(50))), "{urls:?}");
}
