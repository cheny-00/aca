use aca_core::agent::{ModelChoice, ModelOption};
use aca_core::{t, tr};
use ratatui::crossterm::event::KeyCode;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::overlay::kit::picked;
use crate::{kit, plugins, theme};

pub(crate) fn model_text(choice: Option<&ModelChoice>) -> String {
    let unset = t!("不指定", "unset");
    let Some(c) = choice else { return unset.into() };
    let model = if c.model.is_empty() { unset } else { &c.model };
    c.effort.as_ref().map_or_else(|| model.into(), |effort| format!("{model} · {effort}"))
}

pub(crate) struct ModelPicker {
    options: Vec<ModelOption>,
    cursor: usize,
    effort: Option<String>,
    allow_unset: bool,
    has_unset: bool,
    saved: Option<ModelChoice>,
    no_catalog: bool,
}

pub(crate) enum Action {
    Stay,
    Cancel,
    Pick(Option<ModelChoice>),
}

impl ModelPicker {
    pub(crate) fn new(
        mut options: Vec<ModelOption>,
        saved: Option<ModelChoice>,
        selected: Option<&ModelChoice>,
        allow_unset: bool,
    ) -> Self {
        let no_catalog = options.is_empty();
        for c in selected.into_iter().chain(saved.as_ref()).filter(|c| !c.model.is_empty()) {
            if !options.iter().any(|m| m.slug == c.model) {
                options.insert(
                    0,
                    ModelOption { slug: c.model.clone(), efforts: c.effort.iter().cloned().collect(), default_effort: c.effort.clone() },
                );
            }
        }
        let current = selected.or(saved.as_ref()).filter(|c| !c.model.is_empty());
        let has_unset = allow_unset || current.is_none() || saved.as_ref().is_none_or(|c| c.model.is_empty());
        let cursor = current.and_then(|c| options.iter().position(|m| m.slug == c.model)).unwrap_or(options.len());
        let effort = current.and_then(|c| c.effort.clone());
        Self { options, cursor, effort, allow_unset, has_unset, saved, no_catalog }
    }

    fn saved_row(&self) -> usize {
        self.saved.as_ref().and_then(|c| self.options.iter().position(|m| m.slug == c.model)).unwrap_or(self.options.len())
    }

    fn selected(&self) -> Option<ModelChoice> {
        self.options.get(self.cursor).map(|m| ModelChoice { model: m.slug.clone(), effort: self.effort.clone() })
    }

    pub(crate) fn unchanged(&self, choice: Option<&ModelChoice>) -> bool {
        self.saved.as_ref() == choice
            || (!self.allow_unset
                && self.saved.as_ref().zip(choice).is_some_and(|(saved, next)| {
                    saved.model == next.model
                        && saved.effort.is_none()
                        && self.options.get(self.saved_row()).is_some_and(|m| m.default_effort == next.effort)
                }))
    }

    pub(crate) fn key(&mut self, key: KeyCode) -> Action {
        match key {
            KeyCode::Esc => return Action::Cancel,
            KeyCode::Enter => return Action::Pick(self.selected()),
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Down | KeyCode::Char('j') => {
                let len = self.options.len() + usize::from(self.has_unset);
                let step = if matches!(key, KeyCode::Up | KeyCode::Char('k')) { len - 1 } else { 1 };
                self.cursor = (self.cursor + step) % len;
                let prior = self.effort.take();
                self.effort = self.options.get(self.cursor).and_then(|m| {
                    prior.filter(|e| m.efforts.contains(e)).or_else(|| {
                        if self.cursor == self.saved_row() {
                            self.saved.as_ref().and_then(|s| s.effort.clone())
                        } else {
                            m.default_effort.clone()
                        }
                    })
                });
            }
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Right | KeyCode::Char('l') if self.has_effort() => {
                let lower = matches!(key, KeyCode::Left | KeyCode::Char('h'));
                let m = &self.options[self.cursor];
                let next = self.effort_index().map_or(0, |i| if lower { i.saturating_sub(1) } else { (i + 1).min(m.efforts.len() - 1) });
                self.effort = Some(m.efforts[next].clone());
            }
            _ => {}
        }
        Action::Stay
    }

    fn effort_index(&self) -> Option<usize> {
        let m = self.options.get(self.cursor)?;
        let current = self.effort.as_ref().or(m.default_effort.as_ref())?;
        m.efforts.iter().position(|e| e == current)
    }

    pub(crate) fn has_effort(&self) -> bool {
        self.options.get(self.cursor).is_some_and(|m| m.efforts.len() >= 2)
    }

    pub(crate) fn height(&self) -> usize {
        self.options.len()
            + usize::from(self.has_unset)
            + usize::from(self.has_unset && !self.options.is_empty())
            + usize::from(self.no_catalog)
    }

    pub(crate) fn lines(&self, w: usize, h: usize) -> Vec<Line<'static>> {
        if h == 0 {
            return vec![];
        }
        let mut out = vec![];
        let mut h = h;
        if self.no_catalog && h >= 2 {
            let notice = if self.allow_unset {
                t!("暂无本地模型列表 · 先运行一次 codex 或按 p 手填", "no local model list yet · run codex once or press p")
            } else {
                t!("暂无本地模型列表 · 先运行一次 codex", "no local model list yet · run codex once")
            };
            let wrapped = kit::wrap_width(notice, w);
            let count = wrapped.len().min(h - 1);
            out.extend(wrapped.into_iter().take(count).map(|line| Line::styled(line, kit::dim())));
            h -= count;
        }
        let gap_at = self.options.len();
        let gap = usize::from(self.has_unset && gap_at > 0);
        let len = gap_at + usize::from(self.has_unset) + gap;
        let at = self.cursor + if self.cursor == gap_at { gap } else { 0 };
        let mut shown = h.min(len);
        let scroll = |rows| plugins::scroll(Some(at), len, rows);
        while shown > 1 {
            let top = scroll(shown);
            let markers = usize::from(top > 0) + usize::from(top + shown < len);
            if shown + markers <= h {
                break;
            }
            shown -= 1;
        }
        let top = scroll(shown);
        let above = top - if top > gap_at { gap } else { 0 };
        if above > 0 && h > shown {
            out.push(Line::styled(tr!("↑ 还有 {above} 个", "↑ {above} more"), kit::dim()));
            h -= 1;
        }
        let end = top + shown;
        for i in top..end {
            if gap > 0 && i == gap_at {
                out.push(Line::raw(""));
            } else {
                out.push(self.row(i.min(gap_at), w));
            }
        }
        let below = len - end - if end <= gap_at { gap } else { 0 };
        if below > 0 && h > shown {
            out.push(Line::styled(tr!("↓ 还有 {below} 个", "↓ {below} more"), kit::dim()));
        }
        out
    }

    fn row(&self, i: usize, w: usize) -> Line<'static> {
        let on = i == self.cursor;
        let saved = i == self.saved_row();
        let option = self.options.get(i);
        let slug = option
            .map(|m| m.slug.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| if self.allow_unset { t!("不指定", "unset") } else { t!("工具默认", "tool default") });
        let tag = if self.allow_unset { t!("当前", "current") } else { t!("默认", "default") };
        let e = if on {
            self.effort.as_deref().or(option.and_then(|m| m.default_effort.as_deref()))
        } else if saved {
            self.saved.as_ref().and_then(|c| c.effort.as_deref())
        } else {
            None
        };
        let arrows = on && self.has_effort();
        let e = e.unwrap_or(if arrows { "·" } else { "" });
        let suffix = if saved { tag.width() } else { 0 };
        let effort_w = 12.max(e.width() + 4);
        let slug_w = self.options.iter().map(|m| m.slug.width()).max().unwrap_or(0).max(14) + 3;
        let slug_w = slug_w.min(w.saturating_sub(2 + effort_w + suffix));
        let slug_w = if arrows || !e.is_empty() || saved { slug_w } else { w.saturating_sub(2) };
        let mut spans = vec![
            Span::styled(if on { "› " } else { "  " }, theme::accent()),
            Span::styled(kit::clip(slug, slug_w), if on { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() }),
        ];
        if arrows {
            let edge = |enabled| if enabled { theme::accent() } else { theme::faint() };
            let pos = self.effort_index();
            spans.extend([
                Span::styled("‹ ", edge(pos.is_some_and(|i| i > 0))),
                Span::styled(e.to_string(), theme::accent().add_modifier(Modifier::BOLD)),
                Span::styled(" ›", edge(pos != option.map(|m| m.efforts.len() - 1))),
                Span::raw(" ".repeat(effort_w.saturating_sub(e.width() + 4))),
            ]);
        } else if saved || !e.is_empty() {
            spans.push(Span::styled(format!("  {}", kit::clip(e, effort_w - 2)), kit::dim()));
        }
        if saved {
            spans.push(Span::styled(tag, kit::dim()));
        }
        picked(Line::from(spans), w, on)
    }

    pub(crate) fn footer(&self, w: usize, confirm: &str) -> Line<'static> {
        let effort = ("←→", t!("推理强度", "reasoning effort"));
        let mut keys = vec![("⏎", confirm)];
        if self.has_effort() {
            keys.push(effort);
        }
        kit::keys_line(&keys, vec![], w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aca_core::agent::claude_models;

    fn choice(model: &str, effort: Option<&str>) -> ModelChoice {
        ModelChoice { model: model.into(), effort: effort.map(String::from) }
    }

    #[test]
    fn picker_wraps_between_models_but_clamps_effort_and_inherits_it() {
        let mut p = ModelPicker::new(claude_models(), Some(choice("opus", Some("xhigh"))), None, true);
        p.key(KeyCode::Down);
        assert_eq!(p.selected(), Some(choice("sonnet", Some("xhigh"))));
        for _ in 0..2 {
            p.key(KeyCode::Right);
        }
        assert_eq!(p.selected(), Some(choice("sonnet", Some("max"))));
        p.key(KeyCode::Down);
        assert_eq!(p.selected(), Some(choice("haiku", None)));
        assert!(!p.has_effort());
        p.key(KeyCode::Down);
        assert!(matches!(p.key(KeyCode::Enter), Action::Pick(None)));
        assert!(!p.has_effort());
        p.key(KeyCode::Down);
        assert_eq!(p.selected(), Some(choice("fable", Some("high"))));
        for _ in 0..3 {
            p.key(KeyCode::Left);
        }
        assert_eq!(p.selected(), Some(choice("fable", Some("low"))));
        p.key(KeyCode::Up);
        assert!(p.selected().is_none());
    }

    #[test]
    fn custom_is_retained_and_the_saved_effort_is_visible_while_scrolling() {
        let options = (0..15).map(|i| ModelOption { slug: format!("model-{i}"), efforts: vec![], default_effort: None }).collect();
        let custom = choice("custom-slug", Some("xhigh"));
        let mut p = ModelPicker::new(options, Some(custom.clone()), None, true);
        assert_eq!(p.selected(), Some(custom));
        p.key(KeyCode::Down);
        let top = p.lines(46, 5).iter().map(Line::to_string).collect::<Vec<_>>();
        assert!(top[0].contains("custom-slug") && top[0].contains("xhigh") && top[0].contains(t!("当前", "current")));
        assert!(top.last().unwrap().starts_with('↓'));
        for _ in 0..7 {
            p.key(KeyCode::Down);
        }
        let middle = p.lines(46, 5).iter().map(Line::to_string).collect::<Vec<_>>();
        assert!(middle[0].starts_with('↑') && middle.last().unwrap().starts_with('↓'));
        assert!(middle.iter().any(|r| r.contains("› model-7")));
    }

    #[test]
    fn codex_with_no_local_catalog_can_keep_or_clear_a_custom_default() {
        let custom = choice("private-model", Some("high"));
        let mut p = ModelPicker::new(vec![], Some(custom.clone()), None, true);
        let text = p.lines(64, 9).iter().map(Line::to_string).collect::<Vec<_>>().join("\n");
        for label in ["codex", "private-model", t!("不指定", "unset"), t!("当前", "current")] {
            assert!(text.contains(label), "{text}");
        }
        assert!(p.unchanged(Some(&custom)));
        p.key(KeyCode::Down);
        assert!(matches!(p.key(KeyCode::Enter), Action::Pick(None)));
    }

    #[test]
    fn effort_only_choices_open_on_the_bottom_row_and_can_be_cleared() {
        let effort = choice("", Some("xhigh"));
        for (saved, selected, allow_unset) in
            [(effort.clone(), None, true), (effort.clone(), None, false), (choice("opus", Some("high")), Some(&effort), false)]
        {
            let options = claude_models();
            let mut p = ModelPicker::new(options.clone(), Some(saved), selected, allow_unset);
            assert_eq!(p.options, options);
            assert!(p.has_unset);
            assert_eq!(p.cursor, options.len());
            let lines = p.lines(64, 10);
            let label = if allow_unset { t!("不指定", "unset") } else { t!("工具默认", "tool default") };
            assert!(lines.last().unwrap().to_string().starts_with(&format!("› {label}")));
            assert_eq!(lines.iter().filter(|l| l.to_string().contains(label)).count(), 1);
            assert!(matches!(p.key(KeyCode::Enter), Action::Pick(None)));
            assert!(!p.unchanged(None));
            p.key(KeyCode::Down);
            assert_eq!(p.selected(), Some(choice("fable", Some("high"))));
        }
    }

    #[test]
    fn scroll_hints_count_selectable_rows_on_either_side_of_the_gap() {
        let mut p = ModelPicker::new(claude_models(), None, None, true);
        assert_eq!(p.lines(64, 2)[0].to_string(), t!("↑ 还有 4 个", "↑ 4 more"));
        p.key(KeyCode::Down);
        assert_eq!(p.lines(64, 3).last().unwrap().to_string(), t!("↓ 还有 3 个", "↓ 3 more"));
    }

    #[test]
    fn draft_can_return_to_an_implicit_default_effort() {
        let saved = choice("opus", None);
        let custom = choice("opus", Some("low"));
        let mut p = ModelPicker::new(claude_models(), Some(saved.clone()), Some(&custom), false);
        p.key(KeyCode::Left);
        assert_eq!(p.selected(), Some(custom));
        assert!(!p.unchanged(p.selected().as_ref()));
        p.key(KeyCode::Right);
        p.key(KeyCode::Right);
        assert_eq!(p.selected(), Some(choice("opus", Some("high"))));
        assert!(p.unchanged(p.selected().as_ref()));
    }
}
