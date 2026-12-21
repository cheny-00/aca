//! Snapshot and refresh work runs off the UI thread. One generation owns its
//! queue, directory listings and batches. The UI discards superseded messages.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use aca_core::acl::{Actor, GroupPolicy};
use aca_core::paths::Res;
use aca_core::store::{Session, Store};
use aca_core::t;
use aca_records::agent::{Agent, agent_of_tool};
use aca_records::history::{self, Entry, Scope};

use super::tz_offset;
use crate::ansi;
use crate::notes::Notes;

const REFRESH_WORKERS: usize = 4;
const BATCH_INTERVAL: Duration = Duration::from_millis(16);

/// Captured by the normal refresh worker, without opening any cards or transcripts.
#[derive(PartialEq)]
pub(crate) struct Stamp {
    actor: Actor,
    policy: GroupPolicy,
    is_owner: bool,
    pub(super) sessions: Vec<Session>,
    pub(super) ids: HashSet<String>,
    pub(super) tasks: Vec<(i64, String, String)>,
    notes: Option<SystemTime>,
}

impl Stamp {
    pub fn read(store: &Store) -> Res<Self> {
        let actor = store.live_actor()?;
        if &actor != store.actor() {
            return Err(t!("调用者身份已变化", "caller identity changed").into());
        }
        let is_owner = store.is_owner();
        let sessions = history::scoped_sessions(store, Scope::StoppedAndHistory)?;
        let ids: HashSet<_> = sessions.iter().map(|s| s.id.clone()).collect();
        let tasks = if ids.is_empty() {
            vec![]
        } else {
            store.tasks()?.into_iter().filter(|t| ids.contains(&t.session)).map(|t| (t.n, t.session, t.title)).collect()
        };
        let notes = if is_owner { Notes::default_path().and_then(|p| p.metadata().ok()?.modified().ok()) } else { None };
        Ok(Self { actor, policy: store.visibility_policy()?, is_owner, sessions, ids, tasks, notes })
    }

    pub fn same_scope(&self, other: &Self) -> bool {
        self.actor == other.actor && self.policy == other.policy && self.is_owner == other.is_owner
    }
}

pub fn load(store: &Store) -> Res<Vec<Entry>> {
    let notes = if store.is_owner() { Notes::open(Notes::default_path()).into_map() } else { Default::default() };
    history::list(store, &aca_core::config::load(), Scope::StoppedAndHistory, None, None, &notes)
}

pub enum Record {
    Trace(Box<crate::trace::Trace>),
    Dialog(Vec<ansi::Styled>),
}

fn record(store: &Store, id: &str) -> Res<Record> {
    let cfg = aca_core::config::load();
    let (agent, path) = history::record_entry(store, &cfg, id)?;
    if agent == Agent::Agy {
        let dialog = aca_records::dialog::dialog(&path, agent)?;
        let text = aca_records::dialog::render(id, &path, agent, &dialog, aca_records::dialog::unix_now(), tz_offset());
        return Ok(Record::Dialog(ansi::parse_lines(&text.lines().map(String::from).collect::<Vec<_>>())));
    }
    crate::trace::load_record(path, agent).map(Box::new).map(Record::Trace)
}

fn tool_agents(cfg: &aca_core::config::Config, entries: &[Entry]) -> HashMap<String, Agent> {
    let mut map = HashMap::new();
    for e in entries {
        map.entry(e.card.tool.clone()).or_insert_with(|| agent_of_tool(cfg, &e.card.tool));
    }
    map
}

pub(super) type Patch = (String, Option<Entry>);

pub enum Data {
    Cards(Vec<Entry>),
    Peek { entries: Vec<Entry>, pending: Vec<String>, agents: HashMap<String, Agent> },
    Patches(Vec<Patch>),
    Done,
    Record(Record),
}

#[derive(Clone)]
pub struct Request {
    pub generation: u64,
    pub id: Option<String>,
    pub priority: Option<String>,
    pub verify: bool,
}

impl Request {
    pub fn cards(generation: u64, priority: Option<String>, verify: bool) -> Self {
        Self { generation, id: None, priority, verify }
    }

    pub fn record(generation: u64, id: String) -> Self {
        Self { generation, id: Some(id), priority: None, verify: false }
    }

    /// Synchronous single-shot execution used by snapshots and unit tests.
    pub fn run(&self) -> Res<Data> {
        let store = Store::open_scoped()?;
        let before = Stamp::read(&store)?;
        let result = match &self.id {
            Some(id) => Data::Record(record(&store, id)?),
            None => Data::Cards(load(&store)?),
        };
        if before != Stamp::read(&store)? {
            return Err(t!("历史已变更，正在刷新", "History changed, refreshing").into());
        }
        Ok(result)
    }

    /// Two-phase streaming loader for the live UI: emits cached/metadata rows immediately, then refreshes
    /// stale cards (selected first) in bounded parallel workers without blocking navigation.
    pub fn run_stream(&self, active_gen: &AtomicU64, emit: &(impl Fn(Data) + Send + Sync)) -> Res<()> {
        let active = || active_gen.load(Ordering::Relaxed) == self.generation;
        if !active() {
            return Ok(());
        }
        if self.id.is_some() {
            let data = self.run()?;
            if active() {
                emit(data);
            }
            return Ok(());
        }
        let store = Store::open_scoped()?;
        let before = Stamp::read(&store)?;
        let cfg = aca_core::config::load();
        let notes: HashMap<String, String> = if before.is_owner { Notes::open(Notes::default_path()).into_map() } else { HashMap::new() };
        let (entries, stale) = history::peek_list(&store, &cfg, Scope::StoppedAndHistory, &notes)?;
        if !active() {
            return Ok(());
        }
        let mut todo = if self.verify { entries.iter().map(|e| e.card.id.clone()).collect() } else { stale };
        if let Some(first) = &self.priority
            && let Some(pos) = todo.iter().position(|id| id == first)
        {
            let id = todo.remove(pos);
            todo.insert(0, id);
        }
        let agents = tool_agents(&cfg, &entries);
        let task_map: HashMap<_, _> =
            entries.iter().filter(|e| !e.tasks.is_empty()).map(|e| (e.card.id.clone(), e.tasks.clone())).collect();
        emit(Data::Peek { entries, pending: todo.clone(), agents });
        if !active() {
            return Ok(());
        }
        if todo.is_empty() {
            emit(Data::Done);
            return Ok(());
        }
        let locator = (todo.len() > 1).then(history::RecordLocator::default);
        let workers = REFRESH_WORKERS.min(todo.len());
        let queue = Mutex::new(VecDeque::from(todo));
        let work = |tx: mpsc::Sender<Patch>| -> Res<()> {
            let st = Store::open_scoped()?;
            while active() {
                let Some(id) = queue.lock().unwrap().pop_front() else { break };
                let tasks = task_map.get(&id).cloned().unwrap_or_default();
                let note = notes.get(&id).cloned().unwrap_or_default();
                let entry = match &locator {
                    Some(batch) => batch.load_one(&st, &cfg, &id, tasks, note),
                    None => history::load_one(&st, &cfg, &id, tasks, note),
                }
                .unwrap_or(None);
                if tx.send((id, entry)).is_err() {
                    break;
                }
            }
            Ok(())
        };
        std::thread::scope(|sc| -> Res<()> {
            let (tx, rx) = mpsc::channel();
            let mut jobs = Vec::with_capacity(workers);
            for _ in 0..workers {
                let tx = tx.clone();
                let work = &work;
                jobs.push(sc.spawn(move || work(tx)));
            }
            drop(tx);
            // Wait on the background coordinator, never on the input thread.
            // Closing the last sender releases a partial batch immediately.
            while active()
                && let Ok(first) = rx.recv()
            {
                let deadline = Instant::now() + BATCH_INTERVAL;
                let mut batch = vec![first];
                while let Some(left) = deadline.checked_duration_since(Instant::now())
                    && let Ok(update) = rx.recv_timeout(left)
                {
                    batch.push(update);
                }
                if active() {
                    emit(Data::Patches(batch));
                }
            }
            for job in jobs {
                job.join().unwrap()?;
            }
            Ok(())
        })?;
        if !active() {
            return Ok(());
        }
        if !before.same_scope(&Stamp::read(&store)?) {
            return Err(t!("历史已变更，正在刷新", "History changed, refreshing").into());
        }
        emit(Data::Done);
        Ok(())
    }
}

#[test]
fn stream_prioritizes_selection_flushes_all_updates_and_stops_on_cancellation() {
    if crate::host::isolated_history() {
        return;
    }
    let store = Store::open().unwrap();
    for i in 0..12 {
        store.insert(&Session { id: format!("row{i}"), tool: "shell".into(), history: 1, ..Default::default() }).unwrap();
    }
    let request = Request::cards(3, Some("row8".into()), true);
    let active = AtomicU64::new(3);
    let messages = Mutex::new(Vec::new());
    request.run_stream(&active, &|data| messages.lock().unwrap().push(data)).unwrap();
    let mut messages = messages.into_inner().unwrap().into_iter();
    let Some(Data::Peek { pending, .. }) = messages.next() else { panic!("missing preview") };
    assert_eq!(pending[0], "row8");
    assert_eq!(pending.len(), 12);
    assert!(matches!(messages.next_back(), Some(Data::Done)));
    let mut remaining: HashSet<_> = pending.into_iter().collect();
    for message in messages {
        let Data::Patches(batch) = message else { panic!("unexpected message") };
        assert!(!batch.is_empty());
        for (id, row) in batch {
            assert!(remaining.remove(&id));
            assert_eq!(row.unwrap().card.id, id);
        }
    }
    assert!(remaining.is_empty());
    request
        .run_stream(&active, &|data| {
            assert!(matches!(data, Data::Peek { .. }));
            active.store(4, Ordering::Relaxed);
        })
        .unwrap();
    request.run_stream(&active, &|_| panic!("obsolete generation emitted a message")).unwrap();
}
