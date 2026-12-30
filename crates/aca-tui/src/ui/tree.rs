//! Project the ordered, scoped list into visible rows. Never change registration,
//! pin rank or sibling order when hiding a branch. Keep panes with their owner.
use super::*;

#[derive(Default, Clone)]
pub(super) struct Tree {
    pub auto: bool,
    closed: HashSet<String>,
    opened: HashSet<String>,
    groups: HashSet<String>,
    pub headings: HashMap<String, Summary>,
    pub branches: HashMap<String, Summary>,
    pub totals: HashMap<String, usize>,
    pub group_off: HashMap<String, (usize, usize)>,
    pub peek: Option<Box<Peek>>,
}

#[derive(Clone)]
pub(super) struct Peek {
    tree: Tree,
    selected: Option<String>,
    head: Option<String>,
    targets: Vec<String>,
    next: usize,
}

#[derive(Default, Clone)]
pub(super) struct Summary {
    total: usize,
    ask: usize,
    unread: usize,
    error: usize,
    running: usize,
    reaped: usize,
    stopped: usize,
    pub folded: bool,
}

impl Summary {
    fn add(&mut self, s: &Session) {
        self.total += 1;
        match s.state {
            State::Ask => self.ask += 1,
            State::Error | State::Crashed => self.error += 1,
            State::Unread => self.unread += 1,
            State::Running => self.running += 1,
            _ if reaped(s) => self.reaped += 1,
            _ if !s.state.is_open() => self.stopped += 1,
            _ => {}
        }
    }

    pub fn badge(&self) -> String {
        if !self.folded {
            return "▾ ".into();
        }
        let mut out = format!("▸{}", self.total);
        for (icon, n) in [
            ("◆", self.ask),
            ("✕", self.error),
            ("◐", self.unread),
            ("●", self.running),
            (aca_core::status::IDLE_STOPPED, self.reaped),
            ("■", self.stopped),
        ] {
            if n > 0 {
                out.push_str(&format!(" {icon}{n}"));
            }
        }
        out + " "
    }
}

impl Tree {
    pub fn heading(&self, s: &Session) -> bool {
        !s.pinned && self.headings.contains_key(&s.group)
    }

    pub fn project(&mut self, all: &[Session], view: &mut Vec<usize>, sections: bool, filtered: bool) {
        self.headings.clear();
        self.branches.clear();
        self.totals.clear();
        self.group_off.clear();
        if filtered || view.is_empty() {
            return;
        }
        let parents = hangs(all);
        let by_name: HashMap<_, _> = view.iter().map(|&i| &all[i]).filter(|s| s.sub.is_none()).map(|s| (s.name.as_str(), s)).collect();
        for s in by_name.values().filter(|s| !s.blank) {
            if !s.pinned {
                *self.totals.entry(s.group.clone()).or_default() += 1;
                if reaped(s) {
                    self.group_off.entry(s.group.clone()).or_default().0 += 1;
                } else if !s.state.is_open() {
                    self.group_off.entry(s.group.clone()).or_default().1 += 1;
                }
                if sections && self.groups.contains(&s.group) {
                    let h = self.headings.entry(s.group.clone()).or_default();
                    h.folded = true;
                    h.add(s);
                }
            }
            for p in s.ancestors(&parents).take_while(|p| by_name.get(p).is_some_and(|a| a.pinned == s.pinned)) {
                self.branches.entry(p.to_owned()).or_default().add(s);
            }
        }
        for (name, b) in &mut self.branches {
            b.folded = self.closed.contains(name) || (self.auto && b.total >= 4 && !self.opened.contains(name));
        }
        // Preserve a pinned descendant when only its unpinned parent is folded.
        let mut kept = HashSet::new();
        view.retain(|&i| {
            let s = &all[i];
            if self.heading(s) {
                return kept.insert(&s.group);
            }
            by_name.get(s.family()).is_none_or(|root| {
                !root
                    .ancestors(&parents)
                    .take_while(|p| by_name.get(p).is_some_and(|a| a.pinned == root.pinned))
                    .any(|p| self.branches.get(p).is_some_and(|b| b.folded))
            })
        });
    }

    fn open(&mut self, name: &str) {
        self.closed.remove(name);
        self.opened.insert(name.to_string());
    }
}

impl App {
    /// When a refresh or clearing search hides the selected row, land on the
    /// branch that now represents it. Never drift to a different sibling.
    pub(super) fn folded_ancestor(&self, name: &str) -> Option<usize> {
        let s = self.all.iter().find(|s| s.name == name)?;
        if self.tree.heading(s) {
            return self.head_pos(&s.group);
        }
        let parents = hangs(&self.all);
        let root = self.all.iter().find(|r| r.name == s.family())?;
        root.ancestors(&parents)
            .filter(|p| self.tree.branches.get(*p).is_some_and(|b| b.folded))
            .find_map(|p| self.view.iter().position(|&i| self.all[i].name == p))
    }

    pub(super) fn fold_group(&mut self, group: &str, fold: bool) -> bool {
        if !self.tree.totals.contains_key(group) {
            return false;
        }
        let changed = if fold { self.tree.groups.insert(group.to_string()) } else { self.tree.groups.remove(group) };
        if changed {
            self.rebuild()
        }
        changed
    }

    pub(super) fn fold_branch(&mut self, fold: bool) -> bool {
        let Some(s) = self.current() else { return false };
        let Some(b) = self.tree.branches.get(&s.name) else { return false };
        let name = s.name.clone();
        if b.folded == fold {
            if !fold && let Some(p) = self.view.iter().position(|&i| self.all[i].sub.is_none() && self.all[i].under() == Some(&name)) {
                self.select(Some(p));
                return true;
            }
            return false;
        }
        if fold {
            self.tree.opened.remove(&name);
            self.tree.closed.insert(name);
        } else {
            self.tree.open(&name);
        }
        self.rebuild();
        true
    }

    pub(super) fn fold_all(&mut self, fold: bool) {
        if fold {
            if let Some(s) = self.current() {
                let parents = hangs(&self.all);
                let parent = s.ancestors(&parents).filter(|p| self.tree.branches.contains_key(*p)).last();
                self.selected = Some(parent.unwrap_or(s.family()).to_owned());
            }
            self.tree.closed.extend(self.tree.branches.keys().cloned());
            self.tree.opened.clear();
        } else {
            self.tree.groups.clear();
            self.tree.closed.clear();
            self.tree.opened.extend(self.tree.branches.keys().cloned());
        }
        self.rebuild();
    }

    pub(super) fn reveal(&mut self, i: usize) {
        let s = &self.all[i];
        self.tree.groups.remove(&s.group);
        for name in s.ancestors(&hangs(&self.all)) {
            self.tree.open(name)
        }
        self.selected = Some(s.name.clone());
        self.head = None;
        self.rail = None;
        self.rebuild();
    }

    pub(super) fn peek_waiting(&mut self) -> bool {
        if self.tree.peek.is_none() {
            if self.tree.headings.is_empty() && !self.tree.branches.values().any(|b| b.folded) {
                return false;
            }
            let mut pending: Vec<_> = self
                .listing(self.group.as_ref())
                .1
                .into_iter()
                .map(|i| &self.all[i])
                .filter(|s| {
                    s.sub.is_none()
                        && (s.state == State::Error
                            || (waiting(s)
                                && crate::reads::is_fresh(&s.deck_id, &notes::key(s), s.state == State::Unread, &self.reads, s.active_at)))
                })
                .collect();
            if pending.is_empty() {
                return false;
            }
            pending.sort_by_key(|s| (s.state != State::Ask, s.state != State::Error, s.idle_for));
            self.tree.peek = Some(Box::new(Peek {
                tree: self.tree.clone(),
                selected: self.selected.clone(),
                head: self.head.clone(),
                targets: pending.into_iter().map(|s| s.name.clone()).collect(),
                next: 0,
            }));
        }
        let mut peek = self.tree.peek.take().unwrap();
        for _ in 0..peek.targets.len() {
            let target = &peek.targets[peek.next];
            peek.next = (peek.next + 1) % peek.targets.len();
            if let Some(i) = self.all.iter().position(|s| s.name == *target && (waiting(s) || s.state == State::Error)) {
                self.tree = peek.tree.clone();
                self.tree.peek = Some(peek);
                self.reveal(i);
                self.flash(t!("i 下一个待处理  ⏎ 进入  Esc 恢复折叠", "i next pending  Enter open  Esc restore folds"));
                return true;
            }
        }
        self.tree.peek = Some(peek);
        self.end_peek();
        true
    }

    pub(super) fn end_peek(&mut self) {
        if let Some(p) = self.tree.peek.take() {
            self.tree = p.tree;
            self.selected = p.selected;
            self.head = p.head;
            self.rebuild();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{at, keys, mk, order, reader_rows, select, with_grandchildren};

    fn children() -> Vec<Session> {
        let mut v = vec![mk("parent", "fun", State::Idle, 100)];
        for (title, state) in [("ask", State::Ask), ("run", State::Running), ("new", State::Unread), ("error", State::Error)] {
            v.push(Session { up: Up::Under("parent".into(), "parent".into()), ..mk(title, "fun", state, 1) });
        }
        v.push(mk("peer", "work", State::Idle, 1));
        v
    }

    #[test]
    fn folding_keeps_the_registry_and_counts_and_peek_restores_the_cursor() {
        let mut app = App::new(String::new(), children());
        app.tree.auto = true;
        app.rebuild();
        assert_eq!(order(&app), ["parent", "peer"]);
        assert_eq!(app.scope_count(Scope::All), 6);
        assert_eq!(app.scope_count(Scope::Open), 6);
        let screen = reader_rows(&mut app, 120, 30).join("\n");
        assert!(screen.contains("▸4 ◆1 ✕1 ◐1 ●1"), "{screen}");
        select(&mut app, "peer");
        keys(&mut app, "i");
        assert_eq!(at(&app), "ask");
        assert!(app.attach.is_none());
        keys(&mut app, "i");
        assert_eq!(at(&app), "error");
        keys(&mut app, "⎋");
        assert_eq!((at(&app), app.view.len()), ("peer".into(), 2));
        keys(&mut app, "/ask⏎");
        assert_eq!(order(&app), ["parent", "ask"]);
        keys(&mut app, "⎋");
        assert_eq!(order(&app), ["parent", "peer"]);
        select(&mut app, "parent");
        keys(&mut app, "l");
        app.set_sessions(children());
        assert_eq!(app.view.len(), 6);
        keys(&mut app, "hl");
        assert_eq!(app.view.len(), 6);
    }

    #[test]
    fn a_new_fourth_child_moves_a_hidden_selection_to_the_parent() {
        let mut rows = children();
        rows.remove(4);
        let mut app = App::new(String::new(), rows);
        app.tree.auto = true;
        app.rebuild();
        select(&mut app, "new");
        app.set_sessions(children());
        assert_eq!(at(&app), "parent");
        assert_eq!(order(&app), ["parent", "peer"]);
    }

    #[test]
    fn nested_folds_keep_panes_and_remember_child_choices() {
        let mut app = with_grandchildren();
        select(&mut app, "曾孙");
        keys(&mut app, "-");
        assert_eq!(at(&app), "闲");
        assert!(!order(&app).contains(&"zsh".to_owned()));
        keys(&mut app, "l");
        let rows = order(&app);
        assert!(rows.contains(&"zsh".to_owned()) && !rows.contains(&"孙".to_owned()), "{rows:?}");
        keys(&mut app, "ll");
        assert_eq!(at(&app), "子跑");
        assert!(order(&app).contains(&"孙".to_owned()));
        keys(&mut app, "+");
        assert!(order(&app).contains(&"曾孙".to_owned()));
    }

    #[test]
    fn collapsed_group_is_one_header_and_never_a_hidden_row_stop() {
        let mut app = App::new(String::new(), children());
        app.select_head(0);
        keys(&mut app, "h");
        assert_eq!(app.head.as_deref(), Some("fun"));
        assert!(!app.stops().contains(&Jump::Row(0)));
        let screen = reader_rows(&mut app, 120, 30).join("\n");
        assert!(screen.contains("▸5") && !screen.contains("parent"), "{screen}");
        keys(&mut app, "j");
        assert_eq!(app.head.as_deref(), Some("work"));
        keys(&mut app, "kl");
        assert_eq!(app.view.len(), 6);
    }

    #[test]
    fn dormant_counts_summary_badge_appends_reaped_and_stopped_and_keeps_crashed_as_error() {
        let mut v = vec![mk("parent", "fun", State::Idle, 100)];
        let child = |title: &str, state: State, idle_stopped: u64| {
            let mut s = Session { up: Up::Under("parent".into(), "parent".into()), ..mk(title, "fun", state, 10) };
            s.idle_stopped = idle_stopped;
            s
        };
        v.push(child("ask", State::Ask, 0));
        v.push(child("err", State::Error, 0));
        v.push(child("crash", State::Crashed, 0));
        v.push(child("sleep", State::Stopped, 500));
        v.push(child("stop", State::Stopped, 0));
        let mut app = App::new(String::new(), v);
        app.tree.auto = true;
        app.rebuild();
        let badge = app.tree.branches.get("parent").unwrap().badge();
        assert_eq!(badge, "▸5 ◆1 ✕2 ☾1 ■1 ");
    }

    #[test]
    fn dormant_counts_tree_group_off_clears_and_matches_pre_projection_totals() {
        let parent = mk("parent", "fun", State::Running, 5);
        let mut child = Session { up: Up::Under("parent".into(), "parent".into()), ..mk("sleep", "fun", State::Stopped, 600) };
        child.idle_stopped = 400;
        let mut app = App::new(String::new(), vec![parent, child]);
        select(&mut app, "parent");
        keys(&mut app, "h");
        assert_eq!(order(&app), ["parent"]);
        assert_eq!(app.tree.totals.get("fun"), Some(&2));
        assert_eq!(app.tree.group_off.get("fun"), Some(&(1, 0)));
        // Filtering clears group_off at top of Tree::project so stale counts never linger
        keys(&mut app, "/parent⏎");
        assert!(app.tree.group_off.is_empty());
    }
}
