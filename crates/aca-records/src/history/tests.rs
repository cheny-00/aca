use super::*;
use std::collections::HashMap;
use std::fs::{self, File, FileTimes};
use std::ops::ControlFlow;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use aca_core::acl::Visibility;
use aca_core::config::{Config, Tool};
use aca_core::store::{Session, Store, Task};
use aca_core::{paths, runtime};
use serde_json::json;

use crate::{agent::Agent, dialog};

// HOME is part of Antigravity's record path. Change it only in a child with its own registry.
fn isolated() -> bool {
    if std::env::var_os("ACA_TEST_HISTORY_CARDS").is_some() {
        return false;
    }
    let root = std::env::temp_dir().join(format!("aca-cards-{}", paths::short_id()));
    fs::create_dir(&root).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap(), "--test-threads=1", "--nocapture"])
        .env("ACA_TEST_HISTORY_CARDS", "1")
        .env("HOME", &root)
        .env("ACA_HOME", &root)
        .env("ACA_TMUX_SOCKET", root.file_name().unwrap())
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .output()
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    true
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn cache(id: &str) -> PathBuf {
    paths::state_dir().join("history").join(format!("{id}.json"))
}

fn register(st: &Store, id: &str, tool: &str, group: &str) -> Session {
    let dir = paths::home().join("project");
    fs::create_dir_all(&dir).unwrap();
    let s = Session {
        id: id.into(),
        title: id.into(),
        tool: tool.into(),
        group: group.into(),
        dir: dir.display().to_string(),
        conv: format!("conv-{id}"),
        created: 1,
        history: 3,
        ..Default::default()
    };
    st.insert(&s).unwrap();
    s
}

fn log(s: &Session) -> PathBuf {
    let home = paths::home();
    match s.tool.as_str() {
        "claude" => home.join(format!(".claude/projects/proj/{}.jsonl", s.conv)),
        "codex" => home.join(format!(".codex/sessions/2026/01/01/rollout-now-{}.jsonl", s.conv)),
        "agy" => home.join(format!(".gemini/antigravity-cli/brain/{}/.system_generated/logs/transcript_full.jsonl", s.conv)),
        _ => home.join(format!("{}.jsonl", s.conv)),
    }
}

fn point_at(s: &Session, path: &Path) {
    runtime::try_update(&s.id, |r| {
        r.ts = 7;
        r.last_active = 7;
        r.prompt = "runtime question".into();
        r.last = "runtime answer".into();
        r.transcript = path.display().to_string();
    })
    .unwrap();
}

fn full(st: &Store, text: &str) -> Vec<Hit> {
    let q = Query { text, scope: Scope::History, group: None, full: true, limit: None };
    search(st, &Config::default(), &q, &HashMap::new()).unwrap()
}

fn card(st: &Store, id: &str) -> Card {
    refresh_card(st, &Config::default(), id).unwrap().unwrap()
}

#[test]
fn harnesses_extract_only_supported_facts_and_full_search_reads_dialog_text() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    let mut cfg = Config::default();
    cfg.tools.insert("toy".into(), Tool { cmd: vec!["toy".into()], resume: vec!["--resume".into()], ..Default::default() });
    for tool in ["claude", "codex", "agy", "pi", "opencode", "shell", "toy"] {
        let s = register(&st, tool, tool, "team");
        let path = log(&s);
        let body = match tool {
            "claude" => vec![
                json!({"type":"user","sessionId":s.conv,"cwd":s.dir,"message":{"content":"first"}}),
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"thinking aloud"},{"type":"tool_use","name":"secret-tool"}]}}),
                json!({"type":"user","toolUseResult":{"filePath":"src/app.rs"},"message":{"content":[{"type":"tool_result","content":"tool noise"}]}}),
                json!({"type":"user","toolUseResult":{"bashEditDiff":{"changedFiles":["src/app.rs"]}}}),
                json!({"type":"user","isCompactSummary":true,"message":{"content":"compacted history"}}),
                json!({"type":"user","message":{"content":"second\n登录卡顿"}}),
                json!({"type":"assistant","message":{"content":"last"}}),
            ],
            "codex" => vec![
                json!({"type":"session_meta","payload":{"id":s.conv,"cwd":s.dir}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"first"}]}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"thinking aloud"}]}}),
                json!({"type":"event_msg","payload":{"type":"patch_apply_end","success":true,"changes":{"src/app.rs":{"type":"update"}}}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"second\n登录卡顿"}]}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"last"}]}}),
            ],
            "agy" => vec![
                json!({"type":"USER_INPUT","content":"<USER_REQUEST>first</USER_REQUEST>"}),
                json!({"type":"PLANNER_RESPONSE","content":"thinking aloud","thinking":"secret-tool"}),
                json!({"type":"USER_INPUT","content":"second\n登录卡顿"}),
                json!({"type":"PLANNER_RESPONSE","content":"last"}),
            ],
            _ => vec![json!({"type":"user","message":{"content":"secret-tool"}})],
        };
        write(&path, &body.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"));
        point_at(&s, &path);
        if matches!(tool, "claude" | "codex" | "agy") {
            let recent = dialog::turns(&cfg, &s, 1).unwrap();
            assert!(recent.contains("登录卡顿") && !recent.contains("thinking aloud"));
            dialog::text_file(&cfg, &s).unwrap();
            let saved = paths::state_dir().join("ui/handoff").join(format!("{}.md", s.conv));
            assert!(fs::read_to_string(saved).unwrap().contains("thinking aloud"));
        }
        if tool == "claude" {
            let folded = dialog::turns_view(&cfg, &s, 2, true).unwrap();
            let key = folded.lines().find_map(|line| line.split_once(" --summary ").map(|(_, key)| key)).unwrap();
            assert_eq!(dialog::summary(&cfg, &s, key).unwrap(), "compacted history");
            assert!(full(&st, "compacted").is_empty());
        }
        let c = refresh_card(&st, &cfg, tool).unwrap().unwrap();
        assert_eq!(c.resumable, !matches!(tool, "shell" | "toy"), "{tool}");
        let expected = match tool {
            "pi" | "opencode" => (0, "runtime question", "runtime answer"),
            "shell" | "toy" => (0, "", ""),
            _ => (2, "first", "last"),
        };
        assert_eq!((c.turn_count, c.first_prompt.as_str(), c.last_reply.as_str()), expected, "{tool}");
        if matches!(tool, "claude" | "codex") {
            assert_eq!(c.files, ["src/app.rs"]);
        } else {
            assert!(c.files.is_empty());
        }
    }
    let hits = full(&st, "登 卡顿");
    assert_eq!(hits.iter().map(|h| h.card.id.as_str()).collect::<Vec<_>>(), ["agy", "claude", "codex"]);
    for h in hits {
        assert_eq!(h.matched_fields, ["transcript"]);
        assert_eq!(h.full_turn, Some(2));
        assert_eq!(h.snippet, "second 登录卡顿");
    }
    let replies = full(&st, "ALOuD");
    assert_eq!(replies.len(), 3);
    assert!(replies.iter().all(|h| h.full_turn == Some(1)));
    assert_eq!(full(&st, "src/APP 登录").len(), 2);
    for word in ["role", "type", "tool_use", "secret-tool", "noise", "\\n", "sessionId", "USER_REQUEST"] {
        assert!(full(&st, word).is_empty(), "{word}");
    }
}

#[test]
fn streaming_stops_before_a_broken_tail_and_merges_adjacent_blocks() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    let s = register(&st, "short", "claude", "");
    let path = log(&s);
    write(
        &path,
        r#"{"type":"user","message":{"content":"one"}}
{"type":"user","message":{"content":"continued"}}
{"type":"assistant","message":{"content":"a"}}
{"type":"assistant","message":{"content":"b"}}
{"type":"user","message":{"content":"two"}}
broken"#,
    );
    let mut seen = 0;
    dialog::stream_turns(&path, Agent::Claude, |t| {
        seen += 1;
        assert_eq!((t.number, t.prompt.as_str(), t.reply.as_str()), (1, "one\n\ncontinued", "a\n\nb"));
        ControlFlow::Break(())
    })
    .unwrap();
    assert_eq!(seen, 1);
    assert!(dialog::stream_turns(&path, Agent::Claude, |_| ControlFlow::Continue(())).is_err());
    point_at(&s, &path);
    let c = card(&st, &s.id);
    assert_eq!((c.turn_count, c.first_prompt.as_str()), (0, "runtime question"));
    assert!(full(&st, "continued").is_empty());
}

#[test]
fn fingerprint_reuses_and_invalidates_cards_and_rebuilds_from_sources() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    let s = register(&st, "cache", "claude", "one");
    let path = log(&s);
    let mut lines = vec![json!({"type":"user","cwd":s.dir,"sessionId":s.conv,"message":{"content":"汉".repeat(300)}}).to_string()];
    for i in 0..15 {
        lines.push(json!({"type":"user","toolUseResult":{"filePath":format!("/r/{i}")}}).to_string());
    }
    lines.push(json!({"type":"assistant","message":{"content":"字".repeat(340)}}).to_string());
    write(&path, &lines.join("\n"));
    point_at(&s, &path);
    let original = card(&st, &s.id);
    assert_eq!(original.version, 1);
    assert_eq!(original.first_prompt.chars().count(), 240);
    assert_eq!(original.last_reply.chars().count(), 320);
    assert_eq!(original.files.len(), 12);
    assert_eq!(original.files[0], "/r/3");
    let cached = cache(&s.id);
    let mut marked = original.clone();
    marked.updated_at = 17;
    write(&cached, &serde_json::to_string(&marked).unwrap());
    assert_eq!(card(&st, &s.id), marked);
    for field in ["conv", "account", "dir", "title", "group", "history_at", "transcript_mtime", "transcript_len", "runtime_ts", "version"] {
        let mut stale = serde_json::to_value(&marked).unwrap();
        let value = if field == "version" { &mut stale["version"] } else { &mut stale["fingerprint"][field] };
        *value = if value.is_string() { json!("stale") } else { json!(99) };
        write(&cached, &stale.to_string());
        assert_ne!(card(&st, &s.id).updated_at, 17, "{field}");
    }
    fs::remove_dir_all(cached.parent().unwrap()).unwrap();
    let rebuilt = list(&st, &Config::default(), Scope::History, None, None, &HashMap::new()).unwrap().remove(0).card;
    assert_eq!(rebuilt, Card { updated_at: rebuilt.updated_at, ..original.clone() });
    assert!(cached.exists() && path.exists());
    let mtime = UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
    let changed = card(&st, &s.id);
    assert_ne!(changed.fingerprint.transcript_mtime, original.fingerprint.transcript_mtime);
    lines.push(json!({"type":"user","message":{"content":"new turn"}}).to_string());
    write(&path, &lines.join("\n"));
    File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
    let appended = card(&st, &s.id);
    assert_eq!(appended.turn_count, 2);
    assert_ne!(appended.fingerprint.transcript_len, changed.fingerprint.transcript_len);
    st.set_title(&s.id, "renamed", true).unwrap();
    st.set_group(&s.id, "two").unwrap();
    st.set_history(&s.id, 55).unwrap();
    runtime::try_update(&s.id, |r| {
        r.ts = 8;
        r.last_active = 8;
        r.conv = "other".into();
    })
    .unwrap();
    let c = card(&st, &s.id);
    assert_eq!(
        (c.title.as_str(), c.group.as_str(), c.history_at, c.active_at, c.conv.as_str(), c.turn_count),
        ("renamed", "two", 55, 8, "other", 0)
    );
}

#[test]
fn rejects_foreign_wrong_project_and_escaping_records_even_after_a_cache_hit() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    for tool in ["claude", "codex", "agy"] {
        let s = register(&st, tool, tool, "team");
        let path = log(&s);
        let outside = paths::home().join("other-account").join(path.file_name().unwrap());
        let body = match tool {
            "agy" => json!({"type":"USER_INPUT","content":"protected"}).to_string(),
            "codex" => format!(
                "{}\n{}",
                json!({"type":"session_meta","payload":{"id":s.conv,"cwd":s.dir}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"text":"protected"}]}})
            ),
            _ => json!({"type":"user","sessionId":s.conv,"cwd":s.dir,"message":{"content":"protected"}}).to_string(),
        };
        write(&path, &body);
        point_at(&s, &path);
        let warm = card(&st, tool);
        assert_eq!(warm.first_prompt, "protected");
        assert_eq!(card(&st, tool), warm);
        let denied = || {
            let c = card(&st, tool);
            assert_eq!((c.turn_count, c.first_prompt.as_str(), c.last_reply.as_str()), (0, "runtime question", "runtime answer"));
            assert!(full(&st, "protected").is_empty());
        };
        st.set_account(tool, tool, "unknown-account").unwrap();
        denied();
        st.set_account(tool, tool, "").unwrap();
        runtime::try_update(tool, |r| r.conv = "../bad".into()).unwrap();
        denied();
        runtime::try_update(tool, |r| r.conv.clear()).unwrap();
        write(&outside, &body);
        point_at(&s, &outside);
        assert!(dialog::turns(&Config::default(), &s, 1).unwrap().contains("protected"));
        denied();
        point_at(&s, &path);
        fs::remove_file(&path).unwrap();
        symlink(&outside, &path).unwrap();
        denied();
        fs::remove_file(&path).unwrap();
        denied();
        if tool != "agy" {
            write(&path, &body.replace(&s.conv, "different-id"));
            denied();
            write(&path, &body.replace(&s.dir, "/another-project"));
            denied();
        }
        write(&path, &body);
        fs::remove_dir(&s.dir).unwrap();
        denied();
        fs::remove_file(&path).unwrap();
    }
    for id in ["../bad", "/tmp/bad", ".", "a\\b", ""] {
        assert!(remove_card(id).is_err());
        assert!(refresh_card(&st, &Config::default(), id).is_err());
    }
}

#[test]
fn caller_supplements_and_visibility_never_cross_the_disk_boundary() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    let cfg = Config::default();
    register(&st, "visible", "shell", "public");
    register(&st, "hidden", "shell", "private");
    register(&st, "viewer", "shell", "public");
    register(&st, "archived", "shell", "public");
    st.set_history("viewer", 0).unwrap();
    st.set_history("archived", 0).unwrap();
    st.set_archived("archived", 2).unwrap();
    st.group_set_visibility("private", Visibility::Private).unwrap();
    for (n, group, title) in [(8, "private", "restricted task"), (9, "public", "shared task")] {
        let task = Task { n, title: title.into(), group: group.into(), session: "visible".into(), ..Default::default() };
        assert!(st.task_put(&task).unwrap());
    }
    let notes = HashMap::from([("visible".into(), "owner memo".into())]);
    let owner = list(&st, &cfg, Scope::History, Some("public"), None, &notes).unwrap();
    assert_eq!(owner.len(), 1);
    assert_eq!(owner[0].tasks, ["#8 restricted task", "#9 shared task"]);
    assert_eq!(owner[0].note, "owner memo");
    assert!(!cache("hidden").exists());
    let raw = fs::read_to_string(cache("visible")).unwrap();
    for private in ["owner memo", "restricted task", "shared task", "\"note\"", "\"tasks\""] {
        assert!(!raw.contains(private));
    }

    let viewer = Store::open().unwrap().scoped_to_session("viewer").unwrap();
    let notes = HashMap::from([("visible".into(), "viewer memo".into()), ("hidden".into(), "hidden memo".into())]);
    let hidden = cache("hidden");
    write(&hidden, "unread");
    File::open(&hidden).unwrap().set_times(FileTimes::new().set_accessed(UNIX_EPOCH + Duration::from_secs(100))).unwrap();
    let access = hidden.metadata().unwrap().accessed().unwrap();
    let visible = list(&viewer, &cfg, Scope::History, None, None, &notes).unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].tasks, ["#9 shared task"]);
    assert_eq!(search_loaded(&visible, "#9", None)[0].matched_fields, ["tasks"]);
    assert_eq!(visible[0].note, "viewer memo");
    let query =
        |text| search(&viewer, &cfg, &Query { text, group: None, scope: Scope::MainAndHistory, full: true, limit: None }, &notes).unwrap();
    assert_eq!(query("").len(), 2);
    assert_eq!(query("#9")[0].card.id, "visible");
    for text in ["#8", "restricted", "owner", "hidden", "archived"] {
        assert!(query(text).is_empty());
    }
    assert_eq!(query("ShArEd memo")[0].matched_fields, ["tasks", "note"]);
    let limited = Query { text: "hidden", group: None, scope: Scope::MainAndHistory, full: true, limit: Some(1) };
    assert!(search(&viewer, &cfg, &limited, &notes).unwrap().is_empty());
    let shared = Query { text: "shared memo", ..limited };
    assert_eq!(search(&viewer, &cfg, &shared, &notes).unwrap(), query("shared memo"));
    assert!(refresh_card(&viewer, &cfg, "hidden").unwrap().is_none());
    assert!(!hidden.with_extension("lock").exists());
    assert_eq!(hidden.metadata().unwrap().accessed().unwrap(), access);
    assert_eq!(fs::read_to_string(hidden).unwrap(), "unread");
    assert_eq!(fs::read_to_string(cache("visible")).unwrap(), raw);
    assert!(!cache("archived").exists());

    write(&cache("archived"), "retained");
    write(&cache("orphan"), "gone");
    assert_eq!(prune_orphans(&viewer).unwrap(), 0);
    assert!(cache("orphan").exists());
    assert_eq!(prune_orphans(&st).unwrap(), 1);
    assert!(!cache("orphan").exists());
    for id in ["visible", "hidden", "viewer", "archived"] {
        assert!(cache(id).exists());
    }
    st.set_group("viewer", "another").unwrap();
    assert!(search(&viewer, &cfg, &shared, &notes).is_err());
}

#[test]
fn delayed_refresh_cannot_recreate_a_dropped_or_replaced_registration() {
    if isolated() {
        return;
    }
    let st = Store::open().unwrap();
    for id in ["gone", "renamed"] {
        let s = register(&st, id, "shell", "public");
        card(&st, id);
        let (resume, waiting) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let store = Store::open().unwrap();
            waiting.recv().unwrap();
            card::load(&store, &Config::default(), &s, false).unwrap()
        });
        if id == "gone" {
            st.remove(id).unwrap();
        } else {
            st.set_title(id, "new registration", true).unwrap();
        }
        remove_card(id).unwrap();
        resume.send(()).unwrap();
        assert!(worker.join().unwrap().is_none());
        assert!(!cache(id).exists());
    }
}

#[test]
fn head_in_a_repository_and_a_worktree_needs_no_git_process() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    let s = register(&st, "main", "shell", "");
    let git = Path::new(&s.dir).join(".git");
    write(&git.join("HEAD"), "ref: refs/heads/feature/test\n");
    assert_eq!(card(&st, "main").branch, "feature/test");
    let mut w = s;
    w.id = "work".into();
    w.dir = paths::home().join("checkout").display().to_string();
    st.insert(&w).unwrap();
    write(&git.join("worktrees/link/HEAD"), "ref: refs/heads/another\n");
    write(&Path::new(&w.dir).join(".git"), "gitdir: ../project/.git/worktrees/link\n");
    assert_eq!(card(&st, "work").branch, "another");
}

#[test]
fn loaded_search_ranks_fields_recency_and_id_and_requires_every_term() {
    let entry = |id: &str| Entry { card: Card { id: id.into(), ..Card::default() }, ..Default::default() };
    let text = "登录卡顿 src/Foo.rs::get";
    let mut rows: Vec<_> = ["z", "y", "x", "w", "v", "u", "t", "s", "r"].into_iter().map(entry).collect();
    rows[0].card.title = text.into();
    rows[1].card.files.push(text.into());
    rows[1].card.history_at = 20;
    rows[2].card.branch = text.into();
    rows[2].card.active_at = 30;
    rows[3].card.dir = text.into();
    rows[4].card.group = text.into();
    rows[5].tasks.push(text.into());
    rows[6].note = text.into();
    rows[7].card.first_prompt = text.into();
    rows[8].card.last_reply = text.into();
    let hits = search_loaded(&rows, "登", None);
    assert_eq!(
        hits.iter().map(|h| (h.card.id.as_str(), h.score)).collect::<Vec<_>>(),
        [("z", 10), ("x", 6), ("y", 6), ("w", 6), ("t", 5), ("u", 5), ("v", 5), ("s", 4), ("r", 2)]
    );
    assert_eq!(search_loaded(&rows, "登录  卡顿\tSRC/foo.RS::get", Some(2)).len(), 2);
    assert!(search_loaded(&rows, "登录 另一词", None).is_empty());
    rows[0].note = "另一词".into();
    let hits = search_loaded(&rows, "另一词   卡顿", None);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].matched_fields, ["title", "note"]);
    assert!(search_loaded(&rows, "登录", Some(0)).is_empty());
}

#[test]
fn stopped_and_history_scope_includes_stopped_main_and_reads_transcript() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    let cfg = Config::default();

    let archived = register(&st, "archived", "claude", "team");
    let stopped = register(&st, "stopped", "claude", "team");
    let running = register(&st, "running", "claude", "team");
    st.set_history(&stopped.id, 0).unwrap();
    st.set_history(&running.id, 0).unwrap();

    // Write valid Claude transcripts for both stopped and running main-list sessions.
    for s in [&archived, &stopped, &running] {
        let path = log(s);
        let body = format!(
            "{}\n{}",
            json!({"type":"user","sessionId":s.conv,"cwd":s.dir,"message":{"content":format!("hi {}", s.id)}}),
            json!({"type":"assistant","message":{"content":format!("bye {}", s.id)}})
        );
        write(&path, &body);
        point_at(s, &path);
    }

    // Mark `stopped` as stopped (stopped_at >= started) and `running` as running with live PID.
    runtime::try_update(&stopped.id, |r| {
        r.started = 100;
        r.stopped_at = 200;
        r.status = "ended".into();
    })
    .unwrap();
    runtime::try_update(&running.id, |r| {
        r.started = 100;
        r.stopped_at = 0;
        r.status = "idle".into();
        r.backend = Some(aca_core::runtime::BackendState {
            kind: "tern".into(),
            pane: "1".into(),
            runner_pid: Some(std::process::id()),
            agent_pid: None,
            server: None,
        });
    })
    .unwrap();

    let notes = HashMap::new();
    let only_hist: Vec<String> =
        list(&st, &cfg, Scope::History, None, None, &notes).unwrap().into_iter().map(|e| e.card.id).collect();
    assert_eq!(only_hist, ["archived"]);

    let mut both: Vec<String> =
        list(&st, &cfg, Scope::StoppedAndHistory, None, None, &notes).unwrap().into_iter().map(|e| e.card.id).collect();
    both.sort();
    assert_eq!(both, ["archived", "stopped"]);

    let (peeked, _) = peek_list(&st, &cfg, Scope::StoppedAndHistory, &notes).unwrap();
    let mut peek_ids: Vec<String> = peeked.into_iter().map(|e| e.card.id).collect();
    peek_ids.sort();
    assert_eq!(peek_ids, ["archived", "stopped"]);

    // `record()` remains archived-only; `record_entry()` also serves stopped main-list sessions but rejects running ones.
    assert!(record(&st, &cfg, &stopped.id).is_err());
    let (agent, path) = record_entry(&st, &cfg, &stopped.id).expect("stopped main session should load transcript");
    assert_eq!(agent, Agent::Claude);
    assert_eq!(path, fs::canonicalize(log(&stopped)).unwrap());
    assert!(record_entry(&st, &cfg, &running.id).is_err());
}

#[test]
fn incremental_index_matches_detailed_scoring_across_edits_and_updates() {
    let mut rows = vec![];
    for i in 0..30 {
        let mut e = Entry::default();
        e.card.id = format!("r{i}");
        e.card.tool = ["claude", "codex", "agy"][i % 3].into();
        e.card.active_at = (i % 5) as u64;
        e.card.history_at = (i % 4) as u64;
        e.card.files = vec!["foo".into(), "bar".into(), "src/Dir.rs".into()];
        e.card.title = if i % 2 == 0 { "登录卡顿" } else { "ΟΣΑ" }.into();
        e.card.group = "team".into();
        e.card.host = "GPU".into();
        e.card.last_reply = "登录".into();
        e.note = format!("ticket{i}");
        e.tasks = vec!["#5 Fix".into()];
        rows.push(e);
    }
    let mut index = SearchIndex::from(rows.clone());
    let check = |idx: &SearchIndex, rows: &[Entry], query| {
        let mut actual = idx.matches(query);
        actual.sort_by_key(Match::rank);
        let expected = search_loaded(rows, query, None);
        assert!(actual.iter().map(|m| (&m.row.card.id, m.score)).eq(expected.iter().map(|h| (&h.card.id, h.score))), "{query}");
    };
    for q in [
        "",
        "c",
        "co",
        "cod",
        "codex",
        "codex 登",
        "codex 登录",
        "登录",
        "登录 登录",
        "ΟΣ",
        "ΟΣΑ",
        "GPU #5",
        "ticket1",
        "ticket11",
        "foo bar",
        "foobar",
        "src/DIR.rs",
        "无匹配",
        "",
    ] {
        check(&index, &rows, q);
    }
    check(&index, &rows, "unique");
    rows[1].note = "uniquely".into();
    assert!(index.replace(rows[1].clone()));
    assert!(!index.replace(rows[1].clone()));
    check(&index, &rows, "uniquely");
    index.remove("r1");
    assert!(!index.replace(rows.remove(1)));
    check(&index, &rows, "unique");
    check(&index, &rows, "ticket29");
    assert!(index.get("r1").is_none());
}

#[test]
fn parallel_text_build_preserves_positions_across_chunks_and_removals() {
    let rows = (0..4097)
        .map(|i| {
            let mut entry = Entry::default();
            entry.card.id = format!("id{i}");
            entry.card.title = format!("record-{i}.");
            entry
        })
        .collect::<Vec<_>>();
    let mut index = SearchIndex::from(rows);
    for i in [0, 1024, 1025, 2050, 3075, 4096] {
        let matched = index.matches(&format!("record-{i}."));
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].row.card.id, format!("id{i}"));
    }
    index.remove("id1025");
    assert_eq!(index.matches("record-4096.")[0].row.card.id, "id4096");
    assert!(index.matches("record-1025.").is_empty());
}

#[test]
fn batch_discovery_preserves_hyphenated_ids_and_detects_new_ambiguity() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    let cfg = Config::default();
    let locator = RecordLocator::default();
    let load = |id: &str| locator.load_one(&st, &cfg, id, vec![], String::new()).unwrap().unwrap().card;
    for tool in ["claude", "codex"] {
        let s = register(&st, &format!("{tool}-part-x"), tool, "one");
        let path = log(&s);
        let body = |text| {
            if tool == "claude" {
                json!({"type":"user","sessionId":s.conv,"cwd":s.dir,"message":{"content":text}}).to_string()
            } else {
                format!(
                    "{}\n{}",
                    json!({"type":"session_meta","payload":{"id":s.conv,"cwd":s.dir}}),
                    json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}})
                )
            }
        };
        write(&path, &body("visible"));
        write(&path.with_file_name("rollout-wrong-part-x.jsonl"), &body("other"));
        let duplicate = path.parent().unwrap().parent().unwrap().join("02").join(path.file_name().unwrap());
        fs::create_dir_all(duplicate.parent().unwrap()).unwrap();
        assert_eq!(load(&s.id).first_prompt, "visible");
        // A new candidate in a previously empty sibling invalidates the listing.
        write(&duplicate, &body("ambiguous"));
        assert_eq!(load(&s.id).turn_count, 0);
        fs::remove_file(&duplicate).unwrap();
        assert_eq!(load(&s.id).first_prompt, "visible");
        let outside = paths::home().join("foreign").join(path.file_name().unwrap());
        write(&outside, &body("private"));
        symlink(&outside, &duplicate).unwrap();
        assert_eq!(load(&s.id).turn_count, 0);
    }
}

#[test]
fn deferred_read_does_not_follow_a_replacement_after_ranking() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    let s = register(&st, "pending", "claude", "one");
    let path = log(&s);
    write(&path, &json!({"type":"user","cwd":s.dir,"message":{"content":"old"}}).to_string());
    point_at(&s, &path);
    let (_, record) = card::load(&st, &Config::default(), &s, true).unwrap().unwrap();
    let outside = paths::home().join("different.jsonl");
    write(&outside, &json!({"type":"user","cwd":s.dir,"message":{"content":"new"}}).to_string());
    fs::remove_file(&path).unwrap();
    symlink(outside, path).unwrap();
    assert!(record.unwrap().stream(|_| panic!("replacement was read")).is_none());
}

#[test]
fn parallel_limits_match_exhaustive_search_including_ties_and_misses() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    for i in 0..18 {
        let s = register(&st, &format!("item{i}"), "claude", "team");
        let path = log(&s);
        let question = if i % 3 == 0 { "target" } else { "miss" };
        let middle = if i % 4 == 0 { "needle" } else { "target needle" };
        let rows = [
            json!({"type":"user","sessionId":s.conv,"cwd":s.dir,"message":{"content":question}}),
            json!({"type":"assistant","message":{"content":middle}}),
            json!({"type":"user","message":{"content":"second"}}),
            json!({"type":"assistant","message":{"content":"done"}}),
        ];
        write(&path, &rows.map(|row| row.to_string()).join("\n"));
        point_at(&s, &path);
    }
    for text in ["target needle", "target", "done", "absent", "item1 needle", "NEEDLE needle"] {
        let expected = full(&st, text);
        for limit in [0, 1, 3, 7, 18, 100] {
            let q = Query { text, scope: Scope::History, group: None, full: true, limit: Some(limit) };
            let hits = search(&st, &Config::default(), &q, &HashMap::new()).unwrap();
            assert_eq!(hits, expected[..limit.min(expected.len())], "{text} {limit}");
        }
    }
}

#[test]
fn dormant_card_fp_invalidates_legacy_card_missing_runtime_activity_even_when_created_zero() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    let cfg = Config::default();
    let dir = paths::home().join("legacy-zero");
    fs::create_dir_all(&dir).unwrap();
    let s = Session {
        id: "zero0".into(),
        title: "zero0".into(),
        tool: "shell".into(),
        group: "team".into(),
        dir: dir.display().to_string(),
        conv: "conv-zero0".into(),
        created: 0,
        history: 3,
        ..Default::default()
    };
    st.insert(&s).unwrap();
    runtime::try_update(&s.id, |r| {
        r.status = "ended".into();
        r.ts = 8;
        r.last_active = 0;
    })
    .unwrap();
    // Legacy on-disk card has no `runtime_activity` field (deserializes as None != Some(0)).
    let legacy = json!({
        "version": 1,
        "id": s.id,
        "title": s.title,
        "group": s.group,
        "tool": s.tool,
        "account": s.account,
        "dir": s.dir,
        "branch": "",
        "conv": s.conv,
        "resumable": false,
        "created_at": 0,
        "active_at": 8,
        "history_at": 3,
        "turn_count": 0,
        "first_prompt": "",
        "last_reply": "",
        "files": [],
        "fingerprint": {
            "conv": s.conv,
            "account": s.account,
            "dir": s.dir,
            "title": s.title,
            "group": s.group,
            "history_at": 3,
            "transcript_mtime": 0,
            "transcript_len": 0,
            "runtime_ts": 8
        },
        "updated_at": 17
    });
    write(&cache(&s.id), &legacy.to_string());
    let (peeked, hit) = card::peek(&cfg, &s);
    assert!(!hit, "legacy card missing runtime_activity must miss peek even when created == 0");
    assert_eq!(peeked.active_at, 0);
    let rebuilt = refresh_card(&st, &cfg, &s.id).unwrap().unwrap();
    assert_ne!(rebuilt.updated_at, 17);
    assert_eq!(rebuilt.active_at, 0);
    assert_eq!(rebuilt.fingerprint.runtime_activity, Some(0));
    let (peeked2, hit2) = card::peek(&cfg, &s);
    assert!(hit2);
    assert_eq!(peeked2.active_at, 0);
}

#[test]
fn dormant_card_fp_invalidates_both_paths_when_last_active_changes_with_same_ts() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    let cfg = Config::default();
    let s = register(&st, "same-ts", "shell", "team");
    runtime::try_update(&s.id, |r| {
        r.status = "ended".into();
        r.ts = 500;
        r.last_active = 100;
    })
    .unwrap();
    let first = refresh_card(&st, &cfg, &s.id).unwrap().unwrap();
    assert_eq!(first.active_at, 100);
    assert_eq!(first.fingerprint.last_active, 100);
    assert_eq!(first.fingerprint.runtime_activity, Some(100));
    let mut marked = first.clone();
    marked.updated_at = 23;
    write(&cache(&s.id), &serde_json::to_string(&marked).unwrap());
    assert!(card::peek(&cfg, &s).1);

    // Bump last_active while keeping r.ts identical.
    runtime::try_update(&s.id, |r| {
        r.last_active = 250;
    })
    .unwrap();
    let (peeked, hit) = card::peek(&cfg, &s);
    assert!(!hit);
    assert_eq!(peeked.active_at, 250);
    let rebuilt = refresh_card(&st, &cfg, &s.id).unwrap().unwrap();
    assert_ne!(rebuilt.updated_at, 23);
    assert_eq!(rebuilt.active_at, 250);
    assert_eq!(rebuilt.fingerprint.last_active, 250);
    assert_eq!(rebuilt.fingerprint.runtime_activity, Some(250));
}

#[test]
fn dormant_card_fp_ignores_transcript_mtime_and_waiting_reminder_ts() {
    if isolated() {
        return;
    }
    let st = Store::memory();
    let cfg = Config::default();
    let s = register(&st, "mtime-no", "claude", "team");
    let path = log(&s);
    let body = json!({"type":"user","sessionId":s.conv,"cwd":s.dir,"message":{"content":"hello"}}).to_string();
    write(&path, &body);
    let later = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
    runtime::try_update(&s.id, |r| {
        r.status = "waiting".into();
        r.event = "Notification".into();
        r.ts = 9_000;
        r.done = 300;
        r.last_active = 400;
        r.stopped_at = 8_000;
        r.idle_stopped = 8_000;
        r.transcript = path.display().to_string();
    })
    .unwrap();
    let (peeked, _) = card::peek(&cfg, &s);
    assert_eq!(peeked.active_at, 400);
    let loaded = refresh_card(&st, &cfg, &s.id).unwrap().unwrap();
    assert_eq!(loaded.active_at, 400);
    assert_eq!(loaded.fingerprint.runtime_activity, Some(400));
}
