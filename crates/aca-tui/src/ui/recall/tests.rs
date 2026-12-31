use super::*;
use crate::ui::tests::{fixture, keys, mk, press, reader_rows, sessions, tool};

fn entry(id: &str, group: &str, at: u64) -> Entry {
    Entry {
        card: Card {
            id: id.into(),
            title: format!("fix {id}"),
            tool: "codex".into(),
            account: "dev".into(),
            dir: "/src".into(),
            group: group.into(),
            active_at: at,
            history_at: at + 100,
            resumable: true,
            ..Card::default()
        },
        ..Default::default()
    }
}

fn menu() -> Result<Vec<Tool>, String> {
    Ok(vec![
        tool("dev", "codex", "dev", Agent::Codex),
        tool("pro", "codex", "pro", Agent::Codex),
        tool("work", "claude", "work", Agent::Claude),
    ])
}

fn ready() -> App {
    let mut app = fixture().with_tools(menu);
    keys(&mut app, "b");
    app.history.loaded(vec![entry("prior", "work", epoch())], "");
    app
}

#[test]
fn reference_picker_uses_history_and_recent_without_launching_or_editing_sessions() {
    let mut app = fixture();
    app.visits.mark_read("id-跑", 5, &|_| true).unwrap();
    app.insert_to = Some("%7".into());
    keys(&mut app, "b");
    assert!(app.history.page.is_none(), "a repeated prefix shortcut must be harmless");
    keys(&mut app, "B");
    app.history.loaded(vec![entry("prior", "work", epoch())], "");
    assert!(app.history.page.as_ref().unwrap().referencing);
    keys(&mut app, "H;RXcvVdW");
    assert!(app.job.is_none() && app.attach.is_none() && app.clip.is_none() && app.recall.dialog.is_none());
    assert!(!app.history.page.as_ref().unwrap().picking());
    keys(&mut app, "w⏎");
    assert_eq!(app.put.take().unwrap().0, "[aca:id-跑 跑] (aca output 'id-跑' --recent)");
    keys(&mut app, "b⏎");
    assert_eq!(app.put.take().unwrap().0, "[aca:prior fix prior] (aca output 'prior' --recent)");
    assert!(app.job.is_none() && app.attach.is_none());
    assert_eq!(app.insert_to.as_deref(), Some("%7"));
}

#[test]
fn reference_picker_carries_search_to_other_groups_and_returns_to_the_recipient() {
    let mut app = fixture();
    let target = app.current().unwrap().name.clone();
    app.insert_back = Some((target.clone(), "target".into()));
    app.insert_to = Some("%7".into());
    keys(&mut app, "/prior⇥");
    app.history.loaded(vec![entry("prior", "project/api", epoch()), entry("other", "project/b", epoch())], "prior");
    let page = app.history.page.as_ref().unwrap();
    assert_eq!(page.finder.mode, Source::Search);
    assert_eq!(page.query, "prior");
    keys(&mut app, "Fproject api⏎⏎");
    assert_eq!(app.put.take().unwrap().0, "[aca:prior fix prior] (aca output 'prior' --recent)");
    assert!(app.job.is_none() && app.attach.is_none());
    app.end_insert();
    assert_eq!(app.current().unwrap().name, target);
    assert!(app.history.page.is_none() && app.filter.is_empty() && app.insert_to.is_none());
}

#[test]
fn recent_follows_visits_to_open_sessions_across_groups() {
    let mut v = sessions();
    v.push(mk("stopped", "lab/api", State::Stopped, 100));
    let i = v.iter().position(|s| s.title == "跑").unwrap();
    v[i].account = "team".into();
    v[i].recall.prompt = "fix the renderer".into();
    let mut app = App::new(String::new(), v.clone());
    app.visits.mark_read("id-跑", 5, &|_| true).unwrap();
    app.visits.mark_read("id-闲", 7, &|_| true).unwrap();
    app.visits.mark_read("id-stopped", 10, &|_| true).unwrap();
    app.set_group(Some("fun".into()));
    keys(&mut app, "w");
    assert!(app.history.pending.is_none(), "recent must not start history indexing");
    let ids = |a: &App| a.history.page.as_ref().unwrap().rows.iter().map(|e| e.card.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&app), ["id-闲", "id-跑"]);
    v[i].active_at = epoch() + 60;
    app.set_sessions(v);
    assert_eq!(ids(&app), ["id-闲", "id-跑"]);
    let rendered = reader_rows(&mut app, 150, 30).join("\n");
    assert!(!rendered.contains("●运行") && !rendered.contains("○空闲") && !rendered.contains("已停"), "{rendered}");
    keys(&mut app, "/work team claude render⏎");
    assert_eq!(ids(&app), ["id-跑"]);
    let screen = reader_rows(&mut app, 150, 30).join("\n");
    for need in ["@team", "work", "Claude", "fix the renderer", "最近"] {
        assert!(screen.contains(need), "{need}: {screen}")
    }
    keys(&mut app, "W");
    assert_eq!(app.group.as_deref(), Some("work"));
    assert_eq!(app.current().unwrap().title, "跑");
    assert!(app.job.is_none() && app.attach.is_none());
    keys(&mut app, "⎋");
    assert_eq!(app.group.as_deref(), Some("fun"));
    assert_eq!(ids(&app), ["id-跑"]);
    keys(&mut app, "⏎");
    assert_eq!(app.attach.as_deref(), Some("跑"));
}

#[test]
fn stopping_and_restarting_moves_one_registration_between_recent_and_history() {
    let mut rows = sessions();
    let i = rows.iter().position(|s| s.title == "跑").unwrap();
    let mut app = App::new(String::new(), rows.clone());
    app.visits.mark_read("id-跑", 5, &|_| true).unwrap();
    keys(&mut app, "w");
    let count = |a: &App| a.history.count(a.in_group(None));
    assert_eq!(count(&app), 0);
    for state in [State::Ask, State::Idle, State::Unread, State::Error, State::Running] {
        rows[i].state = state;
        app.set_sessions(rows.clone());
        assert_eq!(app.history.current().unwrap().card.id, "id-跑");
    }
    for state in [State::Dead, State::Stopped, State::Crashed, State::Exited] {
        rows[i].state = state;
        app.set_sessions(rows.clone());
        assert!(app.history.current().is_none());
        assert!(app.view.iter().any(|&k| app.all[k].deck_id == "id-跑"));
        assert!(!in_scope(Scope::Open, &app.all[i]));
        assert_eq!(count(&app), 1);
    }
    keys(&mut app, "b");
    assert_eq!(app.history.current().unwrap().card.id, "id-跑");
    let mut indexed = entry("id-跑", "work", epoch());
    indexed.card.history_at = 0;
    app.history.loaded(vec![indexed], "");
    assert_eq!(app.history.page.as_ref().unwrap().rows.len(), 1);
    assert_eq!(app.history.current().unwrap().card.title, "fix id-跑");
    keys(&mut app, "/fix⏎");
    rows[i].state = State::Idle;
    app.set_sessions(rows);
    assert_eq!(count(&app), 0);
    assert!(app.history.current().is_none());
    keys(&mut app, "0w");
    assert_eq!(app.history.current().unwrap().card.id, "id-跑");
}

#[test]
fn many_groups_can_be_matched_by_path_and_filtered_before_switching_pages() {
    let mut app = ready();
    let rows = (0..400).map(|n| entry(&n.to_string(), &format!("platform/p{n}/api"), n + 1)).collect();
    app.history.loaded(rows, "");
    keys(&mut app, "Fapi p278⏎");
    let p = app.history.page.as_ref().unwrap();
    assert_eq!((p.rows.len(), p.rows[p.at].card.id.as_str()), (1, "278"));
    keys(&mut app, "ha/fix⏎w");
    let p = app.history.page.as_ref().unwrap();
    assert!(p.rows.is_empty());
    assert_eq!(p.filter.group.as_deref(), Some("platform/p278/api"));
    keys(&mut app, "b");
    assert_eq!(app.history.current().unwrap().card.id, "278");
    keys(&mut app, "0F⇥");
    press(&mut app, KeyCode::End);
    let screen = reader_rows(&mut app, 83, 21).join("\n");
    assert!(screen.contains("p99/api"), "{screen}");
    keys(&mut app, "⎋1");
    assert_eq!(app.history.current().unwrap().card.id, "399");
    press(&mut app, KeyCode::Backspace);
    assert_eq!(app.history.page.as_ref().unwrap().rows.len(), 400);
}

#[test]
fn start_rehome_and_new_harness_bind_only_to_the_history_id() {
    let mut app = ready();
    keys(&mut app, ";R");
    assert!(app.job.is_none());
    keys(&mut app, "⏎");
    let job = app.take_job().unwrap();
    assert!(matches!(&job, Job::Start{id,..} if id=="prior"));
    app.job_done(&job, Outcome::Done(String::new()), sessions());
    assert!(app.history.page.is_some() && app.attach.is_none());
    let mut app = ready();
    keys(&mut app, "X⏎");
    assert!(matches!(&app.job, Some(Job::Rehome{t,to,..}) if t.id=="prior" && to=="codex:pro"));
    let mut app = ready();
    keys(&mut app, "He先看测试⏎⏎");
    let new = app.create.as_ref().unwrap();
    assert_eq!((new.spec().as_str(), new.dir.as_str(), new.group.as_str()), ("claude:work", "/src", "work"));
    let draft = &app.recall.draft.as_ref().unwrap().1;
    assert!(draft.contains("[aca:prior fix prior]") && draft.ends_with("先看测试"));
    assert!(app.job.is_none() && app.attach.is_none());
}

#[test]
fn reference_appends_to_a_matching_live_draft_and_never_sends() {
    let mut app = ready();
    app.notes.set("id-闲", "keep").unwrap();
    keys(&mut app, "c/work 闲⏎");
    let draft = app.notes.get("id-闲").unwrap();
    assert!(draft.starts_with("keep\n") && draft.contains("[aca:prior fix prior]"), "{draft}");
    assert!(app.job.is_none() && app.attach.is_none() && app.put.is_none());
    keys(&mut app, "cb");
    assert!(matches!(app.clip, Some(Clip::Ref { .. })));
}

#[test]
fn a_refresh_between_launch_and_confirmation_cannot_retarget_the_command() {
    let mut app = ready();
    keys(&mut app, "X");
    app.history.loaded(vec![entry("different", "work", epoch())], "");
    keys(&mut app, "⏎");
    assert!(app.job.is_none() && app.create.is_none());
}

#[test]
fn search_deduplicates_stopped_rows_and_exposes_the_same_actions() {
    let mut app = fixture();
    keys(&mut app, "/闲⏎");
    let mut past = entry("id-闲", "work", epoch());
    past.card.history_at = 0;
    app.history.loaded(vec![past], "闲");
    app.rebuild();
    assert!(app.history.hits.is_empty());
    keys(&mut app, ";R⏎");
    assert!(matches!(app.job,Some(Job::Restart{ref t,..}) if t.id=="id-闲"));
}

#[test]
fn date_headers_and_multiline_rows_share_the_mouse_map() {
    let mut app = ready();
    let now = epoch();
    let rows = [0, 1, 4, 10].into_iter().map(|days| entry(&days.to_string(), "lab", now - days * 86_400)).collect();
    app.history.loaded(rows, "");
    let screen = reader_rows(&mut app, 146, 32).join("\n");
    for title in ["今天", "昨天", "2–6 天前", "更早"] {
        assert!(screen.contains(title), "{screen}")
    }
    let p = app.history.page.as_mut().unwrap();
    let first = p.list_area.y;
    assert!(!p.click_at(p.list_area.x, first));
    assert!(p.click_at(p.list_area.x, first + 5));
    assert_eq!(p.rows[p.at].card.id, "1");
    keys(&mut app, "L");
    for (w, h) in [(45, 18), (100, 24), (160, 50)] {
        let rendered = reader_rows(&mut app, w, h);
        assert!(rendered.iter().all(|line| line.width() <= w as usize));
        let p = app.history.page.as_ref().unwrap();
        assert!(p.finder.lines.contains(&Some(p.at)));
    }
}

#[test]
fn successful_reply_and_visit_count_but_read_toggle_and_failed_reply_do_not() {
    let mut app = fixture();
    let send = Job::Send {
        t: Target { id: "id-跑".into(), name: "跑".into(), title: "跑".into(), profile: "default".into() },
        text: "ok".into(),
        pane: String::new(),
        key: "id-跑".into(),
    };
    app.job_done(&send, Outcome::Failed("offline".into()), sessions());
    app.reads.mark_read("id-问", 777, &|_| true).unwrap();
    keys(&mut app, "w");
    assert!(app.history.current().is_none());
    app.job_done(&send, Outcome::Done(String::new()), sessions());
    assert_eq!(app.history.current().unwrap().card.id, "id-跑");
    keys(&mut app, "w");
    app.mark_seen("闲");
    keys(&mut app, "w");
    assert_eq!(app.history.page.as_ref().unwrap().rows.len(), 2);
}

#[test]
fn signed_out_destination_is_blocked_before_rehome() {
    let mut app = ready();
    app.rehome_ask = |_, _| crate::accounts::Login::Out;
    keys(&mut app, "X⏎");
    assert!(app.job.is_none());
    assert!(app.msg.as_ref().is_some_and(|(s, _)| s.contains("未登录")));
}

#[test]
fn account_changes_from_restart_also_check_the_destination_login() {
    let mut app = ready();
    app.rehome_ask = |_, _| crate::accounts::Login::Out;
    keys(&mut app, "R");
    assert!(app.tool_logins_at.is_none());
    keys(&mut app, "j⏎");
    assert!(app.job.is_none());
    assert!(app.msg.as_ref().is_some_and(|(s, _)| s.contains("未登录")));
}

#[test]
fn recent_and_reference_targets_stay_inside_the_workspace() {
    let mut app = fixture();
    app.spaces.set("id-闲", Some(spaces::HIDDEN));
    app.set_sessions(sessions());
    app.visits.mark_read("id-闲", 15, &|_| true).unwrap();
    keys(&mut app, "w");
    assert!(app.history.current().is_none());
    keys(&mut app, "b");
    app.history.loaded(vec![entry("prior", "work", epoch())], "");
    keys(&mut app, "c/闲⏎");
    assert!(app.notes.get("id-闲").is_none());
    keys(&mut app, "⎋Shw");
    assert_eq!(app.history.current().unwrap().card.id, "id-闲");
}

#[test]
fn locating_an_older_group_does_not_start_a_session_or_lose_the_result() {
    let mut app = ready();
    keys(&mut app, "/fix⏎W");
    assert_eq!(app.group.as_deref(), Some("work"));
    assert!(app.attach.is_none() && app.start.is_none() && app.job.is_none());
    keys(&mut app, "⎋");
    assert_eq!(app.history.current().unwrap().card.id, "prior");
    assert_eq!(app.history.page.as_ref().unwrap().query, "fix");
}

#[test]
fn locating_a_stopped_session_opens_only_its_groups_open_rows() {
    let mut rows = sessions();
    rows.push(mk("old", "work", State::Stopped, 10));
    let mut app = App::new(String::new(), rows);
    crate::ui::tests::to_scope(&mut app, Scope::Open);
    keys(&mut app, "bW");
    assert_eq!(app.group.as_deref(), Some("work"));
    assert!(app.status.is_none() && app.scope == Scope::All);
    assert_eq!(app.current().unwrap().title, "old");
    keys(&mut app, "⎋");
    assert_eq!(app.scope, Scope::Open);
    assert_eq!(app.history.current().unwrap().card.id, "id-old");
}

#[test]
fn switching_between_recent_and_history_reuses_an_inflight_request() {
    let mut app = fixture();
    keys(&mut app, "b");
    let request = app.history.pending.take().unwrap();
    keys(&mut app, "wb");
    assert_eq!(app.history.generation, request.generation);
    assert!(app.history.pending.is_none());
    app.history_done(request, Ok(history::Data::Cards(vec![entry("prior", "work", epoch())])));
    assert_eq!(app.history.current().unwrap().card.id, "prior");
}

#[test]
fn tab_promotes_a_main_search_to_a_filterable_global_result() {
    let mut app = fixture();
    app.set_group(Some("fun".into()));
    keys(&mut app, "/闲⇥");
    let mut stopped = entry("extra", "project/api", epoch());
    stopped.card.title = "闲置任务".into();
    app.history.loaded(vec![stopped], "闲");
    let p = app.history.page.as_ref().unwrap();
    assert_eq!(p.finder.mode, Source::Search);
    assert_eq!(p.rows.len(), 2);
    keys(&mut app, "Fproject api⏎");
    assert_eq!(app.history.current().unwrap().card.id, "extra");
    keys(&mut app, ";R⏎");
    assert!(matches!(app.job, Some(Job::Start {ref id,..}) if id=="extra"));
}

#[test]
fn batched_updates_keep_the_cursor_and_reject_stale_or_removed_rows() {
    let mut app = ready();
    let rows = vec![entry("first", "work", 40), entry("second", "work", 20)];
    let ids = vec!["first".to_string(), "second".to_string()];
    app.history.peeked(rows.clone(), ids, Default::default(), "fix");
    keys(&mut app, "/fix⏎jv⎋");
    assert_eq!(app.history.current().unwrap().card.id, "second");
    let request = history::Request::cards(app.history.generation, None, false);
    let batch = || {
        history::Data::Patches(vec![
            ("first".into(), Some(entry("first", "work", 30))),
            ("second".into(), Some(entry("second", "work", 60))),
        ])
    };
    app.history_done(history::Request::cards(request.generation + 1, None, false), Ok(batch()));
    assert_eq!(app.history.indexing.len(), 2);
    app.history_done(request.clone(), Ok(batch()));
    assert!(app.history.indexing.is_empty());
    assert_eq!(app.history.current().unwrap().card.id, "second");
    let page = app.history.page.as_ref().unwrap();
    assert_eq!(page.at, 0);
    assert_eq!(page.chosen(), ["second"]);
    app.history.removed("first");
    app.history_done(request.clone(), Ok(batch()));
    app.history_done(request, Ok(history::Data::Done));
    assert_eq!(app.history.entries.len(), 1);
    assert_eq!(app.history.page.as_ref().unwrap().rows.len(), 1);
}

#[test]
fn a_live_row_shadows_a_matching_old_card_before_incremental_filtering() {
    let mut app = fixture();
    let mut past = entry("id-跑", "work", epoch());
    past.card.title = "obsolete private text".into();
    app.history.loaded(vec![past], "");
    app.open_history();
    app.switch_source(Source::Search);
    keys(&mut app, "/obsolete⏎");
    assert!(app.history.page.as_ref().unwrap().rows.is_empty());
    keys(&mut app, "0/跑⏎");
    assert_eq!(app.history.current().unwrap().card.id, "id-跑");
}

#[test]
fn narrowing_uses_all_matches_even_after_the_main_list_hid_one() {
    let mut h = history::History::default();
    h.loaded(vec![entry("alpha", "work", 1), entry("beta", "work", 2)], "f");
    h.hits.retain(|e| e.card.id != "alpha");
    h.filter("fix alp");
    assert_eq!(h.hits.len(), 1);
    assert_eq!(h.hits[0].card.id, "alpha");
}

#[test]
fn dormant_default_view_locate_jumps_to_stopped_row_and_all_stopped_group() {
    let mut dormant = mk("dorm", "quiet", State::Stopped, 5 * 86_400);
    dormant.idle_stopped = 1;
    let mut rows = sessions();
    rows.push(dormant);
    let mut app = App::new(String::new(), rows);
    crate::ui::tests::to_scope(&mut app, Scope::Open);
    // Group `quiet` has only a stopped/dormant row; W from History locates it in Scope::All.
    keys(&mut app, "b");
    let req = app.history.pending.take().unwrap();
    app.history_done(req, Ok(history::Data::Cards(vec![entry("id-dorm", "quiet", epoch())])));
    keys(&mut app, "W");
    assert_eq!(app.group.as_deref(), Some("quiet"));
    assert_eq!(app.scope, Scope::All);
    assert_eq!(app.current().unwrap().title, "dorm");
    // Esc returns to History and restores the prior Scope::Open.
    keys(&mut app, "⎋");
    assert_eq!(app.scope, Scope::Open);
    assert_eq!(app.history.current().unwrap().card.id, "id-dorm");
}
