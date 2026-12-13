//! A stopped session's thread: archived when it stops (after the line saying so, when Discord stopped it), still its own, and
//! open again with its next message; the hourly tick and `/aca tidy` archive the threads of stopped sessions too. The main
//! channel and project channels aren't threads and are never archived.
use super::super::{Discord, desk};
use super::{ME, back, click, edited, line, now, original, report, slash};
use crate::{Sandbox, write};
use serde_json::{Value, json};
use std::fs;

/// The stand-in curl, closer to Discord: a message sent into an archived thread opens it again. With `slow` in place, a
/// message and a reply edit take a second each before they arrive
fn like_discord(sb: &Sandbox) {
    let curl = sb.home.join("fakebin/curl");
    let was = fs::read_to_string(&curl).unwrap();
    let now = was
        .replace(
            "jq -cn --arg m",
            "if [ -f slow ]; then case \"$method $path\" in 'POST channels/'*/messages | 'PATCH webhooks/'*) sleep 1 ;; esac; fi\njq -cn --arg m",
        )
        .replace(
            "  'POST channels/'*/messages) echo '{}' ;;",
            "  'POST channels/'*/messages) t=${path#channels/}; rm -f \"archived-${t%%/*}\"; echo '{}' ;;",
        );
    assert!(now.contains("sleep 1") && now.contains("rm -f \"archived-"), "the stand-in curl changed:\n{was}");
    write(&curl, &now);
}

fn archived(sb: &Sandbox, thread: &str) -> bool {
    sb.home.join(format!("archived-{thread}")).exists()
}

fn state(sb: &Sandbox, id: &str) -> String {
    sb.json(&["show", id, "--json"])["state"].as_str().unwrap().to_string()
}

fn stopped(sb: &Sandbox, id: &str) -> bool {
    matches!(state(sb, id).as_str(), "stopped" | "exited")
}

/// The session's first reply opens its thread
fn thread_for(discord: &Discord, id: &str) -> String {
    discord.emit("turn.done", id, &["last=first"]);
    let thread = discord.thread(id);
    discord.calls();
    thread
}

/// Stopped (in aca's list, `aca stop`, by `[idle]`): the event archives its thread and nothing else; the thread stays its
/// own, the next reply after it starts again goes into it and opens it, and `/aca chat` opens it too. An event that comes
/// when the session is up again (a router's next shift) leaves the thread open
#[test]
fn a_stopped_sessions_thread_is_archived_and_opens_again_with_its_next_reply() {
    let Some(sb) = Sandbox::new("dstop-thread") else { return };
    desk(&sb);
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "working"]);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    like_discord(&sb);
    let thread = thread_for(&discord, &id);
    let here = format!("channels/{thread}");

    discord.emit("session.stopped", &id, &["idle=3600"]);
    assert_eq!(discord.calls(), Vec::<Value>::new());
    assert!(!stopped(&sb, &id) && !archived(&sb, &thread));

    discord.run(&["stop", &id]);
    assert!(sb.until(|| archived(&sb, &thread)), "{:?}", discord.calls());
    assert_eq!(discord.calls(), [json!(["PATCH", here, {"archived":true}])]);
    assert!(stopped(&sb, &id));
    assert_eq!(discord.thread(&id), thread);

    // Started again: its next reply goes into the same thread, which that opens
    discord.run(&["start", &id]);
    assert!(sb.until(|| !stopped(&sb, &id)));
    discord.emit("turn.done", &id, &["last=back again"]);
    assert_eq!(discord.calls(), [json!(["POST", format!("{here}/messages"), line("✓ back again")])]);
    assert!(!archived(&sb, &thread));
    assert_eq!(discord.thread(&id), thread);

    // Stopped again, and talked to from Discord: /aca chat opens the same thread
    discord.run(&["stop", &id]);
    assert!(sb.until(|| archived(&sb, &thread)));
    discord.calls();
    discord.feed(&[slash(1, "111", "chat", &[("session", json!(id))])]);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(1), {"type":5,"data":{"flags":64}}]),
            json!(["GET", here, null]),
            json!(["PATCH", here, {"archived":false}]),
            json!(["PATCH", original(1), edited(&format!("<#{thread}>"))]),
        ]
    );
    assert_eq!(discord.thread(&id), thread);
}

/// Stopped from Discord (/aca stop in the main channel or in its thread, a card's Stop): the line saying so goes in first,
/// then the thread is archived, even when posting the line is slow; so the line doesn't open it again
#[test]
fn stopping_from_discord_posts_its_line_before_the_thread_is_archived() {
    let Some(sb) = Sandbox::new("dstop-line") else { return };
    desk(&sb);
    let [a, b, c] = ["from main", "in thread", "on card"].map(|t| sb.aca(&["new", "fake", &sb.proj(), "-t", t]));
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    like_discord(&sb);
    let [ta, tb, tc] = [&a, &b, &c].map(|id| thread_for(&discord, id));
    write(&sb.home.join("slow"), "");

    discord.feed(&[slash(1, "111", "stop", &[("session", json!(a))])]);
    assert!(sb.until(|| archived(&sb, &ta)), "{:?}", discord.calls());
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(1), {"type":5,"data":{"flags":64}}]),
            json!(["POST", format!("channels/{ta}/messages"), line("■ 已停止")]),
            json!(["PATCH", original(1), edited(&format!("■ 已停止 · <#{ta}>"))]),
            json!(["PATCH", format!("channels/{ta}"), {"archived":true}]),
        ]
    );

    discord.feed(&[slash(2, &tb, "stop", &[])]);
    assert!(sb.until(|| archived(&sb, &tb)), "{:?}", discord.calls());
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(2), {"type":5,"data":{}}]),
            json!(["PATCH", original(2), edited("■ 已停止")]),
            json!(["PATCH", format!("channels/{tb}"), {"archived":true}]),
        ]
    );

    discord.feed(&[click(3, "111", &format!("aca:stop:{c}"), &[], json!({"id":"9003","channel_id":"111"}))]);
    assert!(sb.until(|| archived(&sb, &tc)), "{:?}", discord.calls());
    let urls: Vec<String> = discord.calls().iter().map(|c| format!("{} {}", c[0].as_str().unwrap(), c[1].as_str().unwrap())).collect();
    assert_eq!(
        urls,
        [
            format!("POST {}", back(3)),
            format!("POST channels/{tc}/messages"),
            format!("PATCH {}", original(3)),
            format!("PATCH channels/{tc}")
        ]
    );
    for (id, thread) in [(&a, &ta), (&b, &tb), (&c, &tc)] {
        assert!(stopped(&sb, id) && discord.thread(id) == *thread);
    }
}

/// One session in each state that matters here, all made and set before the plugin is installed (so nothing posts or
/// archives yet), each with an open thread: title → (id, thread). Running and idle ones keep theirs; stopped (never
/// started: no pane), stopped with aca stop, its program exited by itself, archived and removed ones don't
fn every_state(sb: &Sandbox) -> (Discord<'_>, Vec<(&'static str, String, String)>) {
    sb.screen_tools();
    desk(sb);
    let proj = sb.proj();
    let new = |tool: &str, title: &str, more: &[&str]| {
        let mut args = vec!["new", tool, proj.as_str(), "-t", title];
        args.extend_from_slice(more);
        sb.aca(&args)
    };
    let runs = new("scr", "runs", &[]);
    sb.set_screen(&runs, &sb.pane(&runs), "✻ Pondering… (3s · ↓ 1k tokens)");
    report(sb, &runs, json!({"status":"running","ts":now(),"turn":now()}));
    let idle = new("fake", "idle", &[]);
    let held = new("fake", "held", &["--hold"]);
    let halted = new("fake", "halted", &[]);
    sb.aca(&["stop", &halted]);
    let quit = new("fake", "quit", &[]);
    let pid = sb.tmux(&["display-message", "-p", "-t", &sb.pane(&quit), "#{pane_pid}"]);
    assert!(std::process::Command::new("kill").arg(&pid).status().unwrap().success());
    assert!(sb.until(|| stopped(sb, &quit)), "{}", state(sb, &quit));
    let shelved = new("fake", "shelved", &[]);
    sb.aca(&["archive", &shelved]);
    let gone = new("fake", "gone", &[]);
    sb.aca(&["rm", &gone]);
    assert_eq!(state(sb, &runs), "running");
    assert_eq!(state(sb, &idle), "idle");
    assert_eq!(state(sb, &held), "stopped");
    assert_eq!(state(sb, &halted), "exited");
    let discord = Discord::install(sb);
    discord.setting("user", ME);
    let all = [("runs", runs), ("idle", idle), ("held", held), ("halted", halted), ("quit", quit), ("shelved", shelved), ("gone", gone)];
    let made: Vec<(&str, String, String)> =
        all.into_iter().enumerate().map(|(n, (title, id))| (title, id, format!("55{:02}", 70 + n))).collect();
    for (_, id, thread) in &made {
        write(&discord.record(id), thread);
    }
    open_in_discord(&discord, &made);
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    discord.calls();
    (discord, made)
}

/// Discord has all these threads open
fn open_in_discord(discord: &Discord, made: &[(&str, String, String)]) {
    let threads: Vec<Value> = made.iter().map(|(_, _, t)| json!({"id":t,"parent_id":"111"})).collect();
    discord.answer("GET", "guilds/222/threads/active", json!({ "threads": threads }));
}

/// The threads archived: each PATCH to archive only, sorted
fn archived_by(calls: &[Value]) -> Vec<String> {
    let mut v: Vec<String> = calls
        .iter()
        .filter(|c| c[0] == "PATCH" && c[1].as_str().unwrap().starts_with("channels/"))
        .map(|c| {
            assert_eq!(c[2], json!({"archived":true}), "{c}");
            c[1].as_str().unwrap().trim_start_matches("channels/").to_string()
        })
        .collect();
    v.sort();
    v
}

/// The hourly tick and /aca tidy archive the threads of stopped (no pane, aca stop, exited by itself), archived and removed
/// sessions, not of running or idle ones; only the removed one's is forgotten, nothing is deleted
#[test]
fn the_hourly_tick_and_tidy_archive_the_threads_of_stopped_sessions_too() {
    let Some(sb) = Sandbox::new("dstop-tidy") else { return };
    let (discord, made) = every_state(&sb);
    let thread = |title: &str| made.iter().find(|m| m.0 == title).unwrap().2.clone();
    let want: Vec<String> = ["held", "halted", "quit", "shelved", "gone"].map(thread).to_vec();
    let kept = |sb: &Sandbox| {
        for (title, id, t) in &made {
            let record = discord.record(id);
            assert_eq!(record.exists(), *title != "gone", "{title}");
            if *title != "gone" {
                assert_eq!(&fs::read_to_string(&record).unwrap(), t, "{title}");
            }
        }
        assert!(!archived(sb, &thread("runs")) && !archived(sb, &thread("idle")));
    };

    discord.feed(&[json!({"tick":"tidy"})]);
    let calls = discord.calls();
    assert_eq!(archived_by(&calls), want, "{calls:?}");
    assert!(calls.iter().all(|c| c[0] != "DELETE"), "{calls:?}");
    kept(&sb);

    // The same with /aca tidy, the threads open again meanwhile (a new message each) and the removed one's known again
    for t in &want {
        fs::remove_file(sb.home.join(format!("archived-{t}"))).unwrap();
    }
    let (_, gone, t) = made.iter().find(|m| m.0 == "gone").unwrap();
    write(&discord.record(gone), t);
    discord.feed(&[slash(1, "111", "tidy", &[])]);
    let calls = discord.calls();
    assert_eq!(archived_by(&calls), want, "{calls:?}");
    assert_eq!(calls.last().unwrap(), &json!(["PATCH", original(1), edited("已收起 5 个串")]));
    kept(&sb);
}

/// Project channels off: threads are all under the main channel, the desk has one of its own too. A stopped session's
/// thread and the stopped desk's are archived, the next reply opens it again; the hourly tick archives the stopped desk's,
/// not the idle ones'
#[test]
fn with_project_channels_off_stopped_threads_are_archived_the_same() {
    let Some(sb) = Sandbox::new("dstop-flat") else { return };
    let desk = desk(&sb);
    let [worker, other] = ["working", "resting"].map(|t| sb.aca(&["new", "fake", &sb.proj(), "-t", t]));
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.setting("projects", "false");
    like_discord(&sb);
    let [td, tw, to] = [&desk, &worker, &other].map(|id| {
        discord.emit("turn.done", id, &["last=first"]);
        let calls = discord.calls();
        assert_eq!(
            calls[0],
            json!(["POST","channels/111/threads",{"name":sb.json(&["show", id, "--json"])["title"],"type":11,"auto_archive_duration":1440}])
        );
        discord.thread(id)
    });

    discord.run(&["stop", &worker]);
    assert!(sb.until(|| archived(&sb, &tw)), "{:?}", discord.calls());
    assert_eq!(discord.calls(), [json!(["PATCH", format!("channels/{tw}"), {"archived":true}])]);
    discord.run(&["start", &worker]);
    assert!(sb.until(|| !stopped(&sb, &worker)));
    discord.emit("turn.done", &worker, &["last=back again"]);
    assert_eq!(discord.calls(), [json!(["POST", format!("channels/{tw}/messages"), line("✓ back again")])]);
    assert!(!archived(&sb, &tw) && discord.thread(&worker) == tw);

    discord.run(&["stop", &desk]);
    assert!(sb.until(|| archived(&sb, &td)), "{:?}", discord.calls());
    assert_eq!(discord.calls(), [json!(["PATCH", format!("channels/{td}"), {"archived":true}])]);
    assert_eq!(discord.thread(&desk), td);

    fs::remove_file(sb.home.join(format!("archived-{td}"))).unwrap();
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    let threads: Vec<Value> = [&td, &tw, &to].iter().map(|t| json!({"id":t,"parent_id":"111"})).collect();
    discord.answer("GET", "guilds/222/threads/active", json!({ "threads": threads }));
    discord.feed(&[json!({"tick":"tidy"})]);
    assert_eq!(archived_by(&discord.calls()), [td.as_str()]);
    for (id, t) in [(&desk, &td), (&worker, &tw), (&other, &to)] {
        assert_eq!(&discord.thread(id), t);
    }
}

/// The main channel and a project's channel aren't threads: the desk and a project's router stopping archive nothing, and
/// neither does the hourly tick; a stopped session's thread under the project channel is archived
#[test]
fn stopping_the_desk_or_a_projects_router_archives_no_channel() {
    let Some(sb) = Sandbox::new("dstop-chan") else { return };
    let desk = desk(&sb);
    let router = sb.aca(&["new", "fake", &sb.proj(), "-g", "fun/app", "-t", "app router"]);
    sb.aca(&["group", "router", "fun/app", &router]);
    let worker = sb.aca(&["new", "fake", &sb.proj(), "-g", "fun/app", "-t", "app work"]);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.answer("GET", "channels/111", json!({"id":"111","guild_id":"222"}));
    for id in [&desk, &router] {
        discord.emit("turn.done", id, &["via=Discord", "last=ready"]);
    }
    let projects: Value = serde_json::from_str(&fs::read_to_string(discord.file("projects-111")).unwrap()).unwrap();
    let chan = projects.as_object().unwrap().keys().next().unwrap().clone();
    discord.emit("turn.done", &worker, &["last=done"]);
    let calls = discord.calls();
    assert!(calls.iter().any(|c| c[0] == "POST" && c[1] == format!("channels/{chan}/threads")), "{calls:?}");
    let thread = discord.thread(&worker);
    let untouched =
        |calls: &[Value]| !calls.iter().any(|c| c[1] == format!("channels/{chan}") || (c[1] == "channels/111" && c[0] != "GET"));

    for id in [&desk, &router, &worker] {
        discord.run(&["stop", id]);
        assert!(stopped(&sb, id));
    }
    assert!(sb.until(|| archived(&sb, &thread)), "{:?}", discord.calls());
    assert_eq!(discord.calls(), [json!(["PATCH", format!("channels/{thread}"), {"archived":true}])]);
    // The desk's and the router's own stop events, handed over one at a time: nothing
    for id in [&desk, &router] {
        discord.emit("session.stopped", id, &[]);
        assert_eq!(discord.calls(), Vec::<Value>::new());
    }

    fs::remove_file(sb.home.join(format!("archived-{thread}"))).unwrap();
    discord.answer("GET", "guilds/222/threads/active", json!({"threads":[{"id":thread,"parent_id":chan}]}));
    discord.feed(&[json!({"tick":"tidy"})]);
    let calls = discord.calls();
    assert_eq!(archived_by(&calls), [thread.as_str()]);
    assert!(untouched(&calls), "{calls:?}");
}
