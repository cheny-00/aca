use std::cmp::Reverse;
use std::collections::HashMap;

use aca_core::{config::Config, paths::Res, store::Store};
use serde::Serialize;

use super::RecordLocator;
use super::card::{self, Card, Record};
use super::score::{CardScore, recent, terms};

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
            // Use one visible snapshot, even if a session is moving into History.
            let mut list = store.main_and_history_sessions()?;
            list.retain(|s| s.history > 0 || aca_core::status::is_stopped_main(s));
            list.sort_by_key(|s| Reverse((s.history, if s.history > 0 { s.created } else { 0 })));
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

fn task_map(store: &Store) -> Res<HashMap<String, Vec<String>>> {
    let mut tasks: HashMap<String, Vec<String>> = HashMap::new();
    for task in store.tasks()? {
        if !task.session.is_empty() {
            tasks.entry(task.session).or_default().push(format!("#{} {}", task.n, task.title));
        }
    }
    Ok(tasks)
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
    let mut sessions = scoped_sessions(store, scope)?;
    let mut tasks = task_map(store)?;
    sessions.retain(|s| group.is_none_or(|g| g == s.group));
    let locator = (sessions.len() > 1).then(RecordLocator::default);
    for s in sessions {
        if let Some((card, record)) = card::load_with(store, cfg, &s, full, locator.as_ref())? {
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
    let mut tasks = task_map(store)?;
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
    refresh(store, cfg, id, tasks, note, None)
}

impl RecordLocator {
    /// Share discovery across a single batch of visible registrations.
    pub fn load_one(&self, store: &Store, cfg: &Config, id: &str, tasks: Vec<String>, note: String) -> Res<Option<Entry>> {
        refresh(store, cfg, id, tasks, note, Some(self))
    }
}

fn refresh(store: &Store, cfg: &Config, id: &str, tasks: Vec<String>, note: String, locator: Option<&RecordLocator>) -> Res<Option<Entry>> {
    let Some(s) = store.find(id)?.filter(|s| s.id == id && s.archived == 0) else { return Ok(None) };
    Ok(card::load_with(store, cfg, &s, false, locator)?.map(|(card, _)| Entry { card, tasks, note }))
}

pub fn search(store: &Store, cfg: &Config, q: &Query<'_>, notes: &HashMap<String, String>) -> Res<Vec<Hit>> {
    let terms = terms(q.text);
    let full = q.full && !terms.is_empty();
    let policy = (full && !store.is_owner()).then(|| store.visibility_policy()).transpose()?;
    if policy.is_some() && &store.live_actor()? != store.actor() {
        return Err(aca_core::t!("调用者身份已变化", "caller identity changed").into());
    }
    let mut hits = Vec::new();
    let mut pending = Vec::new();
    visit(store, cfg, q.scope, q.group, notes, full, |entry, record| {
        let body = record.filter(|_| full && entry.card.turn_count > 0);
        let score = CardScore::new(&entry, &terms);
        if body.is_none() && score.missing() {
            return;
        }
        let candidate = Candidate { entry, score, body };
        if full && q.limit.is_some() {
            pending.push(candidate);
        } else if let Some(hit) = candidate.finish(&terms) {
            hits.push(hit);
        }
    })?;
    let hits = match q.limit {
        Some(limit) if full => top_hits(pending, &terms, limit),
        _ => rank(hits, q.limit),
    };
    // A scoped query can outlive a change of caller, visibility or group.
    // Recheck before returning any deferred transcript snippets.
    if let Some(policy) = policy {
        let visible: HashMap<_, _> = scoped_sessions(store, q.scope)?.into_iter().map(|s| (s.id, s.group)).collect();
        if &store.live_actor()? != store.actor()
            || store.visibility_policy()? != policy
            || hits.iter().any(|h| visible.get(&h.card.id) != Some(&h.card.group))
        {
            return Err(aca_core::t!("历史已变更，请重试", "History changed, please retry").into());
        }
    }
    Ok(hits)
}

/// Filters an already scoped snapshot without touching the registry, cache or transcripts.
pub fn search_loaded(entries: &[Entry], q_text: &str, limit: Option<usize>) -> Vec<Hit> {
    let terms = terms(q_text);
    let hits = entries.iter().filter_map(|entry| {
        let score = CardScore::new(entry, &terms);
        (!score.missing()).then(|| score.hit(entry.clone()))
    });
    rank(hits.collect(), limit)
}

fn rank(mut hits: Vec<Hit>, limit: Option<usize>) -> Vec<Hit> {
    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| recent(&a.card).cmp(&recent(&b.card))));
    hits.truncate(limit.unwrap_or(hits.len()));
    hits
}

struct Candidate {
    entry: Entry,
    score: CardScore,
    body: Option<Record>,
}

impl Candidate {
    fn rank(&self) -> (Reverse<u32>, (Reverse<u64>, &str)) {
        (Reverse(self.score.score_if_complete()), recent(&self.entry.card))
    }

    fn finish(mut self, terms: &[String]) -> Option<Hit> {
        // Even a complete card match needs its transcript snippet and turn.
        if let Some(record) = self.body {
            self.score.check_body(&record, terms);
        }
        (!self.score.missing()).then(|| self.score.hit(self.entry))
    }
}

/// Every candidate either misses or lands at its exact precomputed rank.
/// Workers take the next highest rank, stop issuing work at K successes and
/// finish all earlier in-flight reads before applying the limit.
fn top_hits(mut pending: Vec<Candidate>, terms: &[String], limit: usize) -> Vec<Hit> {
    use std::sync::Mutex;
    if limit == 0 || pending.is_empty() {
        return Vec::new();
    }
    pending.sort_unstable_by(|a, b| a.rank().cmp(&b.rank()));
    let workers = pending.len().min(super::MAX_SEARCH_WORKERS);
    if workers == 1 || pending.iter().all(|c| c.body.is_none()) {
        return pending.into_iter().filter_map(|c| c.finish(terms)).take(limit).collect();
    }
    let work = Mutex::new((pending.into_iter().enumerate(), Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let next = {
                        let mut work = work.lock().unwrap();
                        if work.1.len() >= limit {
                            break;
                        }
                        work.0.next()
                    };
                    let Some((i, candidate)) = next else { break };
                    if let Some(hit) = candidate.finish(terms) {
                        work.lock().unwrap().1.push((i, hit));
                    }
                }
            });
        }
    });
    let mut hits = work.into_inner().unwrap().1;
    hits.sort_unstable_by_key(|(i, _)| *i);
    hits.into_iter().take(limit).map(|(_, hit)| hit).collect()
}
