//! Project channels: each group with a router (but the desk's, which has the main channel) gets a channel of its own next to
//! the desk's. Its router posts there, what you say there goes to it, `/aca` there is about that project, and the group's
//! sessions get their threads under it.
use super::*;

/// The desk channel as Discord describes it: in category 500, private (everyone denied View Channel, the bot allowed)
fn desk_channel(discord: &Discord) {
    discord.answer(
        "GET",
        "channels/111",
        json!({"id":"111","guild_id":"222","parent_id":"500","permission_overwrites":[
            {"id":"222","type":0,"allow":"0","deny":"1024"},{"id":"900","type":1,"allow":"1024","deny":"0"}]}),
    );
}

/// A project group with its router and a session at work in it
fn project(sb: &Sandbox, group: &str) -> (String, String) {
    let router = sb.aca(&["new", "fake", &sb.proj(), "-g", group, "-t", "app router", "--hold"]);
    project_with(sb, group, router)
}

/// The same with this router
fn project_with(sb: &Sandbox, group: &str, router: String) -> (String, String) {
    sb.aca(&["group", "router", group, &router]);
    let worker = sb.aca(&["new", "fake", &sb.proj(), "-g", group, "-t", "app work", "--hold"]);
    (router, worker)
}

/// Which channel is which group's, as the plugin keeps it
fn projects(discord: &Discord) -> Value {
    serde_json::from_str(&fs::read_to_string(discord.file("projects-111")).unwrap()).unwrap()
}

/// The one project channel there is
fn only_channel(discord: &Discord) -> String {
    let map = projects(discord);
    let map = map.as_object().unwrap();
    assert_eq!(map.len(), 1, "{map:?}");
    map.keys().next().unwrap().clone()
}

/// The channel is made the first time it's needed, private as the desk's and in its category; the router's every turn
/// goes there (marked when Discord didn't start it), as does its typing; the group's sessions get threads under it. A
/// renamed group's channel is renamed, a deleted one made again; a session no longer the router posts in a thread
#[test]
fn a_projects_router_posts_in_its_own_channel_and_the_projects_sessions_get_threads_under_it() {
    let Some(sb) = Sandbox::new("dproj-post") else { return };
    desk(&sb);
    let (router, worker) = project(&sb, "fun/app");
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    desk_channel(&discord);
    discord.emit("turn.done", &router, &["via=Discord", "last=ready"]);
    let chan = only_channel(&discord);
    assert_eq!(projects(&discord)[&chan], json!({"group":"fun/app","router":router}));
    let posts = format!("channels/{chan}/messages");
    assert_eq!(
        discord.calls(),
        [
            json!(["GET", "channels/111", null]),
            json!(["POST","guilds/222/channels",{"name":"fun-app","type":0,"topic":"aca:fun/app 的 router","parent_id":"500",
                "permission_overwrites":[{"id":"222","type":0,"allow":"0","deny":"1024"},{"id":"900","type":1,"allow":"1024","deny":"0"}]}]),
            json!(["POST", posts, line("ready")]),
        ]
    );
    discord.emit("turn.done", &router, &["last=local"]);
    discord.emit("turn.failed", &router, &["error=quota"]);
    assert_eq!(discord.calls(), [json!(["POST", posts, line("✓ local")]), json!(["POST", posts, line("✕ quota")])]);

    discord.emit("turn.done", &worker, &["last=done"]);
    let thread = discord.thread(&worker);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST",format!("channels/{chan}/threads"),{"name":"app work","type":11,"auto_archive_duration":1440}]),
            json!(["POST", format!("channels/{thread}/messages"), line("✓ done")]),
        ]
    );

    let ev = |name: &str, who: &str| json!({"ts":1,"event":name,"session":who});
    discord.feed(&[ev("turn.started", &router), json!({"tick":"typing"}), ev("turn.done", &router), json!({"tick":"typing"})]);
    let typing = format!("POST channels/{chan}/typing");
    assert_eq!(discord.urls(), [typing.as_str(), &typing]);

    sb.aca(&["group", "rename", "fun/app", "fun/apps"]);
    discord.emit("turn.done", &router, &["last=moved"]);
    assert_eq!(
        discord.calls(),
        [
            json!(["PATCH",format!("channels/{chan}"),{"name":"fun-apps","topic":"aca:fun/apps 的 router"}]),
            json!(["POST", posts, line("✓ moved")]),
        ]
    );
    assert_eq!(projects(&discord)[&chan], json!({"group":"fun/apps","router":router}));
    // Not allowed to rename it: still that project's channel, under its old name
    sb.aca(&["group", "rename", "fun/apps", "fun/apps2"]);
    let denied = discord.answer("PATCH", &format!("channels/{chan}"), json!({"code":50013,"message":"Missing Permissions"}));
    write(&denied.with_extension("status"), "403");
    discord.emit("turn.done", &router, &["last=kept"]);
    assert_eq!(discord.urls(), [format!("PATCH channels/{chan}"), format!("POST {posts}")]);
    assert_eq!(projects(&discord)[&chan]["group"], "fun/apps2");
    fs::remove_file(denied.with_extension("status")).unwrap();
    fs::remove_file(denied).unwrap();
    sb.aca(&["group", "rename", "fun/apps2", "fun/apps"]);
    discord.emit("turn.done", &router, &["last=back"]);
    discord.calls();

    let gone = discord.answer("POST", &posts, json!({"code":10003,"message":"Unknown Channel"}));
    discord.emit("turn.done", &router, &["last=again"]);
    let again = only_channel(&discord);
    assert_ne!(again, chan);
    fs::remove_file(gone).unwrap();
    assert_eq!(
        discord.urls(),
        [format!("POST {posts}"), "GET channels/111".into(), "POST guilds/222/channels".into(), format!("POST channels/{again}/messages")]
    );

    sb.aca(&["group", "router", "fun/apps", ""]);
    discord.emit("turn.done", &router, &["last=plain"]);
    let own = discord.thread(&router);
    assert_eq!(
        discord.calls(),
        [
            json!(["POST",format!("channels/{again}/threads"),{"name":"app router","type":11,"auto_archive_duration":1440}]),
            json!(["POST", format!("channels/{own}/messages"), line("✓ plain")]),
        ]
    );
    assert_eq!(projects(&discord)[&again]["group"], "fun/apps");
}

/// What you say in a project's channel goes to its router, from the channel's start, as the timer reads it (only a channel
/// with something new is read) or at once as the gateway brings it; with no router there now, it says so instead
#[test]
fn what_you_say_in_a_projects_channel_goes_to_its_router() {
    let Some(sb) = Sandbox::new("dproj-in") else { return };
    let desk = desk(&sb);
    // Not held: what it's sent waits in its inbox, it doesn't answer in the middle of the test
    let router = sb.aca(&["new", "fake", &sb.proj(), "-g", "app", "-t", "app router"]);
    let (router, _) = project_with(&sb, "app", router);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    desk_channel(&discord);
    discord.emit("turn.done", &router, &["last=hi"]);
    let chan = only_channel(&discord);
    let made: u64 = chan.parse().unwrap();
    discord.calls();
    discord.answer("GET", "channels/111/messages?limit=1", json!([msg(100, ME, "old")]));
    let listing = |last: u64| {
        discord.answer(
            "GET",
            "guilds/222/channels",
            json!([{"id":"500","type":4},{"id":"111","type":0,"last_message_id":"100"},{"id":chan,"type":0,"last_message_id":last.to_string()}]),
        );
    };
    let pull = || discord.run(&["plugin", "run", "aca.discord.pull"]);
    listing(made);
    pull();
    assert_eq!(discord.urls(), ["GET channels/111/messages?limit=1", "GET guilds/222/channels"]);

    let query = |after: u64| format!("channels/{chan}/messages?after={after}&limit=100");
    discord.answer("GET", &query(made), json!([msg(made + 2, "7", "别人的"), msg(made + 1, ME, "给项目")]));
    listing(made + 2);
    pull();
    assert_eq!(
        discord.urls(),
        ["GET channels/111/messages?after=100&limit=100".to_string(), "GET guilds/222/channels".into(), format!("GET {}", query(made))]
    );
    pull();
    assert_eq!(discord.urls(), ["GET channels/111/messages?after=100&limit=100", "GET guilds/222/channels"]);

    let says = |id: u64| json!({"op":0,"t":"MESSAGE_CREATE","s":id,"d":{"id":id.to_string(),"channel_id":chan,"author":{"id":ME,"bot":false},"content":"…"}});
    discord.answer("GET", &query(made + 2), json!([msg(made + 3, ME, "再一句")]));
    discord.feed(&[says(made + 3)]);
    assert_eq!(discord.urls(), [format!("GET {}", query(made + 2))]);
    let sent: Vec<_> =
        session_events(&sb, &router, "message.sent").iter().map(|e| (e["text"].clone(), e["via"].clone(), e["from"].clone())).collect();
    assert_eq!(sent, [(json!("给项目"), json!("Discord"), json!("you")), (json!("再一句"), json!("Discord"), json!("you"))]);
    assert!(session_events(&sb, &desk, "message.sent").is_empty());

    sb.aca(&["group", "router", "app", ""]);
    discord.answer("GET", &query(made + 3), json!([msg(made + 4, ME, "还在吗")]));
    discord.feed(&[says(made + 4)]);
    assert_eq!(
        discord.calls(),
        [
            json!(["GET", query(made + 3), null]),
            json!(["POST", format!("channels/{chan}/messages"), line("这个项目现在没有 router,这句话没有交出去")]),
        ]
    );
    assert_eq!(session_events(&sb, &router, "message.sent").len(), 2);
}

/// Without Manage Channels no channel is made: the router and the group's sessions get threads under the desk channel as
/// before, check says why, and it's asked again 10 minutes later
#[test]
fn without_manage_channels_a_projects_threads_stay_under_the_desk_channel() {
    let Some(sb) = Sandbox::new("dproj-refused") else { return };
    desk(&sb);
    let (router, worker) = project(&sb, "app");
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    desk_channel(&discord);
    let refused = discord.answer("POST", "guilds/222/channels", json!({"code":50013,"message":"Missing Permissions"}));
    write(&refused.with_extension("status"), "403");
    discord.emit("turn.done", &router, &["last=hi"]);
    discord.emit("turn.done", &worker, &["last=done"]);
    let (own, thread) = (discord.thread(&router), discord.thread(&worker));
    assert_eq!(
        discord.urls(),
        [
            "GET channels/111".to_string(),
            "POST guilds/222/channels".into(),
            "POST channels/111/threads".into(),
            format!("POST channels/{own}/messages"),
            "POST channels/111/threads".into(),
            format!("POST channels/{thread}/messages"),
        ]
    );
    discord.answer("GET", "guilds/222/threads/active", json!({"threads":[]}));
    let checked = discord.run(&["plugin", "run", "aca.discord.check"]);
    assert!(checked.contains("makes project channels: no (give the bot Manage Channels)\nproject channels: none"), "{checked}");

    fs::remove_file(refused.with_extension("status")).unwrap();
    fs::remove_file(refused).unwrap();
    write(&discord.file("projects-refused-111"), &(now() - 601).to_string());
    discord.calls();
    discord.emit("turn.done", &router, &["last=later"]);
    let chan = only_channel(&discord);
    assert_eq!(
        discord.urls(),
        ["GET channels/111".to_string(), "POST guilds/222/channels".into(), format!("POST channels/{chan}/messages")]
    );
}

/// /aca in a project's channel is about that project: allowed there, session defaults to its router, ls lists only it,
/// new starts there with its tool and folder and opens the thread under its channel; chat with a router links its channel
#[test]
fn aca_in_a_projects_channel_is_about_that_project() {
    let Some(sb) = Sandbox::new("dproj-aca") else { return };
    let desk = desk(&sb);
    let (router, worker) = project(&sb, "app");
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    desk_channel(&discord);
    discord.emit("turn.done", &router, &["last=hi"]);
    let chan = only_channel(&discord);
    discord.calls();
    // A channel's parent is its category, not the desk channel
    let here = |id: u64, sub: &str, opts: &[(&str, Value)]| {
        let mut v = slash(id, &chan, sub, opts);
        v["d"]["channel"]["parent_id"] = json!("500");
        v
    };
    discord.feed(&[here(1, "ls", &[("show", json!("all"))])]);
    let text = discord.calls()[0][2]["data"]["content"].as_str().unwrap().to_string();
    assert!(text.contains("app router") && text.contains("app work") && !text.contains("reception"), "{text}");
    assert!(text.contains(&format!("<#{chan}>")), "{text}");

    discord.feed(&[here(2, "show", &[])]);
    let text = discord.calls()[0][2]["data"]["content"].as_str().unwrap().to_string();
    assert!(text.contains("**app router**") && text.contains(&router), "{text}");

    discord.feed(&[slash(3, "111", "chat", &[("session", json!(router))])]);
    assert_eq!(discord.calls(), [json!(["POST", back(3), only_you(&format!("<#{chan}>"))])]);

    let before: Vec<String> = [desk.clone(), router.clone(), worker.clone()].into();
    discord.feed(&[here(4, "new", &[("prompt", json!("查一下"))])]);
    let rows = sb.json(&["ls", "--json"]);
    let row = rows.as_array().unwrap().iter().find(|r| !before.contains(&r["id"].as_str().unwrap().to_string())).unwrap().clone();
    let id = row["id"].as_str().unwrap();
    let real = fs::canonicalize(sb.proj()).unwrap();
    assert_eq!((&row["group"], &row["tool"], &row["dir"]), (&json!("app"), &json!("fake"), &json!(real.to_str().unwrap())));
    let thread = discord.thread(id);
    assert_eq!(
        discord.urls(),
        [
            format!("POST {}", back(4)),
            format!("POST channels/{chan}/threads"),
            format!("POST channels/{thread}/messages"),
            format!("PATCH {}", original(4)),
        ]
    );

    discord.feed(&[here(5, "help", &[])]);
    let text = discord.calls()[0][2]["data"]["content"].as_str().unwrap().to_string();
    assert!(text.contains("每个有 router 的项目有自己的频道"), "{text}");
    let mut elsewhere = slash(6, "999", "help", &[]);
    elsewhere["d"]["channel"]["parent_id"] = json!("500");
    discord.feed(&[elsewhere]);
    assert_eq!(discord.calls(), [json!(["POST", back(6), only_you("你无法使用这个指令")])]);
}
