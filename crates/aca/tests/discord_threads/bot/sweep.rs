//! Tidying Discord: threads only are archived (never deleted, no session touched) — those of ended sessions as before, of
//! idle ones quiet for 2 hours, the desk's and project routers' own from before they posted in their channels, and the
//! bot's threads no session has any more — every 10 minutes, with /aca tidy, and with the desk's tool. A thread under the
//! desk channel moves to its project's channel the next time something goes there.
use super::*;

const HOUR: u64 = 3600;

/// A snowflake made `ago` seconds before now
fn snow(ago: u64) -> String {
    (((now() - ago) * 1000 - 1_420_070_400_000) << 22).to_string()
}

/// Each session's state as aca has it, by id
fn states(sb: &Sandbox) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = sb
        .json(&["ls", "--json"])
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["id"].as_str().unwrap().to_string(), r["state"].as_str().unwrap().to_string()))
        .collect();
    v.sort();
    v
}

/// The threads archived by these calls, sorted
fn archived(calls: &[Value]) -> Vec<String> {
    let mut v: Vec<String> = calls
        .iter()
        .filter(|c| c[0] == "PATCH" && c[2] == json!({"archived": true}))
        .map(|c| c[1].as_str().unwrap().trim_start_matches("channels/").to_string())
        .collect();
    v.sort();
    v
}

struct World<'a> {
    discord: Discord<'a>,
    /// title → (session id, its thread)
    made: std::collections::HashMap<&'static str, (String, String)>,
}

/// Sessions in each state that matters, each with a thread open in Discord, plus three threads no session has: the bot's
/// under the desk channel, someone else's there, and the bot's under another channel
fn world(sb: &Sandbox) -> World<'_> {
    sb.screen_tools();
    let desk = desk(sb);
    let proj = sb.proj();
    let new = |tool: &str, title: &str, more: &[&str]| {
        let mut args = vec!["new", tool, proj.as_str(), "-t", title];
        args.extend_from_slice(more);
        sb.aca(&args)
    };
    let router = new("fake", "app router", &["-g", "app"]);
    sb.aca(&["group", "router", "app", &router]);
    let quiet = new("fake", "quiet", &[]);
    report(sb, &quiet, json!({"status":"idle","ts":now() - 3 * HOUR,"started":now() - 3 * HOUR}));
    let lately = new("fake", "lately", &[]);
    report(sb, &lately, json!({"status":"idle","ts":now() - HOUR,"started":now() - HOUR}));
    let talked = new("fake", "talked", &[]);
    report(sb, &talked, json!({"status":"idle","ts":now() - 3 * HOUR,"started":now() - 3 * HOUR}));
    let failed = new("fake", "failed", &[]);
    report(sb, &failed, json!({"status":"error","ts":now() - 3 * HOUR}));
    let runs = new("scr", "runs", &[]);
    sb.set_screen(&runs, &sb.pane(&runs), "✻ Pondering… (3s · ↓ 1k tokens)");
    report(sb, &runs, json!({"status":"running","ts":now(),"turn":now()}));
    let asks = new("scr", "asks", &[]);
    let pane = sb.pane(&asks);
    sb.set_screen(&asks, &pane, " ☐ 测试选择\n测试选 A 还是 B？\n❯ 1. A\n  2. B\nEnter to select · ↑/↓ to navigate · Esc to cancel");
    report(sb, &asks, json!({"status":"waiting","ts":now() - 3 * HOUR,"ask":"测试选 A 还是 B？","ask_kind":"choice","ask_opts":["A","B"]}));
    let states: std::collections::HashMap<String, String> = states(sb).into_iter().collect();
    // (Unread for 2 hours can't be staged here: a reply counts as unread only while it's newer than the pane's last
    // activity, and these panes were just made. markdown.py covers it.)
    for (id, want) in [(&quiet, "idle"), (&lately, "idle"), (&talked, "idle"), (&failed, "error"), (&runs, "running"), (&asks, "ask")] {
        assert_eq!(states[id], want, "{id}");
    }
    let discord = Discord::install(sb);
    discord.setting("user", ME);
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    discord.answer("GET", "users/@me", json!({"id":"900","bot":true}));
    discord.answer("GET", "guilds/222/roles", json!([]));
    // The router's channel as the bot wrote it down
    write(&discord.file("projects-111"), &json!({"1300":{"group":"app","router":router}}).to_string());
    let mut made = std::collections::HashMap::new();
    for (n, (title, id)) in [
        ("desk", &desk),
        ("router", &router),
        ("quiet", &quiet),
        ("lately", &lately),
        ("talked", &talked),
        ("failed", &failed),
        ("runs", &runs),
        ("asks", &asks),
    ]
    .into_iter()
    .enumerate()
    {
        let thread = format!("{}", 5500 + n);
        write(&discord.record(id), &thread);
        made.insert(title, (id.clone(), thread));
    }
    let mut threads: Vec<Value> = made
        .iter()
        .map(|(title, (_, t))| {
            let last = if *title == "talked" || *title == "lately" { snow(HOUR) } else { snow(3 * HOUR) };
            json!({"id":t,"parent_id":"111","owner_id":"900","last_message_id":last})
        })
        .collect();
    threads.push(json!({"id":"5590","parent_id":"111","owner_id":"900","name":"走了的","last_message_id":snow(HOUR)}));
    threads.push(json!({"id":"5591","parent_id":"111","owner_id":"7","name":"别人的"}));
    threads.push(json!({"id":"5592","parent_id":"999","owner_id":"900","name":"别处的"}));
    discord.answer("GET", "guilds/222/threads/active", json!({ "threads": threads }));
    discord.calls();
    World { discord, made }
}

impl World<'_> {
    fn thread(&self, title: &str) -> String {
        self.made[title].1.clone()
    }
}

/// The 10-minute tick and /aca tidy archive: the idle one quiet for 2 hours (itself and its thread), the
/// desk's and the router's own threads (they post in their channels), the bot's thread no session has; not the one active
/// an hour ago, the one with a message an hour ago, running, asking or failed ones, or anyone else's thread. No session
/// changes; a new reply goes into the archived thread as before
#[test]
fn idle_old_home_and_stray_threads_are_archived_and_no_session_is_touched() {
    let Some(sb) = Sandbox::new("dsweep") else { return };
    let w = world(&sb);
    let before = states(&sb);
    w.discord.feed(&[json!({"tick":"tidy"})]);
    let calls = w.discord.calls();
    let mut want: Vec<String> = ["desk", "router", "quiet"].iter().map(|t| w.thread(t)).collect();
    want.push("5590".into());
    want.sort();
    assert_eq!(archived(&calls), want, "{calls:?}");
    assert!(calls.iter().all(|c| c[0] != "DELETE"), "{calls:?}");
    assert_eq!(states(&sb), before);
    for (id, thread) in w.made.values() {
        assert_eq!(&w.discord.thread(id), thread);
    }
    // /aca tidy, the same threads open again: the same, said in a line
    for t in &want {
        fs::remove_file(sb.home.join(format!("archived-{t}"))).unwrap();
    }
    w.discord.feed(&[slash(1, "111", "tidy", &[])]);
    let calls = w.discord.calls();
    assert_eq!(archived(&calls), want, "{calls:?}");
    assert_eq!(calls.last().unwrap(), &json!(["PATCH", original(1), edited("已收起 4 个串")]));
    assert_eq!(states(&sb), before);
    // The quiet one's next reply goes into its thread
    let (quiet, thread) = w.made["quiet"].clone();
    w.discord.emit("turn.done", &quiet, &["last=又来了"]);
    assert_eq!(w.discord.calls(), [json!(["POST", format!("channels/{thread}/messages"), line("✓ 又来了")])]);
}

/// A thread made under the desk channel (its record from before the parent was kept: only the thread id) for a session whose
/// group now has a project channel: its next reply opens a thread under the project channel, the old one gets a small line
/// pointing there and is archived, the record points to the new one. /aca chat does the same
#[test]
fn a_thread_under_the_desk_channel_moves_to_its_projects_channel() {
    let Some(sb) = Sandbox::new("dsweep-move") else { return };
    desk(&sb);
    let router = sb.aca(&["new", "fake", &sb.proj(), "-g", "app", "-t", "app router", "--hold"]);
    sb.aca(&["group", "router", "app", &router]);
    let [a, b] = ["app work", "app chat"].map(|t| sb.aca(&["new", "fake", &sb.proj(), "-g", "app", "-t", t, "--hold"]));
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    write(&discord.file("projects-111"), &json!({"1300":{"group":"app","router":router}}).to_string());
    write(&discord.record(&a), "5600");
    write(&discord.record(&b), "5601");
    discord.calls();

    discord.emit("turn.done", &a, &["last=done"]);
    let new = discord.thread(&a);
    assert_ne!(new, "5600");
    assert_eq!(
        discord.calls(),
        [
            json!(["GET", "channels/5600", null]),
            json!(["POST", "channels/1300/threads", {"name":"app work","type":11,"auto_archive_duration":1440}]),
            json!(["POST", "channels/5600/messages", line(&format!("-# 移到 <#{new}>"))]),
            json!(["PATCH", "channels/5600", {"archived":true}]),
            json!(["POST", format!("channels/{new}/messages"), line("✓ done")]),
        ]
    );
    // Moved: straight there from now on
    discord.emit("turn.done", &a, &["last=again"]);
    assert_eq!(discord.calls(), [json!(["POST", format!("channels/{new}/messages"), line("✓ again")])]);

    discord.feed(&[slash(1, "111", "chat", &[("session", json!(b))])]);
    let moved = discord.thread(&b);
    assert_ne!(moved, "5601");
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(1), {"type":5,"data":{"flags":64}}]),
            json!(["GET", "channels/5601", null]),
            json!(["POST", "channels/1300/threads", {"name":"app chat","type":11,"auto_archive_duration":1440}]),
            json!(["POST", "channels/5601/messages", line(&format!("-# 移到 <#{moved}>"))]),
            json!(["PATCH", "channels/5601", {"archived":true}]),
            json!(["PATCH", original(1), edited(&format!("<#{moved}>"))]),
        ]
    );
    // Already under its project's channel (as Discord says): left where it is
    discord.answer(
        "GET",
        &format!("channels/{moved}"),
        json!({"id":moved,"type":11,"parent_id":"1300","thread_metadata":{"archived":false}}),
    );
    discord.feed(&[slash(2, "111", "chat", &[("session", json!(b))])]);
    assert_eq!(discord.urls(), [format!("POST {}", back(2)), format!("GET channels/{moved}"), format!("PATCH {}", original(2))]);
}

/// The desk's tool: only the desk has it (not a project's router, not a session). Without sessions it archives what's due;
/// with them, only their threads; it says how many and which. The plugin's events, service, timer and commands are as before
#[test]
fn only_the_desk_gets_the_tool_that_archives_threads() {
    let Some(sb) = Sandbox::new("dsweep-tool") else { return };
    let w = world(&sb);
    let (desk, router) = (w.made["desk"].0.clone(), w.made["router"].0.clone());
    let worker = w.made["lately"].0.clone();
    let ask = |who: &str, method: &str, params: Value| -> Value {
        use std::io::Write as _;
        let mut child = sb
            .cmd()
            .env("PATH", w.discord.path())
            .env("ACA_SESSION_ID", who)
            .args(["plugin", "tools"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let msg = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        child.stdin.take().unwrap().write_all(format!("{msg}\n").as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"].clone()
    };
    let has = |who: &str| ask(who, "tools/list", json!({}))["tools"].as_array().unwrap().iter().any(|t| t["name"] == "aca-discord__tidy");
    assert!(has(&desk));
    assert!(!has(&router) && !has(&worker));
    let call = |args: Value| -> (Value, String) {
        let r = ask(&desk, "tools/call", json!({"name":"aca-discord__tidy","arguments":args}));
        (r["isError"].clone(), r["content"][0]["text"].as_str().unwrap().trim_end().to_string())
    };
    let before = states(&sb);
    let (error, said) = call(json!({}));
    assert_eq!(error, json!(false), "{said}");
    let head = said.lines().next().unwrap();
    assert!(head.starts_with("收起了 4 个串:"), "{said}");
    for title in ["reception", "app router", "quiet", "走了的"] {
        assert!(head.contains(title), "{title}: {said}");
    }
    assert_eq!(archived(&w.discord.calls()).len(), 4);
    // Named: only those (running or not), and a name it doesn't know said
    let (runs, lately) = (w.made["runs"].clone(), w.made["lately"].clone());
    let (_, said) = call(json!({"sessions": format!("{} {} nope", runs.0, lately.0)}));
    assert_eq!(said, "收起了 2 个串:runs、lately\n没有会话 nope", "{said}");
    let mut want = vec![runs.1, lately.1];
    want.sort();
    assert_eq!(archived(&w.discord.calls()), want);
    assert_eq!(states(&sb), before);

    // As before for everything else: its service is listed, its timer and commands run, its events post
    assert!(sb.aca(&["plugin", "service", "ls"]).lines().any(|l| l.contains("aca.discord.bot")));
    w.discord.run(&["plugin", "timer", "tick", "aca.discord.pull"]);
    assert!(w.discord.run(&["plugin", "run", "aca.discord.check"]).contains("reads active threads: yes"));
    w.discord.calls();
    w.discord.emit("turn.done", &worker, &["last=hi"]);
    assert_eq!(w.discord.calls(), [json!(["POST", format!("channels/{}/messages", w.thread("lately")), line("✓ hi")])]);
}

/// The bot itself, against a stand-in discord module whose clock lets the first 10 minutes pass at once and holds the
/// second: the threads due are archived once they're up
#[test]
fn the_bot_archives_the_threads_due_every_10_minutes() {
    let Some(sb) = Sandbox::new("dsweep-tick") else { return };
    let w = world(&sb);
    let (_, system_py) = fake_pythons(&sb);
    let source = r#"import asyncio, json, os
__version__ = os.environ.get("FAKE_DISCORD_VERSION", "PINNED")
log = os.environ["FAKE_DISCORD_LOG"]
real_sleep = asyncio.sleep
ticks = []
async def sleep(secs, *args, **kw):
    # The bot's clocks: each wait is noted; the first 10 minutes pass at once, the second are marked, the rest wait
    with open(log + ".sleeps", "a") as f:
        f.write(f"{secs}\n")
    if secs == 600:
        ticks.append(secs)
        if len(ticks) == 1:
            return await real_sleep(0)
        open(log + ".tick2", "w").close()
    await real_sleep(1000)
asyncio.sleep = sleep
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
        for _ in range(500):
            if os.path.exists(log + ".tick2"):
                break
            await real_sleep(0.02)
        await self.on_disconnect()
"#;
    write(&sb.home.join("fakepy/discord/__init__.py"), &source.replace("PINNED", pinned()));
    write(&sb.home.join("feed"), "");
    let out = w.discord.bot(&system_py, &[]);
    assert!(out.status.success(), "{out:?}");
    let log = sb.home.join("discord.log");
    assert!(fs::exists(log.with_extension("log.tick2")).unwrap(), "{out:?}");
    let sleeps = fs::read_to_string(log.with_extension("log.sleeps")).unwrap();
    assert!(sleeps.lines().filter(|l| *l == "600").count() >= 2 && !sleeps.lines().any(|l| l == "3600"), "{sleeps}");
    assert_eq!(archived(&w.discord.calls()).len(), 4);
    assert!(!walk_has_pycache(&sb.home), "bytecode written next to the plugin");
}
