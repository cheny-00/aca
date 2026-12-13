//! The bot side of aca.discord. Gateway events and aca events go to the handler the way bot.py hands them over
//! (`aca plugin run aca.discord.event`, one JSON line each), against the same `curl` stand-in as the threads; the discord.py
//! layer itself runs against a stand-in `discord` module. Nothing talks to Discord, nothing is installed.
use super::{Discord, desk};
use crate::{Sandbox, session_events, write};
use serde_json::{Value, json};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::{fs, time};

mod cards;
mod compact;
mod listing;
mod markdown;
mod projects;
mod respond;
mod stopped;
mod sweep;
mod tidy;
mod typed;

const ME: &str = "42";

impl Discord<'_> {
    fn path(&self) -> String {
        format!("{}/fakebin:{}", self.0.home.display(), std::env::var("PATH").unwrap())
    }

    /// Hands these lines to the handler as the bot does; must succeed; returns what it printed
    fn feed(&self, lines: &[Value]) -> String {
        let out = self.feed_raw(lines);
        assert!(out.status.success(), "{lines:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn feed_raw(&self, lines: &[Value]) -> Output {
        let mut child = self
            .0
            .cmd()
            .env("PATH", self.path())
            .args(["plugin", "run", "aca.discord.event"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();
        child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.home.join("state/plugins/aca.discord").join(name)
    }

    /// "METHOD path" of each call since the last look
    fn urls(&self) -> Vec<String> {
        self.calls().into_iter().map(|c| format!("{} {}", c[0].as_str().unwrap(), c[1].as_str().unwrap())).collect()
    }
}

/// An interaction as the gateway brings it; `place` is the channel or thread it was used in (threads hang off 111)
fn ix(id: u64, kind: u8, place: &str, who: &str, data: Value) -> Value {
    let parent = if place == "111" || place == "333" { Value::Null } else { json!("111") };
    json!({"op":0,"t":"INTERACTION_CREATE","s":id,"d":{
        "id":id.to_string(),"token":format!("tok{id}"),"type":kind,"application_id":"900","guild_id":"222",
        "channel_id":place,"channel":{"id":place,"parent_id":parent},"member":{"user":{"id":who}},"data":data}})
}

fn options(opts: &[(&str, Value)], focus: &str) -> Vec<Value> {
    let kind = |v: &Value| {
        if v.is_boolean() {
            5
        } else if v.is_number() {
            4
        } else {
            3
        }
    };
    opts.iter()
        .map(|(k, v)| {
            let mut o = json!({"name":k,"type":kind(v),"value":v});
            if *k == focus {
                o["focused"] = json!(true);
            }
            o
        })
        .collect()
}

/// `/aca <sub>` used by you
fn slash(id: u64, place: &str, sub: &str, opts: &[(&str, Value)]) -> Value {
    ix(id, 2, place, ME, json!({"id":"1","name":"aca","type":1,"options":[{"type":1,"name":sub,"options":options(opts, "")}]}))
}

/// Typing an option that completes
fn typing_in(id: u64, place: &str, sub: &str, opts: &[(&str, Value)], focus: &str) -> Value {
    ix(id, 4, place, ME, json!({"id":"1","name":"aca","type":1,"options":[{"type":1,"name":sub,"options":options(opts, focus)}]}))
}

/// A button (no values) or a menu pick on this message
fn click(id: u64, place: &str, custom: &str, values: &[&str], message: Value) -> Value {
    let kind = if values.is_empty() { 2 } else { 3 };
    let mut v = ix(id, 3, place, ME, json!({"custom_id":custom,"component_type":kind,"values":values}));
    v["d"]["message"] = message;
    v
}

fn back(id: u64) -> String {
    format!("interactions/{id}/tok{id}/callback")
}

fn original(id: u64) -> String {
    format!("webhooks/900/tok{id}/messages/@original")
}

fn only_you(content: &str) -> Value {
    json!({"type":4,"data":{"content":content,"allowed_mentions":{"parse":[]},"flags":64}})
}

fn edited(content: &str) -> Value {
    json!({"content":content,"allowed_mentions":{"parse":[]}})
}

fn line(content: &str) -> Value {
    json!({"content":content,"allowed_mentions":{"parse":[]}})
}

fn now() -> u64 {
    time::SystemTime::now().duration_since(time::UNIX_EPOCH).unwrap().as_secs()
}

fn msg(id: u64, by: &str, text: &str) -> Value {
    json!({"id":id.to_string(),"author":{"id":by,"bot":false},"content":text})
}

/// The discord.py version the bot pins, as the plugin says it
fn pinned() -> &'static str {
    let source = include_str!("../../../../plugins/discord/aca_discord.py");
    source.lines().find_map(|l| l.strip_prefix("DISCORD_PY = \"")).unwrap().trim_end_matches('"')
}

const READY: &str = r#"{"op":0,"t":"READY","s":1,"d":{"v":10,"user":{"id":"900","bot":true},"application":{"id":"900","flags":0}}}"#;

/// Discord's own fields on a command it lists, and the defaults it leaves out
fn as_listed(mut v: Value) -> Value {
    match &mut v {
        Value::Object(o) => {
            if o.get("required") == Some(&json!(false)) {
                o.remove("required");
            }
            if o.get("options") == Some(&json!([])) {
                o.remove("options");
            }
            if o.contains_key("default_member_permissions") {
                for (k, v) in [("id", json!("1300")), ("application_id", json!("900")), ("version", json!("1301"))] {
                    o.insert(k.into(), v);
                }
                o.insert("guild_id".into(), json!("222"));
                o.insert("nsfw".into(), json!(false));
                o.insert("integration_types".into(), json!([0]));
                // Guild commands may come back without contexts
                o.insert("contexts".into(), Value::Null);
            }
            // Commands and options only (not inside a dictionary of languages)
            if o.contains_key("name") && o.contains_key("type") {
                o.insert("name_localizations".into(), Value::Null);
            }
            for (_, child) in o.iter_mut() {
                *child = as_listed(child.take());
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| *x = as_listed(x.take())),
        _ => {}
    }
    v
}

/// Connecting registers /aca (only when what's registered differs), catches up on what was said meanwhile, and starts
/// the heartbeat: while it's fresh the minute timer asks Discord nothing. Resuming only catches up
#[test]
fn the_bot_registers_aca_once_and_catches_up_whenever_it_connects() {
    let Some(sb) = Sandbox::new("dbot-ready") else { return };
    desk(&sb);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    discord.answer("GET", "channels/111/messages?limit=1", json!([msg(100, ME, "old")]));
    let commands = "applications/900/guilds/222/commands";
    let listing = format!("GET {commands}?with_localizations=true");
    let ready: Value = serde_json::from_str(READY).unwrap();
    discord.calls();
    discord.feed(std::slice::from_ref(&ready));
    let calls = discord.calls();
    let urls: Vec<String> = calls.iter().map(|c| format!("{} {}", c[0].as_str().unwrap(), c[1].as_str().unwrap())).collect();
    assert_eq!(urls, ["GET channels/111", &listing, &format!("PUT {commands}"), "GET channels/111/messages?limit=1"]);
    let put = calls[2][2].clone();
    let aca = &put[0];
    assert_eq!(
        (&aca["name"], &aca["type"], &aca["default_member_permissions"], &aca["contexts"]),
        (&json!("aca"), &json!(1), &json!("8"), &json!([0]))
    );
    let subs = aca["options"].as_array().unwrap();
    let names: Vec<&str> = subs.iter().map(|o| o["name"].as_str().unwrap()).collect();
    let all = [
        "ls",
        "chat",
        "new",
        "show",
        "screen",
        "answer",
        "interrupt",
        "compact",
        "stop",
        "start",
        "restart",
        "rename",
        "archive",
        "projects",
        "threads",
        "tidy",
        "help",
    ];
    assert_eq!(names, all);
    assert!(subs.iter().all(|s| s["type"] == 1));
    // Every description in simplified and traditional Chinese too; the names stay
    let mut described = vec![aca];
    for sub in subs {
        described.push(sub);
        described.extend(sub["options"].as_array().unwrap());
    }
    for d in &described {
        let zh = &d["description_localizations"];
        assert_eq!(zh.as_object().unwrap().keys().collect::<Vec<_>>(), ["zh-CN", "zh-TW"], "{d}");
        assert!(zh["zh-CN"].as_str().unwrap() != zh["zh-TW"].as_str().unwrap() || d["name"] == "help", "{d}");
        assert!(d["name"].as_str().unwrap().is_ascii());
    }
    assert_eq!(
        subs[0]["description_localizations"],
        json!({"zh-CN":"会话列表:状态、标题、id、空闲时长","zh-TW":"會話列表:狀態、標題、id、空閒時長"})
    );
    assert_eq!(aca["description_localizations"]["zh-TW"], "aca 會話");
    // session completes wherever it's taken, and is required only by chat
    for sub in subs {
        for o in sub["options"].as_array().unwrap().iter().filter(|o| o["name"] == "session") {
            assert_eq!((&o["autocomplete"], &o["required"]), (&json!(true), &json!(sub["name"] == "chat")), "{sub}");
        }
    }
    let beat: u64 = fs::read_to_string(discord.file("heartbeat-111")).unwrap().trim().parse().unwrap();
    assert!(now() - beat < 10);
    discord.run(&["plugin", "run", "aca.discord.pull"]);
    assert!(discord.calls().is_empty());

    // Listed back as registered, with Discord's own fields and its defaults left out: not registered again
    let listed = as_listed(put.clone());
    discord.answer("GET", &format!("{commands}?with_localizations=true"), listed.clone());
    discord.feed(std::slice::from_ref(&ready));
    assert_eq!(discord.urls(), [listing.as_str(), "GET channels/111/messages?after=100&limit=100"]);
    // A difference anywhere — a flag, a language missing, one more language — registered again, as a whole
    let mut changed = vec![listed.clone(), listed.clone(), listed];
    changed[0][0]["options"][3]["options"][0]["required"] = json!(true);
    changed[1][0]["options"][5]["options"][0]["description_localizations"].as_object_mut().unwrap().remove("zh-TW");
    changed[2][0]["options"][0]["description_localizations"]["ja"] = json!("セッション");
    for list in changed {
        discord.answer("GET", &format!("{commands}?with_localizations=true"), list);
        discord.feed(std::slice::from_ref(&ready));
        let calls = discord.calls();
        assert_eq!((&calls[1][0], &calls[1][2]), (&json!("PUT"), &put));
    }
    // Resuming: only what was said meanwhile
    discord.feed(&[json!({"op":0,"t":"RESUMED","s":7,"d":null})]);
    assert_eq!(discord.urls(), ["GET channels/111/messages?after=100&limit=100"]);

    discord.answer("GET", "channels/111/messages?limit=5", json!([]));
    discord.answer("GET", "guilds/222/threads/active", json!({"threads":[]}));
    let said = discord.run(&["plugin", "run", "aca.discord.check"]);
    let venv = discord.file("venv");
    let missing = format!("discord.py: not installed (the bot installs {} into {} when it starts)", pinned(), venv.display());
    assert!(said.contains("bot online: yes") && said.contains(&missing), "{said}");
    // A heartbeat gone stale hands the timer its work back
    write(&discord.file("heartbeat-111"), &(now() - 100).to_string());
    discord.calls();
    discord.run(&["plugin", "run", "aca.discord.pull"]);
    assert_eq!(discord.urls(), ["GET channels/111/messages?after=100&limit=100"]);
    assert!(discord.run(&["plugin", "run", "aca.discord.check"]).contains("bot online: no"));
}

/// Commands, completions and buttons answer only `user` (else `mention`), only in the configured channel and its threads;
/// anyone else, or anywhere else, is told it isn't for them and nothing is done
#[test]
fn aca_answers_only_you_and_only_in_its_channel_and_threads() {
    let Some(sb) = Sandbox::new("dbot-who") else { return };
    let desk = desk(&sb);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let no = only_you("你无法使用这个指令");
    let help = || json!({"id":"1","name":"aca","type":1,"options":[{"type":1,"name":"help","options":[]}]});
    for (id, place, who) in [(1, "111", "7"), (2, "333", ME), (3, "555", "7")] {
        discord.feed(&[ix(id, 2, place, who, help())]);
        assert_eq!(discord.calls(), [json!(["POST", back(id), no])], "{place} {who}");
    }
    let mut dm = ix(4, 2, "777", ME, help());
    dm["d"].as_object_mut().unwrap().remove("member");
    dm["d"]["user"] = json!({"id":ME});
    dm["d"]["channel"] = json!({"id":"777","type":1});
    discord.feed(&[dm]);
    assert_eq!(discord.calls(), [json!(["POST", back(4), no])]);
    let mut theirs = typing_in(5, "111", "show", &[("session", json!(""))], "session");
    theirs["d"]["member"]["user"]["id"] = json!("7");
    discord.feed(&[theirs]);
    assert_eq!(discord.calls(), [json!(["POST", back(5), {"type":8,"data":{"choices":[]}}])]);
    let mut pressed = click(6, "111", &format!("aca:scr:{desk}"), &[], json!({"id":"1","channel_id":"111"}));
    pressed["d"]["member"]["user"]["id"] = json!("7");
    discord.feed(&[pressed]);
    assert_eq!(discord.calls(), [json!(["POST", back(6), no])]);

    // You, in the channel or in one of its threads; with user empty, the one in mention
    discord.feed(&[slash(7, "111", "help", &[]), slash(8, "555", "help", &[])]);
    let calls = discord.calls();
    assert_eq!(calls.len(), 2);
    for (call, id) in calls.iter().zip([7, 8]) {
        assert_eq!((&call[1], &call[2]["data"]["flags"]), (&json!(back(id)), &json!(64)));
        let text = call[2]["data"]["content"].as_str().unwrap();
        assert!(text.contains("`/aca ls [show] [group]`") && text.contains("`/aca rename title [session]`"), "{text}");
    }
    discord.setting("user", "");
    discord.setting("mention", ME);
    discord.feed(&[slash(9, "111", "help", &[])]);
    assert_eq!(discord.calls()[0][2]["data"]["flags"], 64);
    discord.setting("mention", "43");
    discord.feed(&[slash(10, "111", "help", &[])]);
    assert_eq!(discord.calls(), [json!(["POST", back(10), no])]);
}

/// ls lists the sessions with a menu to chat with one; chat opens (or reopens, or replaces) its thread, after which even a
/// worker's events go there; show, threads and tidy are seen only by you; tidy only archives
#[test]
fn ls_chat_show_threads_and_tidy_answer_only_you() {
    let Some(sb) = Sandbox::new("dbot-look") else { return };
    let desk = desk(&sb);
    let worker = sb.aca(&["new", "fake", &sb.proj(), "-t", "working", "--parent", &desk, "--hold"]);
    let solo = sb.aca(&["new", "fake", &sb.proj(), "-t", "solo"]);
    let pane = sb.pane(&solo);
    // Its last reply, as its hooks report it, before there is a plugin to post it
    sb.hook(&solo, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"看看"}"#);
    sb.hook(&solo, &pane, r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"修好了","background_tasks":[]}"#);
    let gone = sb.aca(&["new", "fake", &sb.proj(), "-t", "gone", "--hold"]);
    sb.aca(&["rm", &gone]);
    let shelved = sb.aca(&["new", "fake", &sb.proj(), "-t", "shelved", "--hold"]);
    sb.aca(&["archive", &shelved]);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);

    discord.feed(&[slash(1, "111", "ls", &[("show", json!("all"))])]);
    let calls = discord.calls();
    assert_eq!(
        (calls.len(), &calls[0][1], &calls[0][2]["type"], &calls[0][2]["data"]["flags"]),
        (1, &json!(back(1)), &json!(4), &json!(64))
    );
    let text = calls[0][2]["data"]["content"].as_str().unwrap();
    // One line per session, numbered from 1, its group (if any) on the line instead of a line of its own; the counts last
    let (counts, lines) = text.lines().collect::<Vec<_>>().split_last().map(|(c, l)| (*c, l.to_vec())).unwrap();
    assert!(counts.starts_with("-# "), "{text}");
    assert_eq!(lines.len(), 3, "{text}");
    for (n, l) in lines.iter().enumerate() {
        assert!(l.starts_with(&format!("**{}** ", n + 1)), "{text}");
    }
    for (id, title) in [(&desk, "reception"), (&worker, "working"), (&solo, "solo")] {
        let l = lines.iter().find(|l| l.contains(&format!(" {title} `"))).unwrap_or_else(|| panic!("{title}\n{text}"));
        let short = l.split('`').nth(1).unwrap();
        assert!(short.len() >= 2 && id.starts_with(short), "{l}");
        let group = sb.json(&["show", id, "--json"])["group"].as_str().unwrap().to_string();
        let after = l.split_once("` · ").map_or("", |(_, rest)| rest);
        if group.is_empty() {
            assert!(after.is_empty() || after.starts_with(|c: char| c.is_ascii_digit()), "{l}");
        } else {
            assert!(after.starts_with(&format!("{group} · ")) || after == group, "{l}");
        }
    }
    assert!(!text.contains("shelved") && !text.contains("gone"), "{text}");
    // The menu is the last row, under the number buttons (see cards.rs), and shows a card
    let menu = &calls[0][2]["data"]["components"].as_array().unwrap().last().unwrap()["components"][0];
    assert_eq!((&menu["type"], &menu["custom_id"], &menu["placeholder"]), (&json!(3), &json!("aca:card"), &json!("选择会话")));
    // Each pick says its group
    for o in menu["options"].as_array().unwrap() {
        let row = sb.json(&["show", o["value"].as_str().unwrap(), "--json"]);
        let group = if row["group"] == "" { "(未分组)".to_string() } else { row["group"].as_str().unwrap().to_string() };
        assert!(o["description"].as_str().unwrap().starts_with(&format!("{group} · ")), "{o}");
    }
    let mut picks: Vec<&str> = menu["options"].as_array().unwrap().iter().map(|o| o["value"].as_str().unwrap()).collect();
    picks.sort();
    let mut ids = vec![desk.as_str(), worker.as_str(), solo.as_str()];
    ids.sort();
    assert_eq!(picks, ids);

    // Picked in the menu of an ls reply from before the cards (aca:chat): its thread, made now; a worker with an opened thread
    // gets its events there, workers off or not
    discord.feed(&[click(2, "111", "aca:chat", &[&worker], json!({"id":"1","channel_id":"111"}))]);
    let thread = discord.thread(&worker);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(2), {"type":5,"data":{"flags":64}}]),
            json!(["POST","channels/111/threads",{"name":"working","type":11,"auto_archive_duration":1440}]),
            json!(["PATCH", original(2), edited(&format!("<#{thread}>"))]),
        ]
    );
    discord.emit("turn.done", &worker, &["last=worker reply"]);
    assert_eq!(discord.calls(), [json!(["POST", format!("channels/{thread}/messages"), line("✓ worker reply")])]);
    // Archived meanwhile: reopened. Deleted: a new one
    write(&sb.home.join(format!("archived-{thread}")), "");
    discord.feed(&[slash(3, "111", "chat", &[("session", json!(worker))])]);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(3), {"type":5,"data":{"flags":64}}]),
            json!(["GET", format!("channels/{thread}"), null]),
            json!(["PATCH", format!("channels/{thread}"), {"archived":false}]),
            json!(["PATCH", original(3), edited(&format!("<#{thread}>"))]),
        ]
    );
    let deleted = discord.answer("GET", &format!("channels/{thread}"), json!({"code":10003,"message":"Unknown Channel"}));
    discord.feed(&[slash(4, "111", "chat", &[("session", json!(worker))])]);
    fs::remove_file(deleted).unwrap();
    let replaced = discord.thread(&worker);
    assert_ne!(replaced, thread);
    assert_eq!(
        discord.urls(),
        [
            format!("POST {}", back(4)),
            format!("GET channels/{thread}"),
            "POST channels/111/threads".into(),
            format!("PATCH {}", original(4))
        ]
    );

    // show in its thread needs no session; in the main channel it does
    discord.feed(&[slash(5, "111", "chat", &[("session", json!(solo))])]);
    let solo_thread = discord.thread(&solo);
    discord.calls();
    discord.feed(&[slash(6, &solo_thread, "show", &[]), slash(7, "111", "show", &[])]);
    let calls = discord.calls();
    let shown = calls[0][2]["data"]["content"].as_str().unwrap();
    assert!(
        shown.contains(&format!("**solo** `{solo}`\n")) && shown.contains(" · fake · `") && shown.ends_with("proj`\n>>> 修好了"),
        "{shown}"
    );
    assert_eq!(calls[0][2]["data"]["flags"], 64);
    assert_eq!(calls[1], json!(["POST", back(7), only_you("✕ 在主线里使用时需要指定 session")]));

    // threads: each known thread, what its session is now; ended ones can be archived with the button
    write(&discord.record(&shelved), "5551");
    write(&discord.record(&gone), "5552");
    discord.feed(&[slash(8, "111", "threads", &[])]);
    let calls = discord.calls();
    assert_eq!(calls[0], json!(["POST", back(8), {"type":5,"data":{"flags":64}}]));
    assert_eq!((calls.len(), &calls[1][0], &calls[1][1]), (2, &json!("PATCH"), &json!(original(8))));
    let listed = calls[1][2]["content"].as_str().unwrap();
    for want in [
        format!("<#{replaced}> · working `{worker}` · 已停止"),
        format!("<#5551> · shelved `{shelved}` · 已归档"),
        format!("<#5552> · {gone} `{gone}` · 已删除"),
    ] {
        assert!(listed.lines().any(|l| l == want), "{want}\n{listed}");
    }
    let tidy = &calls[1][2]["components"][0]["components"][0];
    assert_eq!((&tidy["custom_id"], &tidy["label"]), (&json!("aca:tidy"), &json!("收起闲置和已结束的")));
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    let active = |ids: &[&str]| {
        let threads: Vec<Value> = ids.iter().map(|id| json!({"id":id,"parent_id":"111"})).collect();
        discord.answer("GET", "guilds/222/threads/active", json!({ "threads": threads }));
    };
    active(&["5551", "5552", &solo_thread]);
    discord.feed(&[click(9, "111", "aca:tidy", &[], json!({"id":"1","channel_id":"111"}))]);
    let mut urls = discord.urls();
    let last = urls.pop().unwrap();
    urls[3..].sort();
    assert_eq!(
        urls,
        [
            format!("POST {}", back(9)),
            "GET channels/111".into(),
            "GET guilds/222/threads/active".into(),
            "PATCH channels/5551".into(),
            "PATCH channels/5552".into()
        ]
    );
    assert_eq!(last, format!("PATCH {}", original(9)));
    // A removed session's thread is forgotten too; an archived one's stays known
    assert!(!discord.record(&gone).exists() && discord.record(&shelved).exists());
    active(&[&solo_thread]);
    discord.feed(&[slash(10, "111", "tidy", &[])]);
    let calls = discord.calls();
    assert_eq!(calls.last().unwrap(), &json!(["PATCH", original(10), edited("已收起 0 个串")]));
}

/// `/aca <sub>` used by someone else (who must be `user` to be answered)
fn slash_by(who: &str, id: u64, place: &str, sub: &str, opts: &[(&str, Value)]) -> Value {
    ix(id, 2, place, who, json!({"id":"1","name":"aca","type":1,"options":[{"type":1,"name":sub,"options":options(opts, "")}]}))
}

/// What the one reply to this interaction says
fn said_back(calls: &[Value]) -> String {
    let reply = calls.iter().find(|c| c[1].as_str().is_some_and(|p| p.starts_with("interactions/") || p.starts_with("webhooks/")));
    let body = &reply.unwrap_or_else(|| panic!("{calls:?}"))[2];
    body["data"]["content"].as_str().or(body["content"].as_str()).unwrap().to_string()
}

/// Writes these fields into a session's run record, as its hooks would have reported them
fn report(sb: &Sandbox, id: &str, fields: Value) {
    let file = sb.home.join(format!("state/run/{id}.json"));
    let mut run: Value = fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| json!({}));
    for (k, v) in fields.as_object().unwrap() {
        run[k] = v.clone();
    }
    write(&file, &run.to_string());
}

const DAY: u64 = 86400;

/// One session in each state ls tells apart, made before the plugin is installed (so none of it posts anything): title → id.
/// Active: 问你 (asks), 坏了 (failed), 读我 and 另组 (unread; 另组 in group side), 跑着 (running). Idle: reception (the desk,
/// group dispatch), 闲着, 旧的 (nothing for two days). Stopped: 停了, 睡了 (stopped by aca for sitting idle)
fn every_kind(sb: &Sandbox) -> std::collections::HashMap<&'static str, String> {
    sb.screen_tools();
    let mut made = std::collections::HashMap::from([("reception", desk(sb))]);
    let proj = sb.proj();
    let new = |tool: &str, title: &str, more: &[&str]| {
        let mut args = vec!["new", tool, proj.as_str(), "-t", title];
        args.extend_from_slice(more);
        sb.aca(&args)
    };
    let asks = new("scr", "问你", &[]);
    let pane = sb.pane(&asks);
    sb.set_screen(&asks, &pane, " ☐ 测试选择\n测试选 A 还是 B？\n❯ 1. A\n  2. B\nEnter to select · ↑/↓ to navigate · Esc to cancel");
    sb.hook(
        &asks,
        &pane,
        r#"{"hook_event_name":"PreToolUse","session_id":"c1","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"测试选 A 还是 B？","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]}]}}"#,
    );
    made.insert("问你", asks);
    let runs = new("scr", "跑着", &[]);
    let pane = sb.pane(&runs);
    sb.set_screen(&runs, &pane, "✻ Pondering… (3s · ↓ 1k tokens)");
    report(sb, &runs, json!({"status":"running","ts":now(),"turn":now()}));
    made.insert("跑着", runs);
    let failed = new("fake", "坏了", &[]);
    report(sb, &failed, json!({"status":"error","ts":now()}));
    made.insert("坏了", failed);
    for (title, more) in [("读我", &[][..]), ("另组", &["-g", "side"][..])] {
        let id = new("fake", title, more);
        report(sb, &id, json!({"status":"done","ts":now(),"done":now()}));
        made.insert(title, id);
    }
    made.insert("闲着", new("fake", "闲着", &[]));
    let old = new("fake", "旧的", &[]);
    report(sb, &old, json!({"status":"idle","ts":now() - 2 * DAY,"started":now() - 2 * DAY}));
    made.insert("旧的", old);
    for title in ["停了", "睡了"] {
        let id = new("fake", title, &[]);
        sb.aca(&["stop", &id]);
        made.insert(title, id);
    }
    report(sb, &made["睡了"], json!({"idle_stopped":now()}));
    let states: Vec<(String, String)> = sb
        .json(&["ls", "--json"])
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["title"].as_str().unwrap().to_string(), r["state"].as_str().unwrap().to_string()))
        .collect();
    for (title, want) in [
        ("问你", "ask"),
        ("坏了", "error"),
        ("读我", "unread"),
        ("另组", "unread"),
        ("跑着", "running"),
        ("reception", "idle"),
        ("闲着", "idle"),
        ("旧的", "idle"),
    ] {
        assert!(states.contains(&(title.to_string(), want.to_string())), "{title} {want}: {states:?}");
    }
    for title in ["停了", "睡了"] {
        assert!(states.iter().any(|(t, s)| t == title && (s == "stopped" || s == "exited")), "{title}: {states:?}");
    }
    made
}

/// The session lines of an ls reply (numbered, without the counts), and its last line
fn ls_lines(text: &str) -> (Vec<String>, String) {
    let all: Vec<String> = text.lines().map(str::to_string).collect();
    let numbered: Vec<String> = all.iter().filter(|l| l.starts_with("**")).cloned().collect();
    (numbered, all.last().cloned().unwrap_or_default())
}

/// The title on a numbered line: `**3** ◆ title `3f` · …`
fn line_title(line: &str) -> String {
    let rest = line.split_once("** ").unwrap().1;
    let rest = rest.split_once(' ').unwrap().1;
    rest.split(" `").next().unwrap().to_string()
}

/// The short id on a numbered line
fn line_short(line: &str) -> String {
    line.split('`').nth(1).unwrap().to_string()
}

/// A short id: the start of its id that no other listed id starts with, at least 2 long, and no longer than it needs to be
/// (one shorter would match another id, be under 2, or read as a number a list of these sessions could reach)
fn assert_short(short: &str, id: &str, ids: &[String]) {
    assert!(short.len() >= 2 && id.starts_with(short), "{short} {id}");
    assert!(ids.iter().filter(|o| o.starts_with(short)).count() == 1, "{short} {ids:?}");
    let less = &short[..short.len() - 1];
    let number = !less.starts_with('0') && less.parse::<usize>().is_ok_and(|n| n <= ids.len());
    assert!(less.len() < 2 || number || ids.iter().filter(|o| o.starts_with(less)).count() > 1, "{short} {ids:?}");
}

/// ls shows one kind (active by default; idle, stopped, the last 24 hours or all), numbered, one line each with its group at the
/// end instead of a line of its own; the last line counts the kinds not shown. group narrows it further
#[test]
fn ls_shows_active_sessions_by_default_numbered_and_counts_the_other_kinds() {
    let Some(sb) = Sandbox::new("dbot-ls") else { return };
    let made = every_kind(&sb);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let rows = sb.json(&["ls", "--json"]);
    let ids: Vec<String> = rows.as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect();
    let active = |id: &str| rows.as_array().unwrap().iter().find(|r| r["id"] == id).unwrap()["active"].as_u64().unwrap();
    let ls = |n: u64, opts: &[(&str, Value)]| -> (String, Value) {
        discord.feed(&[slash(n, "111", "ls", opts)]);
        let calls = discord.calls();
        assert_eq!((calls.len(), &calls[0][1], &calls[0][2]["data"]["flags"]), (1, &json!(back(n)), &json!(64)), "{calls:?}");
        (calls[0][2]["data"]["content"].as_str().unwrap().to_string(), calls[0][2]["data"]["components"].clone())
    };
    let titles = |lines: &[String]| -> Vec<String> { lines.iter().map(|l| line_title(l)).collect() };
    let numbered = |lines: &[String]| {
        for (n, l) in lines.iter().enumerate() {
            assert!(l.starts_with(&format!("**{}** ", n + 1)), "{lines:?}");
        }
    };

    // Active: waiting for you, failed, unread, running; the counts of the rest last
    let (text, menu) = ls(1, &[]);
    let (lines, last) = ls_lines(&text);
    numbered(&lines);
    assert_eq!(text.lines().count(), lines.len() + 1, "{text}");
    let got = titles(&lines);
    assert_eq!((got.len(), got[0].as_str(), got[1].as_str(), got[4].as_str()), (5, "问你", "坏了", "跑着"), "{text}");
    let mut unread = got[2..4].to_vec();
    unread.sort();
    assert_eq!(unread, ["另组", "读我"], "{text}");
    assert_eq!(last, "-# 空闲 3 · 已停止 2");
    assert!(lines[0].starts_with(&format!("**1** ◆ 问你 `{}` · ", line_short(&lines[0]))), "{text}");
    assert!(lines[1].starts_with("**2** ✕ 坏了 `") && lines.iter().any(|l| l.starts_with("**5** ● 跑着 `") && !l.contains(" · ")));
    // The group at the end of its line; none for the ungrouped
    let side = lines.iter().find(|l| line_title(l) == "另组").unwrap();
    assert!(side.contains(&format!("`{}` · side · ", line_short(side))), "{side}");
    assert!(!lines[0].contains("dispatch") && !lines[0].contains("未分组"), "{text}");
    for l in &lines {
        assert_short(&line_short(l), &made[line_title(l).as_str()], &ids);
    }
    // The menu (the last row, under the number buttons) follows the list, each with its number
    let options = menu.as_array().unwrap().last().unwrap()["components"][0]["options"].as_array().unwrap();
    let picks: Vec<(String, String)> =
        options.iter().map(|o| (o["label"].as_str().unwrap().to_string(), o["value"].as_str().unwrap().to_string())).collect();
    let want: Vec<(String, String)> = got.iter().enumerate().map(|(n, t)| (format!("{} {t}", n + 1), made[t.as_str()].clone())).collect();
    assert_eq!(picks, want);

    // Idle, the one quiet for two days last
    let (text, _) = ls(2, &[("show", json!("idle"))]);
    let (lines, last) = ls_lines(&text);
    numbered(&lines);
    let got = titles(&lines);
    assert_eq!((got.len(), got[2].as_str(), last.as_str()), (3, "旧的", "-# 活跃 5 · 已停止 2"), "{text}");
    assert!(got.contains(&"reception".to_string()) && got.contains(&"闲着".to_string()), "{text}");
    assert!(lines[2].starts_with("**3** ○ 旧的 `") && lines[2].ends_with(" · 2天"), "{text}");
    assert!(lines.iter().any(|l| line_title(l) == "reception" && l.contains("` · dispatch · ")), "{text}");

    // Stopped, the one aca stopped for sitting idle among them
    let (text, _) = ls(3, &[("show", json!("stopped"))]);
    let (lines, last) = ls_lines(&text);
    numbered(&lines);
    let mut got = titles(&lines);
    got.sort();
    assert_eq!((got, last.as_str()), (vec!["停了".to_string(), "睡了".to_string()], "-# 活跃 5 · 空闲 3"), "{text}");
    assert!(lines.iter().any(|l| l.contains(" ☾ 睡了 `")) && lines.iter().any(|l| l.contains(" ■ 停了 `")), "{text}");

    // The last 24 hours, whatever the state, latest first
    let (text, _) = ls(4, &[("show", json!("recent"))]);
    let (lines, last) = ls_lines(&text);
    numbered(&lines);
    let got = titles(&lines);
    assert_eq!((got.len(), got.contains(&"旧的".to_string()), last.as_str()), (9, false, "-# 活跃 5 · 空闲 3 · 已停止 2"), "{text}");
    let times: Vec<u64> = got.iter().map(|t| active(&made[t.as_str()])).collect();
    assert!(times.windows(2).all(|w| w[0] >= w[1]), "{times:?}\n{text}");

    // All: active first as above, then the rest, latest first
    let (text, _) = ls(5, &[("show", json!("all"))]);
    let (lines, last) = ls_lines(&text);
    numbered(&lines);
    let got = titles(&lines);
    assert_eq!((got.len(), got[0].as_str(), got[4].as_str(), got[9].as_str()), (10, "问你", "跑着", "旧的"), "{text}");
    assert_eq!(last, "-# 活跃 5 · 空闲 3 · 已停止 2");
    let times: Vec<u64> = got[5..].iter().map(|t| active(&made[t.as_str()])).collect();
    assert!(times.windows(2).all(|w| w[0] >= w[1]), "{times:?}\n{text}");

    // group narrows whichever kind: only 另组 in side, nothing else there to count; dispatch has no active one, only the count
    let (text, _) = ls(6, &[("group", json!("side"))]);
    let (lines, _) = ls_lines(&text);
    assert_eq!((text.lines().count(), lines.len()), (1, 1), "{text}");
    assert!(text.starts_with(&format!("**1** ◐ 另组 `{}` · side · ", line_short(&text))), "{text}");
    let (text, menu) = ls(7, &[("group", json!("dispatch"))]);
    assert_eq!((text.as_str(), &menu), ("-# 空闲 1", &Value::Null));
    let (text, _) = ls(8, &[("show", json!("all")), ("group", json!("side"))]);
    assert_eq!(titles(&ls_lines(&text).0), ["另组"]);
    discord.feed(&[slash(9, "111", "ls", &[("group", json!("nope"))])]);
    assert_eq!(discord.calls(), [json!(["POST", back(9), only_you("✕ 没有分组 nope")])]);

    // Too long for one message: as many lines as fit, then how many more, then the counts; the numbers go on past what's shown
    for title in ["停了", "睡了"] {
        sb.aca(&["rename", &made[title], &"长".repeat(950)]);
    }
    let (text, _) = ls(10, &[("show", json!("all"))]);
    assert!(text.chars().count() <= 2000, "{text}");
    let all: Vec<&str> = text.lines().collect();
    let (lines, _) = ls_lines(&text);
    numbered(&lines);
    assert!(lines.len() < 10, "{text}");
    assert_eq!(all[all.len() - 2..], [format!("… 还有 {} 个", 10 - lines.len()).as_str(), "-# 活跃 5 · 空闲 3 · 已停止 2"]);
    discord.feed(&[slash(11, "111", "show", &[("session", json!("10"))])]);
    assert!(said_back(&discord.calls()).starts_with(&format!("○ **旧的** `{}`\n", made["旧的"])));
}

/// After ls, a session can be named by its number there, for you alone (another user's ls keeps its own); a number past the
/// list, or before any ls, says so instead of trying it as an id. Short ids work as aca's id prefixes do. Completing a session
/// offers your last list, numbered; without one, the active sessions then the recent ones
#[test]
fn a_number_from_your_last_ls_names_that_session_and_completion_offers_that_list() {
    let Some(sb) = Sandbox::new("dbot-nums") else { return };
    let made = every_kind(&sb);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let ids: Vec<String> = sb.json(&["ls", "--json"]).as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect();
    let head = |title: &str, glyph: &str| format!("{glyph} **{title}** `{}`\n", made[title]);
    let show = |n: u64, who: &str, session: &str| -> String {
        discord.feed(&[slash_by(who, n, "111", "show", &[("session", json!(session))])]);
        said_back(&discord.calls())
    };

    // Before any ls: no numbers yet. Completing offers the active ones, then the rest of the last 24 hours, without numbers
    assert_eq!(show(1, ME, "2"), "✕ 没有第 2 个(先 /aca ls)");
    discord.feed(&[typing_in(2, "111", "show", &[("session", json!(""))], "session")]);
    let choices = discord.calls()[0][2]["data"]["choices"].as_array().unwrap().clone();
    let names: Vec<&str> = choices.iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 9, "{names:?}");
    assert!(names[0] == "◆ 问你" && names[1] == "✕ 坏了" && names[4] == "● 跑着", "{names:?}");
    assert!(names.contains(&"◐ 另组 · side") && names.contains(&"○ reception · dispatch") && !names.iter().any(|n| n.contains("旧的")));

    discord.feed(&[slash(3, "111", "ls", &[])]);
    let (lines, _) = ls_lines(&said_back(&discord.calls()));
    let order: Vec<String> = lines.iter().map(|l| line_title(l)).collect();
    assert_eq!(order[1], "坏了");
    let mine: serde_json::Value = serde_json::from_str(&fs::read_to_string(discord.file(&format!("lists-111/{ME}"))).unwrap()).unwrap();
    assert_eq!(mine["ids"], json!(order.iter().map(|t| made[t.as_str()].clone()).collect::<Vec<_>>()));
    assert!(show(4, ME, "2").starts_with(&head("坏了", "✕")));
    assert!(show(5, ME, " 1 ").starts_with(&head("问你", "◆")));
    // Past the list: a number, not tried as an id (a two-digit one no id starts with; one digit is never an id here)
    assert_eq!(show(6, ME, "6"), "✕ 没有第 6 个(先 /aca ls)");
    let free = (10..100).map(|n| n.to_string()).find(|n| !ids.iter().any(|i| i.starts_with(n.as_str()))).unwrap();
    assert_eq!(show(7, ME, &free), format!("✕ 没有第 {free} 个(先 /aca ls)"));
    // A short id from the list, a whole id, a title: as before
    let short = line_short(&lines[2]);
    assert_short(&short, &made[order[2].as_str()], &ids);
    assert!(show(8, ME, &short).contains(&format!(" **{}** `{}`\n", order[2], made[order[2].as_str()])), "{short}");
    assert!(show(9, ME, &made["旧的"]).starts_with(&head("旧的", "○")));
    assert!(show(10, ME, "闲着").starts_with(&head("闲着", "○")));

    // Another user's ls is theirs: their 1 is the first idle one, yours still 问你
    discord.setting("user", "43");
    assert_eq!(show(11, "43", "1"), "✕ 没有第 1 个(先 /aca ls)");
    discord.feed(&[slash_by("43", 12, "111", "ls", &[("show", json!("idle"))])]);
    let (theirs, _) = ls_lines(&said_back(&discord.calls()));
    let first = line_title(&theirs[0]);
    assert!(show(13, "43", "1").starts_with(&format!("○ **{first}** `{}`", made[first.as_str()])));
    assert_eq!(show(14, "43", "4"), "✕ 没有第 4 个(先 /aca ls)");
    discord.setting("user", ME);
    assert!(show(15, ME, "1").starts_with(&head("问你", "◆")));
    assert!(discord.file("lists-111/43").exists());

    // Completing: nothing typed = your list in its order, numbered; typed = number, title, id or group, that number first
    let complete = |n: u64, typed: &str| -> Vec<(String, String)> {
        discord.feed(&[typing_in(n, "111", "show", &[("session", json!(typed))], "session")]);
        let calls = discord.calls();
        assert_eq!(calls[0][1], back(n));
        calls[0][2]["data"]["choices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["name"].as_str().unwrap().to_string(), c["value"].as_str().unwrap().to_string()))
            .collect()
    };
    let listed = complete(16, "");
    assert_eq!(listed.len(), 5);
    for (n, ((name, value), title)) in listed.iter().zip(&order).enumerate() {
        assert!(
            name.starts_with(&format!("{} ", n + 1)) && name.contains(&format!(" {title}")) && *value == made[title.as_str()],
            "{listed:?}"
        );
    }
    assert_eq!(listed[0].0, "1 ◆ 问你");
    assert_eq!(listed[1].0, "2 ✕ 坏了");
    assert!(listed.iter().any(|(n, _)| n.ends_with(" ◐ 另组 · side")), "{listed:?}");
    assert_eq!(complete(17, "2")[0], ("2 ✕ 坏了".to_string(), made["坏了"].clone()));
    assert_eq!(complete(18, "旧"), [("○ 旧的".to_string(), made["旧的"].clone())]);
    assert!(complete(19, "SIDE").iter().any(|(n, v)| n.ends_with("另组 · side") && *v == made["另组"]));
    let by_id = &made["闲着"][..6];
    assert!(complete(20, by_id).iter().any(|(_, v)| *v == made["闲着"]));
    // answer completes for the session a number names
    discord.feed(&[typing_in(21, "111", "answer", &[("answer", json!("")), ("session", json!("1"))], "answer")]);
    assert_eq!(discord.calls()[0][2]["data"]["choices"], json!([{"name":"1 A","value":"1"},{"name":"2 B","value":"2"}]));

    // An action by number: stop 2 stops 坏了
    discord.feed(&[slash(22, "111", "stop", &[("session", json!("2"))])]);
    assert_eq!(
        discord.calls(),
        [json!(["POST", back(22), {"type":5,"data":{"flags":64}}]), json!(["PATCH", original(22), edited("■ 已停止")])]
    );
    assert!(matches!(sb.json(&["show", &made["坏了"], "--json"])["state"].as_str(), Some("stopped" | "exited")));
    assert_eq!(sb.json(&["show", &made["问你"], "--json"])["state"], "ask");

    // Ids are hex, so a number can start one: past your list, two digits or more that start exactly one listed id are that
    // one, and its short id; an archived id starting the same way doesn't get in the way (aca alone would say both match)
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    let (kept, shelved) = (format!("{free}abcdef"), format!("{free}ff0000"));
    for (title, to) in [("停了", &kept), ("睡了", &shelved)] {
        db.execute("update sessions set id = ?1 where id = ?2", rusqlite::params![to, made[title]]).unwrap();
    }
    sb.aca(&["archive", &shelved]);
    assert!(!sb.run(&["show", &free]).status.success());
    assert!(show(23, ME, &free).starts_with(&format!("■ **停了** `{kept}`\n")));
    discord.feed(&[slash(24, "111", "ls", &[("show", json!("stopped"))])]);
    let (lines, _) = ls_lines(&said_back(&discord.calls()));
    let stopped = lines.iter().find(|l| line_title(l) == "停了").unwrap();
    assert_eq!(line_short(stopped), free, "{lines:?}");
    assert!(show(25, ME, &free).starts_with(&format!("■ **停了** `{kept}`\n")));

    // help says how
    discord.feed(&[slash(26, "111", "help", &[])]);
    assert!(said_back(&discord.calls()).contains("session 也可以填编号,即你上一次 /aca ls 每行前面的数字(/aca show 2)"));
}

/// An action leaves a line in its session's thread: used there, the reply is that line; from the main channel, the line goes
/// there and the reply only you see links to it. What can take more than a moment is deferred first
#[test]
fn actions_leave_a_line_in_the_sessions_thread() {
    let Some(sb) = Sandbox::new("dbot-act") else { return };
    desk(&sb);
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "修登录"]);
    let pane = sb.pane(&id);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.feed(&[slash(1, "111", "chat", &[("session", json!(id))])]);
    let thread = discord.thread(&id);
    let here = format!("channels/{thread}");
    let posted = format!("channels/{thread}/messages");
    discord.calls();
    // The session's own hooks rename and archive the thread meanwhile; those aren't the action's
    let own = || discord.calls().into_iter().filter(|c| !(c[0] == "PATCH" && c[1] == here.as_str())).collect::<Vec<_>>();

    discord.feed(&[slash(2, &thread, "rename", &[("title", json!("新名字"))])]);
    assert_eq!(own(), [json!(["POST", back(2), {"type":5,"data":{}}]), json!(["PATCH", original(2), edited("✎ 已重命名为「新名字」")])]);
    assert_eq!(sb.json(&["show", &id, "--json"])["title"], "新名字");

    discord.feed(&[slash(3, &thread, "interrupt", &[])]);
    let calls = own();
    assert_eq!((calls.len(), &calls[0][2]), (2, &json!({"type":5,"data":{}})));
    assert!(calls[1][2]["content"].as_str().unwrap().starts_with("✕ "), "{calls:?}");
    sb.hook(&id, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"go"}"#);
    discord.feed(&[slash(4, "111", "interrupt", &[("session", json!(id))])]);
    assert_eq!(
        own(),
        [
            json!(["POST", back(4), {"type":5,"data":{"flags":64}}]),
            json!(["POST", posted, line("⏸ 已中断当前回合")]),
            json!(["PATCH", original(4), edited(&format!("⏸ 已中断当前回合 · <#{thread}>"))]),
        ]
    );

    discord.feed(&[slash(5, "111", "stop", &[("session", json!(id))])]);
    assert_eq!(
        own(),
        [
            json!(["POST", back(5), {"type":5,"data":{"flags":64}}]),
            json!(["POST", posted, line("■ 已停止")]),
            json!(["PATCH", original(5), edited(&format!("■ 已停止 · <#{thread}>"))]),
        ]
    );
    assert!(matches!(sb.json(&["show", &id, "--json"])["state"].as_str(), Some("stopped" | "exited")));
    discord.feed(&[slash(6, &thread, "start", &[])]);
    assert_eq!(own(), [json!(["POST", back(6), {"type":5,"data":{}}]), json!(["PATCH", original(6), edited("▶ 已启动")])]);
    discord.feed(&[slash(7, &thread, "restart", &[("fresh", json!(true))])]);
    assert_eq!(own(), [json!(["POST", back(7), {"type":5,"data":{}}]), json!(["PATCH", original(7), edited("↻ 已重启(新对话)")])]);

    // Archiving: the line is the thread's last message, the thread closes after it, and the reply is only yours
    discord.feed(&[slash(8, &thread, "archive", &[])]);
    // The renaming hook may land late; the archiving one can land anywhere
    let calls: Vec<Value> = discord.calls().into_iter().filter(|c| !(c[1] == here.as_str() && c[2].get("name").is_some())).collect();
    assert_eq!(calls[0], json!(["POST", back(8), {"type":5,"data":{"flags":64}}]));
    let at = calls.iter().position(|c| c == &json!(["POST", posted, line("▪ 已归档")])).unwrap();
    let done = calls.iter().position(|c| c == &json!(["PATCH", original(8), edited(&format!("▪ 已归档 · <#{thread}>"))])).unwrap();
    assert!(at < done && calls[at..done].contains(&json!(["PATCH", here, {"archived":true}])), "{calls:?}");
    assert!(!sb.aca(&["ls", "--json"]).contains(&id));
}

/// /aca new: the session starts with your words, its thread opens with them as the first message, the reply links there.
/// The tool is new_tool, else the desk's; the group the scratch one unless named
#[test]
fn new_starts_a_session_and_opens_its_thread_with_your_words() {
    let Some(sb) = Sandbox::new("dbot-new") else { return };
    let desk = desk(&sb);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let made = |before: &[String]| -> Value {
        let rows = sb.json(&["ls", "--json"]);
        rows.as_array().unwrap().iter().find(|r| !before.contains(&r["id"].as_str().unwrap().to_string())).unwrap().clone()
    };
    let mut known = vec![desk.clone()];
    discord.feed(&[slash(1, "111", "new", &[("prompt", json!("帮我看看日志"))])]);
    let row = made(&known);
    let id = row["id"].as_str().unwrap().to_string();
    known.push(id.clone());
    let thread = discord.thread(&id);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(1), {"type":5,"data":{"flags":64}}]),
            json!(["POST","channels/111/threads",{"name":row["title"],"type":11,"auto_archive_duration":1440}]),
            json!(["POST", format!("channels/{thread}/messages"), line("❯ 帮我看看日志")]),
            json!(["PATCH", original(1), edited(&format!("<#{thread}>"))]),
        ]
    );
    assert_eq!(
        (&row["tool"], &row["group"], &row["parent"], &row["title"]),
        (&json!("fake"), &json!("dispatch"), &json!(""), &json!("proj"))
    );

    discord.setting("new_tool", "fake");
    discord.feed(&[slash(2, "111", "new", &[("prompt", json!("另一件")), ("group", json!("side"))])]);
    let row = made(&known);
    known.push(row["id"].as_str().unwrap().to_string());
    assert_eq!((&row["tool"], &row["group"]), (&json!("fake"), &json!("side")));
    assert_eq!(discord.urls().len(), 4);
    // tool completes from the names aca knows, keeping what you typed (tool:account isn't listed); group from the groups
    let prompt = ("prompt", json!("x"));
    discord.feed(&[
        typing_in(4, "111", "new", &[prompt.clone(), ("tool", json!("fa"))], "tool"),
        typing_in(5, "111", "new", &[prompt.clone(), ("tool", json!("fake"))], "tool"),
        typing_in(6, "111", "new", &[prompt, ("group", json!("SI"))], "group"),
    ]);
    let choices: Vec<Value> = discord.calls().into_iter().map(|c| c[2]["data"]["choices"].clone()).collect();
    assert_eq!(
        choices,
        [
            json!([{"name":"fa","value":"fa"},{"name":"fake","value":"fake"}]),
            json!([{"name":"fake","value":"fake"}]),
            json!([{"name":"side","value":"side"}]),
        ]
    );

    // Neither new_tool nor a desk: it says so instead
    discord.setting("new_tool", "");
    sb.aca(&["group", "router", "dispatch", ""]);
    discord.feed(&[slash(3, "111", "new", &[("prompt", json!("第三件"))])]);
    assert_eq!(discord.calls().last().unwrap(), &json!(["PATCH", original(3), edited("✕ 未设置 new_tool,也没有总台:请用 tool 指定")]));
    assert!(sb.json(&["ls", "--json"]).as_array().unwrap().len() == known.len());
}

/// The buttons on a question post with it; pressing one answers only while the session still asks that question, and the
/// message then says what was answered. Answered elsewhere, or once the turn ends, its buttons go. /aca answer completes
/// to its current options
#[test]
fn a_questions_buttons_answer_it_only_while_it_still_asks_that() {
    let Some(sb) = Sandbox::new("dbot-ask") else { return };
    sb.screen_tools();
    desk(&sb);
    let box_ = " ☐ 测试选择\n测试选 A 还是 B？\n❯ 1. A\n  2. B\nEnter to select · ↑/↓ to navigate · Esc to cancel";
    let hook = r#"{"hook_event_name":"PreToolUse","session_id":"c1","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"测试选 A 还是 B？","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]}]}}"#;
    let mut askers = vec![];
    for title in ["asker", "second"] {
        let w = sb.aca(&["new", "scr", &sb.proj(), "-t", title]);
        let pane = sb.pane(&w);
        sb.set_screen(&w, &pane, box_);
        sb.hook(&w, &pane, hook);
        askers.push((w, pane));
    }
    let (w, pane) = askers[0].clone();
    let w2 = askers[1].0.clone();
    let quiet = sb.aca(&["new", "fake", &sb.proj(), "-t", "perm", "--hold"]);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.setting("mention", ME);

    // Completing a session: those waiting for you first
    discord.feed(&[typing_in(1, "111", "show", &[("session", json!(""))], "session")]);
    let choices = discord.calls()[0][2]["data"]["choices"].as_array().unwrap().clone();
    assert!(choices.len() >= 3 && choices[..2].iter().all(|c| c["name"].as_str().unwrap().starts_with("◆ ")), "{choices:?}");
    assert!(choices[2..].iter().all(|c| !c["name"].as_str().unwrap().starts_with("◆ ")), "{choices:?}");

    discord.emit("turn.done", &w, &["last=before"]);
    let thread = discord.thread(&w);
    discord.calls();
    let posted = format!("channels/{thread}/messages");
    let row = sb.json(&["show", &w, "--json"]);
    let ask = row["run"]["ask"].as_str().unwrap().to_string();
    let opts = row["run"]["ask_opts"].clone();
    // An older question, then the one it asks now: the older one's buttons go when the newer posts
    discord.answer("POST", &posted, json!({"id":"8001","channel_id":thread}));
    discord.emit("agent.waiting", &w, &["ask=旧的问题", "kind=choice", r#"options=["X","Y"]"#]);
    discord.answer("POST", &posted, json!({"id":"8002","channel_id":thread}));
    discord.emit("agent.waiting", &w, &[&format!("ask={ask}"), "kind=choice", &format!("options={opts}")]);
    let calls = discord.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[1], json!(["PATCH", format!("{posted}/8001"), {"components":[]}]));
    let ids = |c: &Value| -> Vec<String> {
        c[2]["components"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|r| r["components"].as_array().unwrap().clone())
            .map(|b| b["custom_id"].as_str().unwrap().to_string())
            .collect()
    };
    let old = ids(&calls[0]);
    let now_ids = ids(&calls[2]);
    let fp = now_ids[0].split(':').nth(3).unwrap().to_string();
    assert_eq!(now_ids, [format!("aca:ans:{w}:{fp}:1"), format!("aca:ans:{w}:{fp}:2"), format!("aca:scr:{w}")]);
    assert_ne!(old[0], now_ids[0]);
    let content = format!("? <@42> {ask}");
    assert_eq!(
        calls[2],
        json!(["POST", posted, {"content":content,"allowed_mentions":{"parse":[],"users":[ME]},"components":[
            {"type":1,"components":[
                {"type":2,"style":1,"label":"1 A","custom_id":now_ids[0]},
                {"type":2,"style":1,"label":"2 B","custom_id":now_ids[1]}]},
            {"type":1,"components":[{"type":2,"style":2,"label":"看屏幕","custom_id":now_ids[2]}]}]}])
    );
    let message = |id: &str, text: &str| json!({"id":id,"channel_id":thread,"content":text});

    // The older question's button: nothing pressed, and its buttons go
    discord.feed(&[click(10, &thread, &old[0], &[], message("8001", "? <@42> 旧的问题"))]);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(10), {"type":7,"data":{"content":"? <@42> 旧的问题\n… 正在回答:1","components":[],"allowed_mentions":{"parse":[]}}}]),
            json!(["PATCH", original(10), {"content":"? <@42> 旧的问题\n问题已变化,未回答","components":[],"allowed_mentions":{"parse":[]}}]),
        ]
    );
    assert!(discord.file(&format!("asks-111/{w}")).exists());
    // The question it asks: pressed, and the message says what was answered instead of offering buttons
    discord.feed(&[click(11, &thread, &now_ids[1], &[], message("8002", &content))]);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(11), {"type":7,"data":{"content":format!("{content}\n… 正在回答:2 B"),"components":[],"allowed_mentions":{"parse":[]}}}]),
            json!(["PATCH", original(11), {"content":format!("{content}\n✓ 已回答:2 B"),"components":[],"allowed_mentions":{"parse":[]}}]),
        ]
    );
    assert!(sb.wait_screen(&pane, "cancel\n2").ends_with("Esc to cancel\n2"));
    let answered = session_events(&sb, &w, "ask.answered");
    assert_eq!((answered.len(), &answered[0]["answer"], &answered[0]["by"]), (1, &json!("2 B"), &json!("you")));
    assert!(!discord.file(&format!("asks-111/{w}")).exists());
    // Pressed again after that: no longer that question
    discord.feed(&[click(12, &thread, &now_ids[0], &[], message("8002", &content))]);
    assert_eq!(discord.calls()[1][2]["content"], format!("{content}\n问题已变化,未回答"));

    // A permission box: allow, deny, screen. Answered in aca instead: its buttons go and it says who answered what
    discord.emit("turn.done", &quiet, &["last=x"]);
    let t2 = discord.thread(&quiet);
    let p2 = format!("channels/{t2}/messages");
    discord.answer("POST", &p2, json!({"id":"8101"}));
    discord.calls();
    discord.emit("agent.waiting", &quiet, &["ask=Bash: ls", "kind=permission"]);
    let calls = discord.calls();
    let row = &calls[0][2]["components"][0]["components"];
    let labels: Vec<(&str, i64)> =
        row.as_array().unwrap().iter().map(|b| (b["label"].as_str().unwrap(), b["style"].as_i64().unwrap())).collect();
    assert_eq!(labels, [("允许", 3), ("拒绝", 4), ("看屏幕", 2)]);
    let yes = row[0]["custom_id"].as_str().unwrap();
    assert!(
        yes.starts_with(&format!("aca:ans:{quiet}:")) && yes.ends_with(":yes") && row[1]["custom_id"].as_str().unwrap().ends_with(":no")
    );
    discord.emit("ask.answered", &quiet, &["by=you", "answer=yes", "ask=Bash: ls", "kind=permission"]);
    assert_eq!(
        discord.calls(),
        [
            json!(["PATCH", format!("{p2}/8101"), {"content":"? <@42> Bash: ls\n✓ 你已回答:允许","components":[],"allowed_mentions":{"parse":[]}}])
        ]
    );
    // Six options: a menu. The turn ends with it still showing: its buttons go
    discord.emit("agent.waiting", &quiet, &["ask=选哪个", "kind=choice", r#"options=["a","b","c","d","e","f"]"#]);
    let calls = discord.calls();
    let menu = &calls[0][2]["components"][0]["components"][0];
    let values: Vec<(&str, &str)> =
        menu["options"].as_array().unwrap().iter().map(|o| (o["value"].as_str().unwrap(), o["label"].as_str().unwrap())).collect();
    assert_eq!(values, [("1", "1 a"), ("2", "2 b"), ("3", "3 c"), ("4", "4 d"), ("5", "5 e"), ("6", "6 f")]);
    assert_eq!((menu["type"].as_i64(), menu["custom_id"].as_str().unwrap().split(':').count()), (Some(3), 4));
    assert_eq!(calls[0][2]["components"][1]["components"][0]["label"], "看屏幕");
    // Picked in it while it's no longer asking (a held session never was): nothing pressed
    discord.feed(&[click(13, &t2, menu["custom_id"].as_str().unwrap(), &["3"], json!({"id":"8101","channel_id":t2,"content":"x"}))]);
    assert_eq!(discord.calls()[1][2]["content"], "x\n问题已变化,未回答");
    discord.emit("agent.waiting", &quiet, &["ask=选哪个", "kind=choice", r#"options=["a","b"]"#]);
    discord.calls();
    discord.emit("turn.done", &quiet, &["last=done"]);
    assert_eq!(discord.calls(), [json!(["PATCH", format!("{p2}/8101"), {"components":[]}]), json!(["POST", p2, line("✓ done")])]);
    // A question aca can't answer for you (it couldn't tell the kind): no buttons
    discord.emit("agent.waiting", &quiet, &["ask=嗯？"]);
    assert!(discord.calls()[0][2].get("components").is_none());

    // /aca answer: completes to what it asks now, and the answer leaves a line in its thread
    discord.feed(&[slash(20, "111", "chat", &[("session", json!(w2))])]);
    let t3 = discord.thread(&w2);
    discord.calls();
    discord.feed(&[typing_in(21, &t3, "answer", &[("answer", json!(""))], "answer")]);
    assert_eq!(
        discord.calls(),
        [json!(["POST", back(21), {"type":8,"data":{"choices":[{"name":"1 A","value":"1"},{"name":"2 B","value":"2"}]}}])]
    );
    discord.feed(&[typing_in(22, "111", "answer", &[("answer", json!("b")), ("session", json!(w2))], "answer")]);
    assert_eq!(discord.calls()[0][2]["data"]["choices"], json!([{"name":"2 B","value":"2"}]));
    discord.feed(&[slash(23, "111", "answer", &[("answer", json!("1")), ("session", json!(w2))])]);
    let said = format!("↩ 已代 {w2} 回答:1 A");
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(23), {"type":5,"data":{"flags":64}}]),
            json!(["POST", format!("channels/{t3}/messages"), line(&said)]),
            json!(["PATCH", original(23), edited(&format!("{said} · <#{t3}>"))]),
        ]
    );
}

/// While a session with a thread runs a turn, the thread shows it typing: at the start, then on every tick of the bot's
/// clock, until the turn ends or it waits for you. Without a thread: nothing
#[test]
fn a_thread_shows_typing_while_its_session_runs_a_turn() {
    let Some(sb) = Sandbox::new("dbot-typing") else { return };
    desk(&sb);
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "busy", "--hold"]);
    let bare = sb.aca(&["new", "fake", &sb.proj(), "-t", "bare", "--hold"]);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.emit("turn.done", &id, &["last=x"]);
    let typing = format!("POST channels/{}/typing", discord.thread(&id));
    discord.calls();
    let ev = |name: &str, who: &str| json!({"ts":1,"event":name,"session":who});
    let tick = json!({"tick":"typing"});
    discord.feed(&[ev("turn.started", &id), ev("turn.started", &bare), tick.clone(), tick.clone(), ev("turn.done", &id), tick.clone()]);
    assert_eq!(discord.urls(), [typing.as_str(), &typing, &typing]);
    for end in ["agent.waiting", "turn.failed", "turn.interrupted"] {
        discord.feed(&[ev("turn.started", &id), tick.clone(), ev(end, &id), tick.clone()]);
        assert_eq!(discord.urls(), [typing.as_str(), &typing], "{end}");
    }
}

/// Your new message, as the gateway brings it, is taken in at once — the channel's to the desk, a known thread's to its
/// session — from the same read position the timer keeps, so the timer after it finds nothing new. Anyone else's, a bot's,
/// or one in a thread it doesn't know: not even looked up
#[test]
fn what_you_say_is_taken_in_at_once_from_the_timers_read_position() {
    let Some(sb) = Sandbox::new("dbot-msg") else { return };
    let desk = desk(&sb);
    let worker = sb.aca(&["new", "fake", &sb.proj(), "-t", "working", "--hold"]);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.emit("turn.done", &worker, &["last=finished"]);
    let thread = discord.thread(&worker);
    let created: u64 = thread.parse().unwrap();
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    discord.answer("GET", "channels/111/messages?limit=1", json!([msg(100, ME, "old")]));
    let active = |last: u64| {
        discord.answer(
            "GET",
            "guilds/222/threads/active",
            json!({"threads":[{"id":thread,"parent_id":"111","last_message_id":last.to_string()}]}),
        )
    };
    active(created);
    discord.run(&["plugin", "run", "aca.discord.pull"]);
    discord.calls();
    let says = |id: u64, place: &str, by: &str, bot: bool| json!({"op":0,"t":"MESSAGE_CREATE","s":id,"d":{"id":id.to_string(),"channel_id":place,"author":{"id":by,"bot":bot},"content":"…"}});
    discord.answer("GET", "channels/111/messages?after=100&limit=100", json!([msg(101, ME, "给总台")]));
    discord.feed(&[says(101, "111", ME, false), says(102, "111", "7", false), says(103, "111", ME, true), says(104, "999", ME, false)]);
    assert_eq!(discord.urls(), ["GET channels/111/messages?after=100&limit=100"]);
    let in_thread = format!("channels/{thread}/messages?after={created}&limit=100");
    discord.answer("GET", &in_thread, json!([msg(created + 1, ME, "给它")]));
    discord.feed(&[says(created + 1, &thread, ME, false)]);
    assert_eq!(discord.urls(), [format!("GET {in_thread}")]);
    active(created + 1);
    discord.run(&["plugin", "run", "aca.discord.pull"]);
    assert_eq!(discord.urls(), ["GET channels/111/messages?after=101&limit=100", "GET guilds/222/threads/active"]);
    for (id, text) in [(&desk, "给总台"), (&worker, "给它")] {
        let sent = session_events(&sb, id, "message.sent");
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!((&sent[0]["via"], &sent[0]["text"]), (&json!("Discord"), &json!(text)));
    }
}

/// The real python3 these tests run on (before any stand-in is put in front of it)
fn real_python() -> String {
    let found = std::process::Command::new("sh").args(["-c", "command -v python3"]).output().unwrap();
    String::from_utf8(found.stdout).unwrap().trim().to_string()
}

/// Stand-ins for the Pythons the venv can be made with; nothing is installed and nothing is fetched. `fakebin/python3` (first
/// in PATH) and `system-python` (what ACA_DISCORD_SYSTEM_PYTHON names in place of /usr/bin/python3) run scripts with the real
/// python3; their `-m venv` makes a venv whose python fakes `pip install` — failing for the names in FAKE_PIP_FAIL — and, once
/// "installed", imports the stand-in `discord` module. What they're asked to do goes to `$ACA_HOME/pythons`. Returns the paths
/// of the two
fn fake_pythons(sb: &Sandbox) -> (String, String) {
    let real = real_python();
    write(
        &sb.home.join("venv-python"),
        &format!(
            r#"#!/bin/sh
venv=$(cd "$(dirname "$0")/.." && pwd)
base=$(cat "$venv/base")
if [ "$1" = -m ] && [ "$2" = pip ]; then
  shift 2
  echo "$base pip $*" >> "$ACA_HOME/pythons"
  case " $FAKE_PIP_FAIL " in *" $base "*) echo "ERROR: No matching distribution found for aiohttp<4,>=3.7.4 ($base)" >&2; exit 1 ;; esac
  touch "$venv/installed"
  exit 0
fi
if [ -f "$venv/installed" ]; then export PYTHONPATH="$ACA_HOME/fakepy"; fi
exec {real} "$@"
"#
        ),
    );
    let mut made = vec![];
    for (name, file) in [("path", sb.home.join("fakebin/python3")), ("system", sb.home.join("system-python"))] {
        write(
            &file,
            &format!(
                r#"#!/bin/sh
if [ "$1" = -m ] && [ "$2" = venv ]; then
  echo "{name} venv" >> "$ACA_HOME/pythons"
  mkdir -p "$3/bin" && echo {name} > "$3/base" && cp "$ACA_HOME/venv-python" "$3/bin/python" && chmod +x "$3/bin/python"
  exit
fi
exec {real} "$@"
"#
            ),
        );
        fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        made.push(file.to_string_lossy().into_owned());
    }
    (made.remove(0), made.remove(0))
}

/// What the stand-in Pythons were asked to do since the last look
fn asked(sb: &Sandbox) -> Vec<String> {
    let file = sb.home.join("pythons");
    let text = fs::read_to_string(&file).unwrap_or_default();
    write(&file, "");
    text.lines().map(str::to_string).collect()
}

/// The stand-in `discord` module: notes how the client was made and run, then plays the gateway messages in
/// FAKE_DISCORD_FEED to it and disconnects. Returns (that note, the feed)
fn fake_discord(sb: &Sandbox, lines: &[Value]) -> (PathBuf, PathBuf) {
    let source = r#"import asyncio, json, os
__version__ = os.environ.get("FAKE_DISCORD_VERSION", "PINNED")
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
        with open(os.environ["FAKE_DISCORD_LOG"], "a") as log:
            log.write(json.dumps({"token": token, "intents": vars(self.intents), "options": self.options}) + "\n")
        asyncio.run(self.feed())
    async def feed(self):
        await self.setup_hook()
        with open(os.environ["FAKE_DISCORD_FEED"]) as feed:
            for line in feed:
                await self.on_socket_raw_receive(line.strip())
        await self.on_disconnect()
"#;
    write(&sb.home.join("fakepy/discord/__init__.py"), &source.replace("PINNED", pinned()));
    let (log, feed) = (sb.home.join("discord.log"), sb.home.join("feed"));
    let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();
    write(&feed, &text);
    (log, feed)
}

impl Discord<'_> {
    /// The bot command, in the foreground, with the stand-in Pythons and discord module; `more` adds environment
    fn bot(&self, system: &str, more: &[(&str, &str)]) -> Output {
        let home = &self.0.home;
        let mut c = self.0.cmd();
        c.env("PATH", self.path())
            .env("ACA_DISCORD_SYSTEM_PYTHON", system)
            .env("FAKE_DISCORD_VERSION", pinned())
            .env("FAKE_DISCORD_LOG", home.join("discord.log"))
            .env("FAKE_DISCORD_FEED", home.join("feed"));
        for (k, v) in more {
            c.env(k, v);
        }
        c.args(["plugin", "run", "aca.discord.bot"]).output().unwrap()
    }
}

fn pip(base: &str, wheels_only: bool) -> String {
    let only = if wheels_only { "--only-binary=:all: " } else { "" };
    format!("{base} pip install --disable-pip-version-check --quiet {only}discord.py=={}", pinned())
}

/// The discord.py layer, in its venv, against the stand-in module: python3 from PATH can't install discord.py (no wheel), so
/// that venv goes and the system's Python makes it; the bot then runs under the venv's python, connects with the token and
/// the intents it needs, hands each gateway event the handler takes to it as Discord sent it (others are left alone), and
/// writes the heartbeat. Next time the venv is there and nothing is installed
#[test]
fn the_bot_runs_in_its_venv_made_by_the_system_python_when_python3_has_no_wheel_and_hands_events_over() {
    let Some(sb) = Sandbox::new("dbot-layer") else { return };
    desk(&sb);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let (path_py, system_py) = fake_pythons(&sb);
    let help = slash(5, "111", "help", &[]);
    let lines = [
        json!({"op":10,"d":{"heartbeat_interval":41250}}),
        serde_json::from_str(READY).unwrap(),
        json!({"op":11}),
        json!({"op":0,"t":"GUILD_CREATE","s":2,"d":{"id":"222"}}),
        help,
    ];
    let (log, _) = fake_discord(&sb, &lines);
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    discord.answer("GET", "guilds/222/threads/active", json!({"threads":[]}));
    discord.calls();
    let none_yet = discord.run(&["plugin", "run", "aca.discord.check"]);
    assert!(none_yet.contains(&format!("venv python: none yet (the bot tries {path_py} then /usr/bin/python3)")), "{none_yet}");
    // The check found the server too: the bot doesn't ask for it again
    discord.calls();

    let out = discord.bot(&system_py, &[("FAKE_PIP_FAIL", "path")]);
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    let refused =
        format!("用 {path_py} 安装 discord.py {} 失败:ERROR: No matching distribution found for aiohttp<4,>=3.7.4 (path)", pinned());
    assert_eq!(said.matches(&refused).count(), 1, "{said}");
    assert_eq!(asked(&sb), ["path venv".to_string(), pip("path", true), "system venv".into(), pip("system", true)]);
    assert_eq!(fs::read_to_string(discord.file("venv/base")).unwrap().trim(), "system");

    let started: Value = serde_json::from_str(fs::read_to_string(&log).unwrap().trim()).unwrap();
    assert_eq!(started["token"], "T0KEN");
    assert_eq!(started["intents"], json!({"guilds":true,"guild_messages":true,"message_content":true}));
    assert_eq!((&started["options"]["enable_debug_events"], &started["options"]["max_messages"]), (&json!(true), &Value::Null));
    let commands = "applications/900/guilds/222/commands";
    assert_eq!(
        discord.urls(),
        [
            format!("GET {commands}?with_localizations=true"),
            format!("PUT {commands}"),
            "GET channels/111/messages?limit=1".into(),
            format!("POST {}", back(5)),
        ]
    );
    let beat: u64 = fs::read_to_string(discord.file("heartbeat-111")).unwrap().trim().parse().unwrap();
    assert!(now() - beat < 30);
    assert!(!walk_has_pycache(&sb.home), "bytecode written next to the plugin");
    let checked = discord.run(&["plugin", "run", "aca.discord.check"]);
    assert!(
        checked.contains(&format!("discord.py: {} in ", pinned())) && checked.contains(&format!("venv python: {system_py} (3.")),
        "{checked}"
    );

    // Started again: the venv is there, nothing is installed
    let out = discord.bot(&system_py, &[("FAKE_PIP_FAIL", "path")]);
    assert!(out.status.success() && !String::from_utf8_lossy(&out.stdout).contains("失败"), "{out:?}");
    assert!(asked(&sb).is_empty());
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 2);
}

/// The python setting, when set, is the only Python tried (and may build from source); a failed venv is removed; when every
/// Python fails each error is said, once, and none is tried again for a while
#[test]
fn the_python_setting_alone_is_used_and_failed_installs_are_said_once_and_not_retried_for_a_while() {
    let Some(sb) = Sandbox::new("dbot-pythons") else { return };
    desk(&sb);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let (path_py, system_py) = fake_pythons(&sb);
    fake_discord(&sb, &[]);
    let refused = |by: &str, name: &str| {
        format!("用 {by} 安装 discord.py {} 失败:ERROR: No matching distribution found for aiohttp<4,>=3.7.4 ({name})", pinned())
    };
    let fail = [("FAKE_PIP_FAIL", "path system")];

    discord.setting("python", &system_py);
    let out = discord.bot(&system_py, &fail);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!out.status.success() && said.matches(&refused(&system_py, "system")).count() == 1, "{out:?}");
    assert!(!said.contains(&path_py), "{said}");
    assert_eq!(asked(&sb), ["system venv".to_string(), pip("system", false)]);
    assert!(!discord.file("venv").exists());
    // Started again at once (as a service is, 10 seconds later): nothing tried, nothing said
    let again = discord.bot(&system_py, &fail);
    assert!(!again.status.success() && again.stdout.is_empty(), "{again:?}");
    assert!(asked(&sb).is_empty());

    // Another python setting meanwhile: tried at once
    discord.setting("python", &path_py);
    let out = discord.bot(&system_py, &fail);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stdout).contains(&refused(&path_py, "path")), "{out:?}");
    assert_eq!(asked(&sb), ["path venv".to_string(), pip("path", false)]);
    discord.setting("python", &system_py);
    discord.bot(&system_py, &fail);
    assert_eq!(asked(&sb).len(), 2);

    // Ten minutes on, more than an hour since anything was said, the setting cleared: both, each error said
    let marker = discord.file("venv-failed");
    let mut last: Value = serde_json::from_str(&fs::read_to_string(&marker).unwrap()).unwrap();
    last["at"] = json!(now() - 700);
    write(&marker, &last.to_string());
    fs::remove_file(discord.file("notes.json")).unwrap();
    discord.setting("python", "");
    let out = discord.bot(&system_py, &fail);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!out.status.success(), "{out:?}");
    assert_eq!((said.matches(&refused(&path_py, "path")).count(), said.matches(&refused(&system_py, "system")).count()), (1, 1), "{said}");
    assert_eq!(asked(&sb), ["path venv".to_string(), pip("path", true), "system venv".into(), pip("system", true)]);
    assert!(!discord.file("venv").exists());
    let again = discord.bot(&system_py, &fail);
    assert!(!again.status.success() && again.stdout.is_empty() && asked(&sb).is_empty(), "{again:?}");
}

/// A wrapper started by the test as launchd would start it (tests don't touch launchd); TERMed when the test ends
struct Wrapper(std::process::Child);

impl Drop for Wrapper {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = std::process::Command::new("kill").args(["-TERM", &self.0.id().to_string()]).status();
            let _ = self.0.wait();
        }
    }
}

/// The bot is the plugin's service: listed once the plugin is on, and kept running by aca's wrapper. When discord.py can't
/// be installed it exits; started again 10 seconds later, it doesn't try again yet, and the plugin log has each error once
#[test]
fn the_bot_is_a_service_and_a_failing_install_is_logged_once_across_restarts() {
    let Some(sb) = Sandbox::new("dbot-service") else { return };
    desk(&sb);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let listed = sb.aca(&["plugin", "service", "ls"]);
    assert!(listed.lines().any(|l| l.contains("aca.discord.bot")), "{listed}");
    let row: Value = sb
        .aca(&["plugin", "service", "ls", "--json"])
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|r| r["id"] == "aca.discord.bot")
        .unwrap();
    assert_eq!((&row["enabled"], &row["running"]), (&json!(true), &json!(false)));

    let (path_py, system_py) = fake_pythons(&sb);
    fake_discord(&sb, &[]);
    let wrapper = Wrapper(
        sb.cmd()
            .env("PATH", discord.path())
            .env("ACA_DISCORD_SYSTEM_PYTHON", &system_py)
            .env("FAKE_PIP_FAIL", "path system")
            .args(["plugin", "service", "run", "aca.discord.bot"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let log = || sb.aca(&["plugin", "log", "aca.discord"]);
    let marks = |text: &str| text.lines().filter(|l| l.starts_with("--- ") && l.contains(" service bot")).count();
    let deadline = time::Instant::now() + time::Duration::from_secs(40);
    while marks(&log()) < 4 && time::Instant::now() < deadline {
        std::thread::sleep(time::Duration::from_millis(200));
    }
    let text = log();
    // Started, exited, started again, exited again
    assert!(marks(&text) >= 4, "{text}");
    for (by, name) in [(&path_py, "path"), (&system_py, "system")] {
        let refused =
            format!("用 {by} 安装 discord.py {} 失败:ERROR: No matching distribution found for aiohttp<4,>=3.7.4 ({name})", pinned());
        assert_eq!(text.matches(&refused).count(), 1, "{text}");
    }
    assert_eq!(asked(&sb).len(), 4, "installed only on the first start");
    drop(wrapper);
}

/// `screen` and the Screen button: the last lines of its pane as a code block (the bottom kept when it's too long for one
/// message), only you see it; a session that isn't running gets the reason instead
#[test]
fn screen_shows_the_bottom_of_its_pane_or_says_why_not() {
    let Some(sb) = Sandbox::new("dbot-screen") else { return };
    sb.screen_tools();
    desk(&sb);
    let id = sb.aca(&["new", "scr", &sb.proj(), "-t", "looker"]);
    let pane = sb.pane(&id);
    let rows: Vec<String> = (1..=45).map(|n| format!("line {n}")).collect();
    sb.set_screen(&id, &pane, &rows.join("\n"));
    assert!(sb.wait_screen(&pane, "line 45").contains("line 45"));
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.feed(&[slash(1, "111", "chat", &[("session", json!(id))])]);
    let thread = discord.thread(&id);
    discord.calls();
    // What aca screen itself prints: the pane's visible rows, the last 40 of them at most
    let shown = sb.aca(&["screen", &id]);
    let seen: Vec<&str> = shown.lines().collect();
    assert_eq!(seen.last(), Some(&"line 45"));
    let block = |n: usize| format!("```\n{}\n```", seen[seen.len().saturating_sub(n)..].join("\n"));

    discord.feed(&[
        slash(2, &thread, "screen", &[]),
        slash(3, "111", "screen", &[("session", json!(id)), ("lines", json!(3))]),
        click(4, &thread, &format!("aca:scr:{id}"), &[], json!({"id":"8001","channel_id":thread,"content":"?"})),
    ]);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(2), {"type":5,"data":{"flags":64}}]),
            json!(["PATCH", original(2), edited(&block(40))]),
            json!(["POST", back(3), {"type":5,"data":{"flags":64}}]),
            json!(["PATCH", original(3), edited(&block(3))]),
            json!(["POST", back(4), {"type":5,"data":{"flags":64}}]),
            json!(["PATCH", original(4), edited(&block(40))]),
        ]
    );

    // Longer than one message (a taller pane): whole lines from the bottom
    sb.tmux(&["resize-window", "-t", &pane, "-x", "100", "-y", "60"]);
    let wide: Vec<String> = (1..=58).map(|n| format!("{n:02} {}", "x".repeat(57))).collect();
    sb.set_screen(&id, &pane, &wide.join("\n"));
    assert!(sb.wait_screen(&pane, "58 xxx").contains("58 xxx"));
    let all = sb.aca(&["screen", &id, "-n", "60"]);
    assert!(all.chars().count() > 2000, "{all}");
    discord.feed(&[slash(5, &thread, "screen", &[("lines", json!(60))])]);
    let calls = discord.calls();
    let text = calls[1][2]["content"].as_str().unwrap();
    let inner: Vec<&str> = text.strip_prefix("```\n").unwrap().strip_suffix("\n```").unwrap().lines().collect();
    let lines: Vec<&str> = all.lines().collect();
    assert!(text.chars().count() <= 2000 && inner.len() < lines.len() && inner.len() > 20, "{text}");
    assert_eq!(inner, lines[lines.len() - inner.len()..]);

    sb.aca(&["stop", &id]);
    discord.feed(&[slash(6, &thread, "screen", &[])]);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(6), {"type":5,"data":{"flags":64}}]),
            json!(["PATCH", original(6), edited(&format!("✕ {id} 未在运行:没有可显示的屏幕"))])
        ]
    );
}

fn walk_has_pycache(dir: &std::path::Path) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        let p = e.path();
        p.file_name().is_some_and(|n| n == "__pycache__") || (p.is_dir() && walk_has_pycache(&p))
    })
}
