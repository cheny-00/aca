//! Starting a new session (`N`, or after picking a tool in `n`): the path being typed, its candidates and the directory picker.

use super::*;
use crate::modelpick::{Action, ModelPicker, model_text};

impl App {
    /// The path defaults to the selected session's directory — the list itself is the directory picker; mostly just Enter, no typing
    /// paths on a phone
    /// Start of the fzf candidates: the selected session's directory, then the other sessions' in the list
    pub fn dir_hints(&self) -> Vec<String> {
        let first = self.current().map(|s| s.dir.clone());
        first.clone().into_iter().chain(self.view.iter().map(|&i| self.all[i].dir.clone()).filter(|d| Some(d) != first.as_ref())).collect()
    }

    /// The fzf opened by ↓ / ^F: candidate directories, each marked with an icon, which group it goes to, and sessions already in it.
    /// Scans directories and asks zoxide (~0.1s), so prepared before giving up the terminal, to avoid showing the shell underneath
    pub fn dir_pick(&self, width: u16, height: u16) -> Option<DirPick> {
        let base = self.new_draft.as_ref()?.base.clone();
        self.dir_pick_from(create::dir_candidates(base.as_deref(), &self.dir_hints()), width, height)
    }

    pub(super) fn dir_pick_from(&self, cands: Vec<(String, Src)>, width: u16, height: u16) -> Option<DirPick> {
        let d = self.new_draft.as_ref()?;
        let rows = cands
            .into_iter()
            .map(|(dir, src)| {
                // Count only this workspace's: other workspaces' titles (h especially) shouldn't show here
                let here: Vec<&Session> =
                    self.all.iter().filter(|s| s.space == self.space && !s.dir.is_empty() && words::tilde(&s.dir) == dir).collect();
                let mark = match src {
                    _ if !here.is_empty() => '●',
                    Src::Known => '◇',
                    Src::Zoxide => '↗',
                    Src::Near => ' ',
                };
                DirRow {
                    group: d.group_at(&dir),
                    sessions: here.iter().map(|s| (session_icon(s).0.to_string(), s.title.clone())).collect(),
                    dir,
                    mark,
                }
            })
            .collect();
        Some(DirPick {
            rows,
            what: d.label.clone(),
            backend: d.effective_backend().as_str().to_string(),
            query: d.pick_query(),
            width,
            height,
        })
    }

    /// fzf is back: Enter / double click opens there; → fills the path box to
    /// keep typing; Esc changes nothing; errors go below the input box
    pub fn picked(&mut self, got: Result<Option<Picked>, String>) {
        let Some(d) = self.new_draft.as_mut() else { return };
        match got {
            Ok(Some(Picked::Edit(dir))) => d.set_dir(&dir),
            Ok(Some(Picked::Open(dir))) => {
                d.set_dir(&dir);
                match d.finish() {
                    Ok(r) => {
                        self.create = Some(r);
                        self.new_draft = None;
                    }
                    Err(e) => d.hint = e,
                }
            }
            Ok(None) => {}
            Err(e) => d.hint = e,
        }
    }

    pub(super) fn ask_new(&mut self) {
        match self.draft() {
            Ok(mut d) => {
                d.load_model(&aca_core::config::load());
                self.new_draft = Some(d);
                self.pick = self.pick_first();
            }
            Err(e) => self.flash(&e),
        }
    }

    /// Where N / n start filling from: on a session, another one like it; on a group, the group's path (see `group_dir`), into
    /// this group. Empty group: into this group (it stays even if the path changes), starting from the group's default directory,
    /// or if none recorded, from the new group directory like ^N. With no project under the cursor (see `off_projects`) and a
    /// scratch group set up: into that one, in its directory
    pub(super) fn draft(&self) -> Result<Draft, String> {
        if let Some(g) = self.blank_group() {
            let mut d = Draft::from(None, self.group_hints);
            let base = self.group_dir(g).map_or_else(|| (self.new_group_dir)(), |(_, dir, _)| dir);
            d.start_group(g.to_string(), &base);
            return Ok(d);
        }
        if let Some((g, (s, dir, _))) = self.group_row().and_then(|g| Some((g, self.group_dir(g)?))) {
            return Ok(Draft::in_group(s, g, &dir, self.group_hints));
        }
        // The tool and account still come from the row the list is on, when aca started it
        let like = self.current().filter(|s| !s.profile.is_empty());
        match &self.scratch {
            Some(g) if self.off_projects() => Ok(Draft::in_scratch(like, g, &(self.scratch_dir)(), self.group_hints)),
            _ => Ok(Draft::from(self.current(), self.group_hints)),
        }
    }

    /// The cursor is on nothing that belongs to a project: the rail's row for all groups, a plain tmux session, or no row at all
    fn off_projects(&self) -> bool {
        self.on_all_row() || self.current().is_none_or(|s| s.profile.is_empty() || s.group == "-")
    }

    /// Typing (filter words / a new session's path): several keys arriving at once
    /// then is IME suggestions or a paste, not Moshi typing on your behalf
    pub fn typing(&self) -> bool {
        self.filtering
            || self.history.page.as_ref().is_some_and(|p| p.typing || p.finder.groups.is_some())
            || self.recall.typing()
            || self.new_draft.is_some()
            || self.chdir_draft.is_some()
            || self.prompt.is_some()
            || self.term_on.is_some()
            || self.overlays.last().is_some_and(|o| o.typing())
            || self.sheet.as_ref().is_some_and(|s| s.typing())
    }

    pub(super) fn on_draft_key(&mut self, k: KeyEvent) {
        let Some(d) = self.new_draft.as_mut() else { return };
        if let Some(picker) = &mut self.draft_model_picker {
            match picker.key(k.code) {
                Action::Stay => {}
                Action::Cancel => self.draft_model_picker = None,
                Action::Pick(choice) => {
                    d.model_override = if picker.unchanged(choice.as_ref()) { None } else { choice };
                    self.draft_model_picker = None;
                }
            }
            return;
        }
        if let Some((tools, i)) = &mut self.router_picker {
            match k.code {
                KeyCode::Up | KeyCode::Char('k') => *i = (*i + tools.len() - 1) % tools.len(),
                KeyCode::Down | KeyCode::Char('j') => *i = (*i + 1) % tools.len(),
                KeyCode::Enter if tools[*i].problem.is_none() => {
                    let t = &tools[*i];
                    (d.tool, d.account, d.label) = (t.tool.clone(), t.account.clone(), t.name.clone());
                    d.hint.clear();
                    self.router_picker = None;
                }
                KeyCode::Esc => self.router_picker = None,
                _ => {}
            }
            return;
        }
        if crate::backendpick::create_key(&mut self.backend_picker, &mut d.backend, k) {
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Enter => match d.finish() {
                Ok(r) => {
                    self.create = Some(r);
                    self.new_draft = None;
                }
                Err(e) => d.hint = e,
            },
            KeyCode::Esc => self.new_draft = None,
            KeyCode::Tab => d.complete(),
            KeyCode::BackTab => d.complete_back(),
            KeyCode::Right => d.accept(),
            KeyCode::Up if d.router => match (self.tools_loader)() {
                Ok(tools) => {
                    let tools = router_choices(tools, &aca_core::config::load());
                    if tools.is_empty() {
                        d.hint = t!("没有可选的 router 工具", "No router tools available").into();
                    } else {
                        let i = tools.iter().position(|t| t.tool == d.tool && t.account == d.account).unwrap_or(0);
                        self.router_picker = Some((tools, i));
                    }
                }
                Err(e) => d.hint = e,
            },
            KeyCode::Up => {
                if let Some(agent) = d.model_agent() {
                    let options = aca_core::agent::model_options(&aca_core::config::load(), agent);
                    self.draft_model_picker = Some(ModelPicker::new(options, d.default_model.clone(), d.model_override.as_ref(), false));
                }
            }
            KeyCode::Down => self.pick = true,
            KeyCode::Char('f') if ctrl => self.pick = true,
            KeyCode::Backspace => d.backspace(),
            KeyCode::Char('u') if ctrl => d.clear(),
            KeyCode::Char('w') if ctrl => d.kill_segment(),
            // A router is an agent, never a shell
            KeyCode::Char('t') if ctrl && !d.router => d.shell = !d.shell,
            KeyCode::Char('t') if ctrl => {}
            KeyCode::Char(c) if !ctrl => d.push(c),
            _ => {}
        }
    }

    pub(super) fn ask_chdir(&mut self) {
        let Some(t) = self.deck_target(t!("更改目录", "change directory")) else { return };
        let Some(s) = self.current() else { return };
        self.chdir_draft = Some(crate::chdir::ChdirDraft::new(t, s));
    }

    pub fn chdir_dir_pick(&self, req: &crate::chdir::ChdirPick, width: u16, height: u16) -> DirPick {
        self.chdir_dir_pick_from(req, create::dir_candidates(None, &self.dir_hints()), width, height)
    }

    pub(super) fn chdir_dir_pick_from(
        &self,
        req: &crate::chdir::ChdirPick,
        cands: Vec<(String, Src)>,
        width: u16,
        height: u16,
    ) -> DirPick {
        let kept_group = self
            .chdir_draft
            .as_ref()
            .and_then(|d| self.all.iter().find(|s| s.sub.is_none() && s.deck_id == d.t.id))
            .map(|s| s.group.clone())
            .filter(|g| g != crate::data::UNGROUPED)
            .unwrap_or_default();
        let rows = cands
            .into_iter()
            .map(|(dir, src)| {
                let here: Vec<&Session> =
                    self.all.iter().filter(|s| s.space == self.space && !s.dir.is_empty() && words::tilde(&s.dir) == dir).collect();
                let mark = match src {
                    _ if !here.is_empty() => '●',
                    Src::Known => '◇',
                    Src::Zoxide => '↗',
                    Src::Near => ' ',
                };
                DirRow {
                    group: (kept_group.clone(), false),
                    sessions: here.iter().map(|s| (session_icon(s).0.to_string(), s.title.clone())).collect(),
                    dir,
                    mark,
                }
            })
            .collect();
        DirPick { rows, what: req.what.clone(), backend: String::new(), query: req.query.clone(), width, height }
    }

    /// fzf returned for `C`: fill the picked path back into the modal, keep user input on Esc, show error below box.
    pub fn chdir_picked(&mut self, got: Result<Option<Picked>, String>) {
        let Some(d) = self.chdir_draft.as_mut() else { return };
        match got {
            Ok(Some(Picked::Edit(dir))) => d.set_dir(&dir),
            Ok(Some(Picked::Open(dir))) => d.set_dir_exact(&dir),
            Ok(None) => {}
            Err(e) => d.hint = e,
        }
    }

    fn chdir_interrupt_reason(&self, t: &Target) -> String {
        self.all
            .iter()
            .find(|s| s.sub.is_none() && s.deck_id == t.id && s.profile == t.profile)
            .map_or_else(String::new, |s| crate::chdir::interrupt_reason(s.state))
    }

    pub(super) fn on_chdir_key(&mut self, k: KeyEvent) {
        let Some(mut d) = self.chdir_draft.take() else { return };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Enter => match d.expanded_dir() {
                Ok(dir) => {
                    d.why = self.chdir_interrupt_reason(&d.t);
                    if d.why.is_empty() {
                        let job = Job::Chdir { t: d.t.clone(), dir, fresh: d.fresh };
                        self.chdir_pending = Some(d);
                        self.job = Some(job);
                    } else {
                        self.confirm = Some(Confirm::Chdir { draft: Box::new(d), dir });
                    }
                    return;
                }
                Err(e) => d.hint = e,
            },
            KeyCode::Esc => return,
            KeyCode::Tab => d.complete(),
            KeyCode::BackTab => d.complete_back(),
            KeyCode::Right => d.accept(),
            KeyCode::Down => self.pick_chdir = Some(d.pick_request()),
            KeyCode::Char('f') if ctrl => self.pick_chdir = Some(d.pick_request()),
            KeyCode::Backspace => d.backspace(),
            KeyCode::Char('u') if ctrl => d.clear(),
            KeyCode::Char('w') if ctrl => d.kill_segment(),
            KeyCode::Char('t') if ctrl => d.toggle_fresh(),
            KeyCode::Char(c) if !ctrl => d.push(c),
            _ => {}
        }
        self.chdir_draft = Some(d);
    }
}

fn router_choices(tools: Vec<Tool>, cfg: &aca_core::config::Config) -> Vec<Tool> {
    tools
        .into_iter()
        .filter(|t| matches!(t.agent, Agent::Claude | Agent::Codex | Agent::Agy))
        .map(|mut t| {
            if t.agent == Agent::Claude
                && let Ok(p) = aca_core::agent::pick(cfg, &crate::tools::spec(&t.tool, &t.account))
            {
                t.problem = aca_core::router::check_account(cfg, p.agent.name(), &p.account).err().or(t.problem);
            }
            t
        })
        .collect()
}

pub(super) fn draw_router_choices(f: &mut Frame, tools: &[Tool], selected: usize) {
    let visible = usize::from(f.area().height.saturating_sub(8) / 2).clamp(1, DRAFT_ROWS);
    modal(f, 78, theme::pal().accent, |w| {
        let mut out = vec![modal_title(t!("router 工具", "Router tools"), theme::accent(), esc_hint(t!("返回", "back")), w)];
        for (i, t) in tools.iter().enumerate().skip((selected + 1).saturating_sub(visible)).take(visible) {
            let mut name = clip(&t.name, w / 2).trim_end().to_string();
            let kind = match t.agent {
                Agent::Claude => "Claude",
                Agent::Codex => "Codex",
                Agent::Agy => "Antigravity",
                _ => t.tool.as_str(),
            };
            if !name.eq_ignore_ascii_case(kind) {
                name.push_str(&format!("  {kind}"));
            }
            if let Some(reason) = &t.problem {
                name.push_str(&format!("  · {reason}"));
            }
            let style = if t.problem.is_some() { dim() } else { Style::default() };
            let style = if i == selected { style.add_modifier(Modifier::REVERSED) } else { style };
            out.extend(wrap_width(&name, w).into_iter().map(|l| Line::styled(l, style)));
        }
        out.push(Line::styled(
            if tools[selected].problem.is_some() {
                t!("↑↓ 换工具", "↑↓ choose another")
            } else {
                t!("↑↓ 选择  ⏎ 使用", "↑↓ select  ⏎ use")
            },
            dim(),
        ));
        out
    });
}

/// Max rows of candidates listed for new
const DRAFT_ROWS: usize = 8;

pub(super) fn draw_model_picker(f: &mut Frame, d: &Draft, picker: &ModelPicker) {
    let room = usize::from(f.area().height.saturating_sub(10));
    modal(f, 78, theme::pal().accent, |w| {
        let title = if d.label.is_empty() {
            t!("新建会话 · 会话模型", "New session · Model").to_string()
        } else {
            let who = &d.label;
            tr!("新建会话 · 会话模型 ({who})", "New session · Model ({who})")
        };
        let mut out = vec![modal_title(&title, theme::accent(), esc_hint(t!("返回", "back")), w), Line::raw("")];
        out.extend(picker.lines(w, picker.height().min(room)));
        out.push(Line::raw(""));
        out.push(picker.footer(w, t!("选定", "select")));
        out
    });
}

/// `N`'s new popup: which tool, which group it lands in (follows the path), the directory input box, below it Tab-completion candidates
pub(super) fn draw_draft(f: &mut Frame, d: &Draft) {
    let room = usize::from(f.area().height.saturating_sub(screen::modal_chrome(f.area())));
    modal(f, 78, theme::pal().accent, |w| {
        // The label column: Chinese labels are all two chars (4 cells); English ones are padded to the same width
        let lab = |t: &str| Span::styled(format!("{t}{}", " ".repeat(7usize.saturating_sub(t.width()).max(2))), dim());
        let shell = d.is_shell();
        let tool = match () {
            // A shell inside a sandbox, picked in n (^T switches to the plain one)
            _ if shell && !d.shell && !d.account.is_empty() => format!("shell:{}", d.account),
            _ if shell => "shell".to_string(),
            _ if d.router && d.label.is_empty() => "Claude".into(),
            _ if d.label.is_empty() => t!("默认", "default").to_string(),
            _ => d.label.clone(),
        };
        let tool_style = match d.label.split('·').next() {
            _ if shell => Style::new(),
            Some("Claude") => agent_style(Agent::Claude),
            Some("Codex") => agent_style(Agent::Codex),
            Some("Pi") => agent_style(Agent::Pi),
            Some("omp") => agent_style(Agent::Omp),
            Some("OpenCode") => agent_style(Agent::Opencode),
            Some("Antigravity") => agent_style(Agent::Agy),
            _ => Style::new(),
        };
        // ^T switches between the reused tool and a shell (no need if shell was picked in n)
        let swap = match () {
            _ if d.shell => t!("^T 换回", "^T back"),
            _ if d.router => t!("↑ 选工具", "↑ choose tool"),
            _ if shell => "",
            _ => "^T shell",
        };
        let (group, new) = d.group();
        let mut group_line = vec![lab(t!("分组", "group"))];
        if group.is_empty() {
            group_line.push(Span::styled(t!("默认", "default"), dim()));
        } else {
            group_line.push(Span::styled(clip(&group, 24).trim_end().to_string(), Style::new().add_modifier(Modifier::BOLD)));
            // A router's group is the one it was asked for on, there already
            if new && !d.router {
                group_line.push(Span::styled(
                    if d.binds_dir() {
                        t!("  新分组 · 绑定目录", "  new group · bound to the directory")
                    } else {
                        t!("  新分组", "  new group")
                    },
                    theme::warn(),
                ));
            }
        }
        let mark = if d.is_new_dir() { vec![Span::styled(t!("新目录", "new directory"), theme::warn())] } else { vec![] };
        let title = match (d.router, d.desk) {
            (_, true) => t!("新建总台", "New desk"),
            (true, false) => t!("新建 router", "New router"),
            (false, false) => t!("新建会话", "New session"),
        };
        let mut out = vec![
            modal_title(title, theme::accent(), esc_hint(t!("取消", "cancel")), w),
            Line::raw(""),
            spread(
                vec![
                    lab(t!("工具", "tool")),
                    Span::styled(
                        clip(&tool, w.saturating_sub(7 + swap.width() + 2)).trim_end().to_string(),
                        tool_style.add_modifier(Modifier::BOLD),
                    ),
                ],
                vec![Span::styled(swap.to_string(), dim())],
                w,
            ),
        ];
        let can_model = d.model_agent().is_some();
        if can_model {
            let custom = d.model_override.is_some();
            let value = match d.model_override.as_ref().or(d.default_model.as_ref()) {
                Some(model) => model_text(Some(model)),
                None => t!("工具默认", "tool default").into(),
            };
            let hint = t!("↑ 改模型", "↑ model");
            let tag = if custom { t!("  单独指定", "  custom") } else { "" };
            let room = w.saturating_sub(7 + tag.width() + 2 + hint.width());
            let style = if custom { theme::warn() } else { Style::new() };
            out.push(spread(
                vec![
                    lab(t!("模型", "model")),
                    Span::styled(
                        clip(&value, room).trim_end().to_string(),
                        if custom { style.add_modifier(Modifier::BOLD) } else { style },
                    ),
                    Span::styled(tag, style),
                ],
                vec![Span::styled(hint, dim())],
                w,
            ));
        }
        out.push(Line::from(group_line));
        out.push(backend_line(d.effective_backend(), w));
        out.push(Line::raw(""));
        let field = w.saturating_sub(7);
        let mut input = input_row(&d.text, mark, field);
        input.spans.insert(0, lab(t!("目录", "dir")));
        out.push(input);
        out.push(Line::from(vec![Span::raw(" ".repeat(7)), Span::styled("─".repeat(field), dim())]));
        if !d.menu.is_empty() {
            let sel = d.sel.unwrap_or(0);
            let start = (sel + 1).saturating_sub(DRAFT_ROWS).min(d.menu.len().saturating_sub(DRAFT_ROWS));
            for (i, m) in d.menu.iter().enumerate().skip(start).take(DRAFT_ROWS) {
                let mut line = Line::from(vec![Span::raw(" ".repeat(7)), Span::raw(clip(m, field).trim_end().to_string())]);
                if d.sel == Some(i) {
                    let pad = w.saturating_sub(line.width());
                    line.spans.push(Span::raw(" ".repeat(pad)));
                    line = line.patch_style(Style::new().bg(theme::pal().sel).add_modifier(Modifier::BOLD));
                }
                out.push(line);
            }
            let more = d.menu.len().saturating_sub(DRAFT_ROWS);
            if more > 0 {
                out.push(Line::styled(tr!("{}… 还有 {more} 项", "{}… {more} more", " ".repeat(7)), dim()));
            }
        } else if !d.hint.is_empty() {
            out.push(Line::styled(format!("{}{}", " ".repeat(7), clip(&d.hint, field).trim_end()), theme::warn()));
        }
        if out.len() + 1 < room {
            out.push(Line::raw(""));
        }
        let mut keys = vec![("Tab", t!("补全", "complete"))];
        if can_model {
            keys.push(("↑", t!("改模型", "model")));
        }
        keys.push(("↓", "fzf"));
        out.push(keys_line(&keys, vec![button(t!("⏎ 新建", "⏎ create"), theme::pal().accent)], w));
        out
    });
}

/// `C`'s change-directory popup: old directory (noting if missing), keep-conversation / start-fresh toggle,
/// new directory input box with Tab completion and fzf (`↓` / `^F`), and core error hint.
pub(super) fn draw_chdir(f: &mut Frame, d: &crate::chdir::ChdirDraft) {
    let room = usize::from(f.area().height.saturating_sub(screen::modal_chrome(f.area())));
    modal(f, 78, theme::pal().accent, |w| {
        let lab = |s: &str| Span::styled(format!("{s}{}", " ".repeat(8usize.saturating_sub(s.width()).max(2))), dim());
        let field = w.saturating_sub(8);
        let old_shown = if d.old_dir.is_empty() { "-".to_string() } else { words::tilde(&d.old_dir) };
        let gone_tag = if d.old_gone { t!("  (已不存在)", "  (missing)") } else { "" };
        let old_room = field.saturating_sub(gone_tag.width());
        let mut old_spans = vec![
            lab(t!("原目录", "from")),
            Span::styled(clip(&old_shown, old_room).trim_end().to_string(), if d.old_gone { theme::warn() } else { Style::new() }),
        ];
        if !gone_tag.is_empty() {
            old_spans.push(Span::styled(gone_tag, theme::warn()));
        }
        let (mode_label, mode_style, swap_hint) = if d.fresh {
            (
                t!("开新对话 (--fresh)", "start fresh (--fresh)"),
                theme::warn().add_modifier(Modifier::BOLD),
                t!("^T 保留对话", "^T keep"),
            )
        } else {
            (t!("保留对话", "keep conversation"), Style::new().add_modifier(Modifier::BOLD), t!("^T 开新对话", "^T fresh"))
        };
        let mut out = vec![
            modal_title(t!("更改目录", "Change directory"), theme::accent(), esc_hint(t!("取消", "cancel")), w),
            Line::raw(""),
            Line::from(vec![
                lab(t!("会话", "session")),
                Span::styled(clip(&d.t.title, field).trim_end().to_string(), Style::new().add_modifier(Modifier::BOLD)),
            ]),
            Line::from(old_spans),
            spread(vec![lab(t!("对话", "conv")), Span::styled(mode_label, mode_style)], vec![Span::styled(swap_hint, dim())], w),
            Line::raw(""),
        ];
        let mut input = input_row(&d.text, vec![], field);
        input.spans.insert(0, lab(t!("新目录", "dir")));
        out.push(input);
        out.push(Line::from(vec![Span::raw(" ".repeat(8)), Span::styled("─".repeat(field), dim())]));
        if !d.menu.is_empty() {
            let sel = d.sel.unwrap_or(0);
            let start = (sel + 1).saturating_sub(DRAFT_ROWS).min(d.menu.len().saturating_sub(DRAFT_ROWS));
            for (i, m) in d.menu.iter().enumerate().skip(start).take(DRAFT_ROWS) {
                let mut line = Line::from(vec![Span::raw(" ".repeat(8)), Span::raw(clip(m, field).trim_end().to_string())]);
                if d.sel == Some(i) {
                    let pad = w.saturating_sub(line.width());
                    line.spans.push(Span::raw(" ".repeat(pad)));
                    line = line.patch_style(Style::new().bg(theme::pal().sel).add_modifier(Modifier::BOLD));
                }
                out.push(line);
            }
            let more = d.menu.len().saturating_sub(DRAFT_ROWS);
            if more > 0 {
                out.push(Line::styled(tr!("{}… 还有 {more} 项", "{}… {more} more", " ".repeat(8)), dim()));
            }
        } else if !d.hint.is_empty() {
            for line in wrap_width(&d.hint, field).into_iter().take(2) {
                out.push(Line::styled(format!("{}{line}", " ".repeat(8)), theme::warn()));
            }
        }
        if out.len() + 1 < room {
            out.push(Line::raw(""));
        }
        let toggle = if d.fresh { t!("保留对话", "keep") } else { t!("开新对话", "fresh") };
        let keys = vec![("Tab", t!("补全", "complete")), ("↓", "fzf"), ("^T", toggle)];
        out.push(keys_line(&keys, vec![button(t!("⏎ 确认", "⏎ apply"), theme::pal().accent)], w));
        out
    });
}

/// Target backend row shared by creation modals (`N`/`n`/`o`, `^N`, `f`, `H`).
pub(super) fn backend_line(kind: aca_core::backend::Kind, w: usize) -> Line<'static> {
    let label = t!("后端", "backend");
    let lab = Span::styled(format!("{label}{}", " ".repeat(7usize.saturating_sub(label.width()).max(2))), dim());
    let style = if crate::host::adapter(kind).accent_badge() {
        theme::accent().add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    };
    spread(vec![lab, Span::styled(kind.as_str(), style)], vec![Span::styled(crate::backendpick::HINT.get(), dim())], w)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{
        ctrl, fixture, fun_in_h, jump_to_group, keys, mk, pin, press, reader_rows, select, sessions, shows, target, tool, typ, with_windows,
    };

    #[test]
    fn router_picker_preserves_the_draft_and_disables_only_ssh_claude() {
        let cfg = aca_core::config::parse(
            "[tools.cc]\nkind='claude'\naccount='remote'\n[tools.cx]\nkind='codex'\naccount='remote'\n\
            [accounts.claude]\nremote={sandbox='cage'}\nlocal={sandbox='local'}\n[accounts.codex]\nremote={sandbox='cage'}\n\
            [sandbox.cage]\nssh='host'\nworkspace='/cage'\n[sandbox.local]\nworkspace='/local'",
        );
        let menu = router_choices(
            vec![
                tool("remote Claude", "cc", "", Agent::Claude),
                tool("local Claude", "claude", "local", Agent::Claude),
                tool("remote Codex", "cx", "", Agent::Codex),
                tool("pi", "pi", "", Agent::Pi),
                tool("agy", "agy", "", Agent::Agy),
                tool("oc", "opencode", "", Agent::Opencode),
            ],
            &cfg,
        );
        // Claude, Codex, and Antigravity (agy) are eligible router tools; pi and opencode remain excluded.
        assert_eq!(menu.len(), 4);
        let why = aca_core::router::check_account(&cfg, "claude", "remote").unwrap_err();
        assert_eq!(menu[0].problem.as_deref(), Some(why.as_str()));
        assert!(menu[1..].iter().all(|t| t.problem.is_none()));
        let mut app = fixture();
        keys(&mut app, "hjo");
        let text = app.new_draft.as_ref().unwrap().text.clone();
        app.router_picker = Some((menu, 0));
        shows(&reader_rows(&mut app, 46, 30), &["SSH", "↑↓"]);
        press(&mut app, KeyCode::Enter);
        assert!(app.router_picker.is_some() && app.create.is_none());
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(app.router_picker.is_none());
        let d = app.new_draft.as_ref().unwrap();
        assert_eq!((&d.text, d.tool.as_str(), d.account.as_str()), (&text, "claude", "local"));
        press(&mut app, KeyCode::Enter);
        assert!(app.create.is_some_and(|r| r.router && r.group == "fun"));
    }

    #[test]
    fn new_defaults_to_the_selected_sessions_dir_and_group() {
        let mut app = fixture();
        pin(&mut app, "跑"); // select 「跑」 (work group)
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(app.new_draft.as_ref().unwrap().text, "/p/work");
        assert!(app.typing());
        press(&mut app, KeyCode::Enter);
        let r = app.create.take().unwrap();
        assert_eq!((r.dir.as_str(), r.group.as_str(), r.spec().as_str()), ("/p/work", "work", "claude"));
        assert!(r.create_dir); // /p/work doesn't exist
        assert!(app.attach.is_none()); // Enter went to the input box, didn't go into the original session
    }

    #[test]
    fn new_inherits_tool_and_account_from_the_selected_session() {
        let mut v = sessions();
        v[2].tool = "codex".into(); // 「跑」
        v[2].account = "team".into();
        let mut app = App::new(String::new(), v);
        pin(&mut app, "跑");
        press(&mut app, KeyCode::Char('N'));
        press(&mut app, KeyCode::Enter);
        let r = app.create.take().unwrap();
        assert_eq!((r.tool.as_str(), r.account.as_str()), ("codex", "team"));
        pin(&mut app, "闲"); // claude on the default account
        press(&mut app, KeyCode::Char('N'));
        press(&mut app, KeyCode::Enter);
        let r = app.create.take().unwrap();
        assert_eq!((r.tool.as_str(), r.account.as_str()), ("claude", ""));
    }

    #[test]
    fn new_backend_menu_is_optional_and_only_applies_to_this_draft() {
        let default = crate::data::default_new_backend();
        let other = crate::host::next_create_backend(default);
        for start in ["N", "n1"] {
            let mut app = fixture().with_tools(|| Ok(vec![tool("Claude", "claude", "", Agent::Claude)]));
            select(&mut app, "跑");
            keys(&mut app, start);
            let dir = app.new_draft.as_ref().unwrap().text.clone();
            ctrl(&mut app, 'b');
            assert!(app.backend_picker.is_none());
            assert_eq!(app.new_draft.as_ref().unwrap().backend, None);
            shows(&reader_rows(&mut app, 36, 16), &["← 选择", default.as_str()]);
            let en = i18n::with(Lang::En, || reader_rows(&mut app, 32, 12));
            shows(&en, &["← choose", "⏎ create"]);
            press(&mut app, KeyCode::Left);
            shows(&reader_rows(&mut app, 36, 16), &["选择后端", "默认", "tern", "tmux", "rex", "⏎ 确定"]);
            let en = i18n::with(Lang::En, || reader_rows(&mut app, 36, 16));
            shows(&en, &["Choose backend", "default", "↑↓ select", "⏎ apply"]);
            keys(&mut app, "↓⎋");
            assert_eq!(app.new_draft.as_ref().unwrap().backend, None);
            press(&mut app, KeyCode::Left);
            press(&mut app, KeyCode::Char(crate::host::adapter(other).filter_key()));
            press(&mut app, KeyCode::Enter);
            assert!(app.create.is_none());
            let d = app.new_draft.as_ref().unwrap();
            assert_eq!((&d.text, d.backend), (&dir, Some(other)));
            assert_eq!(app.dir_pick_from(vec![], 80, 24).unwrap().backend, other.as_str());
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.create.take().unwrap().backend, Some(other));
            keys(&mut app, start);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.create.take().unwrap().backend, None);
        }
    }

    #[test]
    fn draft_uses_the_picker_from_both_n_and_shift_n_and_can_return_to_default() {
        let cfg = aca_core::config::parse("[tools.claude]\nargs=['--model','opus','--effort','high']");
        for start in ['N', 'n'] {
            let mut app = fixture().with_tools(|| Ok(vec![tool("Claude", "claude", "", Agent::Claude)]));
            pin(&mut app, "跑");
            press(&mut app, KeyCode::Char(start));
            if start == 'n' {
                press(&mut app, KeyCode::Char('1'));
            }
            app.new_draft.as_mut().unwrap().load_model(&cfg);
            shows(&reader_rows(&mut app, 100, 30), &["opus · high", "↑ 改模型"]);
            press(&mut app, KeyCode::Up);
            shows(&reader_rows(&mut app, 100, 30), &["会话模型", "opus", "默认", "⏎ 选定"]);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            shows(&reader_rows(&mut app, 100, 30), &["sonnet · high  单独指定"]);
            let d = app.new_draft.as_ref().unwrap();
            assert_eq!(d.finish().unwrap().args, ["--model", "sonnet", "--effort", "high"]);
            ctrl(&mut app, 't');
            press(&mut app, KeyCode::Up);
            assert!(app.draft_model_picker.is_none());
            assert!(app.new_draft.as_ref().unwrap().finish().unwrap().args.is_empty());
            ctrl(&mut app, 't');
            assert!(app.new_draft.as_ref().unwrap().model_override.is_some());
            press(&mut app, KeyCode::Up);
            press(&mut app, KeyCode::Up);
            press(&mut app, KeyCode::Enter);
            assert!(app.new_draft.as_ref().unwrap().model_override.is_none());
            press(&mut app, KeyCode::Enter);
            assert!(app.create.take().unwrap().args.is_empty());
        }
    }

    #[test]
    fn down_or_ctrl_f_in_new_asks_for_fzf_and_fills_the_path() {
        let mut app = fixture();
        keys(&mut app, "jj"); // select 「跑」
        assert_eq!(app.dir_hints(), ["/p/work", "/p/fun", "/p/fun"]); // the selected one first, its directory not repeated
        press(&mut app, KeyCode::Down); // ↓ in the list moves down, doesn't open fzf
        assert!(!app.pick);
        press(&mut app, KeyCode::Char('N'));
        press(&mut app, KeyCode::Down);
        assert!(std::mem::take(&mut app.pick));
        ctrl(&mut app, 'f');
        assert!(std::mem::take(&mut app.pick));
        app.picked(Ok(None)); // Esc: unchanged
        assert_eq!(app.new_draft.as_ref().unwrap().text, "/p/work");
        app.picked(Err("没装 fzf".into()));
        assert_eq!(app.new_draft.as_ref().unwrap().hint, "没装 fzf");
        app.picked(Ok(Some(Picked::Edit("~/code/app".into())))); // →: fill it back in and keep typing
        typ(&mut app, "new");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.create.take().unwrap().dir, format!("{}/code/app/new", std::env::var("HOME").unwrap()));
    }

    #[test]
    fn enter_in_fzf_opens_right_away() {
        let mut app = fixture().with_group_hints(|| crate::data::GroupHints { groups: vec![("fun".into(), String::new())] });
        press(&mut app, KeyCode::Char('N'));
        app.picked(Ok(Some(Picked::Open("/p/fun".into()))));
        assert!(app.new_draft.is_none());
        let r = app.create.take().unwrap();
        assert_eq!((r.dir.as_str(), r.group.as_str()), ("/p/fun", "fun"));
    }

    #[test]
    fn fzf_rows_mark_dirs_that_already_have_sessions() {
        let mut app = fixture().with_group_hints(|| crate::data::GroupHints { groups: vec![("work".into(), String::new())] });
        press(&mut app, KeyCode::Char('j')); // select 「跑」 (/p/work)
        press(&mut app, KeyCode::Char('N'));
        let cands = [("/p/work", Src::Known), ("/p/gone-quiet", Src::Known), ("/z/often", Src::Zoxide), ("/p/near", Src::Near)];
        let p = app.dir_pick_from(cands.map(|(d, s)| (d.to_string(), s)).to_vec(), 40, 16).unwrap();
        let marks: String = p.rows.iter().map(|r| r.mark).collect();
        assert_eq!(marks, "●◇↗ "); // ● has a session, ◇ registered but no session now
        assert_eq!(p.rows[0].group, ("work".into(), false));
        assert!(p.rows[0].sessions.iter().any(|(_, t)| t == "跑"), "{:?}", p.rows[0].sessions);
        assert_eq!(p.rows[3].group, ("near".into(), true));
        assert_eq!(p.query, "");
    }

    #[test]
    fn ctrl_t_in_new_swaps_the_tool_for_a_shell_and_back() {
        let mut app = fixture();
        press(&mut app, KeyCode::Char('N'));
        shows(&reader_rows(&mut app, 100, 30), &["^T shell"]);
        ctrl(&mut app, 't');
        shows(&reader_rows(&mut app, 100, 30), &["工具   shell", "^T 换回"]);
        assert_eq!(app.new_draft.as_ref().unwrap().finish().unwrap().tool, "shell");
        ctrl(&mut app, 't');
        assert!(!app.new_draft.as_ref().unwrap().is_shell());
        // Phone width: the hint and the tool name squeezed into one row still fit
        let rows = reader_rows(&mut app, 44, 30);
        assert!(rows.iter().any(|r| r.contains("^T shell")), "{rows:#?}");
    }

    #[test]
    fn tab_candidates_list_under_the_input_and_follow_the_pick() {
        let mut app = fixture();
        press(&mut app, KeyCode::Char('N'));
        let d = app.new_draft.as_mut().unwrap();
        d.menu = (0..10).map(|i| format!("item{i}/")).collect();
        d.sel = Some(9);
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        t.draw(|f| draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer().clone();
        let rows = reader_rows(&mut app, 100, 30);
        // At most 8 listed, scrolling with the one switched to; that one's whole row is filled light purple
        assert!(!rows.iter().any(|r| r.contains("item1/")) && rows.iter().any(|r| r.contains("item2/")), "{rows:#?}");
        let y = rows.iter().position(|r| r.contains("item9/")).unwrap() as u16;
        let x = rows[y as usize].find("item9/").map(|b| rows[y as usize][..b].width() as u16).unwrap();
        assert_eq!(buf[(x, y)].bg, theme::pal().sel);
        assert!(rows.iter().any(|r| r.contains("还有 2 项")), "{rows:#?}");
    }

    #[test]
    fn new_session_group_changes_with_the_path() {
        let mut app = fixture()
            .with_group_hints(|| crate::data::GroupHints { groups: vec![("work".into(), String::new()), ("fun".into(), String::new())] });
        pin(&mut app, "跑"); // work group
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(app.new_draft.as_ref().unwrap().group(), ("work".into(), false));
        app.picked(Ok(Some(Picked::Edit("/p/fun".into())))); // the directory name is the fun group
        assert_eq!(app.new_draft.as_ref().unwrap().group(), ("fun".into(), false));
        typ(&mut app, "lab"); // /p/fun/lab: parent is the fun group → nested
        assert_eq!(app.new_draft.as_ref().unwrap().group(), ("fun/lab".into(), true));
        app.picked(Ok(Some(Picked::Edit("/p/brand".into()))));
        let rows = reader_rows(&mut app, 60, 20);
        assert!(rows.iter().any(|r| r.contains("brand  新分组")), "{rows:#?}");
        press(&mut app, KeyCode::Enter);
        let req = app.create.take().unwrap();
        // Derived from the path: no ^N-style binding; left to core to claim by directory (recording the default directory)
        assert_eq!((req.group.as_str(), req.bind, req.by_dir), ("brand", false, true));
    }

    #[test]
    fn f_forks_the_session_and_highlights_the_new_one() {
        let mut app = fixture();
        select(&mut app, "闲");
        press(&mut app, KeyCode::Char('f'));
        // Name it first: prefilled with the default, Enter uses it as is (not locked)
        assert!(app.job.is_none() && app.typing());
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.job, Some(Job::Fork { t: target("闲"), title: None, backend: None }));
        let job = app.take_job().unwrap();
        assert_eq!(app.busy.as_deref(), Some("正在分叉「闲」…"));
        // The fork goes last in the group, the highlight follows it
        let mut fresh = sessions();
        let mut new = mk("闲-fork", "work", State::Running, 0);
        new.slot.1 = 99;
        new.deck_id = "id-新".into();
        fresh.push(new);
        app.job_done(&job, Outcome::Made { msg: "已分出「闲-fork」".into(), id: "id-新".into() }, fresh);
        assert_eq!(app.current().unwrap().title, "闲-fork");
        assert_eq!(app.msg.as_ref().unwrap().0, "已分出「闲-fork」");
        // On failure the highlight stays
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Enter);
        let job = app.take_job().unwrap();
        app.job_done(&job, Outcome::Failed("分叉失败:还没有对话记录".into()), sessions());
        assert_eq!(app.msg.as_ref().unwrap().0, "分叉失败:还没有对话记录");
    }

    #[test]
    fn t_opens_a_terminal_under_the_list_and_esc_puts_it_away() {
        let mut app = with_windows();
        select(&mut app, "zsh");
        press(&mut app, KeyCode::Char('t'));
        let r = app.term_req.take().unwrap();
        assert_eq!((r.key.as_str(), r.family.as_str(), r.w.dir.as_str()), (app.current().unwrap().name.as_str(), "闲", "/p/work"));
        // While open, keys go to the terminal: q doesn't quit, ^C doesn't quit, j doesn't move; Esc hides it
        app.term_on = Some(r.key.clone());
        assert!(app.typing()); // paste / fast typing isn't dropped as automated input
        let at = app.current().unwrap().name.clone();
        press(&mut app, KeyCode::Char('q'));
        ctrl(&mut app, 'c');
        press(&mut app, KeyCode::Char('j'));
        assert!(!app.quit && app.current().unwrap().name == at);
        press(&mut app, KeyCode::Esc);
        assert!(app.term_on.is_none());
        press(&mut app, KeyCode::Char('q'));
        press(&mut app, KeyCode::Char('q'));
        assert!(app.quit);
        // On a group: opens at the group's path (see t_on_a_group_opens_a_terminal_in_the_groups_dir)
        let mut app = fixture();
        jump_to_group(&mut app, "work");
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.term_req.take().map(|r| r.key).as_deref(), Some("group:work"));
    }

    #[test]
    fn n_picks_a_tool_then_asks_for_the_path() {
        let mut app =
            fixture().with_tools(|| Ok(vec![tool("work", "claude", "work", Agent::Claude), tool("cx", "codex", "cx", Agent::Codex)]));
        pin(&mut app, "跑");
        pin(&mut app, "跑"); // select 「跑」
        press(&mut app, KeyCode::Char('n'));
        shows(&reader_rows(&mut app, 46, 12), &["选择工具", "1 work  ~/.work", "2 cx    ~/.cx", "⏎ 选择"]);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j')); // wraps around to the first
        press(&mut app, KeyCode::Esc);
        assert!(app.tool_menu.is_none() && app.new_draft.is_none());
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Char('2')); // a digit picks directly
        let d = app.new_draft.as_ref().unwrap();
        assert_eq!((d.label.as_str(), d.text.as_str()), ("cx", "/p/work"));
        press(&mut app, KeyCode::Enter);
        let r = app.create.take().unwrap();
        assert_eq!((r.spec().as_str(), r.dir.as_str()), ("codex:cx", "/p/work"));
        // A row that can't start (the tool names an unregistered account): says why; picking it only shows a message, the
        // menu stays
        let mut bad = fixture().with_tools(|| {
            Ok(vec![Tool { problem: Some("没有 Codex 账号槽 gone".into()), ..tool("cx", "codex", "gone", Agent::Codex) }])
        });
        pin(&mut bad, "跑");
        pin(&mut bad, "跑");
        press(&mut bad, KeyCode::Char('n'));
        shows(&reader_rows(&mut bad, 46, 12), &["1 cx  没有 Codex 账号槽 gone"]);
        press(&mut bad, KeyCode::Char('1'));
        assert!(bad.tool_menu.is_some() && bad.new_draft.is_none());
        assert_eq!(bad.msg.as_ref().unwrap().0, "没有 Codex 账号槽 gone");
        // Empty menu: say where to change it
        let mut empty = fixture();
        press(&mut empty, KeyCode::Char('n'));
        assert!(empty.tool_menu.is_none() && empty.msg.as_ref().unwrap().0.starts_with("工具菜单为空"));
    }

    #[test]
    fn new_path_can_be_edited_or_cancelled() {
        let mut app = fixture();
        pin(&mut app, "跑");
        press(&mut app, KeyCode::Char('N'));
        typ(&mut app, "q"); // q in the input box is a letter, not quit
        assert!(!app.quit);
        press(&mut app, KeyCode::Esc);
        assert!(app.new_draft.is_none() && app.create.is_none());
        press(&mut app, KeyCode::Char('N'));
        ctrl(&mut app, 'w');
        typ(&mut app, "新项目");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.create.take().unwrap().dir, "/p/新项目");
        press(&mut app, KeyCode::Char('N'));
        ctrl(&mut app, 'u');
        press(&mut app, KeyCode::Enter); // empty path isn't created, the message stays above the input box
        assert!(app.create.is_none());
        assert_eq!(app.new_draft.as_ref().unwrap().hint, "路径不能为空");
    }

    #[test]
    fn keyword_lookup_and_fzf_rows_only_see_this_workspace() {
        let mut app = fun_in_h();
        assert!(app.matching("生活").is_empty());
        assert_eq!(app.matching("工作").len(), 1);
        keys(&mut app, "Sh");
        assert_eq!(app.matching("生活").iter().filter(|s| s.sub.is_none()).count(), 2);
        // N's fzf: sessions in h don't show their titles among 1's candidates
        keys(&mut app, "S1");
        let mut app = app.with_group_hints(|| crate::data::GroupHints { groups: vec![("work".into(), String::new())] });
        press(&mut app, KeyCode::Char('N'));
        let p = app.dir_pick_from(vec![("/p/fun".into(), Src::Known), ("/p/work".into(), Src::Known)], 40, 16).unwrap();
        assert!(p.rows[0].sessions.is_empty() && p.rows[0].mark == '◇', "{:?}", p.rows[0].sessions);
        assert!(p.rows[1].sessions.iter().any(|(_, t)| t == "工作"));
    }

    #[test]
    fn chdir_key_opens_modal_and_toggles_fresh() {
        i18n::with(Lang::Zh, || {
            let mut app = fixture();
            select(&mut app, "闲");
            press(&mut app, KeyCode::Char('C'));
            let d = app.chdir_draft.as_ref().expect("C opens chdir modal");
            assert_eq!((d.t.id.as_str(), d.old_dir.as_str(), d.text.as_str(), d.fresh), ("id-闲", "/p/work", "/p/work", false));
            assert!(app.modal_open() && app.typing());
            shows(&reader_rows(&mut app, 80, 20), &["更改目录", "原目录", "保留对话", "新目录"]);
            ctrl(&mut app, 't');
            assert!(app.chdir_draft.as_ref().unwrap().fresh);
            shows(&reader_rows(&mut app, 80, 20), &["开新对话 (--fresh)"]);
            ctrl(&mut app, 't');
            assert!(!app.chdir_draft.as_ref().unwrap().fresh);
            ctrl(&mut app, 'u');
            typ(&mut app, "/p/new-place");
            press(&mut app, KeyCode::Enter);
            assert!(app.chdir_draft.is_none() && app.confirm.is_none());
            assert_eq!(app.job, Some(Job::Chdir { t: target("闲"), dir: "/p/new-place".into(), fresh: false }));
        });
    }

    #[test]
    fn chdir_key_ignores_group_window_and_unmanaged_rows() {
        i18n::with(Lang::Zh, || {
            // 1. Group heading / rail row.
            let mut app = fixture();
            press(&mut app, KeyCode::Char('h'));
            press(&mut app, KeyCode::Char('j'));
            press(&mut app, KeyCode::Char('C'));
            assert!(app.chdir_draft.is_none() && app.job.is_none() && app.confirm.is_none());

            // 2. Window / split pane inside a session.
            let mut app = with_windows();
            select(&mut app, "闲");
            press(&mut app, KeyCode::Down);
            assert!(app.current().unwrap().sub.is_some());
            press(&mut app, KeyCode::Char('C'));
            assert!(app.chdir_draft.is_none() && app.job.is_none() && app.confirm.is_none());

            // 3. Unmanaged ordinary tmux session (empty deck_id).
            let mut v = sessions();
            v.push(Session { deck_id: String::new(), profile: String::new(), ..mk("裸窗格", "-", State::Idle, 50) });
            let mut app = App::new(String::new(), v);
            select(&mut app, "裸窗格");
            assert!(app.current().unwrap().deck_id.is_empty());
            press(&mut app, KeyCode::Char('C'));
            assert!(app.chdir_draft.is_none() && app.job.is_none() && app.confirm.is_none());
        });
    }

    #[test]
    fn chdir_key_missing_old_dir_marks_missing_and_submits_without_local_gates() {
        i18n::with(Lang::Zh, || {
            let mut v = sessions();
            v[3].dir = "/tmp/aca-definitely-missing-old-dir-99999".into();
            let mut app = App::new(String::new(), v);
            select(&mut app, "闲");
            press(&mut app, KeyCode::Char('C'));
            let d = app.chdir_draft.as_ref().unwrap();
            assert!(d.old_gone);
            shows(&reader_rows(&mut app, 90, 20), &["已不存在"]);
            // Even when the target dir doesn't exist locally, TUI submits directly to core (no local gate checks).
            ctrl(&mut app, 'u');
            typ(&mut app, "/tmp/aca-new-dir-delegated-to-core");
            press(&mut app, KeyCode::Enter);
            assert_eq!(
                app.job,
                Some(Job::Chdir { t: target("闲"), dir: "/tmp/aca-new-dir-delegated-to-core".into(), fresh: false })
            );
        });
    }

    #[test]
    fn chdir_key_running_and_asking_sessions_require_interrupt_confirm() {
        i18n::with(Lang::Zh, || {
            for name in ["跑", "问"] {
                let mut app = fixture();
                select(&mut app, name);
                press(&mut app, KeyCode::Char('C'));
                ctrl(&mut app, 'u');
                typ(&mut app, "/p/next");
                press(&mut app, KeyCode::Enter);
                assert!(app.job.is_none(), "{name} must confirm first");
                assert!(matches!(app.confirm, Some(Confirm::Chdir { .. })), "{name}");
                shows(&reader_rows(&mut app, 80, 20), &["更改会话目录", "将被中断", "/p/next"]);

                // Non-y cancels without dispatching a job.
                press(&mut app, KeyCode::Char('n'));
                assert!(app.confirm.is_none() && app.job.is_none() && app.chdir_draft.is_none());

                // Confirming with y dispatches Job::Chdir carrying fresh toggle.
                press(&mut app, KeyCode::Char('C'));
                ctrl(&mut app, 'u');
                typ(&mut app, "/p/next");
                ctrl(&mut app, 't');
                press(&mut app, KeyCode::Enter);
                assert!(matches!(app.confirm, Some(Confirm::Chdir { .. })));
                press(&mut app, KeyCode::Char('y'));
                assert!(app.confirm.is_none());
                assert_eq!(app.job, Some(Job::Chdir { t: target(name), dir: "/p/next".into(), fresh: true }));
            }
        });
    }

    #[test]
    fn chdir_key_esc_cancels_modal_and_confirm_with_zero_side_effects() {
        let mut app = fixture();
        select(&mut app, "跑");
        press(&mut app, KeyCode::Char('C'));
        ctrl(&mut app, 'u');
        typ(&mut app, "/p/changed");
        ctrl(&mut app, 't');
        press(&mut app, KeyCode::Esc);
        assert!(
            app.chdir_draft.is_none()
                && app.chdir_pending.is_none()
                && app.pick_chdir.is_none()
                && app.job.is_none()
                && app.confirm.is_none()
                && app.undo.is_empty()
                && !app.quit
        );
        // Esc from running confirm also leaves zero side effects.
        press(&mut app, KeyCode::Char('C'));
        ctrl(&mut app, 'u');
        typ(&mut app, "/p/changed");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.confirm, Some(Confirm::Chdir { .. })));
        press(&mut app, KeyCode::Esc);
        assert!(
            app.confirm.is_none()
                && app.chdir_draft.is_none()
                && app.chdir_pending.is_none()
                && app.job.is_none()
                && app.msg.is_none()
                && app.undo.is_empty()
        );
    }

    #[test]
    fn chdir_key_fzf_pick_open_edit_cancel_and_error() {
        let mut app = fixture();
        select(&mut app, "闲");
        press(&mut app, KeyCode::Char('C'));
        press(&mut app, KeyCode::Down);
        let req = app.pick_chdir.take().expect("Down triggers pick_chdir");
        assert_eq!((req.what.as_str(), req.query.as_str()), ("闲", ""));
        let pick = app.chdir_dir_pick_from(&req, vec![("/p/other".into(), Src::Known)], 120, 30);
        assert_eq!((pick.rows.len(), pick.rows[0].dir.as_str(), pick.rows[0].group.0.as_str()), (1, "/p/other", "work"));

        // Ctrl+F also triggers pick_chdir.
        ctrl(&mut app, 'f');
        assert!(app.pick_chdir.take().is_some());

        // Cancel preserves text and fresh flag.
        ctrl(&mut app, 't');
        app.chdir_picked(Ok(None));
        let d = app.chdir_draft.as_ref().unwrap();
        assert_eq!((d.text.as_str(), d.fresh), ("/p/work", true));

        // Error shows in hint while preserving input.
        app.chdir_picked(Err("fzf missing".into()));
        assert_eq!(app.chdir_draft.as_ref().unwrap().hint, "fzf missing");
        assert_eq!(app.chdir_draft.as_ref().unwrap().text, "/p/work");

        // Right-arrow pick fills directory with trailing slash for further editing.
        app.chdir_picked(Ok(Some(Picked::Edit("/p/other".into()))));
        assert_eq!(app.chdir_draft.as_ref().unwrap().text, "/p/other/");
        assert!(app.chdir_draft.as_ref().unwrap().hint.is_empty());

        // Enter pick fills exact directory back into modal without bypassing user review.
        app.chdir_picked(Ok(Some(Picked::Open("/p/final".into()))));
        let d = app.chdir_draft.as_ref().unwrap();
        assert_eq!((d.text.as_str(), d.fresh), ("/p/final", true));
        assert!(app.job.is_none());
    }

    #[test]
    fn chdir_key_failure_preserves_input_and_displays_core_error() {
        i18n::with(Lang::Zh, || {
            let mut app = fixture();
            select(&mut app, "闲");
            press(&mut app, KeyCode::Char('C'));
            ctrl(&mut app, 'u');
            typ(&mut app, "/p/bad-target");
            ctrl(&mut app, 't');
            press(&mut app, KeyCode::Enter);
            let job = app.take_job().expect("Job::Chdir queued");
            app.job_done(&job, Outcome::Failed("更改目录失败:目标目录不存在".into()), sessions());

            // Modal reopens with input + fresh flag preserved and error visible in hint & status bar.
            let d = app.chdir_draft.as_ref().expect("chdir modal kept open on failure");
            assert_eq!((d.text.as_str(), d.fresh), ("/p/bad-target", true));
            assert!(d.hint.contains("目标目录不存在"), "{}", d.hint);
            assert!(app.msg.as_ref().unwrap().0.contains("目标目录不存在"));
            shows(&reader_rows(&mut app, 90, 20), &["/p/bad-target", "目标目录不存在"]);

            // User can edit the preserved path and resubmit cleanly.
            ctrl(&mut app, 'w');
            typ(&mut app, "good-target");
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.job, Some(Job::Chdir { t: target("闲"), dir: "/p/good-target".into(), fresh: true }));
        });
    }

    #[test]
    fn chdir_key_success_keeps_selection_flashes_undo_cmd_and_does_not_push_ctrl_z() {
        i18n::with(Lang::Zh, || {
            let mut app = fixture();
            select(&mut app, "闲");
            // Perform a prior undoable action (pin).
            press(&mut app, KeyCode::Char('p'));
            assert_eq!(app.undo.len(), 1);
            assert!(app.pins.rank("闲").is_some());

            // Run C and complete successfully (simulating tmux session name change on restart).
            press(&mut app, KeyCode::Char('C'));
            ctrl(&mut app, 'u');
            typ(&mut app, "/p/relocated");
            press(&mut app, KeyCode::Enter);
            let job = app.take_job().unwrap();
            let mut fresh = sessions();
            fresh[3].name = "闲-renamed".into();
            fresh[3].dir = "/p/relocated".into();
            app.job_done(
                &job,
                Outcome::Done("已将「闲」目录改为 /p/relocated · 退回:aca chdir id-闲 '/p/work'".into()),
                fresh,
            );

            assert!(app.chdir_draft.is_none() && app.chdir_pending.is_none());
            assert_eq!(app.current().unwrap().deck_id, "id-闲");
            assert_eq!(app.current().unwrap().name, "闲-renamed");
            assert!(app.msg.as_ref().unwrap().0.contains("aca chdir id-闲"));
            // ^Z must NOT have recorded Chdir; pressing ^Z undoes the earlier pin!
            assert_eq!(app.undo.len(), 1);
            ctrl(&mut app, 'z');
            assert!(app.undo.is_empty());
            assert!(app.pins.rank("闲-renamed").is_none());
        });
    }

    #[test]
    fn chdir_key_path_editing_tab_empty_and_acts_docs_sync() {
        let mut app = fixture();
        select(&mut app, "闲");
        press(&mut app, KeyCode::Char('C'));
        // Typing `q` types into the path box, never quits.
        typ(&mut app, "q");
        assert!(!app.quit);
        assert_eq!(app.chdir_draft.as_ref().unwrap().text, "/p/workq");
        // Empty path rejected with hint before dispatch.
        ctrl(&mut app, 'u');
        press(&mut app, KeyCode::Enter);
        assert!(app.job.is_none() && app.chdir_draft.is_some());
        assert!(!app.chdir_draft.as_ref().unwrap().hint.is_empty());
        // English rendering works cleanly too.
        i18n::with(Lang::En, || {
            shows(&reader_rows(&mut app, 80, 20), &["Change directory", "keep conversation", "⏎ apply"]);
        });
        // Job::target / Job::doing, ACTS entry, and bilingual keys docs all include C.
        let job = Job::Chdir { t: target("闲"), dir: "/p/new".into(), fresh: false };
        assert_eq!(job.target().unwrap().id, "id-闲");
        assert!(!job.doing().is_empty());
        let act = crate::acts::ACTS.iter().find(|a| a.key == "C").expect("C in ACTS");
        assert!(act.fits("session") && !act.fits("group") && !act.fits("global"));
        assert!(crate::KEYS.zh.contains("  C         ") && crate::KEYS.en.contains("  C         "));
    }

    #[test]
    fn chdir_key_tab_completion_and_ops_run_delegates_to_core() {
        let base = std::env::temp_dir().join(format!("aca-tui-chdir-tab-{}", aca_core::paths::short_id()));
        let alpha = base.join("alpha");
        let alpine = base.join("alpine");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&alpine).unwrap();

        let mut app = fixture();
        select(&mut app, "闲");
        press(&mut app, KeyCode::Char('C'));
        ctrl(&mut app, 'u');
        typ(&mut app, &format!("{}/al", base.display()));
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.chdir_draft.as_ref().unwrap().menu, ["alpha", "alpine"]);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.chdir_draft.as_ref().unwrap().text, format!("{}/alpha/", base.display()));
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.chdir_draft.as_ref().unwrap().text, format!("{}/alpine/", base.display()));
        press(&mut app, KeyCode::Right);
        assert!(app.chdir_draft.as_ref().unwrap().menu.is_empty());

        let _ = std::fs::remove_dir_all(&base);

        // `ops::run(Job::Chdir)` delegates directly to `aca_core::session::chdir`.
        let out = crate::ops::run(&Job::Chdir {
            t: Target { name: "ghost".into(), title: "ghost".into(), profile: "default".into(), id: "no-such-id-zz99".into() },
            dir: "/tmp".into(),
            fresh: false,
        });
        assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
    }

    #[test]
    fn chdir_key_rechecks_live_state_on_submit_not_open() {
        i18n::with(Lang::Zh, || {
            // 1. Idle -> Running while modal is open (even if list selection changed): must confirm.
            let mut app = fixture();
            select(&mut app, "闲");
            press(&mut app, KeyCode::Char('C'));
            ctrl(&mut app, 'u');
            typ(&mut app, "/p/next-run");
            let mut updated = sessions();
            updated[3].state = State::Running;
            app.set_sessions(updated);
            select(&mut app, "问"); // move selection away to prove lookup uses `d.t.{id,profile}`, not `current()`
            press(&mut app, KeyCode::Enter);
            assert!(app.job.is_none());
            assert!(matches!(&app.confirm, Some(Confirm::Chdir { draft, .. }) if draft.t.id == "id-闲" && draft.why.contains("正在运行")));
            press(&mut app, KeyCode::Char('y'));
            assert_eq!(app.job, Some(Job::Chdir { t: target("闲"), dir: "/p/next-run".into(), fresh: false }));

            // 2. Idle -> Ask while modal is open: must confirm.
            let mut app = fixture();
            select(&mut app, "闲");
            press(&mut app, KeyCode::Char('C'));
            ctrl(&mut app, 'u');
            typ(&mut app, "/p/next-ask");
            let mut updated = sessions();
            updated[3].state = State::Ask;
            app.set_sessions(updated);
            press(&mut app, KeyCode::Enter);
            assert!(app.job.is_none());
            assert!(matches!(&app.confirm, Some(Confirm::Chdir { draft, .. }) if draft.t.id == "id-闲" && draft.why.contains("等待回应")));

            // 3. Reopened after failure, then session becomes Running before retry: must confirm.
            let mut app = fixture();
            select(&mut app, "闲");
            press(&mut app, KeyCode::Char('C'));
            ctrl(&mut app, 'u');
            typ(&mut app, "/p/retry-dir");
            press(&mut app, KeyCode::Enter);
            let job = app.take_job().unwrap();
            let mut busy_fresh = sessions();
            busy_fresh[3].state = State::Running;
            app.job_done(&job, Outcome::Failed("更改目录失败:临时错误".into()), busy_fresh);
            assert!(app.chdir_draft.is_some());
            press(&mut app, KeyCode::Enter);
            assert!(app.job.is_none());
            assert!(matches!(&app.confirm, Some(Confirm::Chdir { draft, .. }) if draft.t.id == "id-闲" && draft.why.contains("正在运行")));

            // 4. Busy (Running) -> Idle while modal is open: submits directly without stale confirmation.
            let mut app = fixture();
            select(&mut app, "跑");
            press(&mut app, KeyCode::Char('C'));
            ctrl(&mut app, 'u');
            typ(&mut app, "/p/now-idle");
            let mut settled = sessions();
            settled[2].state = State::Idle;
            app.set_sessions(settled);
            press(&mut app, KeyCode::Enter);
            assert!(app.confirm.is_none());
            assert_eq!(app.job, Some(Job::Chdir { t: target("跑"), dir: "/p/now-idle".into(), fresh: false }));
        });
    }
}
