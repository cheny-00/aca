//! No two sessions go by the same name, wherever they are kept: what makes one numbers a name nobody typed and refuses one
//! somebody did, before anything is made or stopped for it.
use super::{Sandbox, add_config, at_home, foreign_claude, git, shift_fixture, shift_prompt, write};
use serde_json::Value;
use std::process::{Command, Output, Stdio};

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn title(sb: &Sandbox, id: &str) -> String {
    sb.json(&["show", id, "--json"])["title"].as_str().unwrap().to_string()
}

fn ids(sb: &Sandbox) -> Vec<String> {
    sb.json(&["ls", "--json"]).as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect()
}

/// agent-deck's database with these rows: (id, title, locked, tmux session)
fn deck(sb: &Sandbox, rows: &[(&str, &str, bool, &str)]) {
    let db = sb.home.join(".local/share/agent-deck/profiles/default/state.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let c = rusqlite::Connection::open(db).unwrap();
    c.execute_batch(
        "create table groups(path text, sort_order integer, default_path text);
         create table instances(id text, title text, title_locked integer, group_path text, sort_order integer, tool text, account text,
           project_path text, tool_data text, tmux_session text, archived_at integer, parent_session_id text, created_at integer);",
    )
    .unwrap();
    for (id, title, locked, tmux) in rows {
        c.execute(
            "insert into instances values(?1, ?2, ?3, '', 0, 'claude', '', '/p', '{}', ?4, 0, '', 1790000000)",
            rusqlite::params![id, title, locked, tmux],
        )
        .unwrap();
    }
}

#[test]
fn title_e2e_new_and_fork_number_the_names_nobody_typed() {
    let Some(sb) = Sandbox::new("titles-auto") else { return };
    let made: Vec<String> = (0..3).map(|_| sb.aca(&["new", "fake", &sb.proj()])).collect();
    assert_eq!(made.iter().map(|id| title(&sb, id)).collect::<Vec<_>>(), ["proj", "proj (2)", "proj (3)"]);
    let created: Vec<Value> = sb
        .aca(&["events", "-n", "100"])
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["event"] == "session.created")
        .map(|e| e["title"].clone())
        .collect();
    assert_eq!(created, ["proj", "proj (2)", "proj (3)"]);
    assert_eq!(sb.json(&["show", &made[1], "--json"])["tmux"], "proj (2)");

    let forks: Vec<String> = (0..2).map(|_| sb.aca(&["fork", &made[0]])).collect();
    assert_eq!(forks.iter().map(|id| title(&sb, id)).collect::<Vec<_>>(), ["proj (分叉)", "proj (分叉) (2)"]);
    let taken = sb.run(&["fork", &made[0], "-t", "proj (2)"]);
    assert!(!taken.status.success() && err(&taken).contains(&made[1]), "{taken:?}");
    assert_eq!(ids(&sb).len(), 5);
}

#[test]
fn title_e2e_new_refuses_a_taken_name_before_making_anything() {
    let Some(sb) = Sandbox::new("titles-refuse") else { return };
    let proj = sb.proj();
    git(sb.home.join("proj").as_path(), &["init", "-q"]);
    git(sb.home.join("proj").as_path(), &["commit", "-q", "--allow-empty", "-m", "first"]);
    let old = sb.aca(&["new", "fake", &proj, "-t", "login"]);
    sb.aca(&["history", "add", &old]);
    let (branches, groups) = (git(sb.home.join("proj").as_path(), &["branch", "-a"]), sb.aca(&["group", "ls"]));
    let o = sb.run(&["new", "fake", &proj, "-t", " login ", "-g", ".", "--worktree", "topic"]);
    assert!(!o.status.success(), "{o:?}");
    assert!(err(&o).contains(&old) && err(&o).contains("历史"), "{o:?}");
    assert_eq!(git(sb.home.join("proj").as_path(), &["branch", "-a"]), branches);
    assert_eq!(git(sb.home.join("proj").as_path(), &["worktree", "list"]).lines().count(), 1);
    assert_eq!(sb.aca(&["group", "ls"]), groups);
    assert!(ids(&sb).is_empty());
    // Gone for good, its name is free again
    sb.aca(&["rm", &old]);
    let new = sb.aca(&["new", "fake", &proj, "-t", " login "]);
    assert_eq!(title(&sb, &new), "login");
}

#[test]
fn title_e2e_new_run_twice_at_once_with_one_name_makes_one_session() {
    let Some(sb) = Sandbox::new("titles-race") else { return };
    // The registry is there already: only the name is raced for
    sb.aca(&["ls"]);
    let start = || {
        let mut c = sb.cmd();
        c.args(["new", "fake", &sb.proj(), "-t", "contested"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    };
    let (a, b) = (start(), start());
    let (a, b) = (a.wait_with_output().unwrap(), b.wait_with_output().unwrap());
    assert_eq!([&a, &b].iter().filter(|o| o.status.success()).count(), 1, "{a:?} {b:?}");
    let lost = if a.status.success() { &b } else { &a };
    assert!(err(lost).contains("contested"), "{lost:?}");
    assert_eq!(ids(&sb).len(), 1);
}

#[test]
fn title_e2e_new_registrations_from_outside_are_numbered() {
    let Some(sb) = Sandbox::new("titles-outside") else { return };
    let first = sb.aca(&["new", "fake", &sb.proj(), "-t", "shared"]);
    // Adopted: what its agent calls itself is taken
    let Some((_, pane, pid)) = foreign_claude(&sb, None, "") else { return };
    write(
        &sb.home.join(format!("cc/sessions/{pid}.json")),
        &format!(r#"{{"pid":{pid},"sessionId":"c-live","cwd":"{}","name":"shared"}}"#, sb.proj()),
    );
    let refused = sb.cmd().env("HOME", &sb.home).args(["adopt", &pane, "-t", "shared"]).output().unwrap();
    assert!(!refused.status.success() && err(&refused).contains(&first), "{refused:?}");
    assert_eq!(sb.tmux(&["display-message", "-p", "-t", &pane, "#{@aca_id}"]), "", "refused after marking the pane");
    let said = at_home(&sb, &["adopt", &pane]);
    assert!(said.contains("「shared (2)」"), "{said}");
    let adopted = ids(&sb).into_iter().find(|id| *id != first).unwrap();
    let run = sb.run_json(&adopted);
    assert_eq!((run["auto_title"].as_str(), run["auto_title_raw"].as_str()), (Some("shared (2)"), Some("shared")));
    assert_eq!(sb.tmux(&["display-message", "-p", "-t", &pane, "#{session_name}"]), "shared (2)");

    // Imported: named after the one there already, and as firmly as it was
    deck(&sb, &[("ad-1", "shared", true, ""), ("ad-2", "shared", false, "")]);
    let said = at_home(&sb, &["import", "agent-deck", "--apply"]);
    assert!(said.contains("shared (3)") && said.contains("shared (4)"), "{said}");
    assert_eq!((title(&sb, "ad-1"), title(&sb, "ad-2")), ("shared (3)".into(), "shared (4)".into()));
    assert!(sb.run_state("ad-1").locked);
    let c = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    let locked = |id: &str| c.query_row("select title_locked from sessions where id = ?1", [id], |r| r.get::<_, bool>(0)).unwrap();
    assert_eq!((locked("ad-1"), locked("ad-2")), (true, false));
    let _ = Command::new("kill").arg(&pid).status();
}

/// A session in the main list and `id`, with one name, as an older aca could have left them; returns the first one's id
fn give_twin(sb: &Sandbox, id: &str) -> String {
    let holder = sb.aca(&["new", "fake", &sb.proj(), "--hold", "-t", "same"]);
    sb.legacy_title(id, "same");
    holder
}

fn refused(sb: &Sandbox, args: &[&str], holder: &str, again: &str) {
    let o = sb.run(args);
    assert!(!o.status.success() && err(&o).contains(holder) && err(&o).contains(again), "{args:?} {o:?}");
}

fn pane_pid(sb: &Sandbox, pane: &str) -> String {
    sb.tmux(&["display-message", "-p", "-t", pane, "#{pane_pid}|#{pane_dead}"])
}

#[test]
fn title_e2e_gate_history_restore_takes_another_name() {
    let Some(sb) = Sandbox::new("titles-history") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    sb.aca(&["history", "add", &id]);
    let holder = give_twin(&sb, &id);
    refused(&sb, &["history", "restore", &id], &holder, &format!("aca history restore {id} -t 'same (2)'"));
    assert_eq!(ids(&sb), std::slice::from_ref(&holder));
    let two = sb.run(&["history", "restore", &id, &holder, "-t", "back"]);
    assert!(!two.status.success() && err(&two).contains("-t"), "{two:?}");
    sb.aca(&["history", "restore", &id, "-t", "back"]);
    assert_eq!((title(&sb, &id), ids(&sb).len()), ("back".into(), 2));
}

#[test]
fn title_e2e_gate_unarchive_takes_another_name_and_archived_ones_do_not_start() {
    let Some(sb) = Sandbox::new("titles-archive") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    sb.aca(&["archive", &id]);
    let holder = give_twin(&sb, &id);
    let started = sb.run(&["start", &id, "-t", "free"]);
    assert!(!started.status.success() && err(&started).contains(&format!("aca unarchive {id}")), "{started:?}");
    refused(&sb, &["unarchive", &id], &holder, &format!("aca unarchive {id} -t 'same (2)'"));
    sb.aca(&["unarchive", &id, "-t", "back"]);
    assert_eq!(title(&sb, &id), "back");
    sb.aca(&["unarchive", &id]);
}

#[test]
fn title_e2e_gate_start_takes_another_name() {
    let Some(sb) = Sandbox::new("titles-start") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    sb.aca(&["stop", &id]);
    let holder = give_twin(&sb, &id);
    refused(&sb, &["start", &id], &holder, &format!("aca start {id} -t 'same (2)'"));
    // The command offered works as printed
    sb.aca(&["start", &id, "-t", "same (2)"]);
    let row = sb.json(&["show", &id, "--json"]);
    assert_eq!((row["title"].as_str(), row["tmux"].as_str()), (Some("same (2)"), Some("same (2)")));
    let up = sb.run(&["start", &id, "-t", "other"]);
    assert!(!up.status.success() && err(&up).contains(&format!("aca rename {id}")), "{up:?}");
    // Several at once after a restart: one that can't start doesn't keep the rest from it
    let said = sb.aca(&["restore", &holder, &id]);
    assert_eq!(said.matches('▶').count(), 2, "{said}");
    sb.aca(&["stop", &id]);
    sb.legacy_title(&id, "same");
    let third = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    let said = sb.aca(&["restore", &id, &third]);
    assert!(said.contains(&format!("✕ {id}")) && said.contains(&format!("▶ {third}")), "{said}");
}

#[test]
fn title_e2e_gate_restart_refused_leaves_the_agent_running() {
    let Some(sb) = Sandbox::new("titles-restart") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let pane = sb.pane(&id);
    let was = pane_pid(&sb, &pane);
    let holder = give_twin(&sb, &id);
    refused(&sb, &["restart", &id], &holder, &format!("aca restart {id} -t 'same (2)'"));
    refused(&sb, &["restart", &id, "--fresh"], &holder, &format!("aca restart {id} --fresh -t 'same (2)'"));
    assert_eq!(pane_pid(&sb, &pane), was);
    sb.aca(&["restart", &id, "-t", "again"]);
    assert_ne!(pane_pid(&sb, &pane), was);
    let row = sb.json(&["show", &id, "--json"]);
    assert_eq!((row["title"].as_str(), row["tmux"].as_str()), (Some("again"), Some("again")));
}

#[test]
fn title_e2e_gate_another_account_refused_leaves_the_agent_and_the_account() {
    let Some(sb) = Sandbox::new("titles-account") else { return };
    add_config(&sb, &format!("[accounts.claude]\na = {:?}\nb = {:?}\n", sb.home.join("ca"), sb.home.join("cb")));
    let id = sb.aca(&["new", "fake:a", &sb.proj()]);
    let pane = sb.pane(&id);
    let was = pane_pid(&sb, &pane);
    let holder = give_twin(&sb, &id);
    let account = || sb.json(&["show", &id, "--json"])["account"].as_str().unwrap().to_string();
    refused(&sb, &["restart", &id, "--as", "b"], &holder, &format!("aca restart {id} --as 'b' -t 'same (2)'"));
    assert_eq!((pane_pid(&sb, &pane), account()), (was.clone(), "a".into()));
    sb.aca(&["restart", &id, "--as", "b", "-t", "moved"]);
    assert_ne!(pane_pid(&sb, &pane), was);
    assert_eq!((title(&sb, &id), account()), ("moved".into(), "b".into()));
}

#[test]
fn title_e2e_gate_adopting_a_registered_session_takes_the_name_given() {
    let Some(sb) = Sandbox::new("titles-adopt") else { return };
    deck(&sb, &[("ad-1", "first", false, "agentdeck_one_1"), ("ad-2", "second", true, "agentdeck_two_2")]);
    at_home(&sb, &["import", "agent-deck", "--apply"]);
    let holder = sb.aca(&["new", "fake", &sb.proj(), "--hold", "-t", "live name"]);
    // Its agent goes by a name that is taken: numbered
    let Some((_, _, pid)) = foreign_claude(&sb, Some("agentdeck_one_1"), "AGENTDECK_INSTANCE_ID=ad-1") else { return };
    write(
        &sb.home.join(format!("cc/sessions/{pid}.json")),
        &format!(r#"{{"pid":{pid},"sessionId":"c-old","cwd":"{}","name":"live name"}}"#, sb.proj()),
    );
    let said = at_home(&sb, &["adopt", "one_1"]);
    assert!(said.contains("「live name (2)」 ad-1"), "{said}");
    assert_eq!(title(&sb, "ad-1"), "live name (2)");

    // A name a person gave it, taken meanwhile: refused, and -t gives it another
    sb.legacy_title("ad-2", "live name");
    let Some((_, pane, _)) = foreign_claude(&sb, Some("agentdeck_two_2"), "AGENTDECK_INSTANCE_ID=ad-2") else { return };
    let o = sb.cmd().env("HOME", &sb.home).args(["adopt", "two_2"]).output().unwrap();
    assert!(!o.status.success() && err(&o).contains(&holder) && err(&o).contains("-t 'live name (3)'"), "{o:?}");
    assert_eq!(sb.tmux(&["display-message", "-p", "-t", &pane, "#{@aca_id}"]), "");
    let said = at_home(&sb, &["adopt", "two_2", "-t", "mine"]);
    assert!(said.contains("「mine」 ad-2"), "{said}");
    let row = sb.json(&["show", "ad-2", "--json"]);
    assert_eq!((row["title"].as_str(), row["tmux"].as_str()), (Some("mine"), Some("mine")));
    assert!(sb.run_state("ad-2").locked);
}

#[test]
fn title_e2e_gate_mail_still_wakes_a_router_whose_name_is_taken() {
    let Some(sb) = Sandbox::new("titles-router") else { return };
    let id = shift_fixture(&sb);
    give_twin(&sb, &id);
    let said = sb.aca(&["msg", &id, "hello"]);
    assert!(said.contains("新一班"), "{said}");
    let row = sb.json(&["show", &id, "--json"]);
    assert_eq!(row["title"], "same (2)");
    assert!(shift_prompt(&sb, row["conv"].as_str().unwrap()).ends_with("\nhello"));
    assert!(sb.event_names().contains(&"session.renamed".to_string()));
}
