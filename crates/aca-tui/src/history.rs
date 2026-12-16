//! Scoped history cards shared by the History page and list search. Neither cursor is a live session.

use std::time::SystemTime;

use aca_core::acl::{Actor, GroupPolicy};
use aca_core::paths::{self, Res};
use aca_core::store::{Session, Store};
use aca_core::{t, tr};
use aca_records::agent::Agent;
use aca_records::history::{self, Entry, Scope};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::kit::{clip, clip_left, dim, esc_hint, keys_line, modal_title, spread};
use crate::notes::Notes;
use crate::{ansi, theme};

/// Captured by the normal refresh worker, without opening any cards or transcripts.
#[derive(PartialEq)]
pub(crate) struct Stamp {
    actor: Actor,
    policy: GroupPolicy,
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
        let sessions = store.history_sessions()?;
        let ids: std::collections::HashSet<_> = sessions.iter().map(|s| &s.id).collect();
        let tasks = if ids.is_empty() {
            vec![]
        } else {
            store.tasks()?.into_iter().filter(|t| ids.contains(&t.session)).map(|t| (t.n, t.session, t.title)).collect()
        };
        let notes = if store.is_owner() { Notes::default_path().and_then(|p| p.metadata().ok()?.modified().ok()) } else { None };
        Ok(Self { actor, policy: store.visibility_policy()?, sessions, tasks, notes })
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
            aca_records::dialog::render(id, &path, agent, &dialog, aca_records::dialog::unix_now(), aca_records::usage::local_offset());
        return Ok(Record::Dialog(ansi::parse_lines(&text.lines().map(String::from).collect::<Vec<_>>())));
    }
    crate::trace::load_record(path, agent).map(Box::new).map(Record::Trace)
}

pub enum Data {
    Cards(Vec<Entry>),
    Record(Record),
}

pub struct Request {
    pub generation: u64,
    pub id: Option<String>,
}

impl Request {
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
}

fn search(entries: &[Entry], query: &str) -> Vec<Entry> {
    history::search_loaded(entries, query, None).into_iter().map(|h| Entry { card: h.card, tasks: h.tasks, note: h.note }).collect()
}

#[derive(Default)]
pub struct History {
    stamp: Option<Stamp>,
    pub generation: u64,
    pub pending: Option<Request>,
    pub loading: bool,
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

    pub fn observe(&mut self, stamp: Option<Stamp>, searching: bool) -> bool {
        if self.stamp == stamp && stamp.is_some() {
            return false;
        }
        self.stamp = stamp;
        self.entries.clear();
        self.hits.clear();
        self.selected = None;
        if let Some(page) = &mut self.page {
            page.armed = None;
            page.filtered.clear();
        }
        self.reload(searching || self.page.is_some());
        true
    }

    pub fn open(&mut self) {
        let at = self.hit().and_then(|hit| self.entries.iter().position(|e| e.card.id == hit.card.id)).unwrap_or_default();
        self.page = Some(Page { at, ..Page::default() });
        self.reload(true);
    }

    pub fn reload(&mut self, active: bool) {
        self.generation += 1;
        self.pending = active.then_some(Request { generation: self.generation, id: None });
        self.loading = active;
        self.error = None;
    }

    pub fn filter(&mut self, query: &str) {
        self.hits = if query.trim().is_empty() { vec![] } else { search(&self.entries, query) };
        self.selected = None;
    }

    pub fn loaded(&mut self, entries: Vec<Entry>, query: &str) {
        let selected = self.hit().map(|e| e.card.id.clone());
        let page_id = self.page.as_ref().and_then(|p| p.rows(&self.entries).get(p.at)).map(|e| e.card.id.clone());
        self.loading = false;
        self.entries = entries;
        self.filter(query);
        self.selected = selected.and_then(|id| self.hits.iter().position(|e| e.card.id == id));
        if let Some(page) = &mut self.page {
            page.filter(&self.entries);
            if let Some(at) = page.rows(&self.entries).iter().position(|e| Some(&e.card.id) == page_id.as_ref()) {
                page.at = at;
            } else {
                page.armed = None;
            }
        }
    }

    pub fn removed(&mut self, id: &str) {
        self.entries.retain(|e| e.card.id != id);
        self.hits.retain(|e| e.card.id != id);
        if let Some(page) = &mut self.page {
            page.filter(&self.entries);
        }
    }

    pub fn hit(&self) -> Option<&Entry> {
        self.hits.get(self.selected?)
    }

    pub fn current(&self) -> Option<&Entry> {
        match &self.page {
            Some(p) => p.rows(&self.entries).get(p.at),
            None => self.hit(),
        }
    }
}

#[derive(Default)]
pub struct Page {
    pub typing: bool,
    pub armed: Option<(String, String)>,
    query: String,
    filtered: Vec<Entry>,
    at: usize,
    scroll: u16,
}

impl Page {
    fn rows<'a>(&'a self, entries: &'a [Entry]) -> &'a [Entry] {
        if self.query.is_empty() { entries } else { &self.filtered }
    }

    fn filter(&mut self, entries: &[Entry]) {
        self.filtered = if self.query.is_empty() { vec![] } else { search(entries, &self.query) };
        self.at = self.at.min(self.rows(entries).len().saturating_sub(1));
        self.scroll = 0;
    }

    pub fn step(&mut self, entries: &[Entry], d: isize) {
        if self.armed.is_none() {
            self.at = self.at.saturating_add_signed(d).min(self.rows(entries).len().saturating_sub(1));
            self.scroll = 0;
        }
    }

    /// Consume navigation and text editing before interpreting action keys.
    pub fn navigate(&mut self, entries: &[Entry], key: KeyEvent) -> bool {
        if self.typing {
            match key.code {
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => self.query.push(c),
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Esc => {
                    self.query.clear();
                    self.typing = false;
                }
                KeyCode::Enter => {
                    self.typing = false;
                    return true;
                }
                KeyCode::Down | KeyCode::Up => {
                    self.step(entries, if key.code == KeyCode::Down { 1 } else { -1 });
                    return true;
                }
                _ => return true,
            }
            self.at = 0;
            self.filter(entries);
            return true;
        }
        match key.code {
            KeyCode::Char('/') => self.typing = true,
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.clear();
                self.filter(entries);
            }
            KeyCode::Down | KeyCode::Char('j') => self.step(entries, 1),
            KeyCode::Up | KeyCode::Char('k') => self.step(entries, -1),
            KeyCode::Home | KeyCode::Char('g') => self.step(entries, isize::MIN),
            KeyCode::End | KeyCode::Char('G') => self.step(entries, isize::MAX),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(5),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(5),
            _ => return false,
        }
        true
    }
}

pub fn row(entry: &Entry, width: usize, badge: bool) -> Line<'static> {
    let c = &entry.card;
    let mark = if badge { t!("历史 ", "history ") } else { "" };
    let flag = if c.resumable { "" } else { t!("新开 ", "fresh ") };
    let ago = crate::bill::ago(c.history_at.max(c.active_at) as i64, paths::now() as i64);
    let room = width.saturating_sub(mark.width() + flag.width() + ago.width() + 2);
    let group = clip(if c.group.is_empty() { t!("未分组", "No group") } else { &c.group }, room / 3);
    let title = clip(&c.title, room.saturating_sub(c.tool.width() + group.trim_end().width() + 4));
    let text = format!("{}  {}  {}", c.tool, title.trim_end(), group.trim_end());
    spread(
        vec![Span::styled(mark, theme::accent()), Span::styled(flag, theme::warn()), Span::raw(clip(&text, room))],
        vec![Span::styled(ago, dim())],
        width,
    )
}

pub fn preview(f: &mut Frame, area: Rect, entry: &Entry, scroll: u16) {
    let c = &entry.card;
    let mut lines = Vec::new();
    let mut add = |text: &str, style| {
        lines.extend(crate::kit::wrap_width(text, area.width as usize).into_iter().map(|s| Line::styled(s, style)));
    };
    add(&c.title, theme::accent());
    if !c.resumable {
        add(
            t!("无原对话可续，按 ⏎ 将按原目录新开", "No conversation to resume. Enter starts fresh in the original directory."),
            theme::warn(),
        );
    }
    let tool = crate::tools::spec(&c.tool, &c.account);
    let ago = crate::bill::ago(c.active_at as i64, paths::now() as i64);
    add(&tr!("{tool} · {ago} · {} 轮", "{tool} · {ago} · {} turns", c.turn_count), dim());
    for (label, value) in [
        (t!("目录", "Directory"), &c.dir),
        (t!("分支", "Branch"), &c.branch),
        (t!("首句意图", "First prompt"), &c.first_prompt),
        (t!("末轮结论", "Last reply"), &c.last_reply),
        (t!("文件", "Files"), &c.files.join(" · ")),
        (t!("任务", "Tasks"), &entry.tasks.join(" · ")),
        (t!("便签", "Note"), &entry.note),
    ] {
        if !value.is_empty() {
            add(&format!("{label}  {}", value.replace('\n', " ")), theme::raised());
        }
    }
    let max = lines.len().saturating_sub(area.height as usize);
    let block = Paragraph::new(lines).style(theme::raised());
    f.render_widget(block.scroll(((scroll as usize).min(max) as u16, 0)), area);
}

pub fn keys() -> Vec<crate::sheet::Key> {
    use crate::sheet::key;
    vec![
        key("⏎", t!("恢复启动", "start")),
        key("r", t!("放回主列表", "restore")),
        key("Z", t!("只读查看", "read")),
        key("/", t!("搜索", "search")),
        key("d", t!("移除登记", "remove")),
        key("Pg↑↓", t!("预览", "preview")),
        key("Esc", t!("返回", "back")),
    ]
}

pub fn draw(f: &mut Frame, h: &History, message: Option<String>) {
    let Some(page) = &h.page else { return };
    let area = f.area();
    let w = area.width as usize;
    let [head, body, foot] = Layout::vertical([Constraint::Length(1), Constraint::Fill(1), Constraint::Length(1)]).areas(area);
    let rows = page.rows(&h.entries);
    let pos = if rows.is_empty() { 0 } else { page.at + 1 };
    let title = tr!("历史  {pos}/{}", "History  {pos}/{}", rows.len());
    let filter = format!("/ {}{}", page.query, if page.typing { "▏" } else { "" });
    let mut bar = vec![Span::styled(title, theme::accent())];
    if page.typing || !page.query.is_empty() {
        bar.push(Span::raw(format!("  {}", clip_left(&filter, w.saturating_sub(18)))));
    }
    if h.loading {
        bar.push(Span::styled(t!("  读取中…", "  loading…"), dim()));
    }
    f.render_widget(Paragraph::new(Line::from(bar)), head);
    if rows.is_empty() {
        let msg = match &h.error {
            Some(err) => err.as_str(),
            None if h.loading => t!("正在读取历史卡片…", "Loading History cards…"),
            None if page.query.is_empty() => {
                t!("暂无历史会话 · 在主列表按 d 移入历史", "History is empty. Press d in the main list to move a session here.")
            }
            None => t!("没有匹配的历史会话 · Esc 清除", "No matches in History. Esc clears the filter."),
        };
        f.render_widget(Paragraph::new(msg).wrap(Wrap { trim: true }).style(dim()), body);
    } else {
        let [left, right] = if w >= 90 {
            Layout::horizontal([Constraint::Percentage(42), Constraint::Fill(1)]).spacing(2).areas(body)
        } else {
            Layout::vertical([Constraint::Length((body.height / 3).max(1)), Constraint::Fill(1)]).spacing(1).areas(body)
        };
        let height = left.height as usize;
        let start = page.at.saturating_sub(height / 2).min(rows.len().saturating_sub(height));
        let mut state = ListState::default().with_selected(Some(page.at - start));
        let visible = rows[start..].iter().take(height);
        let list = List::new(visible.map(|e| ListItem::new(row(e, left.width.saturating_sub(2) as usize, false))))
            .highlight_symbol("▌ ")
            .highlight_style(theme::raised());
        f.render_stateful_widget(list, left, &mut state);
        if let Some(e) = rows.get(page.at) {
            preview(f, right, e, page.scroll);
        }
    }
    let hints = if let Some(msg) = message {
        Line::styled(msg, theme::warn())
    } else if page.typing {
        keys_line(&[("⏎", t!("确定", "apply")), ("↑↓", t!("选择", "select"))], esc_hint(t!("清除", "clear")), w)
    } else {
        crate::kit::page_bar(
            &[
                ("⏎", t!("恢复启动", "start"), true),
                ("r", t!("放回", "restore"), false),
                ("Z", t!("只读", "read"), false),
                ("/", t!("搜索", "search"), false),
                ("d", t!("移除登记", "remove"), false),
                ("Pg↑↓", t!("预览", "preview"), false),
            ],
            w,
        )
    };
    f.render_widget(Paragraph::new(hints), foot);
}

pub fn confirmation(title: &str, w: usize) -> Vec<Line<'static>> {
    let mut lines = vec![modal_title(&tr!("移除「{title}」？", "Remove “{title}”?"), theme::warn(), vec![], w)];
    let warning = t!(
        "将从 ACA 永久移除该历史登记并清理历史卡片。原工具本地对话记录与项目目录暂保留（彻底清理原生数据将在后续版本接入）。",
        "Permanently remove this ACA registration and its History card. The original tool’s local conversation and project directory will remain. A future release will support erasing native data."
    );
    lines.extend(crate::kit::wrap_width(warning, w).into_iter().map(Line::raw));
    lines.push(keys_line(&[("y", t!("确认移除", "remove"))], esc_hint(t!("取消", "cancel")), w));
    lines
}
