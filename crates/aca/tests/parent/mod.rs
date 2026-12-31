//! `aca parent`: query, reparent, detach, and live notify updates without restarting.
use super::Sandbox;
use serde_json::Value;

const SUBMIT_ONE: &str = r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"turn1"}"#;
const SUBMIT_TWO: &str = r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"turn2"}"#;
const STOP_ONE: &str = r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"first-reply"}"#;
const STOP_TWO: &str = r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"second-reply"}"#;

fn pane_pid(sb: &Sandbox, pane: &str) -> String {
    sb.tmux(&["display-message", "-p", "-t", pane, "#{pane_pid}"])
}

#[test]
fn parent_e2e_live_notify_change_takes_effect_without_restart() {
    let Some(sb) = Sandbox::new("parent-live-notify") else { return };
    sb.screen_tools();
    let lead = sb.aca(&["new", "fake", &sb.proj(), "-t", "lead"]);
    let w = sb.aca(&["new", "scr", &sb.proj(), "-t", "worker", "--parent", &lead, "--notify", "none"]);
    let pane = sb.pane(&w);
    sb.set_screen(&w, &pane, "❯ ");
    let pid_before = pane_pid(&sb, &pane);
    assert!(!pid_before.is_empty());

    // Turn 1 while notify is none: turn.done fires, but no parent notice is queued.
    sb.hook(&w, &pane, SUBMIT_ONE);
    sb.hook(&w, &pane, STOP_ONE);
    assert_eq!(sb.json(&["inbox", &lead, "--json"]).as_array().unwrap().len(), 0);

    // Switch notify from none -> done without restarting; PID stays identical.
    let out = sb.aca(&["parent", &w, "--notify", "done"]);
    assert_eq!(out, format!("{w}\t{lead}\tdone"));
    assert_eq!(pane_pid(&sb, &pane), pid_before);

    // Turn 2 completion delivers a notice to lead, still same PID.
    sb.hook(&w, &pane, SUBMIT_TWO);
    sb.hook(&w, &pane, STOP_TWO);
    let mail = sb.json(&["inbox", &lead, "--json"]);
    let arr = mail.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{mail}");
    assert!(arr[0]["text"].as_str().unwrap().contains("second-reply"), "{mail}");
    assert_eq!(pane_pid(&sb, &pane), pid_before);
}

#[test]
fn parent_e2e_reparent_redirects_notices_to_new_parent_only() {
    let Some(sb) = Sandbox::new("parent-redirect") else { return };
    sb.screen_tools();
    let lead1 = sb.aca(&["new", "fake", &sb.proj(), "-t", "lead1"]);
    let lead2 = sb.aca(&["new", "fake", &sb.proj(), "-t", "lead2"]);
    let w = sb.aca(&["new", "scr", &sb.proj(), "-t", "worker", "--parent", &lead1, "--notify", "done"]);
    let pane = sb.pane(&w);
    sb.set_screen(&w, &pane, "❯ ");

    let out = sb.aca(&["parent", &w, &lead2]);
    assert_eq!(out, format!("{w}\t{lead2}\tdone"));

    sb.hook(&w, &pane, SUBMIT_ONE);
    sb.hook(&w, &pane, STOP_ONE);
    assert_eq!(sb.json(&["inbox", &lead1, "--json"]).as_array().unwrap().len(), 0);
    let m2 = sb.json(&["inbox", &lead2, "--json"]);
    assert_eq!(m2.as_array().unwrap().len(), 1, "{m2}");
    assert!(m2[0]["text"].as_str().unwrap().contains("first-reply"), "{m2}");
}

#[test]
fn parent_e2e_detach_stops_future_notices_keeps_queued_mail() {
    let Some(sb) = Sandbox::new("parent-detach-mail") else { return };
    sb.screen_tools();
    let lead = sb.aca(&["new", "fake", &sb.proj(), "-t", "lead"]);
    let w = sb.aca(&["new", "scr", &sb.proj(), "-t", "worker", "--parent", &lead, "--notify", "done"]);
    let pane = sb.pane(&w);
    sb.set_screen(&w, &pane, "❯ ");

    // Queue first notice before detaching.
    sb.hook(&w, &pane, SUBMIT_ONE);
    sb.hook(&w, &pane, STOP_ONE);
    assert_eq!(sb.json(&["inbox", &lead, "--json"]).as_array().unwrap().len(), 1);

    // Detach via "-" preserves existing notify value ("done").
    let out = sb.aca(&["parent", &w, "-"]);
    assert_eq!(out, format!("{w}\t-\tdone"));

    // Subsequent turn fires turn.done but does NOT notify lead, while previously queued mail stays in lead's inbox.
    sb.hook(&w, &pane, SUBMIT_TWO);
    sb.hook(&w, &pane, STOP_TWO);
    let done_count = sb.event_names().into_iter().filter(|e| e == "turn.done").count();
    assert_eq!(done_count, 2, "expected both turns to emit turn.done");
    let mail = sb.json(&["inbox", &lead, "--json"]);
    let arr = mail.as_array().unwrap();
    assert_eq!(arr.len(), 1, "{mail}");
    assert!(arr[0]["text"].as_str().unwrap().contains("first-reply"), "{mail}");
}

#[test]
fn parent_e2e_shell_session_can_be_reparented_and_detached() {
    let Some(sb) = Sandbox::new("parent-shell") else { return };
    let lead = sb.aca(&["new", "fake", &sb.proj(), "-t", "lead", "--hold"]);
    let sh = sb.aca(&["new", "shell", &sb.proj(), "-t", "term", "--hold"]);

    assert_eq!(sb.aca(&["parent", &sh, &lead]), format!("{sh}\t{lead}\tdefault"));
    let j = sb.json(&["parent", &sh, "--json"]);
    assert_eq!(j, serde_json::json!([{ "id": sh, "parent": lead, "notify": "default" }]));

    assert_eq!(sb.aca(&["parent", &sh, "--none"]), format!("{sh}\t-\tdefault"));
    let j2 = sb.json(&["parent", &sh, "--json"]);
    assert_eq!(j2, serde_json::json!([{ "id": sh, "parent": "", "notify": "default" }]));
}

#[test]
fn parent_e2e_batch_with_notify_updates_and_prints_unchanged_member() {
    let Some(sb) = Sandbox::new("parent-batch-notify") else { return };
    let p = sb.aca(&["new", "fake", &sb.proj(), "-t", "p", "--hold"]);
    let a = sb.aca(&["new", "fake", &sb.proj(), "-t", "a", "--parent", &p, "--notify", "none", "--hold"]);
    let b = sb.aca(&["new", "fake", &sb.proj(), "-t", "b", "--notify", "none", "--hold"]);

    // `a` is already under `p`, `b` is not; both must get notify=done and both must be printed.
    let out = sb.aca(&["parent", &a, &b, &p, "--notify", "done"]);
    assert_eq!(out, format!("{a}\t{p}\tdone\n{b}\t{p}\tdone"));
    assert_eq!(sb.aca(&["parent", &a]), format!("{a}\t{p}\tdone"));
    assert_eq!(sb.aca(&["parent", &b]), format!("{b}\t{p}\tdone"));

    // Only `b` changed parent, so only `b` emitted session.reparented.
    let reparent_evs: Vec<Value> = sb
        .aca(&["events", "-n", "100"])
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["event"] == "session.reparented")
        .collect();
    assert_eq!(reparent_evs.len(), 1, "{reparent_evs:?}");
    assert_eq!(reparent_evs[0]["session"], b);

    // JSON batch output is always an array.
    let j = sb.json(&["parent", &a, &b, "--none", "--notify", "default", "--json"]);
    assert_eq!(
        j,
        serde_json::json!([
            { "id": a, "parent": "", "notify": "default" },
            { "id": b, "parent": "", "notify": "default" }
        ])
    );
}

#[test]
fn parent_e2e_four_modes_json_and_error_cases() {
    let Some(sb) = Sandbox::new("parent-modes-errs") else { return };
    let p = sb.aca(&["new", "fake", &sb.proj(), "-t", "p", "--hold"]);
    let a = sb.aca(&["new", "fake", &sb.proj(), "-t", "a", "--hold"]);
    let b = sb.aca(&["new", "fake", &sb.proj(), "-t", "b", "--hold"]);

    // 1. Query (text & json, language-independent)
    assert_eq!(sb.aca(&["parent", &a]), format!("{a}\t-\tdefault"));
    let en = sb.cmd().env("ACA_LANG", "en").args(["parent", &a]).output().unwrap();
    assert!(en.status.success());
    assert_eq!(String::from_utf8_lossy(&en.stdout).trim(), format!("{a}\t-\tdefault"));
    assert_eq!(sb.json(&["parent", &a, "--json"]), serde_json::json!([{ "id": a, "parent": "", "notify": "default" }]));

    // 2. Notify-only (single id + --notify)
    assert_eq!(sb.aca(&["parent", &a, "--notify", "done,failed"]), format!("{a}\t-\tdone,failed"));
    assert_eq!(
        sb.json(&["parent", &a, "--notify", "default", "--json"]),
        serde_json::json!([{ "id": a, "parent": "", "notify": "default" }])
    );

    // 3. Reparent (2+ args, last is parent) & Detach (last is "-")
    assert_eq!(sb.aca(&["parent", &a, &b, &p]), format!("{a}\t{p}\tdefault\n{b}\t{p}\tdefault"));
    assert_eq!(sb.aca(&["parent", &a, "-"]), format!("{a}\t-\tdefault"));

    // 4. --none (1+ ids)
    assert_eq!(sb.aca(&["parent", &b, "--none"]), format!("{b}\t-\tdefault"));

    // Empty positional arg must be rejected without mutating an existing parent or notify value.
    assert_eq!(sb.aca(&["parent", &a, &p, "--notify", "none"]), format!("{a}\t{p}\tnone"));
    for bad_empty in [
        vec!["parent", ""],
        vec!["parent", "", &p],
        vec!["parent", &a, ""],
        vec!["parent", &a, "", "--notify", "done"],
    ] {
        let o = sb.run(&bad_empty);
        assert!(!o.status.success(), "expected failure for {bad_empty:?}, stdout={}", String::from_utf8_lossy(&o.stdout));
    }
    assert_eq!(sb.aca(&["parent", &a]), format!("{a}\t{p}\tnone"));
    assert_eq!(sb.aca(&["parent", &a, "-", "--notify", "default"]), format!("{a}\t-\tdefault"));

    // Error cases: 0 ids, bare "-", --none with "-", "-" in middle, unknown flags, invalid --notify
    for bad in [
        vec!["parent"],
        vec!["parent", "--none"],
        vec!["parent", "--notify", "done"],
        vec!["parent", "-"],
        vec!["parent", "-", "--none"],
        vec!["parent", &a, "-", "--none"],
        vec!["parent", &a, "-", &b],
        vec!["parent", &a, "--unknown"],
        vec!["parent", "-x", &a],
        vec!["parent", &a, &p, "--notify", "done,none"],
        vec!["parent", &a, "--notify", "done", "--notify", "failed"],
    ] {
        let o = sb.run(&bad);
        assert!(!o.status.success(), "expected failure for {bad:?}, stdout={}", String::from_utf8_lossy(&o.stdout));
    }
    // Invalid --notify must not have mutated `a`'s parent.
    assert_eq!(sb.aca(&["parent", &a]), format!("{a}\t-\tdefault"));
}

#[test]
fn parent_e2e_non_owner_write_refused_query_redacts_private_parent() {
    let Some(sb) = Sandbox::new("parent-acl") else { return };
    sb.aca(&["group", "create", "pub"]);
    sb.aca(&["group", "create", "priv"]);
    sb.aca(&["group", "visibility", "priv", "private"]);

    let priv_lead = sb.aca(&["new", "fake", &sb.proj(), "-g", "priv", "-t", "priv-lead", "--hold"]);
    let pub_w = sb.aca(&["new", "fake", &sb.proj(), "-g", "pub", "-t", "pub-w", "--hold"]);
    let pub_caller = sb.aca(&["new", "fake", &sb.proj(), "-g", "pub", "-t", "pub-caller", "--hold"]);

    // Owner attaches pub_w under priv_lead (private parent -> share child is allowed).
    assert_eq!(sb.aca(&["parent", &pub_w, &priv_lead]), format!("{pub_w}\t{priv_lead}\tdefault"));

    let as_caller = |args: &[&str]| {
        sb.cmd().args(args).env("ACA_SESSION_ID", &pub_caller).env("ACA_INVOKED_BY", "agent").output().unwrap()
    };

    // Query succeeds for non-owner, but redacts the hidden private parent to "-" / "".
    let q = as_caller(&["parent", &pub_w]);
    assert!(q.status.success(), "{}", String::from_utf8_lossy(&q.stderr));
    assert_eq!(String::from_utf8_lossy(&q.stdout).trim(), format!("{pub_w}\t-\tdefault"));
    let qj = as_caller(&["parent", &pub_w, "--json"]);
    assert!(qj.status.success());
    let j: Value = serde_json::from_slice(&qj.stdout).unwrap();
    assert_eq!(j, serde_json::json!([{ "id": pub_w, "parent": "", "notify": "default" }]));

    // Every write form is rejected from inside a session, with identical error for existing vs missing targets.
    let w_exist = as_caller(&["parent", &pub_w, &pub_caller]);
    let w_missing = as_caller(&["parent", "no-such-id", "no-such-p"]);
    assert!(!w_exist.status.success() && !w_missing.status.success());
    assert_eq!(String::from_utf8_lossy(&w_exist.stderr), String::from_utf8_lossy(&w_missing.stderr));

    let d_fail = as_caller(&["parent", &pub_w, "--none"]);
    assert!(!d_fail.status.success());

    let n_exist = as_caller(&["parent", &pub_w, "--notify", "done"]);
    let n_missing = as_caller(&["parent", "no-such-id", "--notify", "done"]);
    let n_self = as_caller(&["parent", &pub_caller, "--notify", "done"]);
    assert!(!n_exist.status.success() && !n_missing.status.success() && !n_self.status.success());
    assert_eq!(String::from_utf8_lossy(&n_exist.stderr), String::from_utf8_lossy(&n_missing.stderr));
    assert_eq!(String::from_utf8_lossy(&n_exist.stderr), String::from_utf8_lossy(&n_self.stderr));
}

#[test]
fn parent_e2e_non_owner_events_hide_private_old_parent() {
    let Some(sb) = Sandbox::new("parent-events-acl") else { return };
    sb.aca(&["group", "create", "pub"]);
    sb.aca(&["group", "create", "priv"]);
    sb.aca(&["group", "visibility", "priv", "private"]);

    let priv_lead = sb.aca(&["new", "fake", &sb.proj(), "-g", "priv", "-t", "priv-lead", "--hold"]);
    let pub_lead = sb.aca(&["new", "fake", &sb.proj(), "-g", "pub", "-t", "pub-lead", "--hold"]);
    let pub_w = sb.aca(&["new", "fake", &sb.proj(), "-g", "pub", "-t", "pub-w", "--hold"]);
    let pub_w2 = sb.aca(&["new", "fake", &sb.proj(), "-g", "pub", "-t", "pub-w2", "--hold"]);
    let pub_viewer = sb.aca(&["new", "fake", &sb.proj(), "-g", "pub", "-t", "pub-viewer", "--hold"]);

    // Move pub_w under priv_lead then to pub_lead (event carries from = priv_lead).
    sb.aca(&["parent", &pub_w, &priv_lead]);
    sb.aca(&["parent", &pub_w, &pub_lead]);
    // Public-only reparent for pub_w2.
    sb.aca(&["parent", &pub_w2, &pub_lead]);

    // Owner sees priv_lead in events.
    let owner_ev = sb.aca(&["events", "-n", "100"]);
    assert!(owner_ev.contains(&priv_lead), "{owner_ev}");

    // Non-owner in pub must NOT see priv_lead anywhere in `aca events`, while still seeing pub_w2's event.
    let o = sb.cmd().args(["events", "-n", "100"]).env("ACA_SESSION_ID", &pub_viewer).env("ACA_INVOKED_BY", "agent").output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let non_owner_ev = String::from_utf8_lossy(&o.stdout);
    assert!(!non_owner_ev.contains(&priv_lead), "private old parent leaked in events: {non_owner_ev}");
    assert!(non_owner_ev.contains("session.reparented") && non_owner_ev.contains(&pub_w2), "{non_owner_ev}");
}

#[test]
fn parent_e2e_partial_notify_failure_reports_changed_and_unchanged() {
    let Some(sb) = Sandbox::new("parent-partial-notify") else { return };
    let p = sb.aca(&["new", "fake", &sb.proj(), "-t", "p", "--hold"]);
    let a = sb.aca(&["new", "fake", &sb.proj(), "-t", "a", "--parent", &p, "--hold"]);
    let b = sb.aca(&["new", "fake", &sb.proj(), "-t", "b", "--hold"]);
    let c = sb.aca(&["new", "fake", &sb.proj(), "-t", "c", "--hold"]);

    // Corrupt run files of `a` (parent unchanged) and `b` (parent changed) so set_notify fails on both, while `c` succeeds.
    let run_dir = sb.home.join("state/run");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(run_dir.join(format!("{a}.json")), "{corrupt").unwrap();
    std::fs::write(run_dir.join(format!("{b}.json")), "{corrupt").unwrap();

    let o = sb.run(&["parent", &a, &b, &c, &p, "--notify", "done"]);
    assert!(!o.status.success(), "expected non-zero exit when set_notify fails");
    let stdout = String::from_utf8_lossy(&o.stdout);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(stdout.trim(), format!("{c}\t{p}\tdone"), "stdout={stdout}");
    assert!(stderr.contains(&format!("上层已改、通知未改:{b}")), "stderr={stderr}");
    assert!(stderr.contains(&format!("通知未改:{a}")), "stderr={stderr}");
    // Verify `b` and `c` both had their parent updated in SQLite.
    assert_eq!(sb.aca(&["parent", &c]), format!("{c}\t{p}\tdone"));
    assert_eq!(sb.json(&["parent", &b, "--json"])[0]["parent"], p);
}
