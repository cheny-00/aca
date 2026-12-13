//! /aca projects: the desk, then each group with a router — its router's state, its channel, how many of its other
//! sessions are in each state — and the groups without one in small text; a button per router shows its card.
use super::*;

/// The desk and two projects: app (its channel made; its sessions running, asking, idle and stopped) and lib (no channel
/// yet, nothing else in it); misc and tools have no router
#[test]
fn projects_lists_the_desk_each_router_with_its_channel_and_counts_and_the_groups_without_one() {
    let Some(sb) = Sandbox::new("dprojects") else { return };
    sb.screen_tools();
    let desk = desk(&sb);
    let app = sb.aca(&["new", "fake", &sb.proj(), "-g", "app", "-t", "app router"]);
    sb.aca(&["group", "router", "app", &app]);
    let runs = sb.aca(&["new", "scr", &sb.proj(), "-g", "app", "-t", "跑着"]);
    sb.set_screen(&runs, &sb.pane(&runs), "✻ Pondering… (3s · ↓ 1k tokens)");
    report(&sb, &runs, json!({"status":"running","ts":now(),"turn":now()}));
    let asks = sb.aca(&["new", "scr", &sb.proj(), "-g", "app", "-t", "问你"]);
    let pane = sb.pane(&asks);
    sb.set_screen(&asks, &pane, " ☐ 测试选择\n测试选 A 还是 B？\n❯ 1. A\n  2. B\nEnter to select · ↑/↓ to navigate · Esc to cancel");
    sb.hook(
        &asks,
        &pane,
        r#"{"hook_event_name":"PreToolUse","session_id":"c1","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"测试选 A 还是 B？","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]}]}}"#,
    );
    sb.aca(&["new", "fake", &sb.proj(), "-g", "app", "-t", "闲着"]);
    let halted = sb.aca(&["new", "fake", &sb.proj(), "-g", "app", "-t", "停了"]);
    sb.aca(&["stop", &halted]);
    let lib = sb.aca(&["new", "fake", &sb.proj(), "-g", "lib", "-t", "lib router"]);
    sb.aca(&["group", "router", "lib", &lib]);
    for g in ["misc", "tools"] {
        let dir = sb.home.join(g);
        fs::create_dir_all(&dir).unwrap();
        sb.aca(&["group", "create", g, dir.to_str().unwrap()]);
    }
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    // app's channel as the bot wrote it down
    write(&discord.file("projects-111"), &json!({"1300":{"group":"app","router":app}}).to_string());
    let order: Vec<String> =
        sb.json(&["group", "ls", "--json"]).as_array().unwrap().iter().map(|g| g["path"].as_str().unwrap_or("").to_string()).collect();
    let list = |n: u64| -> (Vec<String>, Value) {
        discord.feed(&[slash(n, "111", "projects", &[])]);
        let calls = discord.calls();
        assert_eq!(
            (calls.len(), &calls[0][1], &calls[0][2]["type"], &calls[0][2]["data"]["flags"]),
            (1, &json!(back(n)), &json!(4), &json!(64))
        );
        let text = calls[0][2]["data"]["content"].as_str().unwrap().to_string();
        (text.lines().map(str::to_string).collect(), calls[0][2]["data"]["components"].clone())
    };

    let (lines, buttons) = list(1);
    let mut want = vec!["**总台** · ○ 空闲 · <#111>".to_string()];
    let mut picks = vec![("总台".to_string(), format!("aca:card:{desk}"))];
    for g in &order {
        match g.as_str() {
            "app" => {
                want.push("**app** · ○ 空闲 · <#1300> · 在跑 1 · 等你 1 · 空闲 1 · 已停 1".into());
                picks.push(("app".into(), format!("aca:card:{app}")));
            }
            "lib" => {
                want.push("**lib** · ○ 空闲".into());
                picks.push(("lib".into(), format!("aca:card:{lib}")));
            }
            _ => {}
        }
    }
    let bare: Vec<&str> = order.iter().map(String::as_str).filter(|g| *g == "misc" || *g == "tools").collect();
    want.push(format!("-# 没有 router:{}", bare.join(" · ")));
    assert_eq!(lines, want);
    let got: Vec<(String, String)> = buttons[0]["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["label"].as_str().unwrap().to_string(), b["custom_id"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(got, picks);

    // A router's button: its card
    discord.feed(&[click(2, "111", &format!("aca:card:{app}"), &[], json!({"id":"9001","channel_id":"111"}))]);
    let calls = discord.calls();
    let card = calls.iter().find(|c| c[1] == original(2)).unwrap()[2]["content"].as_str().unwrap().to_string();
    assert!(card.starts_with("○ **app router** `"), "{card}");

    // In a project's channel: everything too. Project channels off: no channel anywhere
    let mut there = slash(3, "1300", "projects", &[]);
    there["d"]["channel"]["parent_id"] = json!("500");
    discord.feed(&[there]);
    assert_eq!(said_back(&discord.calls()).lines().count(), want.len());
    discord.setting("projects", "false");
    let (lines, _) = list(4);
    assert_eq!(lines[0], "**总台** · ○ 空闲 · <#111>");
    assert!(lines.iter().any(|l| l == "**app** · ○ 空闲 · 在跑 1 · 等你 1 · 空闲 1 · 已停 1"), "{lines:?}");
}
