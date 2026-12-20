//! Screen geometry for one- and two-line cards, including non-selectable date
//! separators. Mouse hit testing consumes the exact map produced by this pass.
use super::*;

fn section(ts: u64, now: u64) -> &'static str {
    let day = |ts: u64| (ts as i64 + tz_offset()).div_euclid(86_400);
    match day(now) - day(ts) {
        ..=0 => t!("今天", "Today"),
        1 => t!("昨天", "Yesterday"),
        2..=6 => t!("2–6 天前", "2–6 days ago"),
        _ => t!("更早", "Earlier"),
    }
}

impl Page {
    pub(super) fn status_text(&self, c: &Card) -> &'static str {
        use data::State::*;
        if c.in_history() {
            return t!(" 已收起", " stored");
        }
        match self.finder.catalog.states.get(&c.id) {
            Some(Running | Idle) if self.finder.mode == Mode::Recent => "",
            Some(Running) => t!(" ●运行", " ●run"),
            Some(Ask) => t!(" ◆待答", " ◆ask"),
            Some(Unread) => t!(" ◐未读", " ◐new"),
            Some(Error | Crashed) => t!(" ✕错误", " ✕err"),
            Some(Idle) => t!(" ○空闲", " ○idle"),
            _ => t!(" 已停", " stopped"),
        }
    }

    pub(super) fn is_live(&self, c: &Card) -> bool {
        !c.in_history() && self.finder.catalog.states.get(&c.id).is_some_and(|s| s.is_open())
    }

    pub(super) fn draw_filters(&self, f: &mut Frame, area: Rect) -> Vec<(Rect, KeyCode)> {
        let mut chips = vec![];
        let mut x = area.x;
        let mut draw = |row, code, label: String, on: bool| {
            if row == 2 && chips.last().is_some_and(|(a, _): &(Rect, KeyCode)| a.y < area.y + 2) {
                x = area.x;
            }
            let remaining = area.right().saturating_sub(x);
            if remaining < 4 {
                return;
            }
            let width = (label.width() as u16).min(remaining);
            let chip = Rect { x, y: area.y + row, width, height: 1 };
            let style = if on { theme::accent().add_modifier(Modifier::BOLD) } else { dim() };
            f.render_widget(Paragraph::new(clip(&label, width.into())).style(style), chip);
            chips.push((chip, code));
            x += width + 2;
        };
        let filter = &self.filter;
        let tool = filter.tool.as_deref().unwrap_or(t!("工具", "harness"));
        let account = filter.account.as_deref().map(account_filter_label).unwrap_or_else(|| t!("账号", "account").into());
        let group =
            filter.group.as_deref().map(group_filter_label).unwrap_or_else(|| tr!("分组 {}", "groups {}", self.finder.options.len()));
        let cap = (area.width as usize / 3).max(9);
        draw(1, KeyCode::Char('F'), format!("F {}", clip_left(&group, cap)), filter.group.is_some());
        draw(1, KeyCode::Char('h'), format!("h {tool}"), filter.tool.is_some());
        draw(1, KeyCode::Char('a'), format!("a @{account}"), filter.account.is_some());
        if let Some(host) = &filter.host {
            draw(1, KeyCode::Char('f'), format!("f {host}"), true);
        }
        if !filter.is_empty() || !self.query.is_empty() {
            draw(1, KeyCode::Char('0'), t!("0 清除", "0 clear").into(), false);
        }
        if self.finder.mode == Mode::History {
            draw(2, KeyCode::Tab, format!("Tab {}", self.finder.kind.label()), self.finder.kind != Kind::All);
        } else {
            draw(2, KeyCode::Char('b'), t!("b 历史", "b History").into(), false);
        }
        for (i, (g, n, _)) in self.finder.options.iter().take(3).enumerate() {
            let label = clip_left(&group_filter_label(g), (area.width as usize / 3).saturating_sub(9).max(3));
            draw(2, KeyCode::Char((b'1' + i as u8) as char), format!("{} {} {n}", i + 1, label), filter.group.as_ref() == Some(g));
        }
        chips
    }
}

pub(super) fn draw_rows(f: &mut Frame, h: &History, page: &Page, area: Rect, bridge: u16, picked: &HashSet<&str>) -> Vec<Option<usize>> {
    let width = area.width as usize;
    let height = area.height as usize;
    if height == 0 || width == 0 {
        return vec![];
    }
    if page.rows.is_empty() {
        let msg = match h.error.as_deref().filter(|_| page.finder.mode != Mode::Recent) {
            Some(e) => e,
            None if !page.query.is_empty()
                || !page.filter.is_empty()
                || (page.finder.mode == Mode::History && page.finder.kind != Kind::All) =>
            {
                t!("没有匹配的会话 · 0 清除筛选", "No matches · 0 clears filters")
            }
            None if page.finder.mode == Mode::Recent => {
                t!("暂无访问记录 · 进入或回复会话后会显示在这里", "No visits yet. Open a session or reply to see it here.")
            }
            None if h.loading => t!("正在读取历史卡片…", "Loading History cards…"),
            _ => t!("暂无历史会话 · 在主列表按 d 移入历史", "History is empty. Press d in the main list to move a session here."),
        };
        f.render_widget(Paragraph::new(wrap_width(msg, width).into_iter().map(Line::from).collect::<Vec<_>>()).style(dim()), area);
        return vec![];
    }
    let now = paths::now();
    let detailed = !page.finder.compact && height >= 5;
    let row_h = 1 + usize::from(detailed);
    let sections = page.finder.mode == Mode::History && height >= 4;
    let bucket = |i: usize| section(page.time(&page.rows[i].card), now);
    // Walk back from the cursor using actual heights. Include a heading at the viewport edge.
    let mut start = page.at;
    let mut used = row_h + usize::from(sections);
    while start > 0 {
        let extra = row_h + usize::from(sections && bucket(start) != bucket(start - 1));
        if used + extra > height || (used > height / 2 && (page.rows.len() - page.at) * row_h >= height / 2) {
            break;
        }
        used += extra;
        start -= 1;
    }
    let visible = &page.rows[start..(start + height).min(page.rows.len())];
    let mut col = columns(&page.rows, visible, width, &h.agents);
    if detailed {
        col.group_w = 0;
    }
    let mut lines = Vec::new();
    for (i, e) in page.rows.iter().enumerate().skip(start) {
        let c = &e.card;
        let section = sections && (i == start || bucket(i) != bucket(i - 1));
        if lines.len() + row_h + usize::from(section) > height {
            break;
        }
        if section {
            let rect = Rect { y: area.y + lines.len() as u16, height: 1, ..area };
            f.render_widget(Paragraph::new(subheading(bucket(i), width)), rect);
            lines.push(None);
        }
        let selected = i == page.at;
        let ticked = picked.contains(c.id.as_str());
        let rect = Rect { y: area.y + lines.len() as u16, height: row_h as u16, ..area };
        if ticked && !selected {
            f.buffer_mut().set_style(rect, Style::new().bg(theme::pal().pick));
        }
        let row = page_row(e, i + 1, width, &col, h.agent_of(&c.tool), page, now, selected, ticked, h.indexing.contains(&c.id));
        let mut text = vec![row];
        if detailed {
            let snippet =
                [&c.first_prompt, &e.note, &c.last_reply, &c.dir].into_iter().find(|s| !s.trim().is_empty()).map_or("", String::as_str);
            let group = group_filter_label(&c.group);
            let group = clip_left(&group, (width / 3).max(4));
            let status = page.status_text(c);
            let account = if col.acct_w == 0 { format!(" @{}", account_label(&c.account)) } else { String::new() };
            let left = format!("  {group}{account}{status}  ");
            text.push(Line::from(vec![
                Span::styled(left.clone(), if selected { theme::accent() } else { dim() }),
                Span::styled(clip(&snippet.replace(['\r', '\n'], " "), width.saturating_sub(left.width())), dim()),
            ]));
        }
        f.render_widget(Paragraph::new(text), rect);
        if selected {
            draw_cursor_bridge(f, rect.y, area.x, bridge);
            if detailed {
                f.buffer_mut().set_style(Rect { y: rect.y + 1, height: 1, ..rect }, theme::raised());
            }
        }
        lines.extend(std::iter::repeat_n(Some(i), row_h));
    }
    lines
}
