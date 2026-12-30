//! The settings page (`^S` / `,`) and the theme list: integrates the two-column visual settings
//! page (`settingspage.rs`) with `App` lifecycle (`ThemeMenu`, `Prompt`, `with_setting`, `External::Config`).

use super::*;
use crate::settingspage::{Action, CONFIG_TEMPLATE, Cat, ExtraRow, Focus, SettingsPage};

pub(super) type Settings = SettingsPage;

/// The theme list's keys, for its bottom bar and `?`
fn theme_keys() -> Vec<crate::sheet::Key> {
    use crate::sheet::{key, more};
    vec![key("↑↓", t!("预览", "preview")), key("⏎", t!("应用", "use it")), more("Esc", t!("不换", "keep the old one"))]
}

/// The palette list (「主题」 ("theme") in `^S`, see `open_themes`): all themes (each one's colors prepared up front; moving onto one
/// switches the whole interface to it), which one is highlighted,
/// the one in use before opening (Esc switches back), the one saved in config (marked ✓)
pub(super) struct ThemeMenu {
    list: Vec<(theme::Theme, &'static theme::Pal)>,
    sel: usize,
    was: &'static theme::Pal,
    now: String,
}

impl App {
    /// The color list (the settings page's "theme"): lists themes, the highlight on the one in use
    fn open_themes(&mut self) {
        let now = theme::current();
        let list: Vec<(theme::Theme, &'static theme::Pal)> = theme::list()
            .into_iter()
            .map(|t| {
                let p: &'static theme::Pal = Box::leak(Box::new(t.pal));
                (t, p)
            })
            .collect();
        let sel = list.iter().position(|x| x.0.name == now).unwrap_or(0);
        self.theme_menu = Some(ThemeMenu { list, sel, was: theme::pal(), now });
    }

    /// Color list: moving ↑↓ switches the whole interface to that theme, ⏎ uses it
    /// (saved to config.toml), Esc switches back to the one before opening
    pub(super) fn on_theme_key(&mut self, k: KeyEvent) {
        let Some(m) = self.theme_menu.as_mut() else { return };
        let n = m.list.len();
        match k.code {
            KeyCode::Char('?') if !k.modifiers.contains(KeyModifiers::CONTROL) => return self.open_sheet(&theme_keys()),
            KeyCode::Down | KeyCode::Char('j') => m.sel = (m.sel + 1) % n,
            KeyCode::Up | KeyCode::Char('k') => m.sel = (m.sel + n - 1) % n,
            KeyCode::Enter => {
                let (t, p) = &m.list[m.sel];
                let name = t.name.clone();
                theme::set(p);
                self.theme_menu = None;
                match theme::choose(&name) {
                    Ok(()) => {
                        self.config_dirty = true;
                        self.flash(&tr!("配色:{name}", "colors: {name}"));
                    }
                    Err(e) => self.flash(&e),
                }
                return self.back_to_settings();
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                theme::set(m.was);
                self.theme_menu = None;
                return self.back_to_settings();
            }
            _ => return,
        }
        theme::set(m.list[m.sel].1);
    }

    /// `^S` / `,`: the two-column visual settings page.
    pub(super) fn open_settings(&mut self) {
        self.settings = Some(self.load_settings(Focus::Cat, Cat::Appearance, 0));
    }

    /// Values shown by the settings page, read fresh
    fn load_settings(&self, focus: Focus, cat: Cat, sel_item: usize) -> Settings {
        let mut bad = (self.config_bad)();
        bad.extend(
            self.sync_failed.iter().map(|e| {
                tr!("config.toml 有误,已忽略账号和工具设置:{e}", "config.toml has a problem; accounts and tools are ignored: {e}")
            }),
        );
        let extra = self
            .setting_rows
            .iter()
            .enumerate()
            .map(|(index, r)| ExtraRow { index, key: r.key(), name: r.name(), value: r.value(), mark: r.mark() })
            .collect();
        SettingsPage::new(
            focus,
            cat,
            sel_item,
            (self.config_text)(),
            theme::current(),
            i18n::lang(),
            (self.ime_auto)(),
            (self.new_group_dir)(),
            words::tilde(&(self.scratch_dir)()),
            bad,
            (self.accounts_lister)(),
            extra,
        )
    }

    /// Language changed (u on the settings page, another aca changed config.toml): text written and stored in the old language is
    /// void, what needs rereading is reread at once. List and popup text is built every frame, nothing to do; this handles what was
    /// read in the background or computed on opening
    pub fn lang_changed(&mut self) {
        // Diff stats at the top of the preview (the branch's "detached", why a directory can't be read)
        self.clear_glances();
        // Billing: quota descriptions are written by a subprocess in the language of the time; reread at once if open, next open if closed
        self.bill_data = None;
        self.bill_got = None;
        self.bill_want = self.bill.is_some();
        // Records: node labels are set when read, reread all of it
        if let Some(v) = self.trace.take() {
            self.trace = Some(TraceView::new(v.name));
        }
        if let Some(d) = self.reader.as_mut().and_then(|r| r.diff.as_mut()) {
            d.want = true;
        }
        for o in &mut self.overlays {
            o.reload();
        }
        self.reload_settings();
    }

    /// config.toml changed (in an editor, another aca): an open settings page rereads
    pub fn reload_settings(&mut self) {
        if let Some(s) = self.settings.take() {
            let mut fresh = self.load_settings(s.focus, s.cat, s.sel_item);
            fresh.editing = s.editing;
            fresh.problem_scroll = s.problem_scroll;
            self.settings = Some(fresh);
        }
    }

    /// What was done from the settings page is finished (or cancelled): back to where it was on the settings page, values reread
    pub(super) fn back_to_settings(&mut self) {
        if let Some(s) = self.settings_back.take() {
            self.settings = Some(self.load_settings(s.focus, s.cat, s.sel_item));
        }
    }

    /// Leave the settings page to do something, back when done
    fn leave_settings(&mut self) {
        self.settings_back = self.settings.take();
    }

    pub(super) fn on_settings_key(&mut self, k: KeyEvent) {
        let Some(action) = self.settings.as_mut().map(|s| s.on_key(k)) else { return };
        match action {
            Action::None => {}
            Action::Close => self.settings = None,
            Action::OpenSheet => {
                if let Some(s) = &self.settings {
                    let keys = s.sheet_keys();
                    self.open_sheet(&keys);
                }
            }
            Action::OpenThemes => {
                self.leave_settings();
                self.open_themes();
            }
            Action::OpenAccounts => {
                if let Some(page) = self.accounts_page {
                    self.leave_settings();
                    self.open(page(self.accounts_opening()));
                }
            }
            Action::OpenPlugins => {
                if self.plugins_page.is_some() {
                    self.leave_settings();
                    self.open_plugins();
                }
            }
            Action::OpenMounts => {
                self.leave_settings();
                self.open_mcp();
                if self.overlays.is_empty() {
                    self.back_to_settings();
                }
            }
            Action::OpenPromptGroupDir(text) => {
                self.leave_settings();
                self.prompt = Some(Prompt { ask: Ask::GroupDir, text, hint: String::new() });
            }
            Action::OpenPromptScratchDir(text) => {
                self.leave_settings();
                self.prompt = Some(Prompt { ask: Ask::ScratchDir { desk: false }, text, hint: String::new() });
            }
            Action::OpenEditor(section) => {
                self.leave_settings();
                let path = crate::config::path().to_string_lossy().into_owned();
                self.external = Some(External::Config { path, template: CONFIG_TEMPLATE.to_string(), section });
            }
            Action::RunExtra(i) => {
                let mut fx = Fx::default();
                if let Some(row) = self.setting_rows.get(i) {
                    row.enter(&mut fx);
                }
                self.config_dirty = true;
                self.leave_settings();
                self.apply(fx);
                // Didn't go anywhere (switched on the spot): back to the settings page, values reread
                if self.overlays.is_empty() && self.external.is_none() {
                    self.back_to_settings();
                }
            }
            Action::SetLang(to) => {
                let val = toml::Value::String(to.code().into());
                match (self.config_set)("ui", "lang", val.clone()) {
                    Ok(()) => {
                        i18n::set(to);
                        self.config_dirty = true;
                        if let Some(s) = self.settings.as_mut() {
                            s.lang = to;
                            s.mirror_set("ui", "lang", &val);
                        }
                        if i18n::forced() {
                            self.flash(t!(
                                "已切换;当前终端设置了 ACA_LANG,下次打开仍以它为准",
                                "switched; this terminal sets ACA_LANG, which wins next time"
                            ));
                        }
                    }
                    Err(e) => self.flash(&e),
                }
            }
            Action::SetIme(on) => {
                let val = toml::Value::Boolean(on);
                match (self.config_set)("ime", "auto", val.clone()) {
                    Ok(()) => {
                        self.ime_changed = true;
                        self.config_dirty = true;
                        if let Some(s) = self.settings.as_mut() {
                            s.ime = on;
                            s.mirror_set("ime", "auto", &val);
                        }
                        if crate::ime::forced() {
                            self.flash(t!("当前终端设置了 ACA_IME,以它为准", "this terminal sets ACA_IME, which wins"));
                        }
                    }
                    Err(e) => self.flash(&e),
                }
            }
            Action::SetValue { section, key, value, flash, keys_changed } => {
                match (self.config_set)(section, key, value.clone()) {
                    Ok(()) => {
                        self.config_dirty = true;
                        if keys_changed {
                            self.keys_dirty = true;
                        }
                        if let Some(s) = self.settings.as_mut() {
                            s.mirror_set(section, key, &value);
                        }
                        if let Some(msg) = flash {
                            self.flash(&msg);
                        }
                    }
                    Err(e) => self.flash(&e),
                }
            }
            Action::UnsetValues { targets, flash, keys_changed, refresh_list } => {
                let res: Result<(), String> = if let Some(unset_many) = self.config_unset_many {
                    unset_many(&targets)
                } else if targets.len() > 1 {
                    // Pre-validate every target sequentially against the same file text before
                    // writing anything, so an unsupported secondary key never leaves a partial unset.
                    (self.config_text)().and_then(|mut cur| {
                        for &(section, key) in &targets {
                            let segs = aca_core::config::edit::parse_section_path(section).ok_or_else(|| {
                                t!("config.toml 格式有误,未保存", "config.toml is malformed; not saved").to_string()
                            })?;
                            let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
                            cur = aca_core::config::edit::unset_value(&cur, &refs, key).map_err(|e| e.to_string())?;
                        }
                        for &(section, key) in &targets {
                            (self.config_unset)(section, key)?;
                        }
                        Ok(())
                    })
                } else if let Some(&(section, key)) = targets.first() {
                    (self.config_unset)(section, key)
                } else {
                    Ok(())
                };
                if let Err(e) = res {
                    self.flash(&e);
                    return;
                }
                self.config_dirty = true;
                if keys_changed {
                    self.keys_dirty = true;
                }
                if refresh_list {
                    self.refresh = true;
                }
                for &(section, key) in &targets {
                    if let Some(s) = self.settings.as_mut() {
                        s.mirror_unset(section, key);
                    }
                    match (section, key) {
                        ("ui", "lang") => {
                            i18n::set(Lang::En);
                            if let Some(s) = self.settings.as_mut() {
                                s.lang = Lang::En;
                            }
                        }
                        ("ime", "auto") => {
                            self.ime_changed = true;
                            if let Some(s) = self.settings.as_mut() {
                                s.ime = true;
                            }
                        }
                        ("new_group", "default_path") => {
                            let dir = (self.new_group_dir)();
                            if let Some(s) = self.settings.as_mut() {
                                s.group_dir = dir;
                            }
                        }
                        ("scratch", "dir") => {
                            if let Some(s) = self.settings.as_mut() {
                                s.scratch_dir.clear();
                            }
                        }
                        ("theme", "name") => {
                            if let Some(s) = self.settings.as_mut() {
                                s.theme = "latte".into();
                            }
                        }
                        _ => {}
                    }
                }
                // Refresh extra feature rows (e.g., TrustRow / ModRow) after an unset.
                let extra: Vec<ExtraRow> = self
                    .setting_rows
                    .iter()
                    .enumerate()
                    .map(|(index, r)| ExtraRow { index, key: r.key(), name: r.name(), value: r.value(), mark: r.mark() })
                    .collect();
                if let Some(s) = self.settings.as_mut() {
                    s.extra = extra;
                }
                if let Some(msg) = flash {
                    self.flash(&msg);
                }
            }
            Action::Flash(msg) => self.flash(&msg),
        }
    }
}

/// Color theme list. Unlike other popups it doesn't grey out what's below: the aca below is the preview. On desktop it floats in the
/// bottom-left corner (most of the list and preview stay visible), on a phone it rises from the bottom. One theme per row: ✓ on the saved
/// one, name, its own accent color, state colors (red green yellow), account colors
pub(super) fn draw_themes(f: &mut Frame, m: &ThemeMenu) {
    let (outer, w) = side_width(f.area(), 50);
    let mut body = vec![modal_title(t!("配色", "Colors"), theme::accent(), esc_hint(t!("返回", "back")), w), Line::raw("")];
    let name_w = m.list.iter().map(|x| x.0.name.width()).max().unwrap_or(0).min(16);
    let mut last = None;
    for (i, (t, _)) in m.list.iter().enumerate() {
        if last != Some(t.dark) {
            if last.is_some() {
                body.push(Line::raw(""));
            }
            body.push(Line::styled(if t.dark { t!("深色", "dark") } else { t!("浅色", "light") }, dim()));
            last = Some(t.dark);
        }
        let p = &t.pal;
        let block = |c: Color, n: usize| Span::styled("█".repeat(n), Style::new().fg(c));
        let mut spans = vec![
            if t.name == m.now { Span::styled("✓ ", theme::accent()) } else { Span::raw("  ") },
            Span::styled(clip(&t.name, name_w), Style::new().add_modifier(Modifier::BOLD)),
            Span::raw("  "),
            block(p.accent, 2),
            Span::raw(" "),
        ];
        spans.extend([p.red, p.green, p.amber].map(|c| block(c, 1)));
        spans.push(Span::raw(" "));
        spans.extend(p.series.iter().take(w.saturating_sub(name_w + 11)).map(|&c| block(c, 1)));
        let mut line = Line::from(spans);
        if i == m.sel {
            let pad = w.saturating_sub(line.width());
            line.spans.push(Span::raw(" ".repeat(pad)));
            line = line.patch_style(Style::new().bg(theme::pal().sel));
        }
        body.push(line);
    }
    body.push(Line::raw(""));
    body.push(keys_line_help(&crate::sheet::foot(&theme_keys()), vec![], w));
    side_panel(f, outer, body);
}

/// Which of the tool menu's two sets it shows: `n`'s (true = the special environments' are there for `^E`), or the special
/// environments' (back: switched to from `n`'s, Esc goes back)
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Set {
    Here(bool),
    Special { back: bool },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::DIVIDER;
    use crate::settingspage::{Item, LANG_CHOICES};
    use crate::ui::tests::{
        FakePage, FakeRow, SaysRow, ctrl, fixture, keys, life_and_work, press, reader_rows, sessions, shows, target, tool, typ,
    };

    #[test]
    fn plus_in_the_tool_menu_opens_the_accounts_page_ready_to_add() {
        let mut app = fixture()
            .with_tools(|| Ok(vec![]))
            .with_accounts(|o| Box::new(FakePage(if o == crate::acctpage::Opening::Adding { 7 } else { 0 })));
        app.tools_loader = || Ok(vec![tool("work", "claude", "work", Agent::Claude)]);
        press(&mut app, KeyCode::Char('n'));
        shows(&reader_rows(&mut app, 60, 14), &["+ 添加账号"]);
        press(&mut app, KeyCode::Char('+'));
        // The menu closes, into the accounts page (opening on adding an account); closing it returns to the list, not the
        // menu, no settings page
        assert!(app.tool_menu.is_none() && app.modal_open());
        shows(&reader_rows(&mut app, 100, 30), &["假页面 7"]);
        press(&mut app, KeyCode::Esc);
        assert!(!app.modal_open() && app.tool_menu.is_none() && app.settings.is_none());
        // By default (snapshots, other tests) there's no accounts page and config isn't touched: + does nothing, the menu stays
        let mut plain = fixture().with_tools(|| Ok(vec![tool("x", "x", "", Agent::Other)]));
        press(&mut plain, KeyCode::Char('n'));
        press(&mut plain, KeyCode::Char('+'));
        assert!(plain.tool_menu.is_some() && plain.overlays.is_empty());
    }

    #[test]
    fn the_theme_list_previews_each_theme_on_the_whole_screen_and_esc_puts_it_back() {
        let mut app = App::new(String::new(), life_and_work());
        let latte = theme::pal().accent;
        // Takes no single key on the list
        keys(&mut app, "C");
        assert!(app.theme_menu.is_none() && !app.modal_open());
        app.open_themes();
        let m = app.theme_menu.as_ref().unwrap();
        assert_eq!(m.list.iter().map(|x| x.0.name.as_str()).collect::<Vec<_>>(), ["latte", "mocha"]);
        assert_eq!(m.sel, 0);
        keys(&mut app, "j");
        let mocha = theme::pal().accent;
        assert_ne!(mocha, latte);
        // The layer below isn't dimmed (the layer below is the preview), the popup sits in the bottom-left corner
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer().clone();
        assert!(!buf.content().iter().any(|c| c.fg == theme::pal().fade));
        let rows = reader_rows(&mut app, 100, 30);
        let y = rows.iter().position(|r| r.contains("配色")).unwrap();
        assert!(y > 10 && rows[y].find("配色").unwrap() < 10, "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("✓ latte")) && rows.iter().any(|r| r.contains("深色")), "{rows:#?}");
        keys(&mut app, "⎋");
        assert!(app.theme_menu.is_none());
        assert_eq!(theme::pal().accent, latte);
        // ⏎ uses it
        app.open_themes();
        keys(&mut app, "k⏎");
        assert!(app.theme_menu.is_none());
        assert_eq!(theme::pal().accent, mocha);
        assert_eq!(app.msg.as_ref().unwrap().0, "配色:mocha");
    }

    thread_local! {
        /// What the settings page writes to config.toml (the fake config_set records it here)
        static WROTE: std::cell::RefCell<Vec<(String, String, String)>> = const { std::cell::RefCell::new(vec![]) };
        /// What the settings page unsets from config.toml (the fake config_unset records it here)
        static UNSET: std::cell::RefCell<Vec<(String, String)>> = const { std::cell::RefCell::new(vec![]) };
        /// Custom in-memory config.toml content fed to settings page tests
        static CFG_TEXT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    }

    fn wrote() -> Vec<(String, String, String)> {
        WROTE.with(|w| w.borrow_mut().drain(..).collect())
    }

    fn unset_log() -> Vec<(String, String)> {
        UNSET.with(|u| u.borrow_mut().drain(..).collect())
    }

    fn set_cfg_text(text: &str) {
        CFG_TEXT.with(|c| *c.borrow_mut() = text.to_string());
    }

    fn settings_app() -> App {
        set_cfg_text("");
        fixture()
            .with_settings(
                || true,
                Vec::new,
                |sec, key, v| {
                    WROTE.with(|w| w.borrow_mut().push((sec.into(), key.into(), v.to_string())));
                    Ok(())
                },
                || {
                    let acct = |agent, name: &str, dir: &str| crate::accounts::Account { agent, name: name.into(), dir: dir.into() };
                    vec![acct(Agent::Claude, "work", "~/.claude-work"), acct(Agent::Codex, "cx", "~/.codex-cx")]
                },
            )
            .with_config_unset(|sec, key| {
                UNSET.with(|u| u.borrow_mut().push((sec.into(), key.into())));
                Ok(())
            })
            .with_config_text(|| Ok(CFG_TEXT.with(|c| c.borrow().clone())))
    }

    #[test]
    fn idle_settings_show_defaults_and_the_legacy_history_key() {
        i18n::with(Lang::Zh, || {
            let mut app = settings_app();
            ctrl(&mut app, 's');
            app.settings.as_mut().unwrap().cat = Cat::Automation;
            let text = reader_rows(&mut app, 120, 32).join("\n");
            assert!(text.contains("stop_after") && text.contains("3d") && text.contains("history_after") && text.contains("5d"), "{text}");

            set_cfg_text("[idle]\nremove_after = \"5d\"\n");
            app.reload_settings();
            let text = reader_rows(&mut app, 120, 32).join("\n");
            assert!(text.contains("5d") && text.contains("remove_after"), "{text}");

            set_cfg_text("[idle]\nhistory_after = \"never\"\n");
            app.reload_settings();
            let text = reader_rows(&mut app, 120, 32).join("\n");
            assert!(text.contains("never"), "{text}");
        });
    }

    #[test]
    fn ctrl_s_opens_settings_letters_act_and_plain_s_still_sends() {
        let mut app = settings_app();
        wrote();
        ctrl(&mut app, 's');
        assert!(app.settings.is_some() && app.confirm.is_none());
        press(&mut app, KeyCode::Char('i'));
        if cfg!(target_os = "macos") {
            assert_eq!(wrote(), [("ime".to_string(), "auto".to_string(), "false".to_string())]);
            assert!(!app.settings.as_ref().unwrap().ime && app.ime_changed);
            press(&mut app, KeyCode::Enter);
            assert_eq!(wrote()[0].2, "true");
        } else {
            assert!(wrote().is_empty() && !app.ime_changed);
        }
        ctrl(&mut app, 's');
        assert!(app.settings.is_none());
        ctrl(&mut app, 's');
        press(&mut app, KeyCode::Esc);
        assert!(app.settings.is_none() && !app.quit);
    }

    #[test]
    fn u_in_settings_switches_the_language_right_away_and_saves_it() {
        i18n::with(Lang::Zh, || {
            let mut app = settings_app();
            wrote();
            ctrl(&mut app, 's');
            shows(&reader_rows(&mut app, 120, 32), &["u", "语言", "zh  en"]);
            press(&mut app, KeyCode::Char('u'));
            assert_eq!(wrote(), [("ui".to_string(), "lang".to_string(), "\"en\"".to_string())]);
            assert_eq!(i18n::lang(), Lang::En);
            shows(&reader_rows(&mut app, 120, 32), &["Settings", "language", "zh  en"]);
            press(&mut app, KeyCode::Enter);
            assert_eq!((wrote()[0].2.as_str(), i18n::lang()), ("\"zh\"", Lang::Zh));
            shows(&reader_rows(&mut app, 120, 32), &["设置", "语言"]);
        });
    }

    #[test]
    fn a_language_change_rereads_what_was_asked_when_settings_opened() {
        i18n::with(Lang::Zh, || {
            let mut app = settings_app().with_setting(Box::new(SaysRow));
            app.bill_got = Some(Instant::now());
            ctrl(&mut app, 's');
            app.settings.as_mut().unwrap().cat = Cat::ToolsChannels;
            shows(&reader_rows(&mut app, 120, 32), &["假功能", "关着"]);
            press(&mut app, KeyCode::Char('u'));
            app.lang_changed();
            app.settings.as_mut().unwrap().cat = Cat::ToolsChannels;
            shows(&reader_rows(&mut app, 120, 32), &["fake feature", "off"]);
            app.settings.as_mut().unwrap().cat = Cat::Appearance;
            shows(&reader_rows(&mut app, 120, 32), &["language"]);
            assert!(app.bill_got.is_none() && app.bill_data.is_none());
        });
    }

    #[test]
    fn an_empty_feature_value_hides_its_row_and_shortcut_without_shifting_other_keys() {
        let app = settings_app().with_setting(Box::new(FakeRow));
        let mut s = app.load_settings(Focus::Cat, Cat::ToolsChannels, 0);
        s.extra.insert(0, ExtraRow { index: 99, key: 'c', name: "channels", value: vec![], mark: "" });
        assert!(!s.items_of(Cat::ToolsChannels).contains(&Item::Extra(99)));
        assert!(s.items_of(Cat::ToolsChannels).iter().any(|&it| s.item_key(it) == Some('d')));
        assert!(!s.sheet_keys().iter().any(|k| k.key == "c"));
    }

    #[test]
    fn a_feature_adds_a_settings_row_and_its_own_popup() {
        let mut app = settings_app().with_setting(Box::new(FakeRow));
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().cat = Cat::ToolsChannels;
        shows(&reader_rows(&mut app, 120, 32), &["假功能", "现在关着"]);
        press(&mut app, KeyCode::Char('d'));
        assert!(app.settings.is_none() && app.modal_open());
        shows(&reader_rows(&mut app, 100, 30), &["假页面 0"]);
        shows(&reader_rows(&mut app, 44, 30), &["假页面 0"]);
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.msg.as_ref().unwrap().0, "说一句");
        let rows = reader_rows(&mut app, 44, 30);
        let at = |want: &str| rows.iter().position(|r| r.contains(want)).unwrap_or_else(|| panic!("没有「{want}」:{rows:#?}"));
        assert!(at("说一句") > at("假页面 0") && rows[at("说一句")].starts_with('│'), "{rows:#?}");
        press(&mut app, KeyCode::Char('n'));
        shows(&reader_rows(&mut app, 100, 30), &["假页面 1"]);
        assert!(app.typing());
        press(&mut app, KeyCode::Esc);
        assert!(!app.typing());
        shows(&reader_rows(&mut app, 100, 30), &["假页面 0"]);
        press(&mut app, KeyCode::Char('j'));
        let job = app.take_job().unwrap();
        assert_eq!(job, Job::Stop { t: target("闲") });
        shows(&reader_rows(&mut app, 44, 30), &["│ 正在停止「闲」…"]);
        press(&mut app, KeyCode::Char('j'));
        assert!(app.job.is_none());
        assert_eq!(app.msg.as_ref().unwrap().0, "请稍候:正在停止「闲」…");
        app.job_done(&job, Outcome::Done("好了".into()), sessions());
        shows(&reader_rows(&mut app, 100, 30), &["假页面 10"]);
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(app.clip.take(), Some(Clip::Text("https://a.ts.net/".into())));
        assert!(!app.overlays.is_empty());
        press(&mut app, KeyCode::Char('e'));
        assert_eq!(app.external.take(), Some(External::Lazygit("/p".into())));
        app.external_done(None);
        assert!(app.settings.is_none());
        shows(&reader_rows(&mut app, 100, 30), &["假页面 20"]);
        press(&mut app, KeyCode::Esc);
        assert!(app.overlays.is_empty());
        let s = app.settings.as_ref().unwrap();
        assert_eq!((s.cat, s.cur_item()), (Cat::ToolsChannels, Some(Item::Extra(0))));
        // Esc from right pane returns to left pane; second Esc closes settings.
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.settings.as_ref().unwrap().focus, Focus::Cat);
        press(&mut app, KeyCode::Esc);
        assert!(!app.modal_open() && !app.quit);
    }

    #[test]
    fn shift_p_opens_the_plugins_page_from_the_list_not_from_settings() {
        let mut app = fixture().with_plugins(|| Box::new(FakePage(0)));
        press(&mut app, KeyCode::Char('P'));
        assert!(app.modal_open() && app.settings.is_none());
        shows(&reader_rows(&mut app, 100, 30), &["假页面 0"]);
        press(&mut app, KeyCode::Char('n'));
        shows(&reader_rows(&mut app, 100, 30), &["假页面 1"]);
        press(&mut app, KeyCode::Esc);
        shows(&reader_rows(&mut app, 100, 30), &["假页面 0"]);
        press(&mut app, KeyCode::Esc);
        assert!(!app.modal_open() && app.settings.is_none() && !app.quit);
        let mut app = settings_app().with_plugins(|| Box::new(FakePage(0)));
        ctrl(&mut app, 's');
        assert!(!reader_rows(&mut app, 120, 32).iter().any(|r| r.contains("tailnet")));
    }

    #[test]
    fn settings_come_back_after_the_theme_list_the_dir_prompt_and_the_editor() {
        let mut app = settings_app();
        wrote();
        ctrl(&mut app, 's');
        press(&mut app, KeyCode::Char('t'));
        assert!(app.theme_menu.is_some() && app.settings.is_none());
        press(&mut app, KeyCode::Esc);
        assert!(app.theme_menu.is_none() && app.settings.as_ref().is_some_and(|s| s.cur_item() == Some(Item::Theme)));

        press(&mut app, KeyCode::Char('p'));
        assert!(matches!(app.prompt.as_ref().map(|p| (&p.ask, p.text.as_str())), Some((Ask::GroupDir, "~/workspace"))));
        ctrl(&mut app, 'u');
        press(&mut app, KeyCode::Enter);
        assert!(app.prompt.as_ref().is_some_and(|p| p.hint == "目录不能为空") && wrote().is_empty());
        for c in "~/code".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("new_group".to_string(), "default_path".to_string(), "\"~/code\"".to_string())]);
        assert!(app.prompt.is_none() && app.settings.as_ref().is_some_and(|s| s.cur_item() == Some(Item::GroupDir)));
        press(&mut app, KeyCode::Char('p'));
        press(&mut app, KeyCode::Esc);
        assert!(app.prompt.is_none() && app.settings.is_some() && app.msg.is_none());

        press(&mut app, KeyCode::Char('n'));
        let Some(External::Config { path, template, section }) = app.external.take() else { panic!("{:?}", app.external) };
        assert!(path.ends_with("config.toml") && template.starts_with('#') && section == Some("ui"));
        assert!(app.settings.is_none());
        app.external_done(None);
        assert!(app.settings.as_ref().is_some_and(|s| s.cur_item() == Some(Item::UiMenuHide)));
        // Returning focus to category list and pressing `e` opens at the top of config.toml.
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('e'));
        assert!(matches!(app.external.take(), Some(External::Config { path, section: None, .. }) if path.ends_with("config.toml")));
        app.external_done(None);
        app.settings = None;
        app.external_done(None);
        assert!(app.settings.is_none());
    }

    #[test]
    fn s_in_settings_sets_the_scratch_directory_once_its_group_is_made_sure_of() {
        let ensure = |dir: &str| if dir.ends_with("/nope") { Err("无法创建目录".to_string()) } else { Ok("随手问".to_string()) };
        let mut app = settings_app().with_scratch(String::new, ensure);
        wrote();
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().cat = Cat::Env;
        shows(&reader_rows(&mut app, 120, 32), &["随手问目录"]);
        press(&mut app, KeyCode::Char('s'));
        assert!(matches!(app.prompt.as_ref().map(|p| (&p.ask, p.text.as_str())), Some((Ask::ScratchDir { desk: false }, ""))));
        typ(&mut app, "~/nope");
        press(&mut app, KeyCode::Enter);
        assert!(app.prompt.as_ref().is_some_and(|p| p.hint == "无法创建目录") && wrote().is_empty() && !app.refresh);
        ctrl(&mut app, 'u');
        typ(&mut app, "~/home");
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("scratch".to_string(), "dir".to_string(), "\"~/home\"".to_string())]);
        assert!(app.prompt.is_none() && app.refresh && app.settings.as_ref().is_some_and(|s| s.cur_item() == Some(Item::ScratchDir)));
        press(&mut app, KeyCode::Char('s'));
        ctrl(&mut app, 'u');
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("scratch".to_string(), "dir".to_string(), "\"\"".to_string())]);
        assert!(app.prompt.is_none());
    }

    #[test]
    fn a_in_settings_opens_the_accounts_page_and_closing_it_comes_back() {
        let mut app = settings_app().with_accounts(|o| Box::new(FakePage(if o == crate::acctpage::Opening::Adding { 7 } else { 0 })));
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().cat = Cat::Catalogs;
        shows(&reader_rows(&mut app, 120, 32), &["账号", "Claude 1  Codex 1"]);
        press(&mut app, KeyCode::Char('a'));
        assert!(app.settings.is_none() && app.modal_open());
        shows(&reader_rows(&mut app, 100, 30), &["假页面 0"]);
        press(&mut app, KeyCode::Esc);
        assert!(app.overlays.is_empty());
        assert_eq!(app.settings.as_ref().map(|s| (s.cat, s.cur_item())), Some((Cat::Catalogs, Some(Item::AccountsMap))));
        let mut plain = settings_app();
        ctrl(&mut plain, 's');
        press(&mut plain, KeyCode::Char('a'));
        assert!(plain.settings.is_some() && plain.overlays.is_empty());
    }

    #[test]
    fn problems_are_listed_only_when_there_are_some() {
        let mut app = settings_app();
        ctrl(&mut app, 's');
        assert!(!app.settings.as_ref().unwrap().cats().contains(&Cat::Problems));
        app.settings = None;
        app.sync_failed = vec!["config.toml 有误".into()];
        ctrl(&mut app, 's');
        press(&mut app, KeyCode::Char('k')); // Up from top category wraps to Problems
        assert_eq!(app.settings.as_ref().unwrap().cat, Cat::Problems);
        let rows = reader_rows(&mut app, 120, 36);
        assert!(rows.iter().any(|r| r.contains("config.toml 有误")), "{rows:#?}");
        press(&mut app, KeyCode::Char('e'));
        assert!(matches!(app.external.take(), Some(External::Config { path, section: None, .. }) if path.ends_with("config.toml")));
    }

    #[test]
    fn the_settings_popup_is_centered_on_desktop_and_fills_the_width_on_a_phone() {
        let mut app = settings_app();
        ctrl(&mut app, 's');
        let rows = reader_rows(&mut app, 120, 36);
        let at = |t: &str| rows.iter().position(|r| r.contains(t)).unwrap_or_else(|| panic!("{t}: {rows:#?}"));
        for t in ["设置", "外观与界面", "主题", "latte", "语言", "zh  en", DIVIDER] {
            at(t);
        }
        assert_eq!(rows.iter().any(|r| r.contains("自动切英文")), cfg!(target_os = "macos"), "{rows:#?}");
        // Centered on wide desktop and dims the layer underneath.
        let top = at("设置") - 2;
        let col = |c: char| rows[top][..rows[top].find(c).unwrap()].width();
        let (l, r) = (col('╭'), col('╮'));
        assert!((l as i32 - (120 - 1 - r as i32)).abs() <= 1, "{l} {r}: {rows:#?}");
        let mut t = Terminal::new(TestBackend::new(120, 36)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        assert!(t.backend().buffer().content().iter().any(|c| c.fg == theme::pal().fade));
        // Narrow phone fills full width and stacks panes vertically with dashed separator.
        let rows = reader_rows(&mut app, 46, 24);
        let head = rows.iter().position(|r| r.contains("设置")).unwrap();
        assert!(rows[head - 1].starts_with('╭') && rows[head - 1].ends_with('╮'), "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains('┄')), "{rows:#?}");
    }

    #[test]
    fn settings_page_categories_cover_all_fixed_sections_and_conditional_problems() {
        let mut app = settings_app();
        ctrl(&mut app, 's');
        let s = app.settings.as_ref().unwrap();
        assert_eq!(s.cats().len(), 8);
        assert!(!s.cats().contains(&Cat::Problems));
        app.settings = None;
        app.sync_failed = vec!["bad syntax".into()];
        ctrl(&mut app, 's');
        let s = app.settings.as_ref().unwrap();
        assert_eq!(s.cats().len(), 9);
        assert_eq!(s.cats().last(), Some(&Cat::Problems));
    }

    #[test]
    fn settings_page_navigation_switches_columns_and_stacks_on_narrow_screen() {
        let mut app = settings_app();
        ctrl(&mut app, 's');
        assert_eq!(app.settings.as_ref().unwrap().focus, Focus::Cat);
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.settings.as_ref().unwrap().focus, Focus::Item);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.settings.as_ref().unwrap().focus, Focus::Cat);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.settings.as_ref().unwrap().focus, Focus::Item);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.settings.as_ref().unwrap().focus, Focus::Cat);
        // Narrow screen hides category list when focused on right pane items.
        press(&mut app, KeyCode::Enter);
        let narrow = reader_rows(&mut app, 50, 24);
        assert!(!narrow.iter().any(|r| r.contains('┄')), "{narrow:#?}");
        assert!(narrow.iter().any(|r| r.contains("主题")), "{narrow:#?}");
    }

    #[test]
    fn settings_page_idle_edit_validates_and_unset_clears_legacy_remove_after() {
        let mut app = settings_app();
        set_cfg_text("[idle]\nstop_after = \"2h\"\nremove_after = \"7d\"\n");
        wrote();
        unset_log();
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().select_item(Cat::Automation, Item::IdleStopAfter);
        // Reject invalid duration while staying in inline edit mode.
        press(&mut app, KeyCode::Enter);
        assert!(app.typing());
        ctrl(&mut app, 'u');
        typ(&mut app, "badunit");
        press(&mut app, KeyCode::Enter);
        assert!(app.typing() && wrote().is_empty());
        // Valid duration saves.
        ctrl(&mut app, 'u');
        typ(&mut app, "45m");
        press(&mut app, KeyCode::Enter);
        assert!(!app.typing());
        assert_eq!(wrote(), [("idle".into(), "stop_after".into(), "\"45m\"".into())]);
        // Moving to history_after and pressing `-` unsets both `history_after` and legacy `remove_after`.
        app.settings.as_mut().unwrap().select_item(Cat::Automation, Item::IdleHistoryAfter);
        press(&mut app, KeyCode::Char('-'));
        assert_eq!(unset_log(), [("idle".into(), "history_after".into()), ("idle".into(), "remove_after".into())]);
    }

    #[test]
    fn settings_page_inbox_notify_toggles_five_events_and_unset_clears() {
        let mut app = settings_app();
        wrote();
        unset_log();
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().select_item(Cat::Automation, Item::InboxNotify(0)); // done
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(wrote(), [("inbox".into(), "notify".into(), "[\"done\"]".into())]);
        app.settings.as_mut().unwrap().select_item(Cat::Automation, Item::InboxNotify(1)); // failed
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("inbox".into(), "notify".into(), "[\"done\", \"failed\"]".into())]);
        press(&mut app, KeyCode::Char('-'));
        assert_eq!(unset_log(), [("inbox".into(), "notify".into())]);
    }

    #[test]
    fn settings_page_router_validates_tool_kind_effort_idle_and_compact_at() {
        let mut app = settings_app();
        set_cfg_text("[tools.ccx]\nkind = \"claude\"\n[tools.mypi]\nkind = \"pi\"\n");
        wrote();
        ctrl(&mut app, 's');
        // Unsupported built-in (`shell`) and unsupported custom kind (`mypi`) are rejected.
        app.settings.as_mut().unwrap().select_item(Cat::Router, Item::RouterTool);
        press(&mut app, KeyCode::Enter);
        ctrl(&mut app, 'u');
        typ(&mut app, "shell");
        press(&mut app, KeyCode::Enter);
        assert!(app.typing() && wrote().is_empty());
        ctrl(&mut app, 'u');
        typ(&mut app, "mypi");
        press(&mut app, KeyCode::Enter);
        assert!(app.typing() && wrote().is_empty());
        // Supported custom claude tool with account passes.
        ctrl(&mut app, 'u');
        typ(&mut app, "ccx:work");
        press(&mut app, KeyCode::Enter);
        assert!(!app.typing());
        assert_eq!(wrote(), [("router".into(), "tool".into(), "\"ccx:work\"".into())]);
        // Effort cycles from default `high` to `xhigh`.
        app.settings.as_mut().unwrap().select_item(Cat::Router, Item::RouterEffort);
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("router".into(), "effort".into(), "\"xhigh\"".into())]);
        // compact_at rejects >100 and writes integer for valid percent.
        app.settings.as_mut().unwrap().select_item(Cat::Router, Item::RouterCompactAt);
        press(&mut app, KeyCode::Enter);
        ctrl(&mut app, 'u');
        typ(&mut app, "150");
        press(&mut app, KeyCode::Enter);
        assert!(app.typing() && wrote().is_empty());
        ctrl(&mut app, 'u');
        typ(&mut app, "75%");
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("router".into(), "compact_at".into(), "75".into())]);
    }

    #[test]
    fn settings_page_keys_empty_unbinds_dash_resets_and_marks_keys_dirty() {
        let mut app = settings_app();
        wrote();
        unset_log();
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().select_item(Cat::Keys, Item::KeysRef);
        // Invalid hotkey rejected.
        press(&mut app, KeyCode::Enter);
        ctrl(&mut app, 'u');
        typ(&mut app, "C-q");
        press(&mut app, KeyCode::Enter);
        assert!(app.typing() && wrote().is_empty() && !app.keys_dirty);
        // Empty string explicitly writes `""` to unbind and marks `keys_dirty`.
        ctrl(&mut app, 'u');
        press(&mut app, KeyCode::Enter);
        assert!(!app.typing() && app.keys_dirty);
        assert_eq!(wrote(), [("keys".into(), "ref".into(), "\"\"".into())]);
        // `-` truly unsets the key to restore default `prefix b`.
        app.keys_dirty = false;
        press(&mut app, KeyCode::Char('-'));
        assert!(app.keys_dirty);
        assert_eq!(unset_log(), [("keys".into(), "ref".into())]);
    }

    #[test]
    fn settings_page_login_and_context_options_and_multiline_extra_fail_closed() {
        let mut app = settings_app();
        set_cfg_text("[context]\nextra = \"\"\"\nline1\nline2\n\"\"\"\n");
        wrote();
        unset_log();
        ctrl(&mut app, 's');
        // login.remote cycles auto -> yes.
        app.settings.as_mut().unwrap().select_item(Cat::LoginContext, Item::LoginRemote);
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("login".into(), "remote".into(), "\"yes\"".into())]);
        // context.tern: empty string writes `""` (suppresses presets), `-` unsets back to None.
        app.settings.as_mut().unwrap().select_item(Cat::LoginContext, Item::ContextTern);
        press(&mut app, KeyCode::Enter);
        ctrl(&mut app, 'u');
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("context".into(), "tern".into(), "\"\"".into())]);
        press(&mut app, KeyCode::Char('-'));
        assert_eq!(unset_log(), [("context".into(), "tern".into())]);
        // context.presets splits comma-separated items into array.
        app.settings.as_mut().unwrap().select_item(Cat::LoginContext, Item::ContextPresets);
        press(&mut app, KeyCode::Enter);
        ctrl(&mut app, 'u');
        typ(&mut app, "mermaid, custom");
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("context".into(), "presets".into(), "[\"mermaid\", \"custom\"]".into())]);
        // Multiline context.extra refuses inline editing and guides user to `e` (which jumps to `[context]`).
        app.settings.as_mut().unwrap().select_item(Cat::LoginContext, Item::ContextExtra);
        press(&mut app, KeyCode::Enter);
        assert!(!app.typing() && wrote().is_empty());
        assert!(app.msg.as_ref().is_some_and(|(m, _)| m.contains('e')));
        press(&mut app, KeyCode::Char('e'));
        assert!(matches!(app.external.take(), Some(External::Config { section: Some("context"), .. })));
    }

    #[test]
    fn settings_page_backend_enum_cycles_with_restart_hint_and_unset() {
        let mut app = settings_app();
        wrote();
        unset_log();
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().select_item(Cat::Env, Item::BackendKind);
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("backend".into(), "kind".into(), "\"tmux\"".into())]);
        assert!(app.msg.as_ref().is_some_and(|(m, _)| m.contains("^L") && m.contains("ACA_BACKEND")));
        press(&mut app, KeyCode::Char('-'));
        assert_eq!(unset_log(), [("backend".into(), "kind".into())]);
    }

    #[test]
    fn settings_page_tools_channels_integrates_mod_trust_hook_trust_and_program_status() {
        let mut app = settings_app()
            .with_setting(Box::new(crate::modrow::ModRow::real()))
            .with_setting(Box::new(crate::trust::TrustRow::real()));
        wrote();
        unset_log();
        ctrl(&mut app, 's');
        let s = app.settings.as_ref().unwrap();
        // No duplicate rows for `'m'` (ModRow) or `'f'` (TrustRow).
        let tools_items = s.items_of(Cat::ToolsChannels);
        assert_eq!(tools_items.iter().filter(|&&it| it == Item::ClaudeMod).count(), 1);
        assert!(!tools_items.iter().any(|it| matches!(it, Item::Extra(_))));
        // Codex hook_trust toggles `"bypass"` then unsets on second press.
        app.settings.as_mut().unwrap().select_item(Cat::ToolsChannels, Item::CodexHookTrust);
        press(&mut app, KeyCode::Enter);
        assert_eq!(wrote(), [("tools.codex".into(), "hook_trust".into(), "\"bypass\"".into())]);
        press(&mut app, KeyCode::Enter);
        assert_eq!(unset_log(), [("tools.codex".into(), "hook_trust".into())]);
        // ClaudeMod `-` unsets `[tools.claude] mod`, TrustFolder `-` unsets `[trust] folder`.
        app.settings.as_mut().unwrap().select_item(Cat::ToolsChannels, Item::ClaudeMod);
        press(&mut app, KeyCode::Char('-'));
        app.settings.as_mut().unwrap().select_item(Cat::Automation, Item::TrustFolder);
        press(&mut app, KeyCode::Char('-'));
        assert_eq!(unset_log(), [("tools.claude".into(), "mod".into()), ("trust".into(), "folder".into())]);
        // program_status hint matches residual 1 (claude, codex, omp; rex/tern native host relay).
        app.settings.as_mut().unwrap().select_item(Cat::ToolsChannels, Item::ProgramStatus);
        let rendered = reader_rows(&mut app, 120, 34).join("\n");
        assert!(rendered.contains("omp") && rendered.contains("rex") && rendered.contains("tern"), "{rendered}");
    }

    #[test]
    fn settings_page_catalogs_summaries_and_section_jumps() {
        let mut app = settings_app().with_plugins(|| Box::new(FakePage(0)));
        set_cfg_text("[tools.ccx]\nkind = \"claude\"\n[sandbox.box1]\nssh = \"box1\"\n[skills.s1]\npath = \"~/s1\"\n[mcps.m1]\ncommand = \"m1\"\n");
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().cat = Cat::Catalogs;
        let rendered = reader_rows(&mut app, 120, 34).join("\n");
        assert!(rendered.contains("技能 [skills.*]") && rendered.contains("MCP [mcps.*]"), "{rendered}");
        // `e` on each of the 5 dynamic maps jumps to its own section (`accounts`, `skills`, `mcps`, `tools`, `sandbox`).
        for (item, expected_sec) in [
            (Item::AccountsMap, "accounts"),
            (Item::SkillsMap, "skills"),
            (Item::McpsMap, "mcps"),
            (Item::ToolsMap, "tools"),
            (Item::SandboxMap, "sandbox"),
        ] {
            app.settings.as_mut().unwrap().select_item(Cat::Catalogs, item);
            press(&mut app, KeyCode::Char('e'));
            assert!(
                matches!(app.external.take(), Some(External::Config { section: Some(sec), .. }) if sec == expected_sec),
                "expected section {expected_sec}"
            );
            app.external_done(None);
        }
        // `P` from settings jumps to plugins page and returns to settings on Esc.
        press(&mut app, KeyCode::Char('P'));
        assert!(app.settings.is_none() && app.modal_open());
        press(&mut app, KeyCode::Esc);
        assert!(app.settings.is_some());
    }

    #[test]
    fn settings_page_inline_typing_blocks_close_and_reports_app_typing() {
        let mut app = settings_app();
        wrote();
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().select_item(Cat::LoginContext, Item::ContextExtra);
        assert!(!app.typing());
        press(&mut app, KeyCode::Enter);
        assert!(app.typing());
        // Comma, q, ?, e, - are typed into the inline input instead of closing or triggering shortcuts.
        typ(&mut app, "a,q?e-");
        assert!(app.settings.is_some() && app.sheet.is_none() && app.external.is_none() && app.typing());
        press(&mut app, KeyCode::Enter);
        assert!(!app.typing());
        assert_eq!(wrote(), [("context".into(), "extra".into(), "\"a,q?e-\"".into())]);
    }

    #[test]
    fn settings_page_lang_choices_data_driven_and_i18n_switches_labels() {
        assert_eq!(LANG_CHOICES, &["zh", "en"]);
        i18n::with(Lang::En, || {
            let mut app = settings_app();
            ctrl(&mut app, 's');
            let rows = reader_rows(&mut app, 120, 32);
            shows(&rows, &["Settings", "Appearance & UI", "language"]);
        });
    }

    thread_local! {
        static DISK_CFG: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    struct DiskGuard(std::path::PathBuf);
    impl Drop for DiskGuard {
        fn drop(&mut self) {
            DISK_CFG.with(|p| *p.borrow_mut() = None);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn disk_app(name: &str, content: &str, with_many: bool) -> (DiskGuard, std::path::PathBuf, App) {
        let dir = std::env::temp_dir().join(format!("aca-settings-disk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        std::fs::write(&file, content).unwrap();
        DISK_CFG.with(|p| *p.borrow_mut() = Some(file.clone()));
        let mut app = fixture()
            .with_settings(
                || true,
                Vec::new,
                |sec, key, v| {
                    DISK_CFG.with(|p| {
                        let path = p.borrow().clone().unwrap();
                        let segs = aca_core::config::edit::parse_section_path(sec).unwrap();
                        let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
                        crate::config::set_path_in(&path, &refs, key, v)
                    })
                },
                Vec::new,
            )
            .with_config_unset(|sec, key| {
                DISK_CFG.with(|p| {
                    let path = p.borrow().clone().unwrap();
                    let segs = aca_core::config::edit::parse_section_path(sec).unwrap();
                    let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
                    crate::config::unset_path_in(&path, &refs, key)
                })
            })
            .with_config_text(|| {
                DISK_CFG.with(|p| {
                    let path = p.borrow().clone().unwrap();
                    aca_core::config::edit::read_strict(&path).map_err(|e| e.to_string())
                })
            });
        if with_many {
            app = app.with_config_unset_many(|targets| {
                DISK_CFG.with(|p| {
                    let path = p.borrow().clone().unwrap();
                    crate::config::unset_many_in(&path, targets)
                })
            });
        }
        (DiskGuard(dir), file, app)
    }

    #[test]
    fn settings_page_partial_section_error_preserves_healthy_sections_and_blocks_broken_section() {
        let initial = "[trust]\nfolder = 1\n[inbox]\nnotify = ['failed', 'waiting']\n[context]\nextra = 'keep me'\n[keys]\nnext = 'M-j'\n";
        let (_g, file, mut app) = disk_app("partial-err", initial, true);
        ctrl(&mut app, 's');
        // 1. Toggling `[inbox] notify` (`done`) preserves existing `failed` and `waiting` despite broken `[trust]`.
        app.settings.as_mut().unwrap().select_item(Cat::Automation, Item::InboxNotify(0));
        press(&mut app, KeyCode::Enter);
        let after = std::fs::read_to_string(&file).unwrap();
        let tbl: toml::Table = toml::from_str(&after).unwrap();
        let notify: Vec<&str> = tbl["inbox"]["notify"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(notify, vec!["failed", "waiting", "done"], "{after}");

        // 2. Entering inline edit on `[context] extra` and `[keys] next` and pressing Enter preserves real values.
        app.settings.as_mut().unwrap().select_item(Cat::LoginContext, Item::ContextExtra);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        app.settings.as_mut().unwrap().select_item(Cat::Keys, Item::KeysNext);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        let after2 = std::fs::read_to_string(&file).unwrap();
        let tbl2: toml::Table = toml::from_str(&after2).unwrap();
        assert_eq!(tbl2["context"]["extra"].as_str(), Some("keep me"), "{after2}");
        assert_eq!(tbl2["keys"]["next"].as_str(), Some("M-j"), "{after2}");

        // 3. Activating broken `[trust] folder = 1` refuses overwrite and guides to `e`.
        app.msg = None;
        app.settings.as_mut().unwrap().select_item(Cat::Automation, Item::TrustFolder);
        press(&mut app, KeyCode::Enter);
        assert!(app.msg.as_ref().is_some_and(|(m, _)| m.contains('e')), "{:?}", app.msg);
        let after3 = std::fs::read_to_string(&file).unwrap();
        assert_eq!(after3, after2);
    }

    #[test]
    fn settings_page_idle_unset_is_atomic_when_legacy_remove_after_is_unsupported() {
        let multiline_legacy = "[idle]\nhistory_after = '30d'\nremove_after = \"\"\"\n1h\"\"\"\n";
        // Test BOTH single-callback pre-validation (`with_many=false`) and atomic `unset_many` (`with_many=true`).
        for (tag, with_many) in [("single", false), ("many", true)] {
            let (_g, file, mut app) = disk_app(&format!("idle-atomic-{tag}"), multiline_legacy, with_many);
            ctrl(&mut app, 's');
            app.settings.as_mut().unwrap().select_item(Cat::Automation, Item::IdleHistoryAfter);
            press(&mut app, KeyCode::Char('-'));
            assert!(app.msg.as_ref().is_some_and(|(m, _)| m.contains('e')), "tag={tag} msg={:?}", app.msg);
            // File must remain byte-for-byte untouched: `history_after = '30d'` must NOT be deleted alone.
            assert_eq!(std::fs::read_to_string(&file).unwrap(), multiline_legacy, "tag={tag}");
        }
        // When both keys are single-line, `-` removes both atomically.
        let both_single = "[idle]\nhistory_after = '30d'\nremove_after = '1h'\n";
        let (_g, file, mut app) = disk_app("idle-atomic-both", both_single, true);
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().select_item(Cat::Automation, Item::IdleHistoryAfter);
        press(&mut app, KeyCode::Char('-'));
        let final_text = std::fs::read_to_string(&file).unwrap();
        assert!(!final_text.contains("history_after") && !final_text.contains("remove_after"), "{final_text}");
    }

    #[test]
    fn settings_page_context_csv_lists_fail_closed_on_commas_spaces_empty_and_noop_unchanged() {
        let complex = "[context]\npresets = ['a,b', 'c']\ntools = [' claude ', '']\n";
        let (_g, file, mut app) = disk_app("csv-complex", complex, true);
        ctrl(&mut app, 's');
        // Both presets (contains comma) and tools (outer spaces / empty element) refuse inline edit.
        for item in [Item::ContextPresets, Item::ContextTools] {
            app.msg = None;
            app.settings.as_mut().unwrap().select_item(Cat::LoginContext, item);
            press(&mut app, KeyCode::Enter);
            press(&mut app, KeyCode::Enter);
            assert!(!app.typing());
            assert!(app.msg.as_ref().is_some_and(|(m, _)| m.contains('e')), "{item:?}: {:?}", app.msg);
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), complex);

        // Lossless array `['a', 'b']`: immediate Enter-Enter is a no-op and preserves exact file bytes.
        let simple = "[context]\npresets = ['a', 'b'] # keep\n";
        let (_g, file2, mut app2) = disk_app("csv-noop", simple, true);
        ctrl(&mut app2, 's');
        app2.settings.as_mut().unwrap().select_item(Cat::LoginContext, Item::ContextPresets);
        press(&mut app2, KeyCode::Enter);
        assert!(app2.typing());
        press(&mut app2, KeyCode::Enter);
        assert!(!app2.typing());
        assert_eq!(std::fs::read_to_string(&file2).unwrap(), simple);
    }

    #[test]
    fn settings_page_skills_and_mcps_have_separate_section_jumps_without_appending_mcps() {
        // Case 1: Only `[skills.s1]` exists -> SkillsMap `e` jumps to `"skills"`, open_at finds `[skills.s1]` without adding `[mcps]`.
        let only_skills = "[skills.s1]\npath = \"~/s1\"\n";
        let mut app = settings_app();
        set_cfg_text(only_skills);
        ctrl(&mut app, 's');
        app.settings.as_mut().unwrap().select_item(Cat::Catalogs, Item::SkillsMap);
        press(&mut app, KeyCode::Char('e'));
        let Some(External::Config { section: Some(sec), .. }) = app.external.take() else { panic!("expected skills section") };
        assert_eq!(sec, "skills");
        let (out_text, line) = crate::config::open_at(only_skills, sec);
        assert_eq!(line, 1);
        assert!(out_text.is_none(), "must locate [skills.s1] in place without appending: {out_text:?}");
        app.external_done(None);

        // Case 2: Both `[skills.s1]` and `[mcps.m1]` exist -> each jumps to its own section, and `M` opens Mounts.
        let both = "[skills.s1]\npath = \"~/s1\"\n\n[mcps.m1]\ncommand = \"m1\"\n";
        let mut app2 = settings_app().with_mcp(|_| {
            Ok(crate::mcp::View::group("work", Default::default(), &Default::default()))
        });
        set_cfg_text(both);
        ctrl(&mut app2, 's');
        app2.settings.as_mut().unwrap().select_item(Cat::Catalogs, Item::SkillsMap);
        press(&mut app2, KeyCode::Char('e'));
        let Some(External::Config { section: Some("skills"), .. }) = app2.external.take() else { panic!("expected skills") };
        assert_eq!(crate::config::open_at(both, "skills").1, 1);
        app2.external_done(None);

        app2.settings.as_mut().unwrap().select_item(Cat::Catalogs, Item::McpsMap);
        press(&mut app2, KeyCode::Char('e'));
        let Some(External::Config { section: Some("mcps"), .. }) = app2.external.take() else { panic!("expected mcps") };
        assert_eq!(crate::config::open_at(both, "mcps").1, 4);
        app2.external_done(None);

        // `M` shortcut still opens the Mounts page.
        press(&mut app2, KeyCode::Char('M'));
        assert!(app2.settings.is_none() && app2.modal_open());
    }

    #[test]
    fn settings_page_problems_scrolls_all_diagnostics_on_narrow_screen() {
        let mut app = settings_app();
        app.sync_failed = (1..=15).map(|i| format!("err-{i:02}")).collect();
        ctrl(&mut app, 's');
        // Wrap up from top category to `Cat::Problems`.
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.settings.as_ref().unwrap().cat, Cat::Problems);
        let text = |app: &App| {
            app.settings
                .as_ref()
                .unwrap()
                .lines_in(40, 14)
                .into_iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let initial = text(&app);
        assert!(initial.contains("err-01") && !initial.contains("err-15"), "{initial}");

        // Enter focuses the right problems pane (full height on narrow screen) and stays on Cat::Problems.
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.settings.as_ref().unwrap().focus, Focus::Item);
        assert_eq!(app.settings.as_ref().unwrap().cat, Cat::Problems);
        let _ = text(&app);

        // `j` / `PageDown` scroll downward without jumping back to Cat::Appearance, reaching err-15.
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.settings.as_ref().unwrap().cat, Cat::Problems);
        for _ in 0..4 {
            press(&mut app, KeyCode::PageDown);
        }
        let bottom = text(&app);
        assert!(bottom.contains("err-15"), "{bottom}");

        // `g` returns to top (err-01), `G` jumps to end (err-15), `h` returns focus to category column.
        press(&mut app, KeyCode::Char('g'));
        assert!(text(&app).contains("err-01"));
        press(&mut app, KeyCode::Char('G'));
        assert!(text(&app).contains("err-15"));
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.settings.as_ref().unwrap().focus, Focus::Cat);
        assert_eq!(app.settings.as_ref().unwrap().cat, Cat::Problems);
    }

    #[test]
    fn settings_page_official_trust_and_claude_mod_rows_follow_per_section_snapshot() {
        let with_official = |name: &str, content: &str| {
            let (g, file, app) = disk_app(name, content, true);
            let app = app
                .with_setting(Box::new(crate::modrow::ModRow::real()))
                .with_setting(Box::new(crate::trust::TrustRow::real()));
            (g, file, app)
        };
        let row_line = |app: &mut App, cat: Cat, needle: &str| -> String {
            app.settings.as_mut().unwrap().cat = cat;
            reader_rows(app, 120, 34)
                .into_iter()
                .find(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?} in {:?}", reader_rows(app, 120, 34)))
        };

        // 1. Broken sibling `[keys] next = 4` + `[trust] folder = true`: `,f` turns it OFF (not stuck on true).
        let (_g, file, mut app) = with_official("trust-on-bad-keys", "[keys]\nnext = 4\n[trust]\nfolder = true\n");
        press(&mut app, KeyCode::Char(','));
        assert!(row_line(&mut app, Cat::Automation, "自动信任目录").contains("开"));
        press(&mut app, KeyCode::Char('f'));
        assert!(app.config_dirty);
        assert!(row_line(&mut app, Cat::Automation, "自动信任目录").contains("关"));
        let tbl: toml::Table = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(tbl["trust"]["folder"].as_bool(), Some(false));

        // 2. Broken sibling `[keys] next = 4` + `[trust] folder = false`: `,ff` flips true then back to false.
        let (_g, file, mut app) = with_official("trust-off-bad-keys", "[keys]\nnext = 4\n[trust]\nfolder = false\n");
        press(&mut app, KeyCode::Char(','));
        assert!(row_line(&mut app, Cat::Automation, "自动信任目录").contains("关"));
        press(&mut app, KeyCode::Char('f'));
        assert!(row_line(&mut app, Cat::Automation, "自动信任目录").contains("开"));
        let tbl1: toml::Table = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(tbl1["trust"]["folder"].as_bool(), Some(true));
        press(&mut app, KeyCode::Char('f'));
        assert!(row_line(&mut app, Cat::Automation, "自动信任目录").contains("关"));
        let tbl2: toml::Table = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(tbl2["trust"]["folder"].as_bool(), Some(false));

        // 3. Broken sibling `[keys] next = 4` + `[tools.claude] mod = true`: `,m` turns it OFF.
        let (_g, file, mut app) = with_official("mod-on-bad-keys", "[keys]\nnext = 4\n[tools.claude]\nmod = true\n");
        press(&mut app, KeyCode::Char(','));
        assert!(row_line(&mut app, Cat::ToolsChannels, "Claude mod").contains("开"));
        press(&mut app, KeyCode::Char('m'));
        assert!(row_line(&mut app, Cat::ToolsChannels, "Claude mod").contains("关"));
        let tbl: toml::Table = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(tbl["tools"]["claude"]["mod"].as_bool(), Some(false));

        // 4. Broken sibling `[keys] next = 4` + `[tools.claude] mod = false`: `,mm` flips true then back to false.
        let (_g, file, mut app) = with_official("mod-off-bad-keys", "[keys]\nnext = 4\n[tools.claude]\nmod = false\n");
        press(&mut app, KeyCode::Char(','));
        assert!(row_line(&mut app, Cat::ToolsChannels, "Claude mod").contains("关"));
        press(&mut app, KeyCode::Char('m'));
        assert!(row_line(&mut app, Cat::ToolsChannels, "Claude mod").contains("开"));
        assert_eq!(app.msg.as_ref().map(|(m, _)| m.as_str()), Some("已保存,新会话生效"));
        let tbl1: toml::Table = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(tbl1["tools"]["claude"]["mod"].as_bool(), Some(true));
        press(&mut app, KeyCode::Char('m'));
        assert!(row_line(&mut app, Cat::ToolsChannels, "Claude mod").contains("关"));
        let tbl2: toml::Table = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(tbl2["tools"]["claude"]["mod"].as_bool(), Some(false));

        // 5. Custom `[tools.claude] cmd` preserves Claude mod "no effect" warning even with broken `[keys]`.
        let (_g, file, mut app) = with_official(
            "mod-custom-cmd",
            "[keys]\nnext = 4\n[tools.claude]\ncmd = [\"my-claude\"]\nmod = false\n",
        );
        press(&mut app, KeyCode::Char(','));
        press(&mut app, KeyCode::Char('m'));
        assert!(app.msg.as_ref().is_some_and(|(m, _)| m.contains("已自定义命令")), "{:?}", app.msg);
        let mod_line = row_line(&mut app, Cat::ToolsChannels, "Claude mod");
        assert!(mod_line.contains("开") && mod_line.contains("不生效"), "{mod_line}");
        let tbl: toml::Table = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(tbl["tools"]["claude"]["mod"].as_bool(), Some(true));

        // 6. Healthy controls (no broken `[keys]`): both `true` flip cleanly to `false`.
        let (_g, file, mut app) = with_official("healthy-trust", "[trust]\nfolder = true\n");
        press(&mut app, KeyCode::Char(','));
        assert!(row_line(&mut app, Cat::Automation, "自动信任目录").contains("开"));
        press(&mut app, KeyCode::Char('f'));
        assert!(row_line(&mut app, Cat::Automation, "自动信任目录").contains("关"));
        let tbl: toml::Table = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(tbl["trust"]["folder"].as_bool(), Some(false));

        let (_g, file, mut app) = with_official("healthy-mod", "[tools.claude]\nmod = true\n");
        press(&mut app, KeyCode::Char(','));
        assert!(row_line(&mut app, Cat::ToolsChannels, "Claude mod").contains("开"));
        press(&mut app, KeyCode::Char('m'));
        assert!(row_line(&mut app, Cat::ToolsChannels, "Claude mod").contains("关"));
        let tbl: toml::Table = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(tbl["tools"]["claude"]["mod"].as_bool(), Some(false));

        // 7. Broken target section itself: shows invalid state, refuses write, guides to `e`, file bytes untouched.
        let bad_trust = "[trust]\nfolder = 1\n";
        let (_g, file, mut app) = with_official("bad-trust", bad_trust);
        press(&mut app, KeyCode::Char(','));
        assert!(row_line(&mut app, Cat::Automation, "自动信任目录").contains("配置有误"));
        press(&mut app, KeyCode::Char('f'));
        assert!(app.msg.as_ref().is_some_and(|(m, _)| m.contains('e')), "{:?}", app.msg);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), bad_trust);

        let bad_mod = "[tools.claude]\nmod = \"yes\"\n";
        let (_g, file, mut app) = with_official("bad-mod", bad_mod);
        press(&mut app, KeyCode::Char(','));
        assert!(row_line(&mut app, Cat::ToolsChannels, "Claude mod").contains("配置有误"));
        press(&mut app, KeyCode::Char('m'));
        assert!(app.msg.as_ref().is_some_and(|(m, _)| m.contains('e')), "{:?}", app.msg);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), bad_mod);
    }
}
