//! Query state for History, Recent and global results. The index owns its scoped
//! cards. A finder only borrows that snapshot and joins it with current rows by id.
use super::*;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    #[default]
    History,
    Recent,
    Search,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::History => t!("历史", "History"),
            Self::Recent => t!("最近", "Recent"),
            Self::Search => t!("搜索", "Search"),
        }
    }
}

#[derive(Default, Copy, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    #[default]
    All,
    Stopped,
    Stored,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => t!("全部", "All"),
            Self::Stopped => t!("已停", "Stopped"),
            Self::Stored => t!("已收起", "Stored"),
        }
    }

    fn includes(self, c: &Card) -> bool {
        self == Self::All || (self == Self::Stored) == c.in_history()
    }
}

#[derive(Default, PartialEq)]
pub(crate) struct Catalog {
    pub main: Vec<Entry>,
    pub visits: HashMap<String, u64>,
    pub states: HashMap<String, data::State>,
    pub parents: HashMap<String, String>,
    pub titles: HashMap<String, String>,
}

#[derive(Default)]
pub(crate) struct GroupPicker {
    query: String,
    alphabetical: bool,
    at: usize,
}

#[derive(Default)]
pub(crate) struct Finder {
    pub mode: Mode,
    pub kind: Kind,
    pub catalog: Catalog,
    pub groups: Option<GroupPicker>,
    pub compact: bool,
    pub lines: Vec<Option<usize>>,
    pub chips: Vec<(Rect, KeyCode)>,
    pub options: Vec<(String, usize, u64)>,
    pub total: usize,
}

impl History {
    pub fn set_catalog(&mut self, mut catalog: Catalog) {
        if let Some(stamp) = &self.stamp {
            for s in &stamp.sessions {
                catalog.titles.entry(s.id.clone()).or_insert_with(|| s.title.clone());
                if !s.parent.is_empty() {
                    catalog.parents.entry(s.id.clone()).or_insert_with(|| s.parent.clone());
                }
            }
        }
        if let Some(page) = &mut self.page {
            if !page.rows.is_empty() && page.finder.catalog == catalog {
                return;
            }
            page.finder.catalog = catalog;
            page.rebuild(&self.entries, true);
        }
    }
}

impl Page {
    pub fn switch(&mut self, mode: Mode, entries: &[Entry]) {
        self.drop_picks();
        self.finder.mode = mode;
        self.sort_by = SortBy::Active;
        self.sort_dir = SortDir::Desc;
        self.sort_pinned = false;
        self.at = 0;
        self.scroll = 0;
        self.rebuild(entries, false);
    }

    fn source<'a>(&'a self, entries: &'a [Entry]) -> Vec<&'a Entry> {
        let f = &self.finder;
        if f.mode == Mode::Recent {
            return f.catalog.main.iter().filter(|e| self.is_live(&e.card) && f.catalog.visits.contains_key(&e.card.id)).collect();
        }
        // Resolve each registration once. A live session supersedes a stale index
        // entry. After a stop, show the cached row until a full card is available.
        let mut seen = HashSet::new();
        f.catalog
            .main
            .iter()
            .filter(|e| self.is_live(&e.card))
            .chain(entries)
            .chain(&f.catalog.main)
            .filter(|e| seen.insert(&e.card.id))
            .filter(|e| f.mode != Mode::History || (!self.is_live(&e.card) && f.kind.includes(&e.card)))
            .collect()
    }

    pub(super) fn candidates(&self, entries: &[Entry]) -> (usize, Vec<Entry>) {
        let src = self.source(entries);
        let rows: Vec<_> = src.into_iter().cloned().collect();
        if self.query.trim().is_empty() {
            (rows.len(), rows)
        } else {
            (rows.len(), search_entries(&rows, &self.query).into_iter().map(|(e, _)| e).collect())
        }
    }

    pub fn time(&self, c: &Card) -> u64 {
        if self.finder.mode == Mode::Recent {
            self.finder.catalog.visits.get(&c.id).copied().unwrap_or_default()
        } else {
            self.sort_by.timestamp(c)
        }
    }

    pub fn rebuild(&mut self, entries: &[Entry], keep_cursor: bool) {
        let cur = keep_cursor.then(|| self.rows.get(self.at).map(|e| e.card.id.clone())).flatten();
        let (total, mut items) = self.candidates(entries);
        self.finder.total = total;
        let mut groups = HashMap::<String, (usize, u64)>::new();
        for e in &items {
            let c = &e.card;
            if self.filter.matches_except(c, Facet::Group) {
                let stat = groups.entry(c.group.clone()).or_default();
                stat.0 += 1;
                stat.1 = stat.1.max(self.finder.catalog.visits.get(&c.id).copied().unwrap_or(c.active_at));
            }
        }
        let mut options: Vec<_> = groups.into_iter().map(|(g, (n, t))| (g, n, t)).collect();
        options.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        self.finder.options = options;
        items.retain(|e| self.filter.matches(&e.card));
        items.sort_by(|a, b| {
            let time = self.time(&a.card).cmp(&self.time(&b.card));
            let order = if self.sort_dir == SortDir::Desc { time.reverse() } else { time };
            if self.query.trim().is_empty() { order.then_with(|| a.card.id.cmp(&b.card.id)) } else { order }
        });
        self.rows = items;
        if self.picking() {
            let ids: HashSet<_> = self.source(entries).into_iter().map(|e| e.card.id.clone()).collect();
            self.retain_ids(&ids.iter().map(String::as_str).collect());
        }
        if let Some(pos) = cur.and_then(|id| self.rows.iter().position(|e| e.card.id == id)) {
            self.at = pos;
        } else {
            self.at = self.at.min(self.rows.len().saturating_sub(1));
            self.scroll = 0;
        }
    }

    pub fn path(&self, id: &str, group: &str) -> String {
        let cat = &self.finder.catalog;
        let mut path = Vec::new();
        let mut next = id;
        for _ in 0..data::DEEP {
            let Some(parent) = cat.parents.get(next) else { break };
            let Some(title) = cat.titles.get(parent) else { break };
            path.push(title.clone());
            next = parent;
        }
        path.push(group_filter_label(group));
        path.reverse();
        path.join(" › ")
    }

    pub(super) fn facet(&self, entries: &[Entry], facet: Facet) -> Vec<(String, usize)> {
        facet_options(&self.candidates(entries).1, &self.filter, "", facet)
    }

    fn cycle(&mut self, entries: &[Entry], facet: Facet) {
        let opts = self.facet(entries, facet);
        let mut ring = opts.into_iter().filter(|(_, n)| *n > 0).map(|(s, _)| s);
        let value = match self.filter.get(facet) {
            None => ring.next(),
            Some(cur) => {
                ring.find(|v| v == cur);
                ring.next()
            }
        };
        self.filter.set(facet, value);
    }

    pub(super) fn shortcuts(&mut self, entries: &[Entry], code: KeyCode) -> bool {
        match code {
            KeyCode::Tab | KeyCode::BackTab if self.finder.mode == Mode::History => {
                use Kind::*;
                self.finder.kind = match (self.finder.kind, code == KeyCode::Tab) {
                    (All, true) | (Stored, false) => Stopped,
                    (Stopped, true) | (All, false) => Stored,
                    _ => All,
                };
                if self.sort_by == SortBy::History {
                    self.sort_by = SortBy::Active
                }
            }
            KeyCode::Char('h') | KeyCode::Tab => self.cycle(entries, Facet::Tool),
            KeyCode::Char('a') => self.cycle(entries, Facet::Account),
            KeyCode::Char('F') => {
                self.finder.groups = Some(GroupPicker::default());
                return true;
            }
            KeyCode::Char('0') => {
                self.filter.clear();
                self.query.clear();
                self.finder.kind = Kind::All;
                if self.sort_by == SortBy::History {
                    self.sort_by = SortBy::Active
                }
            }
            KeyCode::Backspace => self.filter.group = None,
            KeyCode::Char(c @ '1'..='3') => {
                let Some((g, _, _)) = self.finder.options.get(c as usize - '1' as usize) else { return true };
                self.filter.group = (self.filter.group.as_ref() != Some(g)).then(|| g.clone());
            }
            KeyCode::Char('L') => {
                self.finder.compact = !self.finder.compact;
                return true;
            }
            _ => return false,
        }
        self.at = 0;
        self.rebuild(entries, false);
        true
    }

    fn group_rows(&self, menu: &GroupPicker) -> Vec<&(String, usize, u64)> {
        let words: Vec<_> = menu.query.split_whitespace().map(str::to_lowercase).collect();
        let mut rows: Vec<_> = self
            .finder
            .options
            .iter()
            .filter(|(g, _, _)| {
                let path = group_filter_label(g).to_lowercase();
                words.iter().all(|word| path.contains(word))
            })
            .collect();
        if menu.alphabetical {
            rows.sort_by_key(|r| &r.0);
        }
        rows
    }

    pub(super) fn group_key(&mut self, entries: &[Entry], key: KeyEvent) {
        let Some(mut menu) = self.finder.groups.take() else { return };
        let rows = self.group_rows(&menu);
        // Keep an explicit 'all' option only before a query is typed.
        let skip = usize::from(menu.query.is_empty());
        let len = rows.len() + skip;
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Tab => {
                menu.alphabetical = !menu.alphabetical;
                menu.at = 0;
            }
            KeyCode::Up => menu.at = menu.at.saturating_sub(1),
            KeyCode::Down => menu.at = (menu.at + 1).min(len.saturating_sub(1)),
            KeyCode::PageUp => menu.at = menu.at.saturating_sub(8),
            KeyCode::PageDown => menu.at = (menu.at + 8).min(len.saturating_sub(1)),
            KeyCode::Home => menu.at = 0,
            KeyCode::End => menu.at = len.saturating_sub(1),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                menu.query.clear();
                menu.at = 0;
            }
            KeyCode::Char('/') if menu.query.is_empty() => {}
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                menu.query.push(c);
                menu.at = 0;
            }
            KeyCode::Backspace => {
                menu.query.pop();
                menu.at = 0;
            }
            KeyCode::Enter if menu.at < len => {
                self.filter.group = menu.at.checked_sub(skip).map(|i| rows[i].0.clone());
                self.at = 0;
                self.rebuild(entries, false);
                return;
            }
            _ => {}
        }
        self.finder.groups = Some(menu);
    }

    pub fn group_lines(&self, w: usize, height: usize) -> Vec<Line<'static>> {
        let Some(menu) = &self.finder.groups else { return vec![] };
        let rows = self.group_rows(menu);
        let skip = usize::from(menu.query.is_empty());
        let n = rows.len() + skip;
        let limit = height.saturating_sub(9).clamp(1, 14);
        let start = menu.at.saturating_sub(limit / 2).min(n.saturating_sub(limit));
        let order = if menu.alphabetical { t!("名称", "A–Z") } else { t!("最近", "Recent") };
        let mut out = vec![
            modal_title(
                &tr!("分组 · {} 个", "Groups · {}", rows.len()),
                theme::accent(),
                vec![Span::styled(format!("Tab {order}"), dim())],
                w,
            ),
            Line::styled(format!("/ {}▏", clip_left(&menu.query, w.saturating_sub(4))), theme::accent()),
            Line::styled("─".repeat(w), theme::rule()),
        ];
        for i in start..(start + limit).min(n) {
            let (name, count) = if i < skip {
                (t!("所有分组", "All groups").to_string(), rows.iter().map(|r| r.1).sum())
            } else {
                let r = rows[i - skip];
                (group_filter_label(&r.0), r.1)
            };
            let mark = if i == menu.at { "▸ " } else { "  " };
            let line = spread(
                vec![Span::raw(mark), Span::raw(clip_left(&name, w.saturating_sub(10)))],
                vec![Span::styled(count.to_string(), dim())],
                w,
            );
            out.push(if menu.at == i { line.style(theme::accent().bg(theme::pal().sel)) } else { line });
        }
        if n == 0 {
            out.push(Line::styled(t!("没有匹配的分组", "No matching groups"), dim()))
        }
        out.push(Line::styled(
            t!("多词匹配路径  ↑↓ 选择  ⏎ 应用  Esc 取消", "Type path fragments  ↑↓ select  Enter apply  Esc cancel"),
            dim(),
        ));
        out
    }
}
