//! No two sessions go by the same name, wherever they are kept: what makes one numbers a name nobody typed and refuses one
//! somebody did, before anything is made or stopped for it.
use super::{Sandbox, at_home, foreign_claude, git, write};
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
