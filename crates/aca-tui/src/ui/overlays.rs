//! Pages other modules draw (plugins, MCPs, History, a plugin's commands): opening them, handing them keys, and what
//! their actions hand back.

use super::*;

impl App {
    /// M: this session's MCP
    pub(super) fn open_mcp(&mut self) {
        let Some(t) = self.deck_target(t!("查看 MCP", "view the MCPs of")) else { return };
        let Some(s) = self.current() else { return };
        if !matches!(s.agent, Agent::Claude | Agent::Codex) {
            return self.flash(t!("只有 Claude / Codex 会话有 MCP", "only Claude / Codex sessions have MCPs"));
        }
        let info = (self.mcp_loader)(s);
        let v = mcp::View::new(t, s.dir.clone(), info.rows);
        self.open(Box::new(v));
    }

    /// P: the mounts / remote tasks menu (not aimed at a session, opens on a group too)
    pub(super) fn open_plugins(&mut self) {
        if let Some(page) = self.plugins_page {
            self.open(page());
        }
    }

    /// d on a group: the confirm box says subgroups and sessions inside are deleted with it, y deletes (see groups.rs)
    pub(super) fn ask_remove_group(&mut self) {
        if let Some(b) = self.busy.clone().or_else(|| self.job.as_ref().map(Job::doing)) {
            return self.flash(&tr!("请稍候:{b}", "still busy: {b}"));
        }
        let Some(g) = self.group_row().map(String::from) else { return };
        if g == "-" {
            return self.flash(t!("这些是普通 tmux 会话,没有可删除的分组", "these are ordinary tmux sessions; no group to delete"));
        }
        // The scratch group stays (deleting a group above it would take it along)
        if self.scratch.as_deref().is_some_and(|s| groups::within(s, &g)) {
            return self.flash(t!("无法删除随手问所在的分组", "the scratch group can't be deleted"));
        }
        let rows: Vec<groups::Row> = (self.groups_loader)().into_iter().filter(|r| groups::within(&r.path, &g)).collect();
        if !rows.iter().any(|r| r.path == g) {
            return self.flash(&tr!("「{}」不是已登记的分组", "“{}” isn't a registered group", self.shown(&g)));
        }
        let archived = rows.iter().map(|r| r.archived.len()).sum();
        let mine = |s: &&Session| s.sub.is_none() && !s.blank && !s.deck_id.is_empty() && groups::within(&s.group, &g);
        let busy = self.all.iter().filter(mine).filter(|s| s.state == State::Running).count();
        let running = self.all.iter().filter(mine).filter(|s| open(s)).map(|s| s.deck_id.clone()).collect();
        self.confirm = Some(Confirm::Group(GroupRemoval {
            profile: crate::data::REGISTERED.into(),
            group: g,
            kids: rows.len() - 1,
            sessions: rows.iter().map(|r| r.main).sum(),
            history: rows.iter().map(|r| r.history).sum(),
            archived,
            busy,
            running,
        }));
    }

    pub(super) fn open_history(&mut self) {
        self.msg = None;
        self.history.open();
    }

    pub(super) fn on_history_key(&mut self, k: KeyEvent) {
        let Some(page) = &mut self.history.page else { return };
        if let Some((id, title)) = page.armed.take() {
            if k.code == KeyCode::Char('y') && k.modifiers.is_empty() {
                self.history_job(Job::DropHistory { id, title });
            } else if k.code != KeyCode::Esc {
                self.flash(t!("未移除", "kept in History"));
            }
            return;
        }
        if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) || page.navigate(&self.history.entries, k) {
            return;
        }
        match k.code {
            KeyCode::Esc | KeyCode::Char('b' | 'q') => {
                self.history.page = None;
                if self.filter.is_empty() {
                    self.history.reload(false);
                }
            }
            KeyCode::Char('?') => self.open_sheet(&history::keys()),
            _ => self.history_action(k.code),
        }
    }

    fn history_job(&mut self, job: Job) {
        if let Some(b) = self.doing().or_else(|| self.job.as_ref().map(Job::doing)) {
            return self.flash(&tr!("请稍候:{b}", "still busy: {b}"));
        }
        if matches!(job, Job::Start { .. }) {
            self.history.page = None;
            self.history.reload(false);
            self.filter.clear();
            self.filtering = false;
            self.rail = None;
            self.show_sessions();
            self.rebuild();
        }
        self.job = Some(job);
    }

    pub(super) fn history_action(&mut self, code: KeyCode) {
        let Some(entry) = self.history.current() else { return };
        let id = entry.card.id.clone();
        let title = entry.card.title.clone();
        match code {
            KeyCode::Enter => self.history_job(Job::Start { id, title }),
            KeyCode::Char('r') => self.history_job(Job::PutBack { id, title }),
            KeyCode::Char('d') => match &mut self.history.page {
                Some(page) => page.armed = Some((id, title)),
                None => self.flash(t!("请按 b 进入历史页确认删除", "Press b to confirm removal in History")),
            },
            KeyCode::Char('Z') => {
                self.history.reload(false);
                self.history.pending = Some(history::Request { generation: self.history.generation, id: Some(id.clone()) });
                self.trace = Some(TraceView::history(id, title));
            }
            _ => {}
        }
    }

    /// A scope change also invalidates any open record, including the read-only dialog fallback.
    pub(super) fn observe_history(&mut self, stamp: Option<history::Stamp>) {
        let searching = self.insert_to.is_none() && (self.filtering || !self.filter.is_empty());
        if self.history.observe(stamp, searching) {
            if self.trace.as_ref().is_some_and(|v| v.history.is_some()) {
                self.trace = None;
                self.sheet = None;
            }
            if self.reader.as_ref().is_some_and(|r| r.history) {
                self.reader = None;
                self.sheet = None;
            }
        }
    }

    pub(super) fn history_done(&mut self, req: history::Request, result: Result<history::Data, String>) {
        if req.generation != self.history.generation {
            return;
        }
        if let Some(id) = req.id {
            let Some(title) = self.trace.as_ref().filter(|v| v.name == id).and_then(|v| v.history.clone()) else { return };
            match result {
                Ok(history::Data::Record(history::Record::Trace(trace))) => self.set_trace(&id, Ok(*trace)),
                Ok(history::Data::Record(history::Record::Dialog(lines))) => {
                    self.trace = None;
                    self.reader = Some(Reader {
                        name: title,
                        lines,
                        scroll: usize::MAX,
                        wrapped: vec![],
                        wrap_w: 0,
                        dirty: true,
                        view_h: 0,
                        diff: None,
                        plugin: None,
                        history: true,
                    });
                }
                Err(e) => self.set_trace(&id, Err(e)),
                _ => {}
            }
            return;
        }
        match result {
            Ok(history::Data::Cards(entries)) => {
                self.history.loaded(entries, &self.filter);
                self.rebuild();
            }
            Err(e) => {
                self.history.loaded(vec![], &self.filter);
                self.rebuild();
                self.history.error = Some(e.clone());
                self.flash(&e);
            }
            _ => {}
        }
    }

    /// @: local workbench history & material staging basket (see basket.rs)
    pub(super) fn open_basket(&mut self) {
        let current_reg = self
            .current()
            .filter(|s| !self.on_rail() && !self.on_group_row() && s.sub.is_none() && !s.blank && !s.deck_id.is_empty());
        let pinned_id = current_reg.map(|s| s.deck_id.clone());
        let pinned_tool = current_reg.map(|s| (s.tool.clone(), s.account.clone()));
        let pinned_group = current_reg.map(|s| s.group.clone());
        let pinned_dir = current_reg.map(|s| s.dir.clone()).filter(|d| !d.is_empty());

        let cfg = aca_core::config::load();
        let draft = self.draft().ok();

        let mut choices: Vec<crate::basket::ToolChoice> = Vec::new();
        let mut push_choice = |tool: String, account: String| {
            if tool.is_empty() || tool == "shell" || choices.iter().any(|c| c.tool == tool && c.account == account) {
                return;
            }
            if aca_core::agent::pick(&cfg, &crate::tools::spec(&tool, &account)).is_err() {
                return;
            }
            if let Ok((ag, _)) = aca_core::agent::resolve(&cfg, &tool)
                && aca_core::sandbox::cage_of(&cfg, ag.name(), &account).is_some()
            {
                return;
            }
            choices.push(crate::basket::ToolChoice { tool, account });
        };
        if let Some((t, a)) = pinned_tool {
            push_choice(t, a);
        }
        if let Some(d) = &draft {
            push_choice(d.tool.clone(), d.account.clone());
        }
        for t in crate::tools::load() {
            if t.problem.is_none() {
                push_choice(t.tool, t.account);
            }
        }

        let mut group_list: Vec<String> = Vec::new();
        let mut push_group = |g: String| {
            let g = g.trim_matches('/').to_string();
            if g == "-" || g == crate::data::UNGROUPED {
                return;
            }
            if !group_list.contains(&g) {
                group_list.push(g);
            }
        };
        if let Some(g) = pinned_group {
            push_group(g);
        } else if let Some(g) = self.group_row() {
            push_group(g.to_string());
        } else if let Some(d) = &draft {
            push_group(d.group().0);
        }
        if let Ok(store) = aca_core::store::Store::open_scoped()
            && let Ok(gs) = store.groups()
        {
            for g in gs {
                push_group(g.path);
            }
        }

        let dir = pinned_dir
            .or_else(|| {
                let d = self.here_dir();
                (!d.is_empty()).then_some(d)
            })
            .or_else(|| draft.as_ref().map(|d| crate::create::expand(&d.text)).filter(|d| !d.is_empty()))
            .unwrap_or_default();

        self.open(Box::new(crate::basket::Basket::open(pinned_id, choices, group_list, dir)));
    }

    /// Open a feature's own popup (see overlay.rs)
    pub(super) fn open(&mut self, o: Box<dyn Overlay>) {
        self.overlays.push(o);
    }

    /// `?` on the list: its keys by section, the plugins' commands first, aimed at the highlighted row (session / group; plain
    /// tmux sessions and extra windows count as elsewhere)
    pub(super) fn open_main_sheet(&mut self) {
        let row = self.current().filter(|_| !self.on_rail());
        let target = match (self.group_row(), row) {
            (Some(g), _) => crate::caps::Target { on: "group", session: String::new(), label: g.to_string() },
            (None, Some(s)) if s.sub.is_none() && !s.deck_id.is_empty() => {
                crate::caps::Target { on: "session", session: s.deck_id.clone(), label: s.title.clone() }
            }
            _ => crate::caps::Target { on: "global", ..Default::default() },
        };
        let asks = !self.on_group_row() && row.is_some_and(|s| s.state == State::Ask);
        let mut sheet = crate::sheet::main((self.plugin_menu)(), target, self.on_all_row());
        // The scratch group's router is the desk: called that on its row, its sessions' rows and the row for all groups
        let group = self.route_group().or(row.map(|s| s.group.as_str()));
        if self.on_all_row() || group.is_some_and(|g| self.is_scratch(g)) {
            sheet.rename("o", t!("打开 / 新建总台", "open / start the desk"));
        }
        if self.row_router().or(row).is_some_and(list::wakes_on_send) {
            sheet.rename("s", t!("发话唤醒灰色 @", "send to wake the gray @"));
            if self.on_route_row() {
                sheet.rename("o", t!("启动新一班", "start a new shift"));
            } else {
                sheet.rename("⏎", t!("启动新一班", "start a new shift"));
            }
        }
        // On a row waiting for you, s answers it
        if asks {
            sheet.rename("s", t!("回答", "answer"));
        }
        self.sheet = Some(sheet);
    }

    /// `?` on any other page: that page's keys
    pub(super) fn open_sheet(&mut self, keys: &[crate::sheet::Key]) {
        self.sheet = Some(crate::sheet::Sheet::page(keys));
    }

    /// A key while `?` is open: a row picked closes it and its key goes to the page below, as if pressed there
    pub(super) fn on_sheet_key(&mut self, k: KeyEvent) {
        let Some(s) = self.sheet.as_mut() else { return };
        let mut fx = Fx::default();
        if s.on_key(k, &mut fx) == Flow::Close {
            self.sheet = None;
        }
        self.apply(fx);
    }

    /// A plugin finished: views and long output go into the full-screen reader page; short output goes in the bottom bar
    pub fn plugin_done(&mut self, req: crate::caps::Req, ok: bool, out: String) {
        use aca_core::plugin::ItemKind;
        // List view: replace the open page with the new one; if none is open, open one (not for rereads or one already closed)
        if req.item.kind == ItemKind::View && req.item.rows {
            // The "running / rereading…" message is stale by now: the list is there on its own
            self.msg = None;
            if let Some(o) = self.overlays.iter_mut().find(|o| o.takes(&req)) {
                o.feed(ok, &out);
            } else if !req.refresh {
                self.open(Box::new(crate::caps::List::new(req, ok, &out)));
            }
            return;
        }
        // A list key finished: the result goes below that page and the list rereads; if the page is already closed, handle it as usual
        if let Some(view) = req.then.as_deref()
            && let Some(o) = self.overlays.iter_mut().find(|o| o.takes(view))
        {
            o.said(ok, &out);
            self.plugin_q.push(view.clone());
            return;
        }
        let title = req.title();
        let text = out.trim_end();
        let one_line = !text.contains('\n') && text.width() <= 100;
        let mark = if ok { "✓" } else { "✕" };
        match req.item.kind {
            ItemKind::Pane if ok => {}
            ItemKind::Command if text.is_empty() => self.flash(&if ok {
                tr!("✓ {title} 已完成", "✓ {title} done")
            } else {
                tr!("✕ {title} 出错", "✕ {title} failed")
            }),
            ItemKind::Command | ItemKind::Pane if one_line => self.flash(&format!("{mark} {title}:{text}")),
            _ => {
                let lines = ansi::parse_lines(&text.lines().map(str::to_string).collect::<Vec<_>>());
                // The rerun one is open: replace it, keeping the scroll position
                let scroll = self.reader.as_ref().filter(|r| r.plugin.as_ref() == Some(&req)).map_or(usize::MAX, |r| r.scroll);
                self.trace = None;
                self.reader = Some(Reader {
                    name: format!("{mark} {title}"),
                    lines,
                    scroll,
                    wrapped: vec![],
                    wrap_w: 0,
                    dirty: true,
                    view_h: 0,
                    diff: None,
                    plugin: Some(req),
                    history: false,
                });
            }
        }
    }

    /// Keys go to the top popup; do what it asks, and when it closes the one below shows (none left and it came from the
    /// settings page: back to the settings page)
    pub(super) fn on_overlay_key(&mut self, k: KeyEvent) {
        let Some(top) = self.overlays.last_mut() else { return };
        // ?: this page's keys, unless it's typing or asking right now (then ? is its own key)
        if k.code == KeyCode::Char('?')
            && !k.modifiers.contains(KeyModifiers::CONTROL)
            && let Some(keys) = top.sheet()
        {
            return self.open_sheet(&keys);
        }
        let mut fx = Fx::default();
        if top.on_key(k, &mut fx) == Flow::Close {
            self.overlays.pop();
            self.clear_glances();
        }
        self.apply(fx);
        if self.overlays.is_empty() && self.external.is_none() {
            self.back_to_settings();
        }
    }

    /// What a popup / settings row asks the interface to do
    pub(super) fn apply(&mut self, fx: Fx) {
        if let Some(m) = fx.flash {
            self.flash(&m);
        }
        if let Some(j) = fx.job {
            match self.doing() {
                Some(b) => self.flash(&tr!("请稍候:{b}", "still busy: {b}")),
                None => self.job = Some(j),
            }
        }
        if let Some(x) = fx.external {
            self.external = Some(x);
        }
        if let Some(t) = fx.term {
            // The terminal takes the lower half of the screen: all popups are put
            // away, and closing the terminal doesn't return to the settings page
            self.overlays.clear();
            self.clear_glances();
            self.settings_back = None;
            self.term_req = Some(t);
        }
        if let Some(o) = fx.open {
            self.open(o);
        }
        if let Some(t) = fx.copy {
            self.clip = Some(Clip::Text(t));
        }
        if let Some(r) = fx.plugin {
            self.plugin_q.push(r);
        }
        if let Some(k) = fx.key {
            self.on_key(k);
        }
    }

    /// Background work finished, back from the editor: open popups reread
    pub(super) fn reload_overlays(&mut self) {
        self.clear_glances();
        for o in &mut self.overlays {
            o.reload();
        }
    }

    /// Before m moves a group: a session that follows its group would follow to the new group's recorded workspace, so record where
    /// it is now and leave it there after the move
    pub(super) fn stay_on_move(&mut self, name: &str, to: &str) {
        let mut after = self.all.clone();
        for s in after.iter_mut().filter(|s| s.family() == name) {
            s.group = to.to_string();
        }
        let sessions = self.settle(&after, &HashMap::new(), &[]);
        if !sessions.is_empty() {
            let keep = self.keep_marks();
            let _ = self.spaces.assign(&sessions, &[], &keep);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{ctrl, fixture, keys, mk, press, reader_rows, said, select, sessions, shows};

    fn entry(id: &str, title: &str) -> aca_records::history::Entry {
        aca_records::history::Entry {
            card: aca_records::history::Card {
                id: id.into(),
                title: title.into(),
                group: "team".into(),
                tool: "codex".into(),
                account: "dev".into(),
                dir: "/src/a-b".into(),
                branch: "fix/login".into(),
                first_prompt: "检查登录".into(),
                last_reply: "验证通过".into(),
                turn_count: 3,
                files: vec!["src/a.rs".into()],
                history_at: epoch(),
                active_at: epoch(),
                ..Default::default()
            },
            tasks: vec!["#9 修复".into()],
            note: "周五交付".into(),
        }
    }

    fn cards(app: &mut App, entries: Vec<aca_records::history::Entry>) {
        let req = app.history.pending.take().unwrap();
        assert!(req.id.is_none());
        app.history_done(req, Ok(history::Data::Cards(entries)));
    }

    #[test]
    fn history_has_its_own_cursor_filter_and_responsive_preview() {
        let mut app = fixture();
        select(&mut app, "闲");
        keys(&mut app, "b");
        shows(&reader_rows(&mut app, 140, 30), &["正在读取历史卡片"]);
        cards(&mut app, vec![]);
        shows(&reader_rows(&mut app, 42, 24), &["暂无历史会话"]);
        keys(&mut app, "bb");
        cards(&mut app, vec![entry("a", "排查"), entry("b", "登录问题")]);
        for w in [140, 42] {
            let rows = reader_rows(&mut app, w, 32);
            shows(
                &rows,
                &[
                    "历史  1/2",
                    "新开",
                    "codex  排查  team",
                    "刚刚",
                    "/src/a-b",
                    "fix/login",
                    "codex:dev",
                    "3 轮",
                    "检查登录",
                    "验证通过",
                    "src/a.rs",
                    "#9 修复",
                    "周五交付",
                    "无原对话可续，按 ⏎ 将按原目录新开",
                ],
            );
            assert!(rows.iter().all(|r| r.width() <= w as usize));
            let list = rows.iter().position(|r| r.contains("codex  排查")).unwrap();
            let preview = rows.iter().position(|r| r.contains("目录  /src")).unwrap();
            assert_eq!(rows[preview].find("/src").unwrap() > 40, w == 140);
            assert!(list < preview);
        }
        let id = |app: &App| app.history.current().unwrap().card.id.clone();
        keys(&mut app, "G");
        assert_eq!(id(&app), "b");
        keys(&mut app, "kg");
        assert_eq!(id(&app), "a");
        app.on_mouse(MouseEvent { kind: MouseEventKind::ScrollDown, column: 1, row: 1, modifiers: KeyModifiers::NONE });
        assert_eq!(id(&app), "b");
        keys(&mut app, "↑/登");
        assert_eq!(id(&app), "b");
        keys(&mut app, "录");
        assert_eq!(id(&app), "b");
        keys(&mut app, "⎋/a-b⏎");
        assert_eq!(id(&app), "a");
        keys(&mut app, "j");
        assert_eq!(id(&app), "b");
        assert!(app.history.pending.is_none());
        keys(&mut app, "⎋");
        assert!(app.history.page.is_some());
        keys(&mut app, "⎋");
        assert!(app.history.page.is_none());
        assert_eq!(app.current().unwrap().title, "闲");
        assert_eq!(app.rail_rows().last().unwrap().n, 2);
        for code in [KeyCode::Enter, KeyCode::Right, KeyCode::Char('l')] {
            app.rail_go(&RailKind::History);
            press(&mut app, code);
            assert!(app.history.page.is_some());
            keys(&mut app, "q");
            assert!(!app.quit && app.history.page.is_none());
        }
    }

    #[test]
    fn history_and_search_start_only_the_selected_registration() {
        for page in [false, true] {
            let mut app = fixture();
            select(&mut app, "问");
            keys(&mut app, if page { "b" } else { "/跑" });
            let mut past = entry("id-旧", "跑过");
            past.card.resumable = true;
            cards(&mut app, vec![past]);
            if !page {
                assert_eq!(app.current().unwrap().title, "跑");
                keys(&mut app, "⏎j");
                let rows = reader_rows(&mut app, 150, 32);
                shows(&rows, &["历史 codex  跑过", "周五交付", "检查登录"]);
                let at = |word: &str| rows.iter().position(|r| r.contains(word)).unwrap();
                assert!(at("● 跑") < at("历史 codex"));
                assert!(app.current().is_none());
                keys(&mut app, "d");
                assert!(app.job.is_none() && app.confirm.is_none());
                assert_eq!(said(&app), "请按 b 进入历史页确认删除");
                app.history.entries.insert(0, entry("other", "另一项"));
                keys(&mut app, "b");
                assert_eq!(app.history.current().unwrap().card.id, "id-旧");
                cards(&mut app, vec![entry("id-旧", "跑过")]);
                assert_eq!(app.history.current().unwrap().card.id, "id-旧");
                keys(&mut app, "b");
                app.set_sessions(sessions());
                assert_eq!(app.history.hit().unwrap().card.id, "id-旧");
                keys(&mut app, "k");
                assert_eq!(app.current().unwrap().title, "跑");
                keys(&mut app, "j");
            }
            keys(&mut app, "⏎");
            assert!(app.history.page.is_none() && app.filter.is_empty() && !app.filtering);
            let job = app.take_job().unwrap();
            assert_eq!(job, Job::Start { id: "id-旧".into(), title: "跑过".into() });
            let mut fresh = sessions();
            fresh.push(mk("旧", "other", State::Idle, 1));
            app.job_done(&job, Outcome::Done("started".into()), fresh);
            assert_eq!(app.current().unwrap().deck_id, "id-旧");
            assert!(app.refresh && app.history.entries.is_empty());
        }
    }

    #[test]
    fn history_visibility_changes_close_records_and_reject_stale_results() {
        use aca_core::{acl::Visibility, store::Store};
        let mut app = fixture();
        let store = Store::memory();
        store.insert(&aca_core::store::Session { id: "viewer".into(), group: "public".into(), ..Default::default() }).unwrap();
        store.group_create("team", "").unwrap();
        let stamp = || Some(history::Stamp::read(&store).unwrap());
        app.observe_history(stamp());
        keys(&mut app, "/周五");
        let old = app.history.pending.take().unwrap();
        store.group_set_visibility("team", Visibility::Private).unwrap();
        app.observe_history(stamp());
        assert!(app.history.generation > old.generation && app.history.loading);
        app.history_done(old, Ok(history::Data::Cards(vec![entry("old", "stale")])));
        assert!(app.history.entries.is_empty() && app.history.hits.is_empty() && app.history.loading);
        cards(&mut app, vec![entry("a", "private")]);
        assert!(app.current().is_none());
        keys(&mut app, "⏎Z");
        let read = app.history.pending.take().unwrap();
        assert_eq!(read.id.as_deref(), Some("a"));
        assert!(app.trace.is_some() && app.job.is_none());
        let scoped = store.scoped_to_session("viewer").unwrap();
        app.observe_history(Some(history::Stamp::read(&scoped).unwrap()));
        assert!(app.trace.is_none() && app.history.entries.is_empty() && app.history.hits.is_empty());
        app.history_done(read, Ok(history::Data::Record(history::Record::Dialog(vec![]))));
        assert!(app.reader.is_none());
        cards(&mut app, vec![]);
        keys(&mut app, "⎋b");
        cards(&mut app, vec![entry("b", "old scope")]);
        keys(&mut app, "d");
        app.observe_history(None);
        keys(&mut app, "y");
        assert!(app.history.entries.is_empty() && app.job.is_none() && app.history.loading);
    }

    fn worker(app: &mut App) {
        let req = app.history.pending.take().unwrap();
        let (req, data) = thread::spawn(move || {
            let data = req.run();
            (req, data)
        })
        .join()
        .unwrap();
        app.history_done(req, data);
    }

    #[test]
    fn history_starts_a_migrated_registration_once_and_focuses_it() {
        if crate::host::isolated_history_start() {
            return;
        }
        use aca_core::{paths, store::Store, trash::migrate_legacy_deleted_in};
        let store = Store::open().unwrap();
        let home = paths::home();
        let deleted = home.join("deleted");
        let id = "id-old";
        store
            .insert(&aca_core::store::Session {
                id: id.into(),
                title: "old".into(),
                tool: "shell".into(),
                dir: home.display().to_string(),
                archived: 7,
                ..Default::default()
            })
            .unwrap();
        let line = r#"{"id":"one","profile":"default","at":1,"sessions":[{"id":"id-old","title":"old"}]}"#;
        std::fs::write(&deleted, line).unwrap();
        let migrate = || migrate_legacy_deleted_in(&store, &deleted, &home.join("legacy")).unwrap();
        assert_eq!(migrate(), 1);
        assert_eq!(migrate(), 0);
        assert_eq!(std::fs::read_to_string(home.join("deleted.migrated")).unwrap(), line);
        let mut app = fixture();
        keys(&mut app, "b");
        worker(&mut app);
        assert_eq!(app.history.current().unwrap().card.id, id);
        assert!(!home.join("spawned").exists());
        keys(&mut app, "⏎");
        let job = app.take_job().unwrap();
        let (job, out) = thread::spawn(move || {
            let out = ops::run(&job);
            (job, out)
        })
        .join()
        .unwrap();
        assert!(matches!(out, Outcome::Done(_)), "{out:?}");
        assert!(home.join("spawned").exists());
        assert_eq!(store.get(id).unwrap().history, 0);
        assert!(store.history_sessions().unwrap().is_empty());
        app.job_done(&job, out, vec![mk("old", "team", State::Running, 1)]);
        assert_eq!(app.current().unwrap().deck_id, id);
        assert!(app.refresh && app.history.page.is_none());
        assert!(matches!(ops::run(&job), Outcome::Failed(_)));
    }

    #[test]
    fn history_confirm_drops_only_after_success_and_restore_stays_stopped() {
        if crate::host::isolated_history() {
            return;
        }
        use aca_core::{paths, runtime, store::Store};
        let store = Store::open().unwrap();
        let cache = |id: &str| paths::state_dir().join("history").join(format!("{id}.json"));
        for id in ["a1", "b2", "c3"] {
            store
                .insert(&aca_core::store::Session {
                    id: id.into(),
                    title: id.into(),
                    tool: "shell".into(),
                    group: "team".into(),
                    dir: paths::home().display().to_string(),
                    history: 9,
                    ..Default::default()
                })
                .unwrap();
        }
        let mut app = fixture();
        keys(&mut app, "b");
        worker(&mut app);
        assert_eq!(app.history.entries.len(), 3);
        assert!(cache("a1").exists());
        for cancel in ['d', '⏎', 'n', '⎋', 'Y'] {
            keys(&mut app, "d");
            assert!(app.job.is_none());
            shows(&reader_rows(&mut app, 110, 30), &["永久移除该历史登记", "清理历史卡片", "项目目录", "y 确认移除"]);
            keys(&mut app, &cancel.to_string());
            assert!(app.job.is_none());
        }
        keys(&mut app, "dy");
        let job = app.take_job().unwrap();
        assert_eq!(job, Job::DropHistory { id: "a1".into(), title: "a1".into() });
        assert!(cache("a1").exists() && store.get("a1").is_ok());
        let out = ops::run(&job);
        assert!(matches!(out, Outcome::Done(_)), "{out:?}");
        app.job_done(&job, out, sessions());
        assert!(store.get("a1").is_err() && !cache("a1").exists());
        assert_eq!(app.history.entries.len(), 2);
        keys(&mut app, "dy");
        let job = app.take_job().unwrap();
        aca_core::session::from_history(&store, "b2", None).unwrap();
        let expected = aca_core::session::drop_history(&store, &aca_core::config::load(), "b2").unwrap_err();
        let out = ops::run(&job);
        assert_eq!(out, Outcome::Failed(expected.clone()));
        app.job_done(&job, out, sessions());
        assert_eq!(said(&app), expected);
        assert!(cache("b2").exists() && store.get("b2").is_ok());
        keys(&mut app, "Gdy");
        let job = app.take_job().unwrap();
        let live = paths::home().join("live");
        std::fs::write(&live, "c3\t1\t$1\tname\t%9\t0\tsh\t0\t0\t0\t0\t1\t0\t/\t0\t1\tname\t\ttitle\n").unwrap();
        let expected = aca_core::session::drop_history(&store, &aca_core::config::load(), "c3").unwrap_err();
        let out = ops::run(&job);
        assert_eq!(out, Outcome::Failed(expected));
        app.job_done(&job, out, sessions());
        assert!(cache("c3").exists() && store.get("c3").unwrap().history > 0);
        assert!(!paths::home().join("killed").exists());
        std::fs::remove_file(live).unwrap();
        keys(&mut app, "r");
        let job = app.take_job().unwrap();
        assert_eq!(job, Job::PutBack { id: "c3".into(), title: "c3".into() });
        let out = ops::run(&job);
        assert!(matches!(out, Outcome::Done(_)), "{out:?}");
        app.job_done(&job, out, vec![mk("c3", "team", State::Stopped, 0)]);
        assert!(app.history.page.is_some() && app.start.is_none() && app.attach.is_none());
        assert_eq!(store.get("c3").unwrap().history, 0);
        assert!(runtime::load("c3").stopped_at > 0 && cache("c3").exists());
    }

    #[test]
    fn history_worker_scopes_notes_tasks_and_verified_read_only_records() {
        if crate::host::isolated_history() {
            return;
        }
        use aca_core::{
            acl::Visibility,
            paths, runtime,
            store::{Store, Task},
        };
        use serde_json::json;
        let store = Store::open().unwrap();
        let home = paths::home().canonicalize().unwrap();
        let dir = home.join("project");
        std::fs::create_dir_all(&dir).unwrap();
        for tool in ["agy", "claude", "codex", "shell", "viewer"] {
            let conv = format!("conv-{tool}");
            store
                .insert(&aca_core::store::Session {
                    id: tool.into(),
                    title: tool.into(),
                    tool: tool.into(),
                    dir: dir.display().to_string(),
                    conv: conv.clone(),
                    group: "public".into(),
                    history: if tool == "viewer" { 0 } else { 8 },
                    ..Default::default()
                })
                .unwrap();
            let (path, lines) = match tool {
                "agy" => (
                    home.join(format!(".gemini/antigravity-cli/brain/{conv}/.system_generated/logs/transcript_full.jsonl")),
                    vec![
                        json!({"type":"USER_INPUT","content":"<USER_REQUEST>question</USER_REQUEST>"}),
                        json!({"type":"PLANNER_RESPONSE","content":"answer"}),
                    ],
                ),
                "claude" => (
                    home.join(format!(".claude/projects/project/{conv}.jsonl")),
                    vec![
                        json!({"type":"user","sessionId":conv,"cwd":dir,"message":{"content":"question"}}),
                        json!({"type":"assistant","message":{"content":"answer"}}),
                    ],
                ),
                "codex" => (
                    home.join(format!(".codex/sessions/2026/01/01/rollout-now-{conv}.jsonl")),
                    vec![
                        json!({"type":"session_meta","payload":{"id":conv,"cwd":dir,"cli_version":"0.140.0"}}),
                        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"a"}}),
                        json!({"type":"event_msg","payload":{"type":"user_message","message":"question"}}),
                        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"question"}]}}),
                        json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}),
                    ],
                ),
                _ => continue,
            };
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
            runtime::try_update(tool, |r| r.transcript = path.display().to_string()).unwrap();
        }
        store.group_create("private", "").unwrap();
        store.group_set_visibility("private", Visibility::Private).unwrap();
        for (n, group) in [(1, "private"), (2, "public")] {
            store.task_put(&Task { n, group: group.into(), title: group.into(), session: "agy".into(), ..Default::default() }).unwrap();
        }
        Notes::open(Notes::default_path()).set("agy", "owner draft").unwrap();
        let mut app = fixture();
        keys(&mut app, "b");
        worker(&mut app);
        let e = app.history.current().unwrap();
        assert_eq!(e.note, "owner draft");
        assert_eq!(e.tasks, ["#1 private", "#2 public"]);
        let scoped = Store::open().unwrap().scoped_to_session("viewer").unwrap();
        let entries = thread::spawn(move || history::load(&scoped).unwrap()).join().unwrap();
        assert!(entries[0].note.is_empty());
        assert_eq!(entries[0].tasks, ["#2 public"]);
        keys(&mut app, "Z");
        worker(&mut app);
        assert!(app.reader.as_ref().is_some_and(|r| r.history) && app.reader_target().is_none());
        shows(&reader_rows(&mut app, 100, 30), &["question", "answer"]);
        keys(&mut app, "⏎");
        assert!(app.reader.is_none() && app.attach.is_none() && app.job.is_none());
        for tool in ["claude", "codex"] {
            keys(&mut app, "jZ");
            worker(&mut app);
            assert_eq!(app.trace.as_ref().unwrap().history.as_deref(), Some(tool));
            keys(&mut app, "O");
            shows(&reader_rows(&mut app, 110, 30), &["question"]);
            keys(&mut app, "Jx⇥");
            assert!(app.trace.is_some() && app.reader.is_none());
            keys(&mut app, "q");
        }
        keys(&mut app, "jZ");
        worker(&mut app);
        shows(&reader_rows(&mut app, 100, 30), &["不支持"]);
        assert!(app.start.is_none() && app.job.is_none() && app.attach.is_none());
        assert_eq!(store.history_sessions().unwrap().len(), 4);
        keys(&mut app, "qq/owner⏎r");
        assert!(matches!(app.take_job(), Some(Job::PutBack { id, .. }) if id == "agy"));
    }

    fn plugin_req(id: &str, kind: aca_core::plugin::ItemKind) -> crate::caps::Req {
        crate::caps::Req {
            item: aca_core::plugin::MenuItem {
                plugin: "p.x".into(),
                plugin_name: "PX".into(),
                id: id.into(),
                kind,
                title: "看 CI".into(),
                ..Default::default()
            },
            session: "id-闲".into(),
            ..Default::default()
        }
    }

    #[test]
    fn question_mark_on_a_page_lists_its_keys_and_a_key_there_goes_to_that_page() {
        i18n::with(Lang::Zh, || {
            let mut app = fixture();
            app.open(Box::new(crate::ui::tests::FakePage(0)));
            press(&mut app, KeyCode::Char('?'));
            assert!(app.sheet.is_some() && app.overlays.len() == 1);
            shows(&reader_rows(&mut app, 100, 30), &["快捷键", "f  说一句", "n  再开一页"]);
            // f in the sheet: the sheet closes, the page gets f (and stays)
            press(&mut app, KeyCode::Char('f'));
            assert!(app.sheet.is_none() && app.overlays.len() == 1);
            assert_eq!(app.msg.as_ref().map(|m| m.0.as_str()), Some("说一句"));
            // ⏎ on the second row: n opens another page over it
            press(&mut app, KeyCode::Char('?'));
            keys(&mut app, "j");
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.overlays.len(), 2);
            // A page that's typing takes ? as its own key
            app.overlays.clear();
            app.open(Box::new(crate::ui::tests::FakePage(1)));
            press(&mut app, KeyCode::Char('?'));
            assert!(app.sheet.is_none());
            press(&mut app, KeyCode::Esc);
            assert!(app.overlays.is_empty());
        });
    }

    #[test]
    fn every_page_ends_its_bottom_bar_with_esc_back_and_keys_and_popups_with_keys() {
        use aca_core::plugin::ItemKind;
        i18n::with(Lang::Zh, || {
            let mut app = fixture().with_tools(crate::ui::tests::rehome_tools);
            crate::ui::tests::select(&mut app, "跑");
            let last = |app: &mut App, w: u16| -> String {
                app.msg = None;
                reader_rows(app, w, 20).last().unwrap().trim_end().to_string()
            };
            // Output, diff, record, billing, a plugin's output: the page's keys on the left, Esc and ? at the right end
            for open in ["z", "x", "Z", "$", "plugin"] {
                match open {
                    "plugin" => app.plugin_done(plugin_req("ci", ItemKind::View), true, "build  ok".into()),
                    _ => keys(&mut app, open),
                }
                for w in [200, 46] {
                    let bar = last(&mut app, w);
                    assert!(bar.ends_with("Esc 返回 • ? 快捷键") && bar.width() <= w as usize, "{open} {w}: {bar}");
                    // Some of the page's own keys on the left, named as its ? names them
                    assert!(bar.split("Esc 返回").next().unwrap().trim().len() > 4, "{open} {w}: {bar}");
                }
                keys(&mut app, "⎋");
            }
            // Back on the list: its own bar, the keys as caps
            assert!(last(&mut app, 200).contains(&crate::ui::tests::caps("? 快捷键")));
            // Popups with a ?: their key line ends with it; short of room it goes first
            for open in ["F", "S", "n"] {
                keys(&mut app, open);
                let rows = reader_rows(&mut app, 120, 30);
                assert!(
                    rows.iter().any(|r| r.trim_end().trim_end_matches(['│', '░']).trim_end().ends_with("? 快捷键")),
                    "{open}: {rows:#?}"
                );
                keys(&mut app, "⎋");
            }
            keys(&mut app, "F");
            let narrow = reader_rows(&mut app, 24, 20);
            assert!(!narrow.iter().any(|r| r.contains("快捷键")) && narrow.iter().any(|r| r.contains("⏎ 筛选")), "{narrow:#?}");
        });
    }

    #[test]
    fn a_plugins_short_output_goes_to_the_bottom_bar_and_a_long_one_or_a_view_to_the_reader() {
        use aca_core::plugin::ItemKind;
        i18n::with(Lang::Zh, || {
            let mut app = fixture();
            app.plugin_done(plugin_req("ci", ItemKind::Command), true, "全绿\n".into());
            assert_eq!(app.msg.as_ref().map(|m| m.0.as_str()), Some("✓ PX · 看 CI:全绿"));
            app.plugin_done(plugin_req("ci", ItemKind::Command), false, String::new());
            assert_eq!(app.msg.as_ref().map(|m| m.0.as_str()), Some("✕ PX · 看 CI 出错"));
            assert!(app.reader.is_none());
            // A view: opens the reading page even for a single line; ^R reruns, c copies all, Esc comes back
            app.plugin_done(plugin_req("ci", ItemKind::View), true, "build  ok\ntest   ok".into());
            app.msg = None;
            let rows = reader_rows(&mut app, 100, 20);
            shows(&rows, &["build  ok", "test   ok", "^R 重新运行", "c 复制"]);
            assert!(!rows[0].contains("1/") && rows[0].contains("✓ PX · 看 CI"), "{}", rows[0]);
            press(&mut app, KeyCode::Char('r'));
            assert!(app.plugin_q.is_empty());
            ctrl(&mut app, 'r');
            assert_eq!(app.plugin_q.len(), 1);
            press(&mut app, KeyCode::Char('c'));
            assert_eq!(app.clip, Some(Clip::Text("build  ok\ntest   ok".into())));
            // Nothing to go into: ⏎ just closes it
            press(&mut app, KeyCode::Enter);
            assert!(app.reader.is_none() && app.external.is_none());
        });
    }

    #[test]
    fn a_list_view_opens_as_its_own_page_and_its_keys_results_land_there_and_reload_it() {
        use aca_core::plugin::ItemKind;
        i18n::with(Lang::Zh, || {
            let mut app = fixture();
            let mut view = plugin_req("tasks", ItemKind::View);
            view.item.rows = true;
            let list = r#"{"rows":[{"id":"t1","mark":"●","text":"nas  备份","right":"在等"}]}"#;
            app.plugin_done(view.clone(), true, list.into());
            assert_eq!(app.overlays.len(), 1);
            assert!(app.reader.is_none());
            shows(&reader_rows(&mut app, 100, 30), &["● nas  备份", "在等"]);
            // One of its keys finished: the result goes at the bottom of that page, the list is queued to reload; no bottom-bar
            // message, no reading page
            let refresh = crate::caps::Req { refresh: true, ..view.clone() };
            let rm = crate::caps::Req { then: Some(Box::new(refresh.clone())), ..plugin_req("rm", ItemKind::Command) };
            app.plugin_done(rm, true, "已撤 nas 上的「备份」".into());
            assert!(app.msg.is_none() && app.reader.is_none());
            assert_eq!(app.plugin_q, vec![refresh.clone()]);
            app.plugin_done(refresh.clone(), true, r#"{"empty":"没有远端任务"}"#.into());
            assert_eq!(app.overlays.len(), 1);
            shows(&reader_rows(&mut app, 100, 30), &["没有远端任务", "已撤 nas 上的「备份」"]);
            // A reload that comes back after it closed: doesn't open another page
            app.overlays.clear();
            app.plugin_done(refresh, true, list.into());
            assert!(app.overlays.is_empty());
        });
    }
}
