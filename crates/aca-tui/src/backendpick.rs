//! Backend selection shared by session creation and migration.

use aca_core::backend::Kind;
use aca_core::i18n::Tr;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::{Line, Span};

use crate::overlay::kit::{button, dim, esc_hint, key_style, keys_line, modal_title, picked, spread};
use crate::{data, host, theme};

pub(crate) const CHOOSE: Tr = Tr::new("选择后端", "Choose backend");
pub(crate) const HINT: Tr = Tr::new("← 选择", "← choose");
pub(crate) const TARGET: Tr = Tr::new("选择目标后端", "Target backend");
pub(crate) const CURRENT: Tr = Tr::new("当前", "current");
pub(crate) const KEEP: Tr = Tr::new("保持不变", "keep current");
pub(crate) const SWITCH: Tr = Tr::new("切换", "switch");
pub(crate) const SELECT: Tr = Tr::new("选择", "select");
const DEFAULT: Tr = Tr::new("默认", "default");
const BACK: Tr = Tr::new("返回", "back");
const APPLY: Tr = Tr::new("⏎ 确定", "⏎ apply");

pub(crate) fn navigate(k: KeyEvent, selected: &mut Kind, choices: &[Kind]) -> bool {
    if !k.modifiers.is_empty() {
        return false;
    }
    *selected = match k.code {
        KeyCode::Up | KeyCode::Char('k') => host::step_backend(choices, *selected, true),
        KeyCode::Down | KeyCode::Char('j') => host::step_backend(choices, *selected, false),
        KeyCode::Char(c) => {
            let Some(&kind) = choices.iter().find(|&&kind| host::adapter(kind).filter_key() == c) else { return false };
            kind
        }
        _ => return false,
    };
    true
}

/// Only commit on Enter. Esc goes back to the draft with its previous choice intact.
pub(crate) fn create_key(cursor: &mut Option<Kind>, target: &mut Option<Kind>, k: KeyEvent) -> bool {
    let Some(selected) = cursor else {
        if k.code != KeyCode::Left || !k.modifiers.is_empty() {
            return false;
        }
        *cursor = Some(crate::create::resolved_backend(*target));
        return true;
    };
    match k.code {
        KeyCode::Esc => *cursor = None,
        KeyCode::Enter => {
            *target = (*selected != data::default_new_backend()).then_some(*selected);
            *cursor = None;
        }
        _ => {
            navigate(k, selected, host::create_backends(*selected));
        }
    }
    true
}

pub(crate) fn rows(choices: &[Kind], selected: Kind, marked: Option<Kind>, label: &'static str, w: usize) -> Vec<Line<'static>> {
    choices
        .iter()
        .map(|&kind| {
            let on = kind == selected;
            let key = host::adapter(kind).filter_key();
            let left = vec![
                Span::styled(if on { "› " } else { "  " }, theme::accent()),
                Span::styled(format!("{key}  "), key_style()),
                Span::raw(kind.as_str()),
            ];
            let right = if Some(kind) == marked { vec![Span::styled(label, dim())] } else { vec![] };
            picked(spread(left, right, w), w, on)
        })
        .collect()
}

pub(crate) fn create_lines(selected: Kind, w: usize) -> Vec<Line<'static>> {
    let mut out = vec![modal_title(CHOOSE.get(), theme::accent(), esc_hint(BACK.get()), w), Line::raw("")];
    out.extend(rows(host::create_backends(selected), selected, Some(data::default_new_backend()), DEFAULT.get(), w));
    out.push(Line::raw(""));
    out.push(keys_line(&[("↑↓", SELECT.get())], vec![button(APPLY.get(), theme::pal().accent)], w));
    out
}
