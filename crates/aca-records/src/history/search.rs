use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::ControlFlow;

use aca_core::{config::Config, paths::Res, store::Store};
use serde::Serialize;

use super::card::{self, Card, Record};
use crate::dialog;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    History,
    /// Archived History plus stopped main-list sessions (e.g. stopped within the recent window before auto-history).
    StoppedAndHistory,
    MainAndHistory,
}

pub fn scoped_sessions(store: &Store, scope: Scope) -> Res<Vec<aca_core::store::Session>> {
    match scope {
        Scope::History => store.history_sessions(),
        Scope::MainAndHistory => store.main_and_history_sessions(),
        Scope::StoppedAndHistory => {
            let mut list = store.history_sessions()?;
            let hist_ids: std::collections::HashSet<String> = list.iter().map(|s| s.id.clone()).collect();
            for s in store.main_and_history_sessions()? {
                if s.history == 0 && s.archived == 0 && !hist_ids.contains(&s.id) && aca_core::status::is_stopped_main(&s) {
                    list.push(s);
                }
            }
            Ok(list)
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Query<'a> {
    pub text: &'a str,
    pub group: Option<&'a str>,
    pub scope: Scope,
    pub full: bool,
    pub limit: Option<usize>,
}

/// One viewer's in-memory snapshot. Discard it when the viewer or visibility changes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub card: Card,
    pub tasks: Vec<String>,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Hit {
    pub card: Card,
    pub tasks: Vec<String>,
    pub note: String,
    pub score: u32,
    pub matched_fields: Vec<&'static str>,
    pub snippet: String,
    pub full_turn: Option<usize>,
}

fn visit(
    store: &Store,
    cfg: &Config,
    scope: Scope,
    group: Option<&str>,
    notes: &HashMap<String, String>,
    full: bool,
    mut f: impl FnMut(Entry, Option<Record>),
) -> Res<()> {
    let sessions = scoped_sessions(store, scope)?;
    let mut tasks: HashMap<String, Vec<String>> = HashMap::new();
    for task in store.tasks()? {
        if !task.session.is_empty() {
            tasks.entry(task.session).or_default().push(format!("#{} {}", task.n, task.title));
        }
    }
    for s in sessions {
        if group.is_some_and(|g| g != s.group) {
            continue;
        }
        if let Some((card, record)) = card::load(store, cfg, &s, full)? {
            let tasks = tasks.remove(&s.id).unwrap_or_default();
            let note = notes.get(&s.id).cloned().unwrap_or_default();
            f(Entry { card, tasks, note }, record);
        }
    }
    Ok(())
}

pub fn list(
    store: &Store,
    cfg: &Config,
    scope: Scope,
    group: Option<&str>,
    limit: Option<usize>,
    notes: &HashMap<String, String>,
) -> Res<Vec<Entry>> {
    let mut entries = Vec::new();
    visit(store, cfg, scope, group, notes, false, |entry, _| entries.push(entry))?;
    entries.sort_by(|a, b| recent(&a.card).cmp(&recent(&b.card)));
    entries.truncate(limit.unwrap_or(entries.len()));
    Ok(entries)
}

/// Returns scoped entries immediately from cached cards or registration metadata, plus IDs needing refresh.
/// Never acquires per-card locks or parses transcripts.
pub fn peek_list(store: &Store, cfg: &Config, scope: Scope, notes: &HashMap<String, String>) -> Res<(Vec<Entry>, Vec<String>)> {
    let sessions = scoped_sessions(store, scope)?;
    let mut tasks: HashMap<String, Vec<String>> = HashMap::new();
    for task in store.tasks()? {
        if !task.session.is_empty() {
            tasks.entry(task.session).or_default().push(format!("#{} {}", task.n, task.title));
        }
    }
    let mut entries = Vec::with_capacity(sessions.len());
    let mut stale = Vec::new();
    for s in sessions {
        let (card, fresh) = card::peek(cfg, &s);
        if !fresh {
            stale.push(s.id.clone());
        }
        let tasks = tasks.remove(&s.id).unwrap_or_default();
        let note = notes.get(&s.id).cloned().unwrap_or_default();
        entries.push(Entry { card, tasks, note });
    }
    entries.sort_by(|a, b| recent(&a.card).cmp(&recent(&b.card)));
    Ok((entries, stale))
}

/// Refreshes a single visible session card and joins its caller-scoped tasks and note.
pub fn load_one(store: &Store, cfg: &Config, id: &str, tasks: Vec<String>, note: String) -> Res<Option<Entry>> {
    let Some(s) = store.find(id)?.filter(|s| s.id == id && s.archived == 0) else { return Ok(None) };
    Ok(card::load(store, cfg, &s, false)?.map(|(card, _)| Entry { card, tasks, note }))
}

pub fn search(store: &Store, cfg: &Config, q: &Query<'_>, notes: &HashMap<String, String>) -> Res<Vec<Hit>> {
    let terms = terms(q.text);
    let mut hits = Vec::new();
    let full = q.full && !terms.is_empty();
    visit(store, cfg, q.scope, q.group, notes, full, |entry, record| {
        let body = record.as_ref().filter(|_| full && entry.card.turn_count > 0);
        if let Some(hit) = score(&entry, &terms, body) {
            hits.push(hit);
        }
    })?;
    Ok(rank(hits, q.limit))
}

/// Filters an already scoped snapshot without touching the registry, cache or transcripts.
pub fn search_loaded(entries: &[Entry], q_text: &str, limit: Option<usize>) -> Vec<Hit> {
    let terms = terms(q_text);
    rank(entries.iter().filter_map(|e| score(e, &terms, None)).collect(), limit)
}

fn terms(text: &str) -> Vec<String> {
    let mut terms = text.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>();
    terms.sort_unstable();
    terms.dedup();
    terms
}

fn recent(c: &Card) -> (Reverse<u64>, &str) {
    (Reverse(c.active_at.max(c.history_at)), &c.id)
}

fn rank(mut hits: Vec<Hit>, limit: Option<usize>) -> Vec<Hit> {
    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| recent(&a.card).cmp(&recent(&b.card))));
    hits.truncate(limit.unwrap_or(hits.len()));
    hits
}

// Score each term once at its strongest field, so repeated mentions cannot drown out a title.
fn score(entry: &Entry, terms: &[String], body: Option<&Record>) -> Option<Hit> {
    let c = &entry.card;
    let mut weights = vec![0u32; terms.len()];
    let mut matched_fields = Vec::new();
    let mut snippet = String::new();
    let mut field = |name, weight, text: &str| {
        if text.is_empty() || terms.is_empty() {
            return;
        }
        let lower = text.to_lowercase();
        for (term, best) in terms.iter().zip(&mut weights) {
            if let Some(i) = lower.find(term) {
                *best = (*best).max(weight);
                if matched_fields.last() != Some(&name) {
                    matched_fields.push(name);
                }
                if snippet.is_empty() {
                    snippet = excerpt(text, &lower[..i]);
                }
            }
        }
    };
    field("title", 10, &c.title);
    for file in &c.files {
        field("files", 6, file);
    }
    field("branch", 6, &c.branch);
    field("dir", 6, &c.dir);
    field("group", 5, &c.group);
    field("tool", 5, &c.tool);
    field("account", 5, &c.account);
    field("host", 4, &c.host);
    for task in &entry.tasks {
        field("tasks", 5, task);
    }
    field("note", 5, &entry.note);
    field("first_prompt", 4, &c.first_prompt);
    field("last_reply", 2, &c.last_reply);

    let mut full_turn = None;
    if let Some((agent, path)) = body {
        let mut found = weights.clone();
        let mut passage = None;
        let result = dialog::stream_turns(path, *agent, |turn| {
            for text in [&turn.prompt, &turn.reply] {
                let lower = text.to_lowercase();
                for (term, best) in terms.iter().zip(&mut found) {
                    if let Some(i) = lower.find(term) {
                        if *best == 0 || passage.is_none() {
                            passage = Some((turn.number, excerpt(text, &lower[..i])));
                        }
                        *best = (*best).max(1);
                    }
                }
                if passage.is_some() && !found.contains(&0) {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        });
        if result.is_ok()
            && let Some((n, text)) = passage
        {
            weights = found;
            matched_fields.push("transcript");
            full_turn = Some(n);
            snippet = text;
        }
    }
    if weights.contains(&0) {
        return None;
    }
    Some(Hit {
        card: c.clone(),
        tasks: entry.tasks.clone(),
        note: entry.note.clone(),
        score: weights.iter().sum(),
        matched_fields,
        snippet,
        full_turn,
    })
}

fn excerpt(text: &str, prefix: &str) -> String {
    let start = prefix.chars().count().saturating_sub(48);
    let window: String = text.chars().skip(start).take(160).collect();
    window.split_whitespace().collect::<Vec<_>>().join(" ")
}
