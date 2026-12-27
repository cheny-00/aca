//! Boundary between the finder (read-only cards) and the existing session commands.
//! A command is bound to the highlighted registration, never the underlying tree cursor.
use super::*;
use aca_records::history::{Card, Entry};
use history::Mode as Source;

mod actions;
use actions::Dialog;

#[derive(Default)]
pub(super) struct Recall {
    pub dialog: Option<Dialog>,
    pub back: Option<Box<Bookmark>>,
    pub draft: Option<(String, String)>,
    /// The box `draft` was sent from, while the new session is being made: back when that fails
    pub sent: Option<Dialog>,
    pub stay: bool,
}

pub(super) struct Bookmark {
    page: history::Page,
    id: String,
    group: Option<String>,
    head: Option<String>,
    rail: Option<RailAt>,
    scope: Scope,
    space: char,
    selected: Option<String>,
    status: Option<Pick>,
    backend: Option<aca_core::backend::Kind>,
    filter: String,
    tree: tree::Tree,
}

impl App {
    /// Bootstrap once from the pre-upgrade read cursor. From here on explicit
    /// visits and successful replies are independent of read/unread toggles.
    pub(super) fn open_visits(&mut self) {
        let Some(path) = aca_records::paths::state_file("visits") else { return };
        if !path.exists() {
            let mut seed = String::new();
            for s in self.all.iter().filter(|s| s.sub.is_none() && !s.deck_id.is_empty()) {
                let id = &s.deck_id;
                if let Some(ts) = crate::reads::visited_at(id, id, &self.reads) {
                    seed.push_str(&format!("{id}\t{ts}\n"));
                }
            }
            let _ = aca_records::paths::write_atomic(&path, &seed);
        }
        self.visits = Reads::open(Some(path));
    }

    pub(super) fn visit(&mut self, key: &str) {
        if !key.is_empty() && !key.starts_with("tmux:") {
            let _ = self.visits.mark_read(key, epoch(), &self.keep_marks());
        }
    }

    pub(super) fn refresh_finder(&mut self) {
        let Some(page) = self.history.page.as_mut() else { return };
        page.referencing = self.insert_to.is_some();
        let mut catalog = history::Catalog::default();
        for s in self.all.iter().filter(|s| s.space == self.space && s.sub.is_none() && !s.blank && !s.deck_id.is_empty()) {
            let id = &s.deck_id;
            self.history.agents.insert(s.tool.clone(), s.agent);
            catalog.titles.insert(id.clone(), s.title.clone());
            if let Some(parent) = s.under() {
                catalog.parents.insert(id.clone(), parent.to_owned());
            }
            catalog.states.insert(id.clone(), s.state);
            let seen = self.visits.read_at(id).unwrap_or_default().max(s.recall.last_input);
            if seen > 0 {
                catalog.visits.insert(id.clone(), seen);
            }
            let group = if s.group == crate::data::UNGROUPED { String::new() } else { s.group.clone() };
            catalog.main.push(Entry {
                card: Card {
                    id: id.clone(),
                    group,
                    title: s.title.clone(),
                    tool: s.tool.clone(),
                    account: s.account.clone(),
                    host: s.host.clone(),
                    dir: s.dir.clone(),
                    conv: s.recall.conv.clone(),
                    resumable: !s.recall.conv.is_empty(),
                    created_at: s.slot.2.max(0) as u64,
                    active_at: s.active_at,
                    first_prompt: s.recall.prompt.clone(),
                    last_reply: s.replied.clone(),
                    ..Default::default()
                },
                note: self.notes.get(id).unwrap_or_default().to_owned(),
                tasks: (!s.ticket.is_empty()).then(|| s.ticket.clone()).into_iter().collect(),
            });
        }
        self.history.set_catalog(catalog);
    }

    pub(super) fn open_recent(&mut self) {
        self.msg = None;
        self.recall.back = None;
        self.history.page = Some(Default::default());
        self.switch_source(Source::Recent);
        self.refresh_finder();
    }

    fn switch_source(&mut self, mode: Source) {
        if let Some(p) = self.history.page.as_mut() {
            p.switch(mode, &self.history.entries);
        }
        if mode != Source::Recent {
            self.history.ensure_cards();
        }
    }

    pub(super) fn search_finder(&mut self, key: Option<char>) {
        let id = self.history.hit().map(|e| e.card.id.clone()).or_else(|| self.current().map(|s| s.deck_id.clone()));
        self.open_history();
        let p = self.history.page.as_mut().unwrap();
        p.query = self.filter.clone();
        p.switch(Source::Search, &self.history.entries);
        if let Some(i) = p.rows.iter().position(|e| Some(&e.card.id) == id.as_ref()) {
            p.at = i;
        } else if key != Some('F') {
            return;
        }
        if let Some(key) = key {
            self.on_history_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE));
        }
    }

    pub(super) fn finder_key(&mut self, k: KeyEvent) -> bool {
        if let Some(dialog) = self.recall.dialog.take() {
            self.dialog_key(dialog, k);
            return true;
        }
        let Some(p) = self.history.page.as_ref() else { return false };
        if p.typing
            || p.filter_menu.is_some()
            || p.finder.groups.is_some()
            || k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        if self.insert_to.is_some() {
            match k.code {
                KeyCode::Enter => {
                    self.insert_history_reference();
                    return true;
                }
                KeyCode::Char(';' | 'c' | 'R' | 'X' | 'H' | 'W' | 'v' | 'V' | 'd' | 'r' | 'Z') => return true,
                _ => {}
            }
        }
        match k.code {
            KeyCode::Char('w') if p.finder.mode != Source::Recent => self.switch_source(Source::Recent),
            KeyCode::Char('b') if p.finder.mode != Source::History => self.switch_source(Source::History),
            KeyCode::Char('d') if p.finder.mode != Source::History => {
                self.flash(t!("请在主列表确认移入历史", "Move to History from the main list"));
            }
            KeyCode::Char('W') => self.locate(),
            KeyCode::Char('P') => {
                let wide = self.screen.width >= 90;
                let p = self.history.page.as_mut().unwrap();
                p.layout = p.layout.cycle(wide);
            }
            KeyCode::Char(c @ (';' | 'c' | 'R' | 'X' | 'H')) => self.show_action(c),
            KeyCode::Enter if p.finder.mode != Source::History => {
                let Some(c) = self.history.current().map(|e| &e.card) else { return true };
                if c.in_history() {
                    return false;
                }
                if let Some(i) = self.main_pos(&c.id) {
                    self.history.page = None;
                    self.go(i);
                } else {
                    self.stale_action()
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn insert_history_reference(&mut self) {
        let Some(c) = self.history.current().map(|e| &e.card) else { return };
        if c.id.is_empty() || self.history.agent_of(&c.tool) == Agent::None {
            return self.flash(t!("无法引用此会话", "No reference available"));
        }
        let (id, title) = (c.id.clone(), c.title.clone());
        self.insert_reference(&id, &title);
    }

    fn main_pos(&self, id: &str) -> Option<usize> {
        self.all.iter().position(|s| !id.is_empty() && s.deck_id == id && s.sub.is_none())
    }

    fn locate(&mut self) {
        let Some(c) = self.history.current().map(|e| &e.card) else { return };
        let id = c.id.clone();
        let group = if c.group.is_empty() { crate::data::UNGROUPED.to_string() } else { c.group.clone() };
        // Locating an old session must not widen the main list to every stopped row.
        let pos = self.main_pos(&id).filter(|&i| open(&self.all[i]));
        let space = pos
            .map(|i| self.all[i].space)
            .or_else(|| self.all.iter().find(|s| s.space == self.space && s.group == group && !s.blank && open(s)).map(|s| s.space));
        let Some(space) = space else {
            let group = c.group.clone();
            let p = self.history.page.as_mut().unwrap();
            p.filter.group = Some(group);
            p.rebuild(&self.history.entries, true);
            self.flash(t!("该组没有当前会话，已在历史中定位", "No current rows. Showing this group in History."));
            return;
        };
        let mut page = self.history.page.take().unwrap();
        // Don't retain cards across ACL changes while the user is on the tree.
        page.rows.clear();
        page.finder.catalog = Default::default();
        page.finder.options.clear();
        self.recall.back = Some(Box::new(Bookmark {
            page,
            id,
            group: self.group.clone(),
            head: self.head.clone(),
            rail: self.rail,
            scope: self.scope,
            space: self.space,
            selected: self.selected.clone(),
            status: self.status.take(),
            backend: self.backend_filter.take(),
            filter: std::mem::take(&mut self.filter),
            tree: self.tree.clone(),
        }));
        self.space = space;
        self.scope = Scope::Open;
        self.rail = None;
        self.head = None;
        self.set_group(Some(group.clone()));
        self.show_page(&group, Page::Sessions);
        if let Some(i) = pos {
            self.reveal(i);
        }
        self.flash(t!("已定位分组 · Esc 返回结果", "Group located · Esc returns to results"));
    }

    pub(super) fn return_finder(&mut self) {
        let Some(back) = self.recall.back.take() else { return };
        self.space = back.space;
        self.group = back.group;
        self.tree = back.tree;
        self.rail = back.rail;
        self.head = back.head;
        self.scope = back.scope;
        self.status = back.status;
        self.backend_filter = back.backend;
        self.filter = back.filter;
        self.selected = back.selected;
        self.history.filter(&self.filter);
        self.rebuild();
        self.msg = None;
        self.history.page = Some(back.page);
        if self.history.page.as_ref().unwrap().finder.mode != Source::Recent {
            self.history.ensure_cards()
        }
        self.refresh_finder();
        let p = self.history.page.as_mut().unwrap();
        if let Some(i) = p.rows.iter().position(|e| e.card.id == back.id) {
            p.at = i
        }
    }

    fn stale_action(&mut self) {
        self.flash(t!("会话已变化，请重新选择", "Session changed. Select it again."));
    }
}

#[cfg(test)]
mod tests;
