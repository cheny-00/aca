//! Action dialogs hold the identity and original configuration being confirmed.
//! All mutations go through the normal job queue, creation request or draft store.
use super::*;

pub(in crate::ui) struct Dialog {
    id: String,
    tool: String,
    account: String,
    live: bool,
    action: Action,
    pub(in crate::ui) goal: String,
}

enum Action {
    Menu,
    Quote { query: String, typing: bool, at: usize, targets: Vec<(String, String)> },
    Launch { choices: Vec<Vec<(String, String)>>, family: usize, account: usize, unchecked: Option<Vec<Tool>> },
}

impl Recall {
    pub(in crate::ui) fn typing(&self) -> bool {
        self.dialog.as_ref().is_some_and(|d| matches!(d.action, Action::Quote { typing: true, .. }))
    }
}

impl Dialog {
    pub fn invalidate(&mut self) {
        self.id.clear();
        self.action = Action::Menu;
    }

    fn destination(&self) -> (&str, &str) {
        match &self.action {
            Action::Launch { choices, family, account, .. } => {
                let (tool, acct) = &choices[*family][*account];
                (tool, acct)
            }
            _ => (&self.tool, &self.account),
        }
    }

    fn key(&self) -> char {
        let (tool, acct) = self.destination();
        match &self.action {
            Action::Launch { family, .. } if *family != 0 => 'H',
            _ if self.account != acct || self.tool != tool => 'X',
            _ => 'R',
        }
    }

    fn effect(&self) -> &'static str {
        match (self.key(), self.live) {
            ('H', _) => t!("同组同目录新建，引用存入便签，保留原会话", "New session here with a draft. Keeps original."),
            ('X', true) => t!("中断当前回合，原会话换账号重启", "Interrupt the current turn and switch account in place"),
            ('X', _) => t!("原会话换账号启动", "Start this session on another account"),
            (_, true) => t!("原地重启，会中断当前回合", "Restart in place, interrupting the current turn"),
            _ => t!("按原配置启动，成功后放回主列表", "Start with original settings and restore to list"),
        }
    }
}

fn matching<'a>(targets: &'a [(String, String)], query: &str) -> Vec<&'a (String, String)> {
    let words: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
    targets
        .iter()
        .filter(|(_, s)| {
            let text = s.to_lowercase();
            words.iter().all(|w| text.contains(w))
        })
        .collect()
}

impl App {
    fn live_id(&self, id: &str) -> bool {
        self.main_pos(id).is_some_and(|i| !starts(&self.all[i]))
    }

    pub(super) fn show_action(&mut self, key: char) {
        let Some(c) = self.history.current().map(|e| e.card.clone()) else { return };
        if self.history.page.as_ref().is_some_and(|p| p.picking()) {
            return self.flash(t!("请先退出多选", "Leave multi-select first"));
        }
        let live = self.live_id(&c.id);
        let action = match key {
            ';' => Action::Menu,
            'c' => {
                let targets = self
                    .all
                    .iter()
                    .filter(|s| {
                        s.space == self.space && s.sub.is_none() && !s.deck_id.is_empty() && s.deck_id != c.id && cant_fill(s).is_none()
                    })
                    .map(|s| (s.deck_id.clone(), format!("{}  {}  {}", s.group, s.title, crate::tools::spec(&s.tool, &s.account))))
                    .collect();
                Action::Quote { query: String::new(), typing: false, at: 0, targets }
            }
            _ => {
                let mut choices = vec![vec![(c.tool.clone(), c.account.clone())]];
                let tools = match (self.tools_loader)() {
                    Ok(v) => v,
                    Err(_) if key == 'R' => vec![],
                    Err(e) => return self.flash(&e),
                };
                let src = self.history.agent_of(&c.tool);
                let mut families = vec![src];
                let tools: Vec<_> =
                    tools.into_iter().filter(|t| t.problem.is_none() && t.agent != Agent::None && t.within.is_empty()).collect();
                for t in &tools {
                    let pair = (t.tool.clone(), t.account.clone());
                    if let Some(i) = families.iter().position(|a| *a == t.agent) {
                        if (i != 0 || matches!(src, Agent::Claude | Agent::Codex)) && !choices[i].contains(&pair) {
                            choices[i].push(pair);
                        }
                    } else {
                        families.push(t.agent);
                        choices.push(vec![pair]);
                    }
                }
                if key == 'X' && choices[0].len() < 2 {
                    return self.flash(t!("没有其他可切换账号", "No other account available"));
                }
                if key == 'H' && choices.len() < 2 {
                    return self.flash(t!("没有其他可用工具", "No other harness available"));
                }
                // A simple restart should not spawn login checks for unrelated accounts.
                let unchecked = if key == 'R' {
                    Some(tools)
                } else {
                    self.probe_logins(&tools);
                    None
                };
                Action::Launch { choices, family: usize::from(key == 'H'), account: usize::from(key == 'X'), unchecked }
            }
        };
        self.recall.dialog = Some(Dialog { id: c.id, tool: c.tool, account: c.account, live, action, goal: String::new() });
    }

    pub(super) fn dialog_key(&mut self, mut d: Dialog, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            return;
        }
        let Some(c) = self.history.current().map(|e| &e.card) else { return self.stale_action() };
        if c.id != d.id || c.tool != d.tool || c.account != d.account || d.live != self.live_id(&d.id) {
            return self.stale_action();
        }
        if key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) {
            self.recall.dialog = Some(d);
            return;
        }
        match &mut d.action {
            Action::Menu => match key.code {
                KeyCode::Char(c @ ('R' | 'X' | 'H' | 'c')) => return self.show_action(c),
                KeyCode::Char('W') => return self.locate(),
                KeyCode::Char(';') => return,
                _ => {}
            },
            Action::Quote { query, typing, at, targets } => {
                let rows = matching(targets, query);
                match key.code {
                    KeyCode::Char('/') if !*typing => *typing = true,
                    KeyCode::Char(c) if *typing => {
                        query.push(c);
                        *at = 0;
                    }
                    KeyCode::Backspace => {
                        query.pop();
                        *at = 0;
                    }
                    KeyCode::Down | KeyCode::Char('j') => *at = (*at + 1).min(rows.len().saturating_sub(1)),
                    KeyCode::Up | KeyCode::Char('k') => *at = at.saturating_sub(1),
                    KeyCode::Char(c) => return self.history_copy(c),
                    KeyCode::Enter => {
                        let Some((id, _)) = rows.get(*at) else { return self.flash(t!("没有匹配的会话", "No matching session")) };
                        if !self.main_pos(id).is_some_and(|i| self.all[i].space == self.space && cant_fill(&self.all[i]).is_none()) {
                            return self.stale_action();
                        }
                        let Some(text) = history::reference_for(c, self.history.agent_of(&c.tool)) else {
                            return self.flash(t!("无法引用此会话", "No reference available"));
                        };
                        self.save_reference(id, &text);
                        return;
                    }
                    _ => {}
                }
            }
            Action::Launch { family, .. } if *family != 0 && key.code == KeyCode::Char('e') => {
                self.prompt = Some(Prompt { ask: Ask::HandoffGoal, text: d.goal.clone(), hint: String::new() });
            }
            Action::Launch { choices, family, account, unchecked } => {
                let count = choices[*family].len();
                match key.code {
                    KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('H') => {
                        *family = (*family + if matches!(key.code, KeyCode::Left | KeyCode::BackTab) { choices.len() - 1 } else { 1 })
                            % choices.len();
                        *account = 0;
                    }
                    KeyCode::Char('R') => {
                        *family = 0;
                        *account = 0;
                    }
                    KeyCode::Char('c') => return self.show_action('c'),
                    KeyCode::Down | KeyCode::Char('j' | 'X') => *account = (*account + 1) % count,
                    KeyCode::Up | KeyCode::Char('k') => *account = (*account + count - 1) % count,
                    KeyCode::Enter => return self.launch(d),
                    _ => {}
                }
                if (*family != 0 || *account != 0)
                    && let Some(tools) = unchecked.take()
                {
                    self.probe_logins(&tools);
                }
            }
        }
        self.recall.dialog = Some(d);
    }

    pub(in crate::ui) fn save_reference(&mut self, id: &str, text: &str) {
        match self.notes.append(id, text) {
            Ok(()) => {
                self.refresh_finder();
                if self.notes.attached() || self.book.store().is_owner() {
                    self.flash(&tr!("已追加到 {id} 的便签 · E 带入，未发送", "Added to {id}'s draft · E to paste, not sent"));
                } else {
                    self.flash(t!("仅本次界面保留便签", "Draft kept for this UI only"));
                }
            }
            Err(e) => self.flash(&tr!("保存便签失败 · {e}", "Draft failed · {e}")),
        }
    }

    fn logged_out(&self, tool: &str, account: &str) -> bool {
        matches!(
            self.tool_logins.lock().unwrap_or_else(|e| e.into_inner()).get(&crate::tools::spec(tool, account)),
            Some(crate::accounts::Login::Out)
        )
    }

    fn launch(&mut self, d: Dialog) {
        if self.doing().is_some() || self.job.is_some() || self.create.is_some() {
            return self.flash(t!("请等待当前操作完成", "Wait for the current operation"));
        }
        let Some(c) = self.history.current().map(|e| &e.card) else { return };
        let (tool, account) = d.destination();
        if d.key() != 'R' && self.logged_out(tool, account) {
            return self.flash(t!("账号未登录，请先登录", "Sign in to this account first"));
        }
        let id = c.id.clone();
        let title = c.title.clone();
        let t = Target { id: id.clone(), name: id.clone(), title: title.clone(), profile: crate::data::REGISTERED.into() };
        let job = match d.key() {
            'H' => {
                if self.history.agent_of(&c.tool) == Agent::None || id.is_empty() {
                    return self.flash(t!("无法引用此会话", "No reference available"));
                }
                let source = crate::handoff::Source { id: id.clone(), title, goal: d.goal.clone(), note: None };
                // A saved draft may be used after the destination changes its tools.
                self.recall.draft = Some((id, source.prompt(false)));
                self.create = Some(NewReq {
                    dir: c.dir.clone(),
                    group: c.group.clone(),
                    tool: tool.to_string(),
                    account: account.to_string(),
                    args: vec![],
                    create_dir: false,
                    bind: false,
                    by_dir: false,
                    router: false,
                    backend: None,
                });
                return;
            }
            'X' => Job::Rehome { t, to: crate::tools::spec(tool, account), label: account.to_owned() },
            _ if d.live => Job::Restart { t, force: false },
            _ if c.in_history() => Job::Start { id, title },
            _ => Job::StartMain { id, title },
        };
        self.recall.stay = true;
        self.job = Some(job);
    }

    pub(in crate::ui) fn action_lines(&self, w: usize) -> Vec<Line<'static>> {
        let Some(d) = &self.recall.dialog else { return vec![] };
        let Some(c) = self.history.current().map(|e| &e.card).filter(|c| c.id == d.id) else {
            return vec![Line::from(t!("会话已变化 · Esc 返回", "Session changed · Esc back"))];
        };
        let title = match d.action {
            Action::Menu => t!("会话操作", "Session actions"),
            Action::Quote { .. } => t!("引用到便签", "Reference in a draft"),
            Action::Launch { .. } => t!("启动会话", "Launch session"),
        };
        let mut out = vec![
            modal_title(title, theme::accent(), esc_hint(t!("取消", "cancel")), w),
            Line::default(),
            Line::styled(clip(&c.title, w), Style::new().add_modifier(Modifier::BOLD)),
            Line::styled(clip_left(&format!("{} · {} · {}", c.group, crate::tools::spec(&c.tool, &c.account), c.id), w), dim()),
            Line::default(),
        ];
        match &d.action {
            Action::Menu => {
                for s in [
                    t!("c  引用到其他会话", "c  Reference in another session"),
                    t!("R  原配置启动 / 重启", "R  Start / restart"),
                    t!("X  换账号启动", "X  Change account"),
                    t!("H  换工具新建，保留原会话", "H  New session with another harness"),
                    t!("W  定位分组", "W  Locate group"),
                ] {
                    out.push(Line::from(s))
                }
            }
            Action::Quote { targets, query, typing, at } => {
                let rows = matching(targets, query);
                out.push(Line::styled(format!("/ {query}{}", if *typing { "▏" } else { "" }), theme::accent()));
                if rows.is_empty() {
                    out.push(Line::styled(t!("没有可引用到的运行中会话", "No eligible live sessions"), dim()))
                }
                let n = (self.screen.height as usize).saturating_sub(13).clamp(1, 9);
                let start = at.saturating_sub(n / 2).min(rows.len().saturating_sub(n));
                for (i, (_, s)) in rows.iter().enumerate().skip(start).take(n) {
                    out.push(Line::styled(clip(s, w), if i == *at { theme::accent().bg(theme::pal().sel) } else { Style::new() }));
                }
                out.push(Line::styled(
                    t!("⏎ 追加便签，不发送   b 复制引用   c 复制回复", "Enter append draft   b copy ref   c copy reply"),
                    dim(),
                ));
            }
            Action::Launch { choices, family, account, .. } => {
                let (tool, acct) = d.destination();
                out.push(Line::styled(
                    format!(
                        "{}   ← {} →   ↑ @{} ↓  {}/{}",
                        d.key(),
                        tool,
                        if acct.is_empty() { t!("默认", "default") } else { acct },
                        account + 1,
                        choices[*family].len()
                    ),
                    theme::accent(),
                ));
                if d.key() != 'R' && self.logged_out(tool, acct) {
                    out.push(Line::styled(t!("账号未登录", "Signed out"), theme::warn()));
                }
                out.extend(wrap_width(d.effect(), w).into_iter().map(|s| Line::styled(s, theme::warn())));
                if !c.resumable && !d.live && d.key() != 'H' {
                    out.push(Line::styled(t!("没有可续对话，将从原目录新开", "No conversation to resume. Starts fresh."), theme::warn()))
                }
                if d.key() == 'H' {
                    let goal = tr!("e 交代下一步  {}", "e Next step  {}", d.goal);
                    out.push(Line::styled(clip(&goal, w), theme::accent()));
                }
                out.push(Line::styled(t!("←→ 工具   ↑↓ 账号   ⏎ 确认", "←→ harness   ↑↓ account   Enter confirm"), dim()));
            }
        }
        out
    }
}
