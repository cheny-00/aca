use super::*;
use crate::store::{Task, references::Action};
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

const DAY: u64 = 86400;
const AUTO: HistoryMode = HistoryMode::Auto { min_stopped_secs: 7 * DAY };
const MANUAL: HistoryMode = HistoryMode::Manual;

#[test]
fn seven_days_start_at_the_stop_not_the_last_activity() {
    let s = Session { created: 1, ..Default::default() };
    let mut r = Run { started: 1, ..Default::default() };
    let day = |n| 1 + n * DAY;
    assert!(!old_enough(&s, &r, day(10), 7 * DAY));
    r.stopped_at = day(3);
    for idle in [0, day(3)] {
        r.idle_stopped = idle;
        for n in [3, 7, 9] {
            assert!(!old_enough(&s, &r, day(n), 7 * DAY));
        }
        assert!(old_enough(&s, &r, day(10), 7 * DAY));
        assert!(!old_enough(&s, &r, day(400), 7 * DAY));
    }
    r.restored = day(9);
    assert!(!old_enough(&s, &r, day(10), 7 * DAY));
}

// Run the production lock, runtime, registry and subprocess paths in a private home.
fn isolated() -> bool {
    if std::env::var_os("ACA_TEST_HISTORY").is_some() {
        return false;
    }
    let dir = std::env::temp_dir().join(format!("aca-history-{}", paths::short_id()));
    fs::create_dir(&dir).unwrap();
    for (bin, script) in [("tmux", TMUX), ("tern", TERN)] {
        let path = dir.join(bin);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap(), "--test-threads=1", "--nocapture"])
        .env("ACA_TEST_HISTORY", "1")
        .env("HOME", &dir)
        .env("ACA_HOME", &dir)
        .env("ACA_BACKEND", "tmux")
        .env("ACA_TMUX_SOCKET", dir.file_name().unwrap())
        .env("TERN_EXE", dir.join("tern"))
        .env_remove("TERN_DAEMON_SOCKET")
        .env("SHELL", "/bin/sh")
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .output()
        .unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    true
}

const TMUX: &str = r#"#!/bin/sh
cd "$ACA_HOME" || exit 1
case "$3" in
list-panes|display-message)
    touch probed
    if test -f offline; then echo "offline" >&2; exit 1; fi
    if test -f panes; then cat panes
    elif test -f claim; then mv claim "$(cat destination)"; fi ;;
if-shell)
    if test -f refuse; then exit 1; fi
    if ! test -f stuck; then rm -f panes; fi ;;
new-session)
    if test -f fail; then echo "spawn failed" >&2; exit 1; fi
    touch spawned && echo %1 ;;
esac
"#;

const TERN: &str = r#"#!/bin/sh
cd "$ACA_HOME" || exit 1
case "$1" in
inspect) cat world ;;
close) echo '{"sessions":[]}' > world ;;
*) exit 1 ;;
esac
"#;

fn session(store: &Store, id: &str) -> Session {
    let s = Session {
        id: id.into(),
        title: id.into(),
        tool: "shell".into(),
        group: "project".into(),
        dir: paths::home().display().to_string(),
        conv: "original".into(),
        created: 1,
        ..Default::default()
    };
    store.insert(&s).unwrap();
    s
}

fn pane(id: &str, dead: bool, attached: u32) {
    let row = format!("{id}\t1\t$1\tname\t%9\t0\tsh\t{}\t{attached}\t0\t0\t1\t0\t/\t0\t1\tname\t\ttitle\n", u8::from(dead));
    fs::write(paths::home().join("panes"), row).unwrap();
}

#[test]
fn history_round_trip_checks_age_protections_aba_and_exact_removal() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    let cfg = Config::default();
    let id = "roundtrip";
    session(&st, id);
    let now = paths::now();
    let collect = || to_history(&st, &cfg, id, AUTO).unwrap();
    assert_eq!(collect(), ToHistoryOutcome::Skipped);
    assert_eq!(runtime::ensure_stopped_at(id, now), now);
    assert_eq!(runtime::ensure_stopped_at(id, now + 1), now);
    assert_eq!(collect(), ToHistoryOutcome::Skipped);
    runtime::update(id, |r| r.stopped_at = now - paths::CLOCK_JUMP);
    assert_eq!(collect(), ToHistoryOutcome::Skipped);
    runtime::update(id, |r| r.stopped_at = now - 7 * DAY);
    let ui = paths::state_dir().join("ui");
    fs::create_dir_all(&ui).unwrap();
    for (file, value) in [("pinned", id), ("notes", r#"{"roundtrip":"keep"}"#)] {
        fs::write(ui.join(file), value).unwrap();
        assert_eq!(collect(), ToHistoryOutcome::Skipped);
        fs::remove_file(ui.join(file)).unwrap();
    }
    st.insert(&Session { id: "child".into(), parent: id.into(), group: "private".into(), ..Default::default() }).unwrap();
    st.group_set_visibility("private", crate::acl::Visibility::Private).unwrap();
    pane("child", false, 0);
    let scoped = Store::open().unwrap().scoped_to_session(id).unwrap();
    assert_eq!(to_history(&scoped, &cfg, id, AUTO).unwrap(), ToHistoryOutcome::Skipped);
    pane(id, true, 1);
    assert_eq!(collect(), ToHistoryOutcome::Skipped);
    pane(id, true, 0);
    let ToHistoryOutcome::Moved { token: first, history_at, .. } = collect() else { panic!() };
    assert_eq!(runtime::load(id).stopped_at, now - 7 * DAY);
    assert!(!paths::home().join("panes").exists());
    assert_eq!(collect(), ToHistoryOutcome::Skipped);
    assert!(to_history(&st, &cfg, id, MANUAL).is_err());
    from_history(&st, id, Some(&first)).unwrap();
    let r = runtime::load(id);
    assert_eq!(r.stopped_at, r.restored);
    assert!(r.restored >= now && r.history_token.is_empty());
    assert!(drop_history(&st, &cfg, id).is_err());
    assert_eq!(collect(), ToHistoryOutcome::Skipped);
    let ToHistoryOutcome::Moved { token, .. } = to_history(&st, &cfg, id, MANUAL).unwrap() else { panic!() };
    assert_ne!(token, first);
    st.set_history(id, history_at).unwrap();
    assert!(from_history(&st, id, Some(&first)).is_err());
    assert_eq!(st.get(id).unwrap().history, history_at);
    assert_eq!(runtime::load(id).history_token, token);
    assert!(matches!(crate::inbox::deliver(&st, &cfg, id, false), Ok(crate::inbox::Sent::Held(_))));
    assert!(drop_history(&st, &cfg, "round").is_err());
    pane(id, false, 0);
    assert!(drop_history(&st, &cfg, id).is_err());
    fs::remove_file(paths::home().join("panes")).unwrap();
    let transcript = paths::home().join("native.jsonl");
    fs::write(&transcript, "keep").unwrap();
    runtime::update(id, |r| r.transcript = transcript.display().to_string());
    fs::write(crate::inbox::bell(id), "bell").unwrap();
    drop_history(&st, &cfg, id).unwrap();
    assert!(st.get(id).is_err() && !paths::run_file(id).exists() && !crate::inbox::bell(id).exists());
    assert_eq!(fs::read_to_string(transcript).unwrap(), "keep");
}

#[test]
fn start_commits_after_spawn_and_auto_rechecks_a_queued_restart() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    let cfg = Config::default();
    let id = "startme";
    let s = session(&st, id);
    record_stop(&st, &s, Some(3 * DAY)).unwrap();
    let r = runtime::load(id);
    assert!(r.stopped_at > 0 && r.stopped_at == r.idle_stopped);
    let ToHistoryOutcome::Moved { token, history_at, .. } = to_history(&st, &cfg, id, MANUAL).unwrap() else { panic!() };
    let start = || start_on(&st, &cfg, id, Kind::Tmux);
    let fail = paths::home().join("fail");
    fs::write(&fail, "").unwrap();
    assert!(start().unwrap_err().contains("spawn failed"));
    assert_eq!(st.get(id).unwrap().history, history_at);
    assert_eq!(runtime::load(id).history_token, token);
    assert_eq!(runtime::load(id).stopped_at, r.stopped_at);
    fs::remove_file(fail).unwrap();
    start().unwrap();
    assert!(paths::home().join("spawned").exists());
    assert_eq!(st.get(id).unwrap().history, 0);
    let r = runtime::load(id);
    assert!(r.stopped_at == 0 && r.history_token.is_empty() && r.restored >= history_at);
    pane(id, true, 0);
    stop(&st, id).unwrap();
    let r = runtime::load(id);
    assert!(r.stopped_at >= history_at && r.idle_stopped == 0);
    runtime::update(id, |r| {
        r.started = 1;
        r.restored = 1;
        r.stopped_at = paths::now() - 8 * DAY;
    });
    let lock = crate::router::lock_shift(id).unwrap();
    let waiting = std::thread::spawn(move || to_history(&Store::open().unwrap(), &Config::default(), id, AUTO));
    pane(id, false, 0);
    drop(lock);
    assert_eq!(waiting.join().unwrap().unwrap(), ToHistoryOutcome::Skipped);
    assert!(paths::home().join("panes").exists());
    assert_eq!(st.get(id).unwrap().history, 0);
}

#[test]
fn guards_block_before_shutdown_and_router_role_survives_history() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    let cfg = Config::default();
    let worker = session(&st, "worker");
    let source = session(&st, "source");
    session(&st, "reviewer");
    st.group_set_dir("project", &source.dir).unwrap();
    st.claim_router(&source).unwrap();
    let t = st.task_add(&Task { group: "project".into(), title: "guard".into(), ..Default::default() }).unwrap();
    st.reference("source", t.n, 1, Action::Publish { worker: "worker", reviewer: "reviewer", content: "example" }).unwrap();
    pane("worker", false, 0);
    let err = to_history(&st, &cfg, "worker", MANUAL).unwrap_err();
    assert!(err.contains("required by active task reference"), "{err}");
    assert_eq!(to_history(&st, &cfg, "worker", AUTO).unwrap(), ToHistoryOutcome::Skipped);
    assert!(!paths::home().join("probed").exists());
    assert!(paths::home().join("panes").exists());
    assert_eq!(st.get("worker").unwrap(), worker);
    to_history(&st, &cfg, "source", MANUAL).unwrap();
    let s = st.get("source").unwrap();
    assert!(st.router_role("source").unwrap().is_none());
    assert_eq!(st.start_role(&s).unwrap(), Some(crate::store::RouterRole::Project));
    assert!(is_router_shift(&st, &cfg, &Session { tool: "claude".into(), ..s }).unwrap());
}

#[test]
fn a_runner_claiming_a_block_during_the_last_probe_is_preserved() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    let cfg = Config::default();
    let id = "claimed";
    session(&st, id);
    let home = paths::home();
    fs::write(home.join("destination"), paths::run_file(id).as_os_str().as_encoded_bytes()).unwrap();
    let claim = || {
        let mut r = runtime::load(id);
        r.backend = Some(runtime::BackendState {
            kind: "tern".into(),
            pane: "45".into(),
            runner_pid: Some(std::process::id()),
            ..Default::default()
        });
        fs::write(home.join("claim"), serde_json::to_vec(&r).unwrap()).unwrap();
    };
    pane(id, true, 0);
    runtime::ensure_stopped_at(id, paths::now() - 8 * DAY);
    claim();
    assert_eq!(to_history(&st, &cfg, id, AUTO).unwrap(), ToHistoryOutcome::Skipped);
    assert_eq!(st.get(id).unwrap().history, 0);
    assert_eq!(runtime::load(id).backend.unwrap().pane, "45");
    runtime::update(id, |r| r.backend = None);
    st.set_history(id, 1).unwrap();
    claim();
    assert!(drop_history(&st, &cfg, id).is_err());
    assert_eq!(st.get(id).unwrap().history, 1);
}

#[test]
fn failed_probes_and_unreleased_panes_keep_the_registration() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    let cfg = Config::default();
    let id = "blocked";
    session(&st, id);
    let home = paths::home();
    runtime::update(id, |r| r.stopped_at = paths::now() - 8 * DAY);
    pane(id, true, 0);
    let db = rusqlite::Connection::open(paths::db()).unwrap();
    db.execute_batch("create trigger refuse_conv before update of conv on sessions begin select raise(abort,'blocked conv'); end;")
        .unwrap();
    runtime::update(id, |r| r.conv = "latest".into());
    assert!(to_history(&st, &cfg, id, MANUAL).unwrap_err().contains("blocked conv"));
    assert!(home.join("panes").exists());
    assert_eq!(st.get(id).unwrap().history, 0);
    db.execute_batch("drop trigger refuse_conv").unwrap();
    for flag in ["offline", "refuse", "stuck"] {
        fs::write(home.join(flag), "").unwrap();
        assert!(to_history(&st, &cfg, id, MANUAL).is_err());
        assert_eq!(to_history(&st, &cfg, id, AUTO).unwrap(), ToHistoryOutcome::Skipped);
        assert_eq!(st.get(id).unwrap().history, 0);
        fs::remove_file(home.join(flag)).unwrap();
    }
    runtime::update(id, |r| r.backend = Some(runtime::BackendState { kind: "tern".into(), pane: "88".into(), ..Default::default() }));
    assert!(to_history(&st, &cfg, id, MANUAL).is_err());
    fs::write(home.join("world"), r#"{"detached":[{"id":88}]}"#).unwrap();
    runtime::update(id, |r| r.backend.as_mut().unwrap().agent_pid = Some(0));
    assert!(to_history(&st, &cfg, id, MANUAL).is_err());
    assert!(home.join("panes").exists());
    fs::write(home.join("world"), r#"{"detached":[{"id":88,"exited":0}]}"#).unwrap();
    runtime::update(id, |r| r.backend.as_mut().unwrap().agent_pid = None);
    to_history(&st, &cfg, id, MANUAL).unwrap();
    assert_eq!(st.get(id).unwrap().conv, "latest");
    assert!(!home.join("panes").exists() && backend::tern::try_world().unwrap().detached.is_empty());
    runtime::update(id, |r| {
        r.backend = Some(runtime::BackendState {
            kind: "tern".into(),
            pane: "99".into(),
            runner_pid: Some(std::process::id()),
            ..Default::default()
        })
    });
    assert!(drop_history(&st, &cfg, id).is_err());
    fs::remove_file(home.join("world")).unwrap();
    assert!(drop_history(&st, &cfg, id).is_err());
    assert!(st.get(id).unwrap().history > 0);
}

/// A live pane whose process is a real one, to see that nothing stopped it
struct Running(std::process::Child);

impl Running {
    fn new(id: &str) -> Self {
        let child = Command::new("sleep").arg("600").spawn().unwrap();
        let row = format!("{id}\t1\t$1\tname\t%9\t{}\tsleep\t0\t0\t0\t0\t1\t0\t/\t0\t1\tname\t\ttitle\n", child.id());
        fs::write(paths::home().join("panes"), row).unwrap();
        Running(child)
    }

    fn untouched(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none() && paths::home().join("panes").exists()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Two sessions an older aca left with one name; the second one is to come back
fn twins(st: &Store) -> Session {
    session(st, "holder00");
    session(st, "second00");
    st.set_title("holder00", "same", true).unwrap();
    st.set_title("second00", "same", false).unwrap();
    runtime::update("second00", |r| r.auto_title = "same".into());
    st.get("second00").unwrap()
}

fn clash(r: Result<impl std::fmt::Debug, Refused>) -> Clash {
    match r {
        Err(Refused::Title(c)) => c,
        other => panic!("expected a name clash: {other:?}"),
    }
}

fn named(title: &str) -> Naming {
    Naming::As(title.into())
}

fn names(st: &Store, id: &str) -> (String, bool, String, bool) {
    let (s, r) = (st.get(id).unwrap(), runtime::load(id));
    (s.title, s.title_locked, r.auto_title, r.locked)
}

#[test]
fn title_gate_refuses_a_restart_before_the_agent_is_stopped() {
    if isolated() {
        return;
    }
    let (st, cfg) = (Store::open().unwrap(), Config::default());
    let was = twins(&st);
    let mut agent = Running::new("second00");
    let c = clash(restart_as(&st, &cfg, "second00", false, &Naming::Refuse));
    assert_eq!((c.holder_id.as_deref(), c.suggested.as_str()), (Some("holder00"), "same (2)"));
    let said = restart(&st, &cfg, "second00", false).unwrap_err();
    assert!(said.contains("aca restart second00 -t 'same (2)'"), "{said}");
    // Another name that is taken as well is no better
    clash(restart_as(&st, &cfg, "second00", false, &named("same")));
    assert!(agent.untouched() && !paths::home().join("spawned").exists());
    assert_eq!(st.get("second00").unwrap(), was);
}

#[test]
fn title_gate_refuses_another_account_before_anything_is_stopped_or_copied() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    let home = paths::home();
    let cfg: Config =
        toml::from_str(&format!("[accounts.claude]\na = {:?}\nb = {:?}\n", home.join("ca").display().to_string(), home.join("cb").display().to_string()))
            .unwrap();
    twins(&st);
    st.set_account("second00", "claude", "a").unwrap();
    let was = st.get("second00").unwrap();
    let mut agent = Running::new("second00");
    clash(rehome_as(&st, &cfg, "second00", "b", &Naming::Refuse));
    assert!(agent.untouched());
    assert_eq!(st.get("second00").unwrap(), was);
    assert!(!home.join("cb").exists());
    // What rules it out anyway is said first, not the name
    assert!(matches!(rehome_as(&st, &cfg, "second00", "a", &Naming::Refuse), Err(Refused::Other(_))));
}

#[test]
fn title_gate_refuses_another_backend_before_the_source_is_stopped() {
    if isolated() {
        return;
    }
    let (st, cfg) = (Store::open().unwrap(), Config::default());
    twins(&st);
    fs::write(paths::home().join("world"), r#"{"sessions":[]}"#).unwrap();
    let mut agent = Running::new("second00");
    // A shell has no conversation to bring over: that is said, not the name
    assert!(matches!(hop_checked_as(&st, &cfg, "second00", None, Kind::Tern, &Naming::Refuse), Err(Refused::Other(_))));
    st.set_account("second00", "claude", "").unwrap();
    let record = paths::home().join("original.jsonl");
    fs::write(&record, "{\"type\":\"user\"}\n").unwrap();
    runtime::update("second00", |r| (r.conv, r.transcript) = ("original".into(), record.display().to_string()));
    let was = (st.get("second00").unwrap(), runtime::load("second00"));
    clash(hop_checked_as(&st, &cfg, "second00", None, Kind::Tern, &Naming::Refuse));
    assert!(agent.untouched());
    assert_eq!((st.get("second00").unwrap(), runtime::load("second00")), was);
}

#[test]
fn title_gate_starts_a_stopped_one_only_under_a_free_name() {
    if isolated() {
        return;
    }
    let (st, cfg) = (Store::open().unwrap(), Config::default());
    let was = twins(&st);
    clash(start_as(&st, &cfg, "second00", &Naming::Refuse));
    assert!(!paths::home().join("spawned").exists());
    assert_eq!(st.get("second00").unwrap(), was);
    assert!(matches!(start_as(&st, &cfg, "second00", &named("ab12")), Err(Refused::Other(_))), "a name like an id");
    start_as(&st, &cfg, "second00", &named(" new  name ")).unwrap();
    assert!(paths::home().join("spawned").exists());
    assert_eq!(names(&st, "second00"), ("new name".into(), true, "same".into(), true));
    // The other one keeps the name and starts as ever
    start(&st, &cfg, "holder00").unwrap();
}

#[test]
fn title_gate_leaves_a_running_one_alone() {
    if isolated() {
        return;
    }
    let (st, cfg) = (Store::open().unwrap(), Config::default());
    let was = twins(&st);
    let mut agent = Running::new("second00");
    start_as(&st, &cfg, "second00", &Naming::Refuse).unwrap();
    let Err(Refused::Other(why)) = start_as(&st, &cfg, "second00", &named("other")) else { panic!() };
    assert!(why.contains("aca rename second00"), "{why}");
    assert!(agent.untouched());
    assert_eq!(st.get("second00").unwrap(), was);
}

#[test]
fn title_gate_keeps_an_archived_one_from_starting() {
    if isolated() {
        return;
    }
    let (st, cfg) = (Store::open().unwrap(), Config::default());
    session(&st, "archived");
    st.set_archived("archived", 7).unwrap();
    for why in [
        start(&st, &cfg, "archived").unwrap_err(),
        restart(&st, &cfg, "archived", false).unwrap_err(),
        start_as(&st, &cfg, "archived", &named("free")).unwrap_err().said(""),
        start_as(&st, &cfg, "archived", &Naming::Auto).unwrap_err().said(""),
        // The last line, for whatever gets past the others
        launch_on(&st, &cfg, &st.get("archived").unwrap(), None, How::Fresh, Kind::Tmux).unwrap_err(),
    ] {
        assert!(why.contains("aca unarchive archived"), "{why}");
    }
    assert!(!paths::home().join("spawned").exists());
    assert_eq!((st.get("archived").unwrap().archived, st.get("archived").unwrap().title), (7, "archived".into()));
}

#[test]
fn title_gate_brings_one_back_from_history_with_its_name_or_not_at_all() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    twins(&st);
    st.set_history("second00", 5).unwrap();
    runtime::update("second00", |r| r.history_token = "token".into());
    let was = (st.get("second00").unwrap(), runtime::load("second00"));
    let still = || (st.get("second00").unwrap(), runtime::load("second00")) == was;
    clash(from_history_as(&st, "second00", Some("token"), &Naming::Refuse));
    assert!(still());
    // The name was fine; the step after it fails, and takes the name back with it
    assert!(matches!(from_history_as(&st, "second00", Some("stale"), &named("free")), Err(Refused::Other(_))));
    assert!(still());
    from_history_as(&st, "second00", Some("token"), &named("free")).unwrap();
    assert_eq!(names(&st, "second00"), ("free".into(), true, "same".into(), true));
    assert_eq!((st.get("second00").unwrap().history, runtime::load("second00").history_token), (0, String::new()));
}

#[test]
fn title_gate_unarchives_under_a_free_name() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    twins(&st);
    // In the list already: nothing to do, whatever its name
    archive(&st, "second00", false).unwrap();
    assert!(matches!(unarchive_as(&st, "second00", &named("other")), Err(Refused::Other(_))));
    st.set_archived("second00", 5).unwrap();
    let was = st.get("second00").unwrap();
    let said = archive(&st, "second00", false).unwrap_err();
    assert!(said.contains("aca unarchive second00 -t 'same (2)'"), "{said}");
    assert_eq!(st.get("second00").unwrap(), was);
    unarchive_as(&st, "second00", &named("other")).unwrap();
    assert_eq!((names(&st, "second00"), st.get("second00").unwrap().archived), (("other".into(), true, "same".into(), true), 0));
}

#[test]
fn title_gate_numbers_the_name_when_nobody_is_there_to_ask() {
    if isolated() {
        return;
    }
    let (st, cfg) = (Store::open().unwrap(), Config::default());
    twins(&st);
    // A native runner starting its agent again
    let again = relaunch(&cfg, &st, "second00").unwrap();
    drop(again);
    assert_eq!(names(&st, "second00"), ("same (2)".into(), false, "same (2)".into(), false));
    let log = fs::read_to_string(crate::plugin::log_file("aca.session")).unwrap();
    assert!(log.contains("second00") && log.contains("same (2)"), "{log}");
    let events = fs::read_to_string(paths::events_log()).unwrap();
    assert!(events.lines().any(|l| l.contains("session.renamed") && l.contains("same (2)")), "{events}");
}

#[test]
fn title_gate_numbers_a_routers_name_only_when_its_shift_changes() {
    if isolated() {
        return;
    }
    let (st, cfg) = (Store::open().unwrap(), Config::default());
    let s = twins(&st);
    runtime::update("second00", |r| r.started = paths::now());
    // Up, and its shift isn't over: left as it is
    let mut agent = Running::new("second00");
    assert!(!wake_shift(&st, &cfg, &s).unwrap());
    assert!(agent.untouched());
    assert_eq!(st.get("second00").unwrap(), s);
    drop(agent);
    fs::remove_file(paths::home().join("panes")).unwrap();
    assert!(wake_shift(&st, &cfg, &s).unwrap());
    assert!(paths::home().join("spawned").exists());
    assert_eq!(names(&st, "second00").0, "same (2)");
}

#[test]
fn title_gate_reports_each_one_brought_back_after_a_restart() {
    if isolated() {
        return;
    }
    let (st, cfg) = (Store::open().unwrap(), Config::default());
    twins(&st);
    session(&st, "third000");
    let mut said = vec![];
    crate::boot::start(&st, &cfg, &["second00".into(), "third000".into()], &mut |id, r| said.push((id.to_string(), r.map(drop))));
    assert!(said[0].1.as_ref().is_err_and(|e| e.contains("aca start second00 -t 'same (2)'")), "{said:?}");
    assert_eq!(said[1], ("third000".to_string(), Ok(())));
}

#[test]
fn title_gate_says_nothing_about_a_hidden_holder() {
    if isolated() {
        return;
    }
    let (st, cfg) = (Store::open().unwrap(), Config::default());
    twins(&st);
    st.insert(&Session { id: "caller00".into(), title: "caller".into(), group: "project".into(), ..Default::default() }).unwrap();
    st.set_group("holder00", "vault").unwrap();
    st.group_set_visibility("vault", crate::acl::Visibility::Private).unwrap();
    let scoped = Store::open().unwrap().scoped_to_session("caller00").unwrap();
    let c = clash(start_as(&scoped, &cfg, "second00", &Naming::Refuse));
    assert_eq!((&c.holder_id, &c.holder_place), (&None, &None));
    let said = Refused::Title(c).said("aca start second00");
    assert!(!said.contains("holder00") && !said.contains("vault"), "{said}");
}
