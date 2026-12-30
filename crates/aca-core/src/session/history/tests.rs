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
    if test -f panes_pid && test -f panes_dead && ! kill -0 "$(cat panes_pid)" 2>/dev/null; then cat panes_dead
    elif test -f panes; then cat panes
    elif test -f claim; then mv claim "$(cat destination)"; fi ;;
if-shell)
    if test -f refuse; then exit 1; fi
    if ! test -f stuck; then rm -f panes panes_dead panes_pid; fi ;;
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
    record_stop(&st, &s, Some(3 * DAY), None).unwrap();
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

#[test]
fn dormant_activity_old_enough_clock_sane_boundary_with_last_active_and_user_words() {
    let now = 2_000_000_000;
    // Pin every non-last_active timestamp at >= CLOCK_JUMP (365 days) ago so that
    // `last_active` alone determines whether `old_enough` passes `clock_sane`.
    let old = now - paths::CLOCK_JUMP;
    let s = Session { created: old - 10, ..Default::default() };
    let mut r = Run {
        started: old - 10,
        restored: old - 5,
        stopped_at: old,
        ts: old - 2,
        done: old - 2,
        last_active: old,
        ..Default::default()
    };
    assert!(!old_enough(&s, &r, now, 7 * DAY), "all timestamps >= 365d old must fail clock_sane");
    // Crossing inside the 365-day boundary by 1s via last_active alone flips old_enough to true.
    r.last_active = old + 1;
    assert!(old_enough(&s, &r, now, 7 * DAY), "last_active alone inside 365d boundary must flip old_enough");
    // Stepping back by 1s to the exact 365-day mark flips it back to false.
    r.last_active = old;
    assert!(!old_enough(&s, &r, now, 7 * DAY), "last_active at exact 365d mark must fail clock_sane");

    // A future last_active or user_words.ts dropped by try_load/forget_future cannot bypass clock_sane.
    let real_now = paths::now();
    let dir = std::env::temp_dir().join(format!("aca-clock-sane-{}", paths::short_id()));
    fs::create_dir_all(&dir).unwrap();
    let run_file = dir.join("future.json");
    let future_run = Run {
        started: 100,
        stopped_at: 200,
        last_active: real_now + 90_000,
        user_words: Some(runtime::UserWords {
            text: "hi".into(),
            chars: 2,
            via: String::new(),
            ts: real_now + 90_000,
            sent_to: vec![],
        }),
        ..Default::default()
    };
    fs::write(&run_file, serde_json::to_string(&future_run).unwrap()).unwrap();
    let loaded = runtime::try_load_from(&run_file).unwrap();
    assert_eq!(loaded.last_active, 0);
    assert_eq!(loaded.user_words.as_ref().unwrap().ts, 0);
    assert!(!old_enough(&Session { created: 100, ..Default::default() }, &loaded, real_now, 7 * DAY));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dormant_activity_to_history_and_record_stop_capture_last_active() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    let cfg = Config::default();
    let now = paths::now();

    // 1) record_stop persists pure last_active and ignores None / future timestamps.
    let s1 = session(&st, "recstop");
    runtime::update(&s1.id, |r| {
        r.done = now - 500;
        r.ts = now - 10;
    });
    record_stop(&st, &s1, Some(300), Some(now - 200)).unwrap();
    assert_eq!(runtime::load(&s1.id).last_active, now - 200);
    record_stop(&st, &s1, None, Some(now + 90_000)).unwrap();
    assert_eq!(runtime::load(&s1.id).last_active, now - 200);

    // 2) Manual to_history stopping a live pane captures pure touched/last_attached before halt,
    //    ignoring pane redraw output and waiting reminder ts.
    let s2 = session(&st, "livehist");
    runtime::update(&s2.id, |r| {
        r.status = "waiting".into();
        r.ts = now - 5;
        r.done = now - 600;
        r.started = now - 700;
    });
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let pid = child.id();
    let reaper = std::thread::spawn(move || {
        let _ = child.wait();
    });
    let touched = now - 300;
    let last_attached = now - 350;
    let output = now - 1;
    let live_row = format!(
        "{id}\t1\t$1\tname\t%9\t{pid}\tsh\t0\t0\t{last_attached}\t{touched}\t1\t0\t/\t{output}\t1\tname\t\ttitle\n",
        id = s2.id
    );
    let dead_row = format!(
        "{id}\t1\t$1\tname\t%9\t{pid}\tsh\t1\t0\t{last_attached}\t{touched}\t1\t0\t/\t{output}\t1\tname\t\ttitle\n",
        id = s2.id
    );
    let home = paths::home();
    fs::write(home.join("panes"), live_row).unwrap();
    fs::write(home.join("panes_dead"), dead_row).unwrap();
    fs::write(home.join("panes_pid"), pid.to_string()).unwrap();
    let out = to_history(&st, &cfg, &s2.id, MANUAL).unwrap();
    reaper.join().unwrap();
    assert!(matches!(out, ToHistoryOutcome::Moved { was_running: true, .. }));
    let r2 = runtime::load(&s2.id);
    assert_eq!(r2.last_active, touched);
    assert_eq!(r2.activity_at(s2.created), touched);
}
