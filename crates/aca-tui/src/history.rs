//! Scoped history cards shared by the History page and list search. Neither cursor is a live session.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use aca_core::acl::{Actor, GroupPolicy};
use aca_core::paths::{self, Res};
use aca_core::store::{Session, Store};
use aca_core::{t, tr};
use aca_records::agent::{Agent, agent_of_tool, kind_of};
use aca_records::history::{self, Card, Entry, Scope};
use aca_records::words;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use crate::kit::{agent_style, button, clip, clip_left, dim, esc_hint, keys_line, modal_title, spread, swatch, tab, wrap_width};
use crate::notes::Notes;
use crate::{ansi, data, theme};

const REFRESH_WORKERS: usize = 4;
const LOCAL_HOST: &str = "local";

fn tz_offset() -> i64 {
    static TZ: OnceLock<i64> = OnceLock::new();
    *TZ.get_or_init(aca_records::usage::local_offset)
}

/// Captured by the normal refresh worker, without opening any cards or transcripts.
#[derive(PartialEq)]
pub(crate) struct Stamp {
    actor: Actor,
    policy: GroupPolicy,
    is_owner: bool,
    sessions: Vec<Session>,
    tasks: Vec<(i64, String, String)>,
    notes: Option<SystemTime>,
}

impl Stamp {
    pub fn read(store: &Store) -> Res<Self> {
        let actor = store.live_actor()?;
        if &actor != store.actor() {
            return Err(t!("调用者身份已变化", "caller identity changed").into());
        }
        let is_owner = store.is_owner();
        let sessions = store.history_sessions()?;
        let ids: HashSet<_> = sessions.iter().map(|s| &s.id).collect();
        let tasks = if ids.is_empty() {
            vec![]
        } else {
            store.tasks()?.into_iter().filter(|t| ids.contains(&t.session)).map(|t| (t.n, t.session, t.title)).collect()
        };
        let notes = if is_owner { Notes::default_path().and_then(|p| p.metadata().ok()?.modified().ok()) } else { None };
        Ok(Self { actor, policy: store.visibility_policy()?, is_owner, sessions, tasks, notes })
    }

    pub fn same_scope(&self, other: &Self) -> bool {
        self.actor == other.actor && self.policy == other.policy && self.is_owner == other.is_owner
    }
}

pub fn load(store: &Store) -> Res<Vec<Entry>> {
    let notes = if store.is_owner() { Notes::open(Notes::default_path()).into_map() } else { Default::default() };
    history::list(store, &aca_core::config::load(), Scope::History, None, None, &notes)
}

pub enum Record {
    Trace(Box<crate::trace::Trace>),
    Dialog(Vec<ansi::Styled>),
}

fn record(store: &Store, id: &str) -> Res<Record> {
    let cfg = aca_core::config::load();
    let (agent, path) = history::record(store, &cfg, id)?;
    if agent == Agent::Agy {
        let dialog = aca_records::dialog::dialog(&path, agent)?;
        let text =
            aca_records::dialog::render(id, &path, agent, &dialog, aca_records::dialog::unix_now(), tz_offset());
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

pub enum Data {
    Cards(Vec<Entry>),
    Peek { entries: Vec<Entry>, pending: Vec<String>, agents: HashMap<String, Agent> },
    Patch { id: String, entry: Option<Box<Entry>> },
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
        if active_gen.load(Ordering::Relaxed) != self.generation {
            return Ok(());
        }
        if self.id.is_some() {
            let data = self.run()?;
            if active_gen.load(Ordering::Relaxed) == self.generation {
                emit(data);
            }
            return Ok(());
        }
        let store = Store::open_scoped()?;
        let before = Stamp::read(&store)?;
        let cfg = aca_core::config::load();
        let notes: HashMap<String, String> =
            if before.is_owner { Notes::open(Notes::default_path()).into_map() } else { HashMap::new() };
        let (entries, stale) = history::peek_list(&store, &cfg, Scope::History, &notes)?;
        if active_gen.load(Ordering::Relaxed) != self.generation {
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
        let task_map: HashMap<String, Vec<String>> = entries.iter().map(|e| (e.card.id.clone(), e.tasks.clone())).collect();
        emit(Data::Peek { entries, pending: todo.clone(), agents });
        if todo.is_empty() {
            emit(Data::Done);
            return Ok(());
        }
        let queue = Mutex::new(VecDeque::from(todo));
        let workers = REFRESH_WORKERS.min(queue.lock().map_or(1, |q| q.len()).max(1));
        let aborted = AtomicU64::new(0);
        let scope_err = Mutex::new(None::<String>);
        std::thread::scope(|sc| {
            for _ in 0..workers {
                sc.spawn(|| {
                    let Ok(st) = Store::open_scoped() else { return };
                    loop {
                        if active_gen.load(Ordering::Relaxed) != self.generation || aborted.load(Ordering::Relaxed) != 0 {
                            break;
                        }
                        let Some(id) = queue.lock().ok().and_then(|mut q| q.pop_front()) else { break };
                        let tasks = task_map.get(&id).cloned().unwrap_or_default();
                        let note = notes.get(&id).cloned().unwrap_or_default();
                        match history::load_one(&st, &cfg, &id, tasks, note) {
                            Ok(entry) => {
                                if active_gen.load(Ordering::Relaxed) != self.generation {
                                    break;
                                }
                                emit(Data::Patch { id, entry: entry.map(Box::new) });
                            }
                            Err(_) => {
                                emit(Data::Patch { id, entry: None });
                            }
                        }
                    }
                });
            }
        });
        if active_gen.load(Ordering::Relaxed) != self.generation {
            return Ok(());
        }
        if let Ok(after) = Stamp::read(&store)
            && !before.same_scope(&after)
        {
            aborted.store(1, Ordering::Relaxed);
            *scope_err.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(t!("历史已变更，正在刷新", "History changed, refreshing").into());
        }
        if let Some(err) = scope_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(err);
        }
        emit(Data::Done);
        Ok(())
    }
}

pub fn host_label(host: &str) -> &str {
    if host.is_empty() { LOCAL_HOST } else { host }
}

pub fn harness_name(agent: Agent, tool: &str) -> String {
    match agent {
        Agent::Claude => "Claude".into(),
        Agent::Codex => "Codex".into(),
        Agent::Pi => "Pi".into(),
        Agent::Omp => "omp".into(),
        Agent::Opencode => "OpenCode".into(),
        Agent::Agy => "Agy".into(),
        Agent::None if tool.is_empty() || tool == "shell" => "shell".into(),
        Agent::None | Agent::Other => tool.to_string(),
    }
}

fn harness_short(agent: Agent, tool: &str) -> String {
    match agent {
        Agent::Claude => "Cld".into(),
        Agent::Codex => "Cdx".into(),
        Agent::Pi => "Pi".into(),
        Agent::Omp => "omp".into(),
        Agent::Opencode => "Opc".into(),
        Agent::Agy => "Agy".into(),
        Agent::None if tool.is_empty() || tool == "shell" => "sh".into(),
        Agent::None | Agent::Other => clip(tool, 4).trim_end().to_string(),
    }
}

fn account_label(account: &str) -> &str {
    if account.is_empty() { "—" } else { account }
}

fn account_filter_label(account: &str) -> String {
    if account.is_empty() { t!("默认", "default").into() } else { account.to_string() }
}

fn group_filter_label(group: &str) -> String {
    if group.is_empty() { t!("未分组", "No group").into() } else { group.to_string() }
}

fn format_clock(ts: u64, now: u64) -> String {
    if ts == 0 {
        return "—".into();
    }
    let tz = tz_offset();
    let t = ts as i64 + tz;
    let n = now as i64 + tz;
    let (y, m, d) = aca_records::usage::civil_from_days(t.div_euclid(86_400));
    let (ny, _, _) = aca_records::usage::civil_from_days(n.div_euclid(86_400));
    let s = t.rem_euclid(86_400);
    let (hh, mm) = (s / 3600, s / 60 % 60);
    let rel = data::age(now.saturating_sub(ts));
    if y == ny {
        format!("{m:02}-{d:02} {hh:02}:{mm:02} ({rel})")
    } else {
        format!("{y}-{m:02}-{d:02} {hh:02}:{mm:02} ({rel})")
    }
}

fn compact_age(ts: u64, now: u64) -> String {
    if ts == 0 { "—".into() } else { data::age(now.saturating_sub(ts)) }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortBy {
    #[default]
    History,
    Active,
    Created,
}

impl SortBy {
    pub fn next(self) -> Self {
        match self {
            Self::History => Self::Active,
            Self::Active => Self::Created,
            Self::Created => Self::History,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::History => t!("归档", "archived"),
            Self::Active => t!("活动", "active"),
            Self::Created => t!("创建", "created"),
        }
    }

    pub fn long_label(self) -> &'static str {
        match self {
            Self::History => t!("归档时间", "archived time"),
            Self::Active => t!("最后运行", "last active"),
            Self::Created => t!("创建时间", "created time"),
        }
    }

    pub fn timestamp(self, c: &Card) -> u64 {
        match self {
            Self::History => c.history_at,
            Self::Active => c.active_at,
            Self::Created => c.created_at,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortDir {
    #[default]
    Desc,
    Asc,
}

impl SortDir {
    pub fn toggle(self) -> Self {
        match self {
            Self::Desc => Self::Asc,
            Self::Asc => Self::Desc,
        }
    }

    pub fn arrow(self) -> &'static str {
        match self {
            Self::Desc => "↓",
            Self::Asc => "↑",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub tool: Option<String>,
    pub account: Option<String>,
    pub group: Option<String>,
    pub host: Option<String>,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        self.tool.is_none() && self.account.is_none() && self.group.is_none() && self.host.is_none()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn matches(&self, c: &Card) -> bool {
        self.tool.as_deref().is_none_or(|t| c.tool == t)
            && self.account.as_deref().is_none_or(|a| c.account == a)
            && self.group.as_deref().is_none_or(|g| c.group == g)
            && self.host.as_deref().is_none_or(|h| host_label(&c.host) == h)
    }

    fn matches_except(&self, c: &Card, skip: Facet) -> bool {
        (skip == Facet::Tool || self.tool.as_deref().is_none_or(|t| c.tool == t))
            && (skip == Facet::Account || self.account.as_deref().is_none_or(|a| c.account == a))
            && (skip == Facet::Group || self.group.as_deref().is_none_or(|g| c.group == g))
            && (skip == Facet::Host || self.host.as_deref().is_none_or(|h| host_label(&c.host) == h))
    }

    fn get(&self, facet: Facet) -> Option<&str> {
        match facet {
            Facet::Tool => self.tool.as_deref(),
            Facet::Account => self.account.as_deref(),
            Facet::Group => self.group.as_deref(),
            Facet::Host => self.host.as_deref(),
        }
    }

    fn set(&mut self, facet: Facet, value: Option<String>) {
        match facet {
            Facet::Tool => self.tool = value,
            Facet::Account => self.account = value,
            Facet::Group => self.group = value,
            Facet::Host => self.host = value,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Facet {
    #[default]
    Tool,
    Account,
    Group,
    Host,
}

impl Facet {
    const ALL: [Self; 4] = [Self::Tool, Self::Account, Self::Group, Self::Host];

    fn label(self) -> &'static str {
        match self {
            Self::Tool => t!("工具", "Harness"),
            Self::Account => t!("账号", "Account"),
            Self::Group => t!("分组", "Group"),
            Self::Host => t!("主机", "Host"),
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|&f| f == self).unwrap_or(0)
    }

    fn step(self, delta: isize) -> Self {
        let len = Self::ALL.len() as isize;
        let next = (self.index() as isize + delta).rem_euclid(len) as usize;
        Self::ALL[next]
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterMenu {
    pub facet: Facet,
    pub at: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LayoutMode {
    #[default]
    Auto,
    Right,
    Below,
    ListOnly,
}

impl LayoutMode {
    pub fn cycle(self, wide: bool) -> Self {
        if wide {
            match self {
                Self::Auto | Self::Right => Self::Below,
                Self::Below => Self::ListOnly,
                Self::ListOnly => Self::Right,
            }
        } else {
            match self {
                Self::Auto | Self::Below | Self::Right => Self::ListOnly,
                Self::ListOnly => Self::Below,
            }
        }
    }
}

fn search_entries(entries: &[Entry], query: &str) -> Vec<(Entry, u32)> {
    history::search_loaded(entries, query, None)
        .into_iter()
        .map(|h| (Entry { card: h.card, tasks: h.tasks, note: h.note }, h.score))
        .collect()
}

fn seed_entry(s: &Session, tasks: &HashMap<String, Vec<String>>, existing: Option<&Entry>) -> Entry {
    let mut card = existing.map(|e| e.card.clone()).unwrap_or_else(|| Card {
        version: 1,
        id: s.id.clone(),
        conv: s.conv.clone(),
        resumable: !s.conv.is_empty() && !matches!(s.tool.as_str(), "" | "shell"),
        created_at: s.created,
        active_at: s.created,
        ..Card::default()
    });
    card.id = s.id.clone();
    card.title = if s.title.is_empty() { card.title } else { s.title.clone() };
    card.group = s.group.clone();
    card.tool = s.tool.clone();
    card.account = s.account.clone();
    card.dir = s.dir.clone();
    if card.conv.is_empty() {
        card.conv = s.conv.clone();
    }
    card.created_at = s.created;
    card.history_at = s.history;
    if card.active_at == 0 {
        card.active_at = s.created;
    }
    Entry {
        card,
        tasks: tasks.get(&s.id).cloned().unwrap_or_default(),
        note: existing.map(|e| e.note.clone()).unwrap_or_default(),
    }
}

#[derive(Default)]
pub struct History {
    stamp: Option<Stamp>,
    synced: bool,
    pub agents: HashMap<String, Agent>,
    pub generation: u64,
    pub pending: Option<Request>,
    pub loading: bool,
    pub indexing: HashSet<String>,
    pub error: Option<String>,
    pub entries: Vec<Entry>,
    pub page: Option<Page>,
    pub hits: Vec<Entry>,
    pub selected: Option<usize>,
}

impl History {
    pub fn count(&self) -> usize {
        self.stamp.as_ref().map_or(self.entries.len(), |s| s.sessions.len())
    }

    pub fn agent_of(&self, tool: &str) -> Agent {
        self.agents.get(tool).copied().unwrap_or_else(|| kind_of(tool))
    }

    pub fn observe(&mut self, stamp: Option<Stamp>, searching: bool) -> bool {
        if self.stamp == stamp && stamp.is_some() {
            return false;
        }
        let scope_changed = match (&self.stamp, &stamp) {
            (Some(old), Some(new)) => !old.same_scope(new),
            _ => true,
        };
        let active = searching || self.page.is_some();
        self.stamp = stamp;
        self.synced = false;
        self.selected = None;
        if scope_changed {
            self.entries.clear();
            self.hits.clear();
            self.indexing.clear();
            self.agents.clear();
            if let Some(page) = &mut self.page {
                page.drop_picks();
                page.filter_menu = None;
                page.rows.clear();
            }
            self.reload(active, false);
            return true;
        }
        if let Some(st) = &self.stamp {
            let mut task_map: HashMap<String, Vec<String>> = HashMap::new();
            for (n, sid, title) in &st.tasks {
                task_map.entry(sid.clone()).or_default().push(format!("#{n} {title}"));
            }
            let by_id: HashMap<String, Entry> = self.entries.drain(..).map(|e| (e.card.id.clone(), e)).collect();
            let mut next = Vec::with_capacity(st.sessions.len());
            for s in &st.sessions {
                next.push(seed_entry(s, &task_map, by_id.get(&s.id)));
            }
            let keep: HashSet<&str> = next.iter().map(|e| e.card.id.as_str()).collect();
            self.indexing.retain(|id| keep.contains(id.as_str()));
            if let Some(page) = &mut self.page {
                page.retain_ids(&keep);
            }
            self.entries = next;
            if let Some(page) = &mut self.page {
                page.rebuild(&self.entries, true);
            }
            if st.sessions.is_empty() {
                self.generation += 1;
                self.pending = None;
                self.loading = false;
                self.synced = true;
                self.hits.clear();
                return true;
            }
        }
        self.reload(active, false);
        true
    }

    pub fn open(&mut self) {
        let hit_id = self.hit().map(|h| h.card.id.clone());
        let mut page = Page::default();
        if self.entries.is_empty()
            && let Some(st) = &self.stamp
            && !st.sessions.is_empty()
        {
            let mut task_map: HashMap<String, Vec<String>> = HashMap::new();
            for (n, sid, title) in &st.tasks {
                task_map.entry(sid.clone()).or_default().push(format!("#{n} {title}"));
            }
            self.entries = st.sessions.iter().map(|s| seed_entry(s, &task_map, None)).collect();
        }
        page.rebuild(&self.entries, false);
        if let Some(id) = hit_id
            && let Some(pos) = page.rows.iter().position(|e| e.card.id == id)
        {
            page.at = pos;
        }
        let priority = page.rows.get(page.at).map(|e| e.card.id.clone());
        self.page = Some(page);
        if self.synced && self.stamp.is_some() {
            self.loading = false;
            self.error = None;
        } else {
            self.reload_with(true, priority, false);
        }
    }

    pub fn reload(&mut self, active: bool, verify: bool) {
        let priority = self.page.as_ref().and_then(|p| p.rows.get(p.at)).map(|e| e.card.id.clone());
        self.reload_with(active, priority, verify);
    }

    fn reload_with(&mut self, active: bool, priority: Option<String>, verify: bool) {
        self.generation += 1;
        self.pending = active.then(|| Request::cards(self.generation, priority, verify));
        self.loading = active;
        if !active {
            self.indexing.clear();
        }
        self.error = None;
    }

    pub fn filter(&mut self, query: &str) {
        self.hits = if query.trim().is_empty() {
            vec![]
        } else {
            search_entries(&self.entries, query).into_iter().map(|(e, _)| e).collect()
        };
        self.selected = None;
    }

    pub fn loaded(&mut self, entries: Vec<Entry>, query: &str) {
        let selected = self.hit().map(|e| e.card.id.clone());
        self.loading = false;
        self.indexing.clear();
        self.synced = true;
        self.error = None;
        self.entries = entries;
        self.filter(query);
        self.selected = selected.and_then(|id| self.hits.iter().position(|e| e.card.id == id));
        if let Some(page) = &mut self.page {
            page.rebuild(&self.entries, true);
        }
    }

    pub fn failed(&mut self, err: String, query: &str) {
        self.loading = false;
        self.indexing.clear();
        self.synced = false;
        self.error = Some(err);
        self.entries.clear();
        self.filter(query);
        if let Some(page) = &mut self.page {
            page.drop_picks();
            page.rebuild(&self.entries, false);
        }
    }

    pub fn peeked(&mut self, entries: Vec<Entry>, pending: Vec<String>, agents: HashMap<String, Agent>, query: &str) {
        let selected = self.hit().map(|e| e.card.id.clone());
        self.agents.extend(agents);
        self.indexing = pending.into_iter().collect();
        self.loading = !self.indexing.is_empty();
        self.synced = self.indexing.is_empty();
        self.error = None;
        self.entries = entries;
        self.filter(query);
        self.selected = selected.and_then(|id| self.hits.iter().position(|e| e.card.id == id));
        if let Some(page) = &mut self.page {
            page.rebuild(&self.entries, true);
        }
    }

    pub fn patched(&mut self, id: &str, entry: Option<Entry>, query: &str) {
        let selected = self.hit().map(|e| e.card.id.clone());
        self.indexing.remove(id);
        if let Some(updated) = entry
            && let Some(slot) = self.entries.iter_mut().find(|e| e.card.id == id)
        {
            *slot = updated;
        }
        self.filter(query);
        self.selected = selected.and_then(|id| self.hits.iter().position(|e| e.card.id == id));
        if let Some(page) = &mut self.page {
            page.rebuild(&self.entries, true);
        }
    }

    pub fn finished(&mut self) {
        self.indexing.clear();
        self.loading = false;
        self.synced = true;
    }

    pub fn removed(&mut self, id: &str) {
        self.entries.retain(|e| e.card.id != id);
        self.hits.retain(|e| e.card.id != id);
        self.indexing.remove(id);
        if let Some(st) = &mut self.stamp {
            st.sessions.retain(|s| s.id != id);
        }
        if let Some(page) = &mut self.page {
            page.remove_id(id);
            page.rebuild(&self.entries, true);
        }
    }

    pub fn hit(&self) -> Option<&Entry> {
        self.hits.get(self.selected?)
    }

    pub fn current(&self) -> Option<&Entry> {
        match &self.page {
            Some(p) => p.rows.get(p.at),
            None => self.hit(),
        }
    }

    /// Returns the multi-selected rows (including committed ticks outside the active filter), or the highlighted row.
    pub fn targets(&self) -> Vec<&Entry> {
        let Some(page) = &self.page else { return self.hit().into_iter().collect() };
        if !page.picking() {
            return page.rows.get(page.at).into_iter().collect();
        }
        page.chosen().into_iter().filter_map(|id| self.entries.iter().find(|e| e.card.id == id)).collect()
    }
}

#[derive(Default)]
pub struct Page {
    pub typing: bool,
    pub filter_menu: Option<FilterMenu>,
    pub filter: Filter,
    pub sort_by: SortBy,
    pub sort_dir: SortDir,
    sort_pinned: bool,
    pub layout: LayoutMode,
    pub query: String,
    pub picked: Vec<String>,
    pub anchor: Option<String>,
    pub unpick: bool,
    pub rows: Vec<Entry>,
    pub at: usize,
    pub scroll: u16,
    pub list_area: Rect,
    pub list_start: usize,
    pub preview_area: Rect,
    pub preview_max: usize,
}

impl Page {
    pub fn rebuild(&mut self, entries: &[Entry], keep_cursor: bool) {
        let cur_id = keep_cursor.then(|| self.rows.get(self.at).map(|e| e.card.id.clone())).flatten();
        let mut items: Vec<(Entry, u32)> = if self.query.trim().is_empty() {
            entries.iter().filter(|e| self.filter.matches(&e.card)).cloned().map(|e| (e, 0)).collect()
        } else {
            search_entries(entries, &self.query).into_iter().filter(|(e, _)| self.filter.matches(&e.card)).collect()
        };
        let relevance = !self.query.trim().is_empty() && !self.sort_pinned;
        let by = self.sort_by;
        let dir = self.sort_dir;
        items.sort_by(|(a, sa), (b, sb)| {
            let primary = if relevance { sb.cmp(sa) } else { std::cmp::Ordering::Equal };
            let ka = by.timestamp(&a.card);
            let kb = by.timestamp(&b.card);
            let time = match dir {
                SortDir::Desc => kb.cmp(&ka),
                SortDir::Asc => ka.cmp(&kb),
            };
            let tie = b.card.history_at.max(b.card.active_at).cmp(&a.card.history_at.max(a.card.active_at));
            primary.then(time).then(tie).then_with(|| a.card.id.cmp(&b.card.id))
        });
        self.rows = items.into_iter().map(|(e, _)| e).collect();
        let all_ids: HashSet<&str> = entries.iter().map(|e| e.card.id.as_str()).collect();
        self.retain_ids(&all_ids);
        if let Some(id) = cur_id
            && let Some(pos) = self.rows.iter().position(|e| e.card.id == id)
        {
            self.at = pos;
        } else {
            self.at = self.at.min(self.rows.len().saturating_sub(1));
            self.scroll = 0;
        }
    }

    pub fn step(&mut self, d: isize) {
        if self.filter_menu.is_none() {
            let prev = self.at;
            self.at = self.at.saturating_add_signed(d).min(self.rows.len().saturating_sub(1));
            if self.at != prev {
                self.scroll = 0;
            }
        }
    }

    pub fn scroll_preview(&mut self, d: isize) {
        let next = self.scroll.saturating_add_signed(d as i16) as usize;
        self.scroll = next.min(self.preview_max) as u16;
    }

    pub fn click_at(&mut self, col: u16, row: u16) -> bool {
        let pos = ratatui::layout::Position::new(col, row);
        if self.list_area.contains(pos) {
            let idx = self.list_start + (row - self.list_area.y) as usize;
            if idx < self.rows.len() {
                if self.at != idx {
                    self.at = idx;
                    self.scroll = 0;
                }
                return true;
            }
        }
        false
    }

    pub fn cycle_tool(&mut self, entries: &[Entry], forward: bool) {
        let opts = facet_options(entries, &self.filter, &self.query, Facet::Tool);
        if opts.is_empty() {
            return;
        }
        let mut ring: Vec<Option<String>> = vec![None];
        ring.extend(opts.into_iter().map(|(v, _)| Some(v)));
        let cur = ring.iter().position(|v| v == &self.filter.tool).unwrap_or(0);
        let next = if forward { (cur + 1) % ring.len() } else { (cur + ring.len() - 1) % ring.len() };
        self.filter.tool = ring[next].clone();
        self.at = 0;
        self.rebuild(entries, true);
    }

    pub fn cycle_sort(&mut self, entries: &[Entry]) {
        self.sort_by = self.sort_by.next();
        self.sort_dir = SortDir::Desc;
        self.sort_pinned = true;
        self.rebuild(entries, true);
    }

    pub fn flip_sort(&mut self, entries: &[Entry]) {
        self.sort_dir = self.sort_dir.toggle();
        self.sort_pinned = true;
        self.rebuild(entries, true);
    }

    /// Matches main-list yazi-style range selection (`ui/pick.rs`).
    pub fn picking(&self) -> bool {
        !self.picked.is_empty() || self.anchor.is_some()
    }

    fn range(&self) -> Option<std::ops::RangeInclusive<usize>> {
        let a = self.anchor.as_deref()?;
        let at = self.rows.iter().position(|e| e.card.id == a)?;
        if self.rows.is_empty() {
            return None;
        }
        let cur = self.at.min(self.rows.len() - 1);
        Some(at.min(cur)..=at.max(cur))
    }

    /// Selected session IDs: committed ticks plus (or minus, when `unpick`) the live range,
    /// followed by committed ticks currently hidden by search/filters.
    pub fn chosen(&self) -> Vec<String> {
        let ranged: Vec<&str> = self.range().map_or(vec![], |r| r.map(|i| self.rows[i].card.id.as_str()).collect());
        let on = |id: &str| match self.unpick {
            true => self.picked.iter().any(|x| x == id) && !ranged.contains(&id),
            false => self.picked.iter().any(|x| x == id) || ranged.contains(&id),
        };
        let mut out: Vec<String> = self.rows.iter().map(|e| &e.card.id).filter(|id| on(id)).cloned().collect();
        for id in &self.picked {
            if on(id) && !out.contains(id) {
                out.push(id.clone());
            }
        }
        out
    }

    pub fn start_pick(&mut self, unpick: bool) {
        let Some(id) = self.rows.get(self.at).map(|e| e.card.id.clone()) else { return };
        self.unpick = unpick;
        self.anchor = Some(id);
    }

    pub fn commit_range(&mut self) {
        if self.anchor.is_some() {
            self.picked = self.chosen();
            self.anchor = None;
            self.unpick = false;
        }
    }

    pub fn tick(&mut self) {
        let Some(id) = self.rows.get(self.at).map(|e| e.card.id.clone()) else { return };
        if self.picked.contains(&id) {
            self.picked.retain(|x| x != &id);
        } else {
            self.picked.push(id);
        }
        self.step(1);
    }

    pub fn drop_picks(&mut self) {
        self.picked.clear();
        self.anchor = None;
        self.unpick = false;
    }

    fn remove_id(&mut self, id: &str) {
        self.picked.retain(|x| x != id);
        if self.anchor.as_deref() == Some(id) {
            self.anchor = None;
            self.unpick = false;
        }
    }

    fn retain_ids(&mut self, keep: &HashSet<&str>) {
        self.picked.retain(|id| keep.contains(id.as_str()));
        if self.anchor.as_deref().is_some_and(|a| !keep.contains(a)) {
            self.anchor = None;
            self.unpick = false;
        }
    }

    /// Consume filter modal, search typing, and cursor navigation before action keys.
    pub fn navigate(&mut self, entries: &[Entry], key: KeyEvent) -> bool {
        if self.filter_menu.is_some() {
            self.navigate_filter(entries, key);
            return true;
        }
        if self.typing {
            match key.code {
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => self.query.push(c),
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.query.clear();
                }
                KeyCode::Esc => {
                    self.query.clear();
                    self.sort_pinned = false;
                    self.typing = false;
                }
                KeyCode::Enter => {
                    self.typing = false;
                    return true;
                }
                KeyCode::Down | KeyCode::Up => {
                    self.step(if key.code == KeyCode::Down { 1 } else { -1 });
                    return true;
                }
                _ => return true,
            }
            if self.query.is_empty() {
                self.sort_pinned = false;
            }
            self.at = 0;
            self.rebuild(entries, false);
            return true;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('u') => self.scroll_preview(-8),
                KeyCode::Char('d') => self.scroll_preview(8),
                _ => return false,
            }
            return true;
        }
        match key.code {
            KeyCode::Char('/') => self.typing = true,
            KeyCode::Tab => self.cycle_tool(entries, true),
            KeyCode::BackTab => self.cycle_tool(entries, false),
            KeyCode::Char('F') => {
                let facet = Facet::Tool;
                let opts = facet_options(entries, &self.filter, &self.query, facet);
                let at = self.filter.get(facet).and_then(|v| opts.iter().position(|(x, _)| x == v).map(|i| i + 1)).unwrap_or(0);
                self.filter_menu = Some(FilterMenu { facet, at });
            }
            KeyCode::Char('s') => self.cycle_sort(entries),
            KeyCode::Char('S') => self.flip_sort(entries),
            KeyCode::Char(c @ ('v' | 'V')) => self.start_pick(c == 'V'),
            KeyCode::Char(' ') if self.picking() => self.tick(),
            KeyCode::Esc if self.anchor.is_some() => self.commit_range(),
            KeyCode::Esc if !self.picked.is_empty() => self.picked.clear(),
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.clear();
                self.sort_pinned = false;
                self.rebuild(entries, true);
            }
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.rebuild(entries, true);
            }
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Home | KeyCode::Char('g') => self.step(isize::MIN),
            KeyCode::End | KeyCode::Char('G') => self.step(isize::MAX),
            KeyCode::PageUp => self.scroll_preview(-8),
            KeyCode::PageDown => self.scroll_preview(8),
            _ => return false,
        }
        true
    }

    fn navigate_filter(&mut self, entries: &[Entry], key: KeyEvent) {
        let Some(mut menu) = self.filter_menu.clone() else { return };
        let switch = |facet: Facet, filter: &Filter, query: &str| {
            let opts = facet_options(entries, filter, query, facet);
            let at = filter.get(facet).and_then(|v| opts.iter().position(|(x, _)| x == v).map(|i| i + 1)).unwrap_or(0);
            FilterMenu { facet, at }
        };
        let opts = facet_options(entries, &self.filter, &self.query, menu.facet);
        let len = opts.len() + 1;
        match key.code {
            KeyCode::Esc | KeyCode::Char('F' | 'q') => {
                self.filter_menu = None;
                return;
            }
            KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => menu = switch(menu.facet.step(-1), &self.filter, &self.query),
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => menu = switch(menu.facet.step(1), &self.filter, &self.query),
            KeyCode::Char('1') => menu = switch(Facet::Tool, &self.filter, &self.query),
            KeyCode::Char('2') => menu = switch(Facet::Account, &self.filter, &self.query),
            KeyCode::Char('3') => menu = switch(Facet::Group, &self.filter, &self.query),
            KeyCode::Char('4') => menu = switch(Facet::Host, &self.filter, &self.query),
            KeyCode::Down | KeyCode::Char('j') => menu.at = (menu.at + 1) % len,
            KeyCode::Up | KeyCode::Char('k') => menu.at = (menu.at + len - 1) % len,
            KeyCode::Char('c' | 'x') => {
                self.filter.clear();
                self.rebuild(entries, true);
                menu = switch(menu.facet, &self.filter, &self.query);
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let next = if menu.at == 0 {
                    None
                } else {
                    let chosen = opts[menu.at - 1].0.clone();
                    if self.filter.get(menu.facet) == Some(chosen.as_str()) { None } else { Some(chosen) }
                };
                self.filter.set(menu.facet, next);
                self.at = 0;
                self.rebuild(entries, true);
                if key.code == KeyCode::Enter {
                    self.filter_menu = None;
                    return;
                }
            }
            _ => {}
        }
        self.filter_menu = Some(menu);
    }
}

fn facet_options(entries: &[Entry], filter: &Filter, query: &str, facet: Facet) -> Vec<(String, usize)> {
    let base: Vec<&Entry> = if query.trim().is_empty() {
        entries.iter().collect()
    } else {
        let matched: HashSet<String> = history::search_loaded(entries, query, None).into_iter().map(|h| h.card.id).collect();
        entries.iter().filter(|e| matched.contains(&e.card.id)).collect()
    };
    let mut counts: HashMap<String, usize> = HashMap::new();
    for e in base {
        if !filter.matches_except(&e.card, facet) {
            continue;
        }
        let val = match facet {
            Facet::Tool => e.card.tool.clone(),
            Facet::Account => e.card.account.clone(),
            Facet::Group => e.card.group.clone(),
            Facet::Host => host_label(&e.card.host).to_string(),
        };
        *counts.entry(val).or_default() += 1;
    }
    if let Some(active) = filter.get(facet) {
        counts.entry(active.to_string()).or_insert(0);
    }
    let mut out: Vec<(String, usize)> = counts.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// Compact History row used inside the main list's `/` penetrating search results.
pub fn row(entry: &Entry, width: usize, badge: bool) -> Line<'static> {
    let c = &entry.card;
    let agent = kind_of(&c.tool);
    let (dot, dot_st) = swatch(agent);
    let harness = harness_name(agent, &c.tool);
    let mark = if badge { t!("历史 ", "history ") } else { "" };
    let flag = if c.resumable { "" } else { t!("新开 ", "fresh ") };
    let ago = compact_age(c.history_at.max(c.active_at), paths::now());
    let who = if c.account.is_empty() { String::new() } else { format!(":{}", clip(&c.account, 8).trim_end()) };
    let remote = !c.host.is_empty() && c.host != LOCAL_HOST;
    let host = if remote { format!(" @{}", clip(&c.host, 10).trim_end()) } else { String::new() };
    let fixed = mark.width() + 2 + harness.width() + who.width() + host.width() + 2 + flag.width() + ago.width() + 2;
    let room = width.saturating_sub(fixed);
    let group_raw = group_filter_label(&c.group);
    let show_group = room >= 20;
    let group_w = if show_group { (room / 3).min(12) } else { 0 };
    let title_w = room.saturating_sub(if show_group { group_w + 2 } else { 0 }).max(4);
    let mut left = vec![
        Span::styled(mark, theme::accent().add_modifier(Modifier::BOLD)),
        Span::styled(format!("{dot} "), dot_st),
        Span::styled(harness, agent_style(agent)),
    ];
    if !who.is_empty() {
        left.push(Span::styled(who, dim()));
    }
    left.push(Span::raw("  "));
    if !flag.is_empty() {
        left.push(Span::styled(flag, theme::warn()));
    }
    left.push(Span::raw(clip(&c.title, title_w).trim_end().to_string()));
    if show_group {
        left.push(Span::raw("  "));
        left.push(Span::styled(clip(&group_raw, group_w).trim_end().to_string(), dim()));
    }
    if !host.is_empty() {
        left.push(Span::styled(host, theme::accent()));
    }
    spread(left, vec![Span::styled(ago, dim())], width)
}

struct Columns {
    nums: bool,
    short_tool: bool,
    tool_w: usize,
    acct_w: usize,
    group_w: usize,
    host_w: usize,
    age_w: usize,
    show_flags: bool,
    show_fresh: bool,
}

fn columns(all: &[Entry], visible: &[Entry], width: usize, agents: &HashMap<String, Agent>) -> Columns {
    let any_remote = all.iter().any(|e| !e.card.host.is_empty() && e.card.host != LOCAL_HOST);
    let any_acct = all.iter().any(|e| !e.card.account.is_empty());
    let nums = width >= 54;
    let short_tool = width < 48;
    let tool_w = visible
        .iter()
        .map(|e| {
            let a = agents.get(&e.card.tool).copied().unwrap_or_else(|| kind_of(&e.card.tool));
            if short_tool { harness_short(a, &e.card.tool).width() } else { harness_name(a, &e.card.tool).width() }
        })
        .max()
        .unwrap_or(3)
        .min(if short_tool { 4 } else { 8 });
    let acct_w = if any_acct && width >= 36 {
        visible.iter().map(|e| account_label(&e.card.account).width()).max().unwrap_or(1).clamp(2, if width >= 66 { 10 } else { 7 })
    } else {
        0
    };
    let host_w = if any_remote && width >= 50 {
        visible.iter().map(|e| host_label(&e.card.host).width()).max().unwrap_or(5).clamp(5, 11)
    } else {
        0
    };
    let group_w = if width >= 62 { (width / 5).clamp(6, 13) } else { 0 };
    let age_w = data::age_w().max(4);
    let show_flags = width >= 44;
    let show_fresh = width >= 40;
    Columns { nums, short_tool, tool_w, acct_w, group_w, host_w, age_w, show_flags, show_fresh }
}

fn page_row(
    entry: &Entry,
    num: usize,
    width: usize,
    col: &Columns,
    agent: Agent,
    sort_by: SortBy,
    now: u64,
    selected: bool,
    ticked: bool,
    indexing: bool,
) -> Line<'static> {
    let c = &entry.card;
    let green = Style::new().fg(theme::pal().green);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;

    if ticked {
        if col.nums {
            spans.push(Span::styled("▌", green));
            spans.push(Span::styled(format!("{num:>2} "), green.add_modifier(Modifier::BOLD)));
            used += 4;
        } else {
            spans.push(Span::styled("▌ ", green));
            used += 2;
        }
    } else if col.nums {
        spans.push(Span::styled(format!(" {num:>2} "), dim()));
        used += 4;
    } else {
        spans.push(Span::raw("  "));
        used += 2;
    }

    let (dot, dot_st) = swatch(agent);
    let h_name = if col.short_tool { harness_short(agent, &c.tool) } else { harness_name(agent, &c.tool) };
    spans.push(Span::styled(dot, dot_st));
    spans.push(Span::raw(" "));
    let h_st = if selected { agent_style(agent).add_modifier(Modifier::BOLD) } else { agent_style(agent) };
    spans.push(Span::styled(clip(&h_name, col.tool_w), h_st));
    spans.push(Span::raw(" "));
    used += 2 + col.tool_w + 1;

    if col.acct_w > 0 {
        let acct = account_label(&c.account);
        let a_st = if c.account.is_empty() { theme::faint() } else { dim() };
        spans.push(Span::styled(clip(acct, col.acct_w), a_st));
        spans.push(Span::raw(" "));
        used += col.acct_w + 1;
    }

    let fresh = if col.show_fresh && !c.resumable { t!(" 新开", " new") } else { "" };
    let flag = if !col.show_flags {
        ""
    } else if !entry.note.is_empty() {
        "✎"
    } else if indexing {
        "·"
    } else {
        " "
    };
    let tail_w = if col.show_flags { 2 } else { 0 }
        + if col.group_w > 0 { col.group_w + 1 } else { 0 }
        + if col.host_w > 0 { col.host_w + 1 } else { 0 }
        + col.age_w
        + 1;
    let title_budget = width.saturating_sub(used + tail_w).max(6);
    let title_room = if fresh.width() + 4 <= title_budget { title_budget - fresh.width() } else { title_budget };
    let title_shown = clip(&c.title, title_room).trim_end().to_string();
    let title_st = if selected { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() };
    let pad = title_budget.saturating_sub(title_shown.width() + if fresh.width() + 4 <= title_budget { fresh.width() } else { 0 });
    spans.push(Span::styled(title_shown, title_st));
    if !fresh.is_empty() && fresh.width() + 4 <= title_budget {
        spans.push(Span::styled(fresh, theme::warn()));
    }
    spans.push(Span::raw(" ".repeat(pad)));

    if col.show_flags {
        let f_st = if !entry.note.is_empty() { theme::warn() } else { theme::faint() };
        spans.push(Span::raw(" "));
        spans.push(Span::styled(flag, f_st));
    }
    if col.group_w > 0 {
        let g = group_filter_label(&c.group);
        spans.push(Span::raw(" "));
        spans.push(Span::styled(clip(&g, col.group_w), dim()));
    }
    if col.host_w > 0 {
        let h = host_label(&c.host);
        let st = if h == LOCAL_HOST { theme::faint() } else { Style::new().fg(theme::pal().accent) };
        spans.push(Span::raw(" "));
        spans.push(Span::styled(clip(h, col.host_w), st));
    }
    let when = compact_age(sort_by.timestamp(c), now);
    spans.push(Span::raw(" "));
    spans.push(Span::styled(format!("{}{when}", " ".repeat(col.age_w.saturating_sub(when.width()))), dim()));
    Line::from(spans)
}

fn subheading(label: &str, w: usize) -> Line<'static> {
    let lead = format!("{label} ");
    Line::from(vec![
        Span::styled(lead.clone(), dim().add_modifier(Modifier::BOLD)),
        Span::styled("─".repeat(w.saturating_sub(lead.width())), theme::faint()),
    ])
}

/// Preview panel shared by the History page and main-list `/` penetrating search.
pub fn preview(f: &mut Frame, area: Rect, entry: &Entry, scroll: u16) -> usize {
    preview_with(f, area, entry, scroll, kind_of(&entry.card.tool), SortBy::History, false, true)
}

#[allow(clippy::too_many_arguments)]
fn preview_with(
    f: &mut Frame,
    area: Rect,
    entry: &Entry,
    scroll: u16,
    agent: Agent,
    sort_by: SortBy,
    indexing: bool,
    side: bool,
) -> usize {
    if area.width < 6 || area.height == 0 {
        return 0;
    }
    f.buffer_mut().set_style(area, theme::raised());
    let inner = if side && area.width >= 20 {
        Rect { x: area.x + 2, width: area.width.saturating_sub(4), ..area }
    } else {
        Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area }
    };
    let w = inner.width as usize;
    let c = &entry.card;
    let now = paths::now();
    let (dot, dot_st) = swatch(agent);
    let badge = words::agent_label(agent, if c.account.is_empty() { &c.tool } else { &c.account });
    let badge_span = Span::styled(clip(&badge, (w / 3).max(10)).trim_end().to_string(), agent_style(agent).add_modifier(Modifier::BOLD));

    let fresh_tag = if c.resumable { "" } else { t!(" 新开", " fresh") };
    let title_room = w.saturating_sub(2 + fresh_tag.width() + badge_span.content.width() + 2).max(6);
    let mut left_title = vec![
        Span::styled(dot, dot_st),
        Span::raw(" "),
        Span::styled(clip(&c.title, title_room).trim_end().to_string(), Style::new().add_modifier(Modifier::BOLD)),
    ];
    if !fresh_tag.is_empty() {
        left_title.push(Span::styled(fresh_tag, theme::warn()));
    }

    let mut head_lines: Vec<Line<'static>> = if side {
        vec![spread(left_title, vec![badge_span], w)]
    } else {
        let rule_w = w.saturating_sub(
            2 + left_title.iter().map(|s| s.content.width()).sum::<usize>() + badge_span.content.width() + 4,
        );
        let mut line = vec![Span::styled("─ ", theme::rule())];
        line.extend(left_title);
        line.push(Span::raw(" "));
        line.push(Span::styled("─".repeat(rule_w), theme::rule()));
        line.push(Span::raw(" "));
        line.push(badge_span);
        line.push(Span::styled(" ─", theme::rule()));
        vec![Line::from(line)]
    };

    let host = host_label(&c.host);
    let mut meta = vec![
        Span::styled(harness_name(agent, &c.tool), agent_style(agent)),
        Span::styled(" · ", theme::faint()),
        Span::styled(tr!("账号 ", "acct "), dim()),
        Span::styled(account_filter_label(&c.account), Style::new()),
        Span::styled(" · ", theme::faint()),
        Span::styled(tr!("主机 ", "host "), dim()),
        Span::styled(host.to_string(), if host == LOCAL_HOST { Style::new() } else { Style::new().fg(theme::pal().accent) }),
        Span::styled(" · ", theme::faint()),
        Span::styled(group_filter_label(&c.group), dim()),
    ];
    if !c.id.is_empty() && w >= 48 {
        let used: usize = meta.iter().map(|s| s.content.width()).sum();
        if used + 3 + c.id.width() <= w {
            meta.push(Span::styled(" · ", theme::faint()));
            meta.push(Span::styled(c.id.clone(), theme::faint()));
        }
    }
    head_lines.push(Line::from(meta));
    head_lines.push(Line::styled("─".repeat(w), theme::rule()));

    let head_h = (head_lines.len() as u16).min(inner.height);
    f.render_widget(Paragraph::new(head_lines), Rect { height: head_h, ..inner });
    let body = Rect { y: inner.y + head_h, height: inner.height - head_h, ..inner };
    if body.height == 0 {
        return 0;
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    if !c.resumable {
        for l in wrap_width(
            t!("无原对话可续，按 ⏎ 将按原目录新开", "No conversation to resume. Enter starts fresh in the original directory."),
            w,
        ) {
            lines.push(Line::styled(l, theme::warn()));
        }
        lines.push(Line::default());
    }

    let dir_text = words::tilde(&c.dir);
    let mut dir_spans = vec![
        Span::styled(format!("{}  ", t!("目录", "Dir ")), dim()),
        Span::raw(clip_left(&dir_text, w.saturating_sub(if c.branch.is_empty() { 6 } else { c.branch.width() + 11 }))),
    ];
    if !c.branch.is_empty() {
        dir_spans.push(Span::styled("  ⎇ ", theme::faint()));
        dir_spans.push(Span::styled(c.branch.clone(), Style::new().fg(theme::pal().green)));
    }
    lines.push(Line::from(dir_spans));

    let ts_cell = |kind: SortBy, ts: u64| -> Vec<Span<'static>> {
        let active = kind == sort_by;
        let lbl_st = if active { theme::accent().add_modifier(Modifier::BOLD) } else { dim() };
        let val_st = if active { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() };
        vec![Span::styled(format!("{}  ", kind.label()), lbl_st), Span::styled(format_clock(ts, now), val_st)]
    };
    let turns = if indexing {
        tr!("{} 轮 · 同步中…", "{} turns · syncing…", c.turn_count)
    } else {
        tr!("{} 轮", "{} turns", c.turn_count)
    };
    let turn_cell = vec![Span::styled(format!("{}  ", t!("轮次", "Turn")), dim()), Span::raw(turns)];

    if w >= 52 {
        let half = w / 2;
        let pair = |mut a: Vec<Span<'static>>, b: Vec<Span<'static>>| {
            let aw: usize = a.iter().map(|s| s.content.width()).sum();
            a.push(Span::raw(" ".repeat(half.saturating_sub(aw).max(2))));
            a.extend(b);
            Line::from(a)
        };
        lines.push(pair(ts_cell(SortBy::History, c.history_at), ts_cell(SortBy::Active, c.active_at)));
        lines.push(pair(ts_cell(SortBy::Created, c.created_at), turn_cell));
    } else {
        lines.push(Line::from(ts_cell(SortBy::History, c.history_at)));
        lines.push(Line::from(ts_cell(SortBy::Active, c.active_at)));
        lines.push(Line::from(ts_cell(SortBy::Created, c.created_at)));
        lines.push(Line::from(turn_cell));
    }

    if !c.first_prompt.is_empty() {
        lines.push(Line::default());
        lines.push(subheading(t!("首句意图", "First prompt"), w));
        for l in wrap_width(&c.first_prompt.replace('\n', " "), w) {
            lines.push(Line::raw(l));
        }
    }
    if !c.last_reply.is_empty() {
        lines.push(Line::default());
        lines.push(subheading(t!("末轮结论", "Last reply"), w));
        for l in wrap_width(&c.last_reply.replace('\n', " "), w) {
            lines.push(Line::raw(l));
        }
    }
    if !c.files.is_empty() {
        lines.push(Line::default());
        lines.push(subheading(&tr!("{} ({})", "{} ({})", t!("涉及文件", "Files"), c.files.len()), w));
        for file in &c.files {
            lines.push(Line::from(vec![Span::styled("· ", theme::faint()), Span::raw(clip_left(file, w.saturating_sub(2)))]));
        }
    }
    if !entry.tasks.is_empty() {
        lines.push(Line::default());
        lines.push(subheading(t!("关联任务", "Tasks"), w));
        for task in &entry.tasks {
            for l in wrap_width(&format!("· {task}"), w) {
                lines.push(Line::raw(l));
            }
        }
    }
    if !entry.note.is_empty() {
        lines.push(Line::default());
        lines.push(subheading(t!("便签", "Note"), w));
        for l in wrap_width(&entry.note.replace('\n', " "), w.saturating_sub(2)) {
            lines.push(Line::from(vec![Span::styled("✎ ", theme::warn()), Span::styled(l, theme::warn())]));
        }
    }

    let max = lines.len().saturating_sub(body.height as usize);
    let clamped = (scroll as usize).min(max);
    f.render_widget(Paragraph::new(lines).scroll((clamped as u16, 0)), body);
    if clamped < max {
        let more = tr!(" ↓ 还有 {} 行 ", " ↓ {} more ", max - clamped);
        let mw = more.width() as u16;
        if body.width > mw {
            let tag = Rect { x: body.right() - mw, y: body.bottom() - 1, width: mw, height: 1 };
            f.render_widget(Paragraph::new(Line::styled(more, dim())), tag);
        }
    }
    max
}

pub fn keys() -> Vec<crate::sheet::Key> {
    use crate::sheet::key;
    vec![
        key("⏎", t!("恢复并启动", "resume & start")),
        key("r", t!("放回主列表(支持多选)", "restore to list (batch)")),
        key("Z", t!("只读查看对话/轨迹", "read-only trace")),
        key("c", t!("复制(c回复 b引用 i/s/p/a)", "copy menu")),
        key("/", t!("搜索(标题/文件/工具/账号/主机)", "search cards")),
        key("Tab", t!("快速切换工具筛选", "cycle harness filter")),
        key("F", t!("筛选(工具/账号/分组/主机)", "filter menu")),
        key("s", t!("切换排序(归档/活动/创建)", "cycle sort field")),
        key("S", t!("反转排序方向", "reverse sort order")),
        key("v / V", t!("连选 / 取消连选(j/k 扩展)", "range select / unselect")),
        key(t!("空格", "Space"), t!("多选时勾选并下移", "tick and move down")),
        key("L", t!("切换预览布局", "cycle preview layout")),
        key("^R", t!("强制刷新全部卡片", "refresh all cards")),
        key("Pg↑↓", t!("滚动预览(^U/^D)", "scroll preview (^U/^D)")),
        key("b / Esc", t!("返回主列表", "back to list")),
    ]
}

fn draw_cursor_bridge(f: &mut Frame, y: u16, x_start: u16, x_end: u16) {
    let accent = theme::pal().accent;
    let full = f.area();
    if y < full.top() || y >= full.bottom() {
        return;
    }
    let buf = f.buffer_mut();
    let left = x_start.saturating_sub(1).max(full.left());
    let right = x_end.min(full.right());
    if right > left {
        buf.set_style(Rect { x: left, y, width: right - left, height: 1 }, theme::raised());
        if left < x_start || buf[(left, y)].symbol() != "▌" {
            buf[(left, y)].set_symbol("▌").set_fg(accent);
        }
    }
}

pub fn draw(f: &mut Frame, h: &mut History, message: Option<String>, copy_hint: Option<Line<'static>>) {
    let Some(page) = &h.page else { return };
    let full = f.area();
    f.buffer_mut().set_style(full, theme::ground());
    let roomy = full.width >= 100 && full.height >= 30;
    let area = if roomy {
        Rect { x: full.x + 3, y: full.y + 1, width: full.width - 6, height: full.height - 2 }
    } else {
        full
    };
    let gap = u16::from(roomy);
    let [main, _, foot] = Layout::vertical([Constraint::Fill(1), Constraint::Length(gap), Constraint::Length(1)]).areas(area);

    let wide = main.width >= 90;
    let mode = match page.layout {
        LayoutMode::Auto => if wide { LayoutMode::Right } else { LayoutMode::Below },
        other => other,
    };
    let show_facet_bar = main.height >= 12 && (!h.entries.is_empty() || !page.filter.is_empty());
    let head_h = if show_facet_bar { 2 } else { 1 };

    let (left_head, list_area, prev_area, side_preview, bridge_to) = if mode == LayoutMode::Right && main.width >= 76 {
        let list_w = (main.width * 13 / 25).clamp(48, 78).min(main.width.saturating_sub(28));
        let [left_col, _, right_col] =
            Layout::horizontal([Constraint::Length(list_w), Constraint::Length(3), Constraint::Fill(1)]).areas(main);
        let [lh, _, la] = Layout::vertical([Constraint::Length(head_h), Constraint::Length(gap), Constraint::Fill(1)]).areas(left_col);
        let up = u16::from(roomy && right_col.y > full.y);
        let down = u16::from(roomy && right_col.bottom() + 1 == foot.y);
        let pa = Rect { y: right_col.y - up, height: right_col.height + up + down, ..right_col };
        (lh, la, Some(pa), true, right_col.x)
    } else {
        let [lh, _, body] = Layout::vertical([Constraint::Length(head_h), Constraint::Length(gap), Constraint::Fill(1)]).areas(main);
        if mode == LayoutMode::ListOnly || body.height < 8 {
            (lh, body, None, false, body.right())
        } else {
            let top_h = (body.height * 2 / 5).max(4).min(body.height.saturating_sub(4));
            let [la, pa] = Layout::vertical([Constraint::Length(top_h), Constraint::Fill(1)]).areas(body);
            (lh, la, Some(pa), false, la.right())
        }
    };

    // Header row 1: chip, count, selection/search, sync status, sort indicator.
    let hw = left_head.width as usize;
    let shown = page.rows.len();
    let total = h.entries.len().max(h.count());
    let pos = if shown == 0 { 0 } else { page.at + 1 };
    let count_text = if shown == total || total == 0 {
        format!("  {pos}/{shown}")
    } else {
        format!("  {pos}/{shown}/{total}")
    };
    let mut left_spans = vec![
        Span::styled(format!(" {} ", t!("历史", "History")), theme::chip()),
        Span::styled(count_text, dim()),
    ];
    let chosen = page.chosen();
    let chosen_set: HashSet<&str> = chosen.iter().map(String::as_str).collect();
    if page.picking() {
        let count = tr!("已选 {}", "{} selected", chosen.len());
        let badge = match page.anchor {
            Some(_) if page.unpick => button(&format!("{} · {count}", t!("取消选中", "unselect")), theme::pal().red),
            Some(_) => button(&format!("{} · {count}", t!("连选", "range")), theme::pal().green),
            None => button(&count, theme::pal().green),
        };
        left_spans.push(Span::raw("  "));
        left_spans.push(badge);
    }
    if page.typing || !page.query.is_empty() {
        let cur = if page.typing { "▏" } else { "" };
        left_spans.push(Span::raw("  "));
        left_spans.push(Span::styled("/ ", theme::accent().add_modifier(Modifier::BOLD)));
        left_spans.push(Span::styled(
            clip_left(&format!("{}{cur}", page.query), hw.saturating_sub(30).max(8)),
            Style::new().add_modifier(Modifier::BOLD),
        ));
    }
    let mut right_spans = Vec::new();
    if !h.indexing.is_empty() {
        right_spans.push(Span::styled(tr!("同步 {}  ", "sync {}  ", h.indexing.len()), theme::faint()));
    } else if h.loading {
        right_spans.push(Span::styled(t!("读取中…  ", "loading…  "), dim()));
    }
    let sort_tag = format!("{} {}", page.sort_dir.arrow(), page.sort_by.label());
    let sort_st = if page.sort_pinned { theme::accent() } else { dim() };
    right_spans.push(Span::styled(sort_tag, sort_st));
    f.render_widget(Paragraph::new(spread(left_spans, right_spans, hw)), Rect { height: 1, ..left_head });

    // Header row 2: harness facet tabs + active account/group/host chips.
    if show_facet_bar {
        let mut fspans = Vec::new();
        let all_opts = facet_options(&h.entries, &page.filter, &page.query, Facet::Tool);
        let all_count: usize = all_opts.iter().map(|(_, n)| *n).sum();
        fspans.extend(tab(t!("全部", "All"), all_count, page.filter.tool.is_none()));
        let mut fw: usize = fspans.iter().map(|s| s.content.width()).sum();
        let mut active_chips = Vec::new();
        if let Some(a) = &page.filter.account {
            active_chips.push(tr!("账号:{}", "acct:{}", account_filter_label(a)));
        }
        if let Some(g) = &page.filter.group {
            active_chips.push(tr!("分组:{}", "grp:{}", group_filter_label(g)));
        }
        if let Some(ho) = &page.filter.host {
            active_chips.push(tr!("主机:{}", "host:{}", ho));
        }
        let chip_w: usize = active_chips.iter().map(|c| c.width() + 3).sum();
        for (tool, n) in all_opts {
            let a = h.agent_of(&tool);
            let name = harness_name(a, &tool);
            let lit = page.filter.tool.as_deref() == Some(tool.as_str());
            let need = 2 + 2 + name.width() + 1 + n.to_string().len();
            if fw + need + chip_w > hw {
                break;
            }
            fspans.push(Span::raw("  "));
            let (dot, dot_st) = swatch(a);
            fspans.push(Span::styled(format!("{dot} "), dot_st));
            fspans.extend(tab(&name, n, lit));
            fw += need;
        }
        for chip in active_chips {
            fspans.push(Span::raw(" "));
            fspans.push(Span::styled(
                format!(" {chip} "),
                Style::new().fg(theme::pal().accent).bg(theme::pal().sel).add_modifier(Modifier::BOLD),
            ));
        }
        f.render_widget(Paragraph::new(Line::from(fspans)), Rect { y: left_head.y + 1, height: 1, ..left_head });
    }

    // List body.
    let height = list_area.height as usize;
    let start = if height == 0 { 0 } else { page.at.saturating_sub(height / 2).min(shown.saturating_sub(height)) };
    let now = paths::now();
    if shown == 0 {
        let msg = match &h.error {
            Some(err) => err.as_str(),
            None if h.loading => t!("正在读取历史卡片…", "Loading History cards…"),
            None if page.query.is_empty() && page.filter.is_empty() => {
                t!("暂无历史会话 · 在主列表按 d 移入历史", "History is empty. Press d in the main list to move a session here.")
            }
            None => t!("没有匹配的历史会话 · Esc 清除筛选", "No matches in History. Esc clears filters."),
        };
        let pad = Rect { x: list_area.x + 1, width: list_area.width.saturating_sub(2), ..list_area };
        f.render_widget(Paragraph::new(msg).style(dim()), pad);
    } else {
        let visible = &page.rows[start..(start + height).min(shown)];
        let col = columns(&h.entries, visible, list_area.width as usize, &h.agents);
        for (i, entry) in visible.iter().enumerate() {
            let idx = start + i;
            let y = list_area.y + i as u16;
            let selected = idx == page.at;
            let ticked = chosen_set.contains(entry.card.id.as_str());
            let line = page_row(
                entry,
                idx + 1,
                list_area.width as usize,
                &col,
                h.agent_of(&entry.card.tool),
                page.sort_by,
                now,
                selected,
                ticked,
                h.indexing.contains(&entry.card.id),
            );
            let row_rect = Rect { y, height: 1, ..list_area };
            if ticked && !selected {
                f.buffer_mut().set_style(row_rect, Style::new().bg(theme::pal().pick));
            }
            f.render_widget(Paragraph::new(line), row_rect);
            if selected {
                draw_cursor_bridge(f, y, list_area.x, bridge_to);
            }
        }
    }

    // Preview panel.
    let mut preview_max = 0;
    if let Some(pa) = prev_area {
        if let Some(entry) = page.rows.get(page.at) {
            let agent = h.agent_of(&entry.card.tool);
            let indexing = h.indexing.contains(&entry.card.id);
            let inner_pa = if side_preview && roomy {
                Rect { y: main.y, height: main.height, ..pa }
            } else {
                pa
            };
            f.buffer_mut().set_style(pa, theme::raised());
            preview_max = preview_with(f, inner_pa, entry, page.scroll, agent, page.sort_by, indexing, side_preview);
        } else {
            f.buffer_mut().set_style(pa, theme::raised());
        }
    }

    // Footer bar.
    let fw = foot.width as usize;
    let hints = if let Some(bar) = copy_hint {
        bar
    } else if let Some(msg) = message {
        Line::styled(msg, theme::warn()).centered()
    } else if page.typing {
        keys_line(&[("⏎", t!("确定", "apply")), ("↑↓", t!("选择", "select")), ("^U", t!("清空", "clear"))], esc_hint(t!("清除", "clear")), fw)
    } else if page.picking() {
        let n = chosen.len();
        let count = tr!("已选 {n}", "{n} selected");
        let badge = match page.anchor {
            Some(_) if page.unpick => button(&format!("{} · {count}", t!("取消选中", "unselect")), theme::pal().red),
            Some(_) => button(&format!("{} · {count}", t!("连选", "range")), theme::pal().green),
            None => button(&count, theme::pal().green),
        };
        let bw = badge.content.width();
        let mut items = Vec::new();
        if n > 0 {
            items.push(("r", t!("放回主列表", "restore")));
        }
        items.extend([
            ("v", t!("连选", "range")),
            ("V", t!("取消连选", "unselect")),
            (t!("空格", "Space"), t!("勾选", "tick")),
        ]);
        let esc = if page.anchor.is_some() { t!("固定选区", "fix range") } else { t!("清空", "clear") };
        let mut spans = vec![badge, Span::raw("  ")];
        spans.extend(keys_line(&items, esc_hint(esc), fw.saturating_sub(bw + 2)).spans);
        Line::from(spans)
    } else {
        crate::kit::page_bar(
            &[
                ("⏎", t!("恢复启动", "start"), true),
                ("r", t!("放回", "restore"), false),
                ("Z", t!("只读", "read"), false),
                ("c", t!("复制", "copy"), false),
                ("F", t!("筛选", "filter"), !page.filter.is_empty()),
                ("s", t!("排序", "sort"), false),
                ("/", t!("搜索", "search"), false),
                ("v", t!("多选", "select"), false),
            ],
            fw,
        )
    };
    f.render_widget(Paragraph::new(hints), foot);

    if let Some(page) = &mut h.page {
        page.list_area = list_area;
        page.list_start = start;
        page.preview_area = prev_area.unwrap_or_default();
        page.preview_max = preview_max;
        page.scroll = (page.scroll as usize).min(preview_max) as u16;
    }
}

pub fn filter_modal(h: &History, menu: &FilterMenu, w: usize) -> Vec<Line<'static>> {
    let Some(page) = &h.page else { return vec![] };
    let mut out = vec![modal_title(t!("筛选历史", "Filter History"), theme::accent(), esc_hint(t!("关闭", "close")), w), Line::default()];

    let mut tabs = Vec::new();
    for (i, &facet) in Facet::ALL.iter().enumerate() {
        if i > 0 {
            tabs.push(Span::raw("   "));
        }
        let active = page.filter.get(facet).is_some();
        let label = format!("{} {}{}", i + 1, facet.label(), if active { " •" } else { "" });
        if facet == menu.facet {
            tabs.push(Span::styled(
                label,
                Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED).underline_color(theme::pal().accent),
            ));
        } else if active {
            tabs.push(Span::styled(label, theme::accent()));
        } else {
            tabs.push(Span::styled(label, dim()));
        }
    }
    out.push(Line::from(tabs));
    out.push(Line::styled("─".repeat(w), theme::rule()));

    let opts = facet_options(&h.entries, &page.filter, &page.query, menu.facet);
    let total: usize = opts.iter().map(|(_, n)| *n).sum();
    let active_val = page.filter.get(menu.facet);
    let max_rows = 14usize;
    let total_rows = opts.len() + 1;
    let start = menu.at.saturating_sub(max_rows / 2).min(total_rows.saturating_sub(max_rows));
    for idx in start..(start + max_rows).min(total_rows) {
        let focused = idx == menu.at;
        let (is_on, mut left, count) = if idx == 0 {
            (active_val.is_none(), vec![Span::raw(t!("全部", "All"))], total)
        } else {
            let (val, n) = &opts[idx - 1];
            let on = active_val == Some(val.as_str());
            let spans = match menu.facet {
                Facet::Tool => {
                    let a = h.agent_of(val);
                    let (dot, st) = swatch(a);
                    vec![Span::styled(format!("{dot} "), st), Span::styled(harness_name(a, val), agent_style(a))]
                }
                Facet::Account => vec![Span::raw(account_filter_label(val))],
                Facet::Group => vec![Span::raw(group_filter_label(val))],
                Facet::Host => vec![Span::raw(val.clone())],
            };
            (on, spans, *n)
        };
        let check = if is_on { "● " } else { "○ " };
        let lead = if focused { "▌ " } else { "  " };
        let mut row_spans = vec![
            Span::styled(lead, if focused { theme::accent() } else { Style::new() }),
            Span::styled(check, if is_on { theme::accent() } else { theme::faint() }),
        ];
        if focused {
            for s in &mut left {
                s.style = s.style.add_modifier(Modifier::BOLD);
            }
        }
        row_spans.extend(left);
        let mut line = spread(row_spans, vec![Span::styled(count.to_string(), dim())], w);
        if focused {
            line = line.style(Style::new().bg(theme::pal().sel));
        }
        out.push(line);
    }
    if total_rows > max_rows {
        out.push(Line::styled(tr!("  共 {} 项", "  {} items", opts.len()), dim()));
    }
    out.push(Line::default());
    out.push(keys_line(
        &[("←→", t!("切换", "tab")), ("⏎", t!("应用", "apply")), ("c", t!("清空", "clear"))],
        esc_hint(t!("关闭", "close")),
        w,
    ));
    out
}

/// Copy/reference metadata derived purely from a History card.
pub fn copy_info(c: &Card) -> String {
    let mut v = vec![format!("Path: {}", c.dir)];
    if !c.conv.is_empty() {
        v.push(format!("Session: {}", c.conv));
    }
    if !c.tool.is_empty() {
        v.push(format!("Tool: {}", crate::tools::spec(&c.tool, &c.account)));
    }
    if !c.group.is_empty() {
        v.push(format!("Group: {}", c.group));
    }
    v.push(format!("Host: {}", host_label(&c.host)));
    v.join("\n")
}

pub fn reference_for(c: &Card, agent: Agent) -> Option<String> {
    if c.id.is_empty() || agent == Agent::None {
        return None;
    }
    let dir = words::tilde(&c.dir);
    let vendor = words::agent_label(agent, "");
    let vendor = if vendor.is_empty() { c.tool.as_str() } else { vendor.as_str() };
    let id = &c.id;
    let title = &c.title;
    let head = tr!("aca 会话 {id}「{title}」({vendor},{dir})", "aca session {id} “{title}” ({vendor}, {dir})");
    let readable = matches!(agent, Agent::Claude | Agent::Codex | Agent::Agy);
    let read = if readable {
        tr!("aca output {id} --turns 5(整段:--file)", "aca output {id} --turns 5 (all of it: --file)")
    } else {
        format!("aca output {id}")
    };
    let tell = format!("aca msg {id} \"…\"");
    let mut text = format!("{head}\n{}", tr!("看它:{read}　给它传话:{tell}", "Read it: {read} · Message it: {tell}"));
    if readable && !c.conv.is_empty() {
        let q = aca_core::agent::sh_quote(id);
        text.push_str(&tr!(
            "　接近期进度: aca output {q} --turns 5 --fold-summaries",
            " · For recent progress: aca output {q} --turns 5 --fold-summaries"
        ));
    }
    Some(text)
}
