//! A session's card: the numbers under /aca ls (and its menu) show it, only to you, with what can be done to it now; and a
//! number you mention in the main channel, named for the desk, which can't see your list.
use super::*;
use std::collections::HashMap;

/// (label, custom_id) of each button, row by row
fn buttons(rows: &Value) -> Vec<Vec<(String, String)>> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| {
            r["components"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c["type"] == 2)
                .map(|c| (c["label"].as_str().unwrap().to_string(), c["custom_id"].as_str().unwrap().to_string()))
                .collect()
        })
        .collect()
}

/// The custom_ids on the card's last row (its own), with the session id taken off: aca:open, aca:scr…
fn verbs(card: &Value, id: &str) -> Vec<String> {
    let rows = buttons(&card["data"]["components"]);
    rows.last().unwrap().iter().map(|(_, c)| c.strip_suffix(&format!(":{id}")).unwrap_or(c).to_string()).collect()
}

/// The card with the idle time at the end of its second line taken off: a second can pass between two presses
fn steady(card: &Value) -> Value {
    let mut card = card.clone();
    let mut lines: Vec<String> = card["data"]["content"].as_str().unwrap().lines().map(str::to_string).collect();
    lines[1] = lines[1].rsplit_once(" · ").unwrap().0.to_string();
    card["data"]["content"] = json!(lines.join("\n"));
    card
}

/// A Stop hook with this last reply, as Claude's hooks report a finished turn
fn finished(sb: &Sandbox, id: &str, reply: &str) {
    let pane = sb.pane(id);
    sb.hook(id, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"go"}"#);
    let stop = json!({"hook_event_name":"Stop","session_id":"c1","last_assistant_message":reply,"background_tasks":[]});
    sb.hook(id, &pane, &stop.to_string());
}

/// Under ls: a button for each of the first 20 numbers and the numbered menu; a number or a pick shows the same card, only to
/// you, by the session's id (another ls since doesn't change which). The card says what /aca show does, shorter, and carries
/// the buttons that fit its state; waiting for you, the question and its answer buttons too. Each button does what its
/// subcommand does; a session gone since says so
#[test]
fn a_number_under_ls_or_a_pick_in_its_menu_shows_the_sessions_card_with_what_fits_its_state() {
    let Some(sb) = Sandbox::new("dcard") else { return };
    let mut made = every_kind(&sb);
    // One more that has replied (unread), its reply longer than a card quotes
    let talker = sb.aca(&["new", "fake", &sb.proj(), "-t", "说过"]);
    let reply = format!("第一行\n第二行{}", "长".repeat(700));
    finished(&sb, &talker, &reply);
    made.insert("说过", talker.clone());
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    let ls = |n: u64, opts: &[(&str, Value)]| -> (Vec<String>, Value) {
        discord.feed(&[slash(n, "111", "ls", opts)]);
        let calls = discord.calls();
        assert_eq!((calls.len(), &calls[0][1], &calls[0][2]["data"]["flags"]), (1, &json!(back(n)), &json!(64)), "{calls:?}");
        let (lines, _) = ls_lines(calls[0][2]["data"]["content"].as_str().unwrap());
        (lines, calls[0][2]["data"]["components"].clone())
    };
    let from_ls = json!({"id":"9001","channel_id":"111","content":"ls"});
    let press = |n: u64, custom: &str| -> Vec<Value> {
        discord.feed(&[click(n, "111", custom, &[], from_ls.clone())]);
        discord.calls()
    };
    // Deferred (only you see it), then the card edited in: what it says, as {"data": …}
    let card = |n: u64, id: &str| -> Value {
        let calls = press(n, &format!("aca:card:{id}"));
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!((&calls[0], &calls[1][1]), (&json!(["POST", back(n), {"type":5,"data":{"flags":64}}]), &json!(original(n))));
        json!({ "data": calls[1][2] })
    };
    let text = |card: &Value| card["data"]["content"].as_str().unwrap().to_string();

    // Active: six. A button for each number (five to a row), then the menu, each naming its session by id
    let (lines, rows) = ls(1, &[]);
    let order: Vec<String> = lines.iter().map(|l| made[line_title(l).as_str()].clone()).collect();
    assert_eq!(order.len(), 6, "{lines:?}");
    let numbers: Vec<Vec<(String, String)>> = buttons(&rows).into_iter().filter(|r| !r.is_empty()).collect();
    let want: Vec<(String, String)> = order.iter().enumerate().map(|(n, id)| ((n + 1).to_string(), format!("aca:card:{id}"))).collect();
    assert_eq!(numbers, [want[..5].to_vec(), want[5..].to_vec()]);
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 3);
    let menu = &rows[2]["components"][0];
    assert_eq!((&menu["type"], &menu["custom_id"], &menu["placeholder"]), (&json!(3), &json!("aca:card"), &json!("选择会话")));
    let picks: Vec<(String, String)> = menu["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| (o["label"].as_str().unwrap().to_string(), o["value"].as_str().unwrap().to_string()))
        .collect();
    let want: Vec<(String, String)> =
        lines.iter().zip(&order).enumerate().map(|(n, (l, id))| (format!("{} {}", n + 1, line_title(l)), id.clone())).collect();
    assert_eq!(picks, want);

    // Its number and its pick: the same card, only you see it. Waiting for you: the question last, its answer buttons (their
    // Screen left to the card's own row), then open its thread, its screen, stop it (not running a turn: nothing to interrupt)
    let asks = &made["问你"];
    let by_number = card(2, asks);
    discord.feed(&[click(3, "111", "aca:card", &[asks], from_ls.clone())]);
    let calls = discord.calls();
    assert_eq!((calls.len(), &calls[0][1]), (2, &json!(back(3))));
    assert_eq!(steady(&json!({ "data": calls[1][2] })), steady(&by_number));
    let shown = text(&by_number);
    let all: Vec<&str> = shown.lines().collect();
    assert_eq!(all[0], format!("◆ **问你** `{}`", line_short(&lines[0])), "{shown}");
    assert!(all[1].starts_with("等待回应 · scr · "), "{shown}");
    assert_eq!(all.last(), Some(&"? 测试选 A 还是 B？"), "{shown}");
    let rows = buttons(&by_number["data"]["components"]);
    let fp = rows[0][0].1.split(':').nth(3).unwrap().to_string();
    assert_eq!(
        rows,
        [
            vec![("1 A".to_string(), format!("aca:ans:{asks}:{fp}:1")), ("2 B".to_string(), format!("aca:ans:{asks}:{fp}:2"))],
            vec![
                ("打开串".to_string(), format!("aca:open:{asks}")),
                ("看屏幕".to_string(), format!("aca:scr:{asks}")),
                ("停止".to_string(), format!("aca:stop:{asks}")),
            ],
        ]
    );
    // Running a turn: interrupt it too; no idle time
    let runs = &made["跑着"];
    let running = card(4, runs);
    assert_eq!(verbs(&running, runs), ["aca:open", "aca:scr", "aca:int", "aca:stop"]);
    let short = |id: &str| line_short(lines.iter().find(|l| made[line_title(l).as_str()] == id).unwrap());
    assert_eq!(text(&running), format!("● **跑着** `{}`\n运行中 · scr", short(runs)));
    // Its last reply, quoted and cut; the group at the end of the first line
    let said = text(&card(5, &talker));
    let all: Vec<&str> = said.lines().collect();
    assert_eq!(all[0], format!("◐ **说过** `{}`", short(&talker)), "{said}");
    assert!(all[1].starts_with("未读 · fake · "), "{said}");
    let quoted = all[2..].join("\n");
    assert!(quoted.starts_with("> 第一行\n> 第二行长长") && quoted.ends_with("长…"), "{said}");
    assert_eq!(quoted.chars().count(), 600, "{said}");
    assert!(all[2..].iter().all(|l| l.starts_with("> ")), "{said}");
    let side = &made["另组"];
    assert_eq!(text(&card(6, side)).lines().next().unwrap(), format!("◐ **另组** `{}` · side", short(side)));

    // Another ls since (its 1 now another session): the buttons of the first still show the sessions they named. Stopped:
    // open its thread, start it (no screen to look at)
    let (stopped, _) = ls(7, &[("show", json!("stopped"))]);
    assert_ne!(made[line_title(&stopped[0]).as_str()], order[0]);
    assert_eq!(text(&card(8, &order[0])).lines().next().unwrap(), format!("◆ **问你** `{}`", short(&order[0])));
    let halted = &made["停了"];
    let off = card(9, halted);
    assert_eq!(verbs(&off, halted), ["aca:open", "aca:start"]);
    assert!(text(&off).lines().nth(1).unwrap().starts_with("已停止 · fake · "), "{}", text(&off));
    // Idle: open, screen, stop
    let idle = &made["闲着"];
    assert_eq!(verbs(&card(10, idle), idle), ["aca:open", "aca:scr", "aca:compact", "aca:stop"]);

    // Open its thread: as /aca chat
    let calls = press(11, &format!("aca:open:{idle}"));
    let thread = discord.thread(idle);
    assert_eq!(
        calls,
        [
            json!(["POST", back(11), {"type":5,"data":{"flags":64}}]),
            json!(["POST","channels/111/threads",{"name":"闲着","type":11,"auto_archive_duration":1440}]),
            json!(["PATCH", original(11), edited(&format!("<#{thread}>"))]),
        ]
    );
    // Its screen: as /aca screen
    let calls = press(12, &format!("aca:scr:{runs}"));
    let screen = calls[1][2]["content"].as_str().unwrap();
    assert!(
        calls.len() == 2 && screen.starts_with("```\n") && screen.contains("Pondering") && calls[0][2]["data"]["flags"] == 64,
        "{calls:?}"
    );
    // Interrupt: as /aca interrupt, from the main channel (no thread to leave a line in)
    assert_eq!(
        press(13, &format!("aca:int:{runs}")),
        [json!(["POST", back(13), {"type":5,"data":{"flags":64}}]), json!(["PATCH", original(13), edited("⏸ 已中断当前回合")])]
    );
    // Stop: as /aca stop, the line in its thread and the reply linking there; its stop event then archives the thread
    let stopping = press(14, &format!("aca:stop:{idle}"));
    assert_eq!(
        stopping.into_iter().filter(|c| c[1] != format!("channels/{thread}")).collect::<Vec<_>>(),
        [
            json!(["POST", back(14), {"type":5,"data":{"flags":64}}]),
            json!(["POST", format!("channels/{thread}/messages"), line("■ 已停止")]),
            json!(["PATCH", original(14), edited(&format!("■ 已停止 · <#{thread}>"))]),
        ]
    );
    assert!(matches!(sb.json(&["show", idle, "--json"])["state"].as_str(), Some("stopped" | "exited")));
    assert!(sb.until(|| sb.home.join(format!("archived-{thread}")).exists()));
    discord.calls();
    // Start: as /aca start
    assert_eq!(
        press(15, &format!("aca:start:{halted}")),
        [json!(["POST", back(15), {"type":5,"data":{"flags":64}}]), json!(["PATCH", original(15), edited("▶ 已启动")])]
    );
    assert!(sb.until(|| !matches!(sb.json(&["show", halted, "--json"])["state"].as_str(), Some("stopped" | "exited"))));

    // Answered on the card: the card says what was answered and keeps its own row; the answer reaches the session
    let on_card = json!({"id":"9002","channel_id":"111","content":shown,"components":by_number["data"]["components"]});
    discord.feed(&[click(16, "111", &format!("aca:ans:{asks}:{fp}:2"), &[], on_card)]);
    let own_row = by_number["data"]["components"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        discord.calls(),
        [
            json!(["POST", back(16), {"type":7,"data":{"content":format!("{shown}\n… 正在回答:2 B"),"components":[own_row.clone()],"allowed_mentions":{"parse":[]}}}]),
            json!(["PATCH", original(16), {"content":format!("{shown}\n✓ 已回答:2 B"),"components":[own_row],"allowed_mentions":{"parse":[]}}]),
        ]
    );
    assert!(sb.wait_screen(&sb.pane(asks), "cancel\n2").ends_with("Esc to cancel\n2"));

    // Gone since: said so, whichever button
    let failed = &made["坏了"];
    sb.aca(&["rm", failed]);
    discord.calls();
    let gone = only_you("这个会话已经不在了");
    for (n, verb) in [(17, "card"), (18, "open"), (19, "scr"), (20, "int"), (21, "stop"), (22, "start")] {
        assert_eq!(press(n, &format!("aca:{verb}:{failed}")), [json!(["POST", back(n), gone.clone()])], "{verb}");
    }
    discord.feed(&[click(23, "111", "aca:card", &[failed], from_ls.clone())]);
    assert_eq!(discord.calls(), [json!(["POST", back(23), gone])]);
    // Only you can press them
    let mut theirs = click(24, "111", &format!("aca:card:{asks}"), &[], from_ls.clone());
    theirs["d"]["member"]["user"]["id"] = json!("7");
    discord.feed(&[theirs]);
    assert_eq!(discord.calls(), [json!(["POST", back(24), only_you("你无法使用这个指令")])]);

    // More than 20: buttons for the first 20 (four rows of five), the menu for all of them up to 25
    for n in 1..=12 {
        sb.aca(&["new", "fake", &sb.proj(), "-t", &format!("补{n}"), "--hold"]);
    }
    let by_title: HashMap<String, String> = sb
        .json(&["ls", "--json"])
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["title"].as_str().unwrap().to_string(), r["id"].as_str().unwrap().to_string()))
        .collect();
    let (lines, rows) = ls(25, &[("show", json!("all"))]);
    assert_eq!(lines.len(), 22, "{lines:?}");
    let ids: Vec<&String> = lines.iter().map(|l| &by_title[&line_title(l)]).collect();
    let numbers = buttons(&rows);
    assert_eq!(numbers.iter().map(Vec::len).collect::<Vec<_>>(), [5, 5, 5, 5, 0]);
    let flat: Vec<(String, String)> = numbers.concat();
    let want: Vec<(String, String)> = ids[..20].iter().enumerate().map(|(n, id)| ((n + 1).to_string(), format!("aca:card:{id}"))).collect();
    assert_eq!(flat, want);
    let options = rows[4]["components"][0]["options"].as_array().unwrap();
    assert_eq!(options.len(), 22);
    assert!(options[21]["label"].as_str().unwrap().starts_with("22 ") && options[21]["value"] == ids[21].as_str());
}

/// Said in the main channel, a number standing alone (no ASCII letter or digit next to it, not joined to more digits by
/// . : / -) that your /aca ls of the last hour has a line for gets a line after your words naming that session for the desk,
/// worded as an if (the number may mean something else); nothing for one past the list, without a list or with an older one,
/// or in a thread (which is one session's already). /aca help says both ways a number from ls works
#[test]
fn a_number_you_mention_in_the_main_channel_is_named_for_the_desk_from_your_last_ls() {
    let Some(sb) = Sandbox::new("dnum-desk") else { return };
    let desk = desk(&sb);
    // Six held ones, each made a minute before the one before it (a held one is as active as it is old), so the stopped list
    // is 1 to 6 in order; the sixth in a group
    let (proj, mut ids) = (sb.proj(), vec![]);
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    for n in 1..=6u64 {
        let title = if n == 6 { "Raon-1-nano 头脑风暴".to_string() } else { format!("第 {n} 件") };
        let mut args = vec!["new", "fake", proj.as_str(), "-t", title.as_str(), "--hold"];
        if n == 6 {
            args.extend(["-g", "kf-lm"]);
        }
        let id = sb.aca(&args);
        db.execute("update sessions set created_at = ?1 where id = ?2", rusqlite::params![(now() - n * 60) as i64, id]).unwrap();
        ids.push(id);
    }
    drop(db);
    // And one running, whose thread you talk in
    let talking = sb.aca(&["new", "fake", &sb.proj(), "-t", "串里"]);
    let discord = Discord::install(&sb);
    discord.setting("user", ME);
    discord.answer("GET", "channels/111", json!({"guild_id":"222"}));
    discord.answer("GET", "channels/111/messages?limit=1", json!([msg(100, ME, "old")]));
    let pull = || discord.run(&["plugin", "run", "aca.discord.pull"]);
    pull();
    let mut last = 100;
    let mut say = |text: &str| -> String {
        discord.answer("GET", &format!("channels/111/messages?after={last}&limit=100"), json!([msg(last + 1, ME, text)]));
        pull();
        last += 1;
        let sent = session_events(&sb, &desk, "message.sent");
        sent.last().unwrap()["text"].as_str().unwrap().to_string()
    };

    // No list yet: as said
    assert_eq!(say("6现在什么情况了"), "6现在什么情况了");
    discord.feed(&[slash(1, "111", "ls", &[("show", json!("stopped"))])]);
    let (lines, _) = ls_lines(&said_back(&discord.calls()));
    let titles: Vec<String> = lines.iter().map(|l| line_title(l)).collect();
    assert_eq!(titles, ["第 1 件", "第 2 件", "第 3 件", "第 4 件", "第 5 件", "Raon-1-nano 头脑风暴"]);
    let sixth = format!("(如果说的是 /aca ls 的编号:第 6 个 = 「Raon-1-nano 头脑风暴」,会话 {},kf-lm 组)", ids[5]);
    let nth = |n: usize| format!("(如果说的是 /aca ls 的编号:第 {n} 个 = 「第 {n} 件」,会话 {})", ids[n - 1]);
    // Right against Chinese characters, as it's usually written, or with a space
    for said in ["6现在什么情况了", "6 现在什么情况了", "第6个"] {
        assert_eq!(say(said), format!("{said}\n{sixth}"));
    }
    // So also a number that means something else: the line says "if"
    assert_eq!(say("3点开会"), format!("3点开会\n{}", nth(3)));
    // Only the ones mentioned, each once, in the order said; one past the list adds nothing
    assert_eq!(say("2和6呢,6先看,9不算"), format!("2和6呢,6先看,9不算\n{}\n{sixth}", nth(2)));
    // Next to an ASCII letter or digit, or joined to more digits by . : / -: those in the list's range too (1.5, 4:30,
    // 1/2, 2026-1-3, 2-3), not only past it (10:30, 2026-11-28); and a number past the list
    for plain in ["10:30 开会", "1.5 版本", "v2", "2026-11-28", "4:30 见", "1/2", "2026-1-3", "2-3 个", "7 呢", "问问 <@43>"] {
        assert_eq!(say(plain), plain);
    }
    // A thread's words are for its session alone
    discord.emit("turn.done", &talking, &["last=x"]);
    let thread = discord.thread(&talking);
    let created: u64 = thread.parse().unwrap();
    discord.answer(
        "GET",
        "guilds/222/threads/active",
        json!({"threads":[{"id":thread,"parent_id":"111","last_message_id":(created + 1).to_string()}]}),
    );
    discord.answer("GET", &format!("channels/{thread}/messages?after={created}&limit=100"), json!([msg(created + 1, ME, "6怎么样")]));
    pull();
    assert_eq!(session_events(&sb, &talking, "message.sent").last().unwrap()["text"], "6怎么样");
    // A list older than an hour: as said
    let file = discord.file(&format!("lists-111/{ME}"));
    let mut list: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert!(now() - list["at"].as_u64().unwrap() < 60);
    list["at"] = json!(now() - 3540);
    write(&file, &list.to_string());
    assert_eq!(say("6 呢"), format!("6 呢\n{sixth}"));
    list["at"] = json!(now() - 3601);
    write(&file, &list.to_string());
    assert_eq!(say("6现在什么情况了"), "6现在什么情况了");

    // help says so
    discord.feed(&[slash(2, "111", "help", &[])]);
    let help = said_back(&discord.calls());
    assert!(help.contains("\n点 /aca ls 下面的编号(或在下拉里选)会打开那个会话的卡片。\n"), "{help}");
    assert!(help.ends_with("\n在主频道里提到你一小时内 /aca ls 的编号,总台会知道是哪个会话。"), "{help}");
}
