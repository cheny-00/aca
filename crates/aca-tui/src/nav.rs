//! Shared navigation primitives: attention ranking, session/pin ordering, jump hints,
//! and the read-only list snapshot used by `aca ui -l --json`.

use std::cmp::Reverse;
use std::collections::HashMap;

use aca_core::status::{Row, State as CoreState};
use serde::Serialize;

use crate::data::{Session, State as UiState, hangs};
use crate::kit::group_label;
use crate::pins::Pins;
use crate::reads::Reads;

/// How much a session wants you, most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Attention {
    Ask,
    Error,
    Unread,
    Running,
    Idle,
    Stopped,
}

impl Attention {
    pub fn name(self) -> &'static str {
        match self {
            Attention::Ask => "ask",
            Attention::Error => "error",
            Attention::Unread => "unread",
            Attention::Running => "running",
            Attention::Idle => "idle",
            Attention::Stopped => "stopped",
        }
    }

    /// Maps an `aca-core` session state onto its attention bucket.
    pub fn of_core(state: CoreState) -> Self {
        match state {
            CoreState::Ask => Attention::Ask,
            CoreState::Error | CoreState::Unknown => Attention::Error,
            CoreState::Unread => Attention::Unread,
            CoreState::Running => Attention::Running,
            CoreState::Idle => Attention::Idle,
            CoreState::Exited | CoreState::Stopped => Attention::Stopped,
        }
    }

    /// Maps a TUI session state onto its attention bucket.
    pub(crate) fn of_ui(state: UiState) -> Self {
        match state {
            UiState::Ask => Attention::Ask,
            UiState::Error | UiState::Unavailable => Attention::Error,
            UiState::Unread => Attention::Unread,
            UiState::Running => Attention::Running,
            UiState::Idle => Attention::Idle,
            UiState::Exited | UiState::Stopped | UiState::Dead | UiState::Crashed => Attention::Stopped,
        }
    }
}

/// Attention level of a core row with legacy interface read marks layered on.
pub fn attention(r: &Row, reads: &Reads) -> Attention {
    Attention::of_core(crate::reads::core_state(r.state, &r.id, reads, r.active))
}

/// Sorts by [`Attention`], the most recently active first within each kind; ties keep the list's order.
pub fn by_attention(rows: &mut [Row], reads: &Reads) {
    rows.sort_by_key(|r| (attention(r, reads), std::cmp::Reverse(r.active)));
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionOrder {
    #[default]
    Recent,
    Manual,
}

/// The default list order. `aca ls` keeps the registry's order.
pub fn sort_sessions(v: &mut [Session]) {
    sort_sessions_by(v, SessionOrder::default());
}

/// Within each group the router leads, then siblings go by latest activity, breaking ties in registry order.
/// Compare whole paths so a session's windows and descendants move with it.
pub fn sort_sessions_by(v: &mut [Session], order: SessionOrder) {
    let place = |s: &Session| {
        let recent = (order == SessionOrder::Recent).then_some(Reverse(s.active_at));
        (s.slot.0, !s.router, recent, s.slot.1, s.slot.2)
    };
    let slots: HashMap<_, _> = v.iter().filter(|s| s.sub.is_none()).map(|s| (s.name.clone(), place(s))).collect();
    let hangs = hangs(v);
    v.sort_by_cached_key(|s| {
        // Walk from the flush-left one down to this family level by level; if a parent isn't in the list, start here.
        let mut path: Vec<_> = s.ancestors(&hangs).map_while(|p| Some((1, *slots.get(p)?, p.to_string(), (0, 0, 0)))).collect();
        path.reverse();
        // A window or subagent row sorts at its session's place (it isn't marked the router itself).
        let own = slots.get(s.family()).copied().unwrap_or_else(|| place(s));
        path.push((1, own, s.family().to_string(), (0, 0, 0)));
        // Windows and subagents come before this family's child sessions (first element smaller than the session step's).
        if let Some(x) = &s.sub {
            path.push((0, own, String::new(), (if s.subagent.is_some() { 1 } else { 2 }, x.win, x.pane)));
        }
        path
    });
}

/// Pin rank of a session: its own family's pin rank, or the nearest pinned ancestor's rank.
pub(crate) fn pin_rank(pins: &Pins, hangs: &HashMap<String, String>, s: &Session) -> Option<usize> {
    pins.rank(s.family()).or_else(|| s.ancestors(hangs).find_map(|p| pins.rank(p)))
}

/// Orders sessions into scratch-group (desk family first), pinned (in pin order), and regular buckets.
pub(crate) fn order_pinned(all: &mut [Session], pins: &Pins, hangs: &HashMap<String, String>, scratch: Option<&str>) {
    // The desk (with its windows and what it started itself) leads the scratch group's rows.
    let desk = all.iter().find(|s| s.desk && s.sub.is_none()).map(|s| s.name.clone());
    let of_desk = |s: &Session| desk.as_deref().is_some_and(|d| s.family() == d || s.ancestors(hangs).any(|p| p == d));
    all.sort_by_key(|s| match pin_rank(pins, hangs, s) {
        Some(r) => (1, r),
        None if !s.blank && scratch.is_some_and(|g| crate::groups::within(&s.group, g)) => (0, usize::from(!of_desk(s))),
        None => (2, 0),
    });
}

/// Hint letters for jump mode: home row without `a` (which returns to where the jump started).
pub(crate) const JUMP_CHARS: &str = "sdfjklewcmpgh";

/// Hints for `n` rows using Vimium's algorithm: single letters up to 13 rows, then prefix-free two-letter hints.
pub(crate) fn jump_hints(n: usize) -> Vec<String> {
    if n == 0 {
        return vec![];
    }
    let mut hints = vec![String::new()];
    let mut offset = 0;
    while hints.len() - offset < n || hints.len() == 1 {
        let h = hints[offset].clone();
        offset += 1;
        hints.extend(JUMP_CHARS.chars().map(|c| format!("{c}{h}")));
    }
    let mut r = hints[offset..offset + n].to_vec();
    r.sort();
    r.into_iter().map(|s| s.chars().rev().collect()).collect()
}

/// Fallback letter order for groups whose names have no free ASCII letter: home row first.
const GROUP_CHARS: &str = "sadfjklewcmpgh";

/// Assigns a stable uppercase jump letter to each group in order (last path segment first, then full name,
/// then `GROUP_CHARS`, then `a..=z`). Past 26 groups, remaining groups get `None`.
pub(crate) fn group_letters(groups: &[&str]) -> Vec<Option<char>> {
    let mut used: Vec<char> = vec![];
    groups
        .iter()
        .map(|g| {
            let name = group_label(g);
            let last = name.rsplit('/').next().unwrap_or(name);
            let free = |c: &char| c.is_ascii_lowercase() && !used.contains(c);
            let c = last
                .chars()
                .chain(name.chars())
                .map(|c| c.to_ascii_lowercase())
                .find(free)
                .or_else(|| GROUP_CHARS.chars().chain('a'..='z').find(free))?;
            used.push(c);
            Some(c.to_ascii_uppercase())
        })
        .collect()
}

/// Where the highlight can stop: a session (index in the visible list) or a group header (its first session's index).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Jump {
    Row(usize),
    Head(usize),
}

/// Section key: the pinned block is one section, and all other rows are grouped by group name.
pub(crate) fn section_key(s: &Session) -> (bool, &str) {
    (s.pinned, if s.pinned { "" } else { s.group.as_str() })
}

/// Jump targets ordered top to bottom as on screen: in sectioned mode, each unpinned group header precedes its rows.
pub(crate) fn jump_targets(view: &[&Session], sections: bool) -> Vec<Jump> {
    let mut v = vec![];
    let mut cur = None;
    for (pos, s) in view.iter().enumerate() {
        if sections && cur != Some(section_key(s)) {
            cur = Some(section_key(s));
            if !s.pinned {
                v.push(Jump::Head(pos));
            }
        }
        // An empty group has only its header.
        if !s.blank {
            v.push(Jump::Row(pos));
        }
    }
    v
}

pub(crate) enum HintMatch {
    /// Matches exactly one row.
    Hit(usize),
    /// Matches the prefix of at least one hint; wait for the next letter.
    Prefix,
    Miss,
}

pub(crate) fn match_hint(hints: &[String], typed: &str) -> HintMatch {
    let exact = hints.iter().position(|h| h == typed);
    match (exact, hints.iter().filter(|h| h.starts_with(typed)).count()) {
        (Some(p), 1) => HintMatch::Hit(p),
        (_, 0) => HintMatch::Miss,
        _ => HintMatch::Prefix,
    }
}

/// Read-only list snapshot returned by `aca ui -l --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ListSnapshot {
    pub selected: Option<String>,
    pub rows: Vec<ListRow>,
}

/// One row of [`ListSnapshot`], with its first-screen jump key, normalized attention state, host and backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ListRow {
    pub id: String,
    pub title: String,
    pub key: String,
    pub pin: bool,
    pub state: &'static str,
    pub host: String,
    pub backend: &'static str,
}

/// Projects a visible list view into a read-only JSON snapshot using the TUI's first-screen jump hints
/// (skipping group headers and empty-group placeholders).
pub(crate) fn list_snapshot(view: &[&Session], sectioned: bool, selected: Option<&str>) -> ListSnapshot {
    let positions: Vec<usize> = jump_targets(view, sectioned)
        .into_iter()
        .filter_map(|j| match j {
            Jump::Row(pos) => Some(pos),
            Jump::Head(_) => None,
        })
        .collect();
    let hints = jump_hints(positions.len());
    let rows: Vec<ListRow> = positions
        .into_iter()
        .zip(hints)
        .map(|(pos, key)| {
            let s = view[pos];
            ListRow {
                id: s.name.clone(),
                title: s.title.clone(),
                key,
                pin: s.pinned,
                state: if s.state == UiState::Unavailable { "unknown" } else { Attention::of_ui(s.state).name() },
                host: if s.host.is_empty() { "local".into() } else { s.host.clone() },
                backend: if s.state == UiState::Unavailable { "unknown" } else { s.backend.map_or("stopped", |k| k.as_str()) },
            }
        })
        .collect();
    let selected = selected.filter(|id| rows.iter().any(|r| r.id == *id)).map(str::to_string);
    ListSnapshot { selected, rows }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::blank_row;

    fn mk(id: &str, title: &str, group: &str, state: UiState, slot: (usize, i64, i64)) -> Session {
        Session {
            name: id.into(),
            tmux: format!("${id}"),
            title: title.into(),
            group: group.into(),
            state,
            deck_id: id.into(),
            pane: format!("%{id}"),
            slot,
            blank: false,
            ..blank_row(group, 0)
        }
    }

    #[test]
    fn attention_maps_every_core_and_ui_state() {
        assert_eq!(Attention::of_core(CoreState::Ask).name(), "ask");
        assert_eq!(Attention::of_core(CoreState::Error).name(), "error");
        assert_eq!(Attention::of_core(CoreState::Unread).name(), "unread");
        assert_eq!(Attention::of_core(CoreState::Running).name(), "running");
        assert_eq!(Attention::of_core(CoreState::Idle).name(), "idle");
        assert_eq!(Attention::of_core(CoreState::Exited).name(), "stopped");
        assert_eq!(Attention::of_core(CoreState::Stopped).name(), "stopped");

        assert_eq!(Attention::of_ui(UiState::Ask).name(), "ask");
        assert_eq!(Attention::of_ui(UiState::Error).name(), "error");
        assert_eq!(Attention::of_ui(UiState::Unread).name(), "unread");
        assert_eq!(Attention::of_ui(UiState::Running).name(), "running");
        assert_eq!(Attention::of_ui(UiState::Idle).name(), "idle");
        for st in [UiState::Exited, UiState::Stopped, UiState::Dead, UiState::Crashed] {
            assert_eq!(Attention::of_ui(st).name(), "stopped", "{st:?}");
        }
    }

    #[test]
    fn order_pinned_places_scratch_desk_then_pinned_in_pin_order_then_regular() {
        let reg = mk("reg", "Regular", "work", UiState::Idle, (1, 0, 10));
        let mut p2 = mk("p2", "Pin2", "work", UiState::Idle, (1, 1, 20));
        let mut p1 = mk("p1", "Pin1", "work", UiState::Idle, (1, 2, 30));
        let mut desk = mk("desk", "Desk", "tmp", UiState::Idle, (2, 1, 40));
        desk.router = true;
        desk.desk = true;
        let scratch_other = mk("tmp1", "Tmp1", "tmp", UiState::Idle, (2, 0, 5));
        let empty = blank_row("empty", 3);

        let mut pins = Pins::open(None);
        pins.toggle("p1").unwrap();
        pins.toggle("p2").unwrap();
        p1.pinned = true;
        p2.pinned = true;

        let mut all = vec![reg, p2, p1, scratch_other, desk, empty];
        sort_sessions(&mut all);
        let hangs = hangs(&all);
        order_pinned(&mut all, &pins, &hangs, Some("tmp"));

        let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["desk", "tmp1", "p1", "p2", "reg", "\u{3}empty"]);
    }

    #[test]
    fn list_snapshot_skips_group_headers_and_blank_rows_and_matches_jump_hints() {
        let mut pinned = mk("a", "ZuluDesk", "work", UiState::Idle, (0, 0, 1));
        pinned.pinned = true;
        let unread = mk("b", "AlphaDesk", "work", UiState::Unread, (0, 1, 2));
        let empty = blank_row("empty", 1);

        let view = [&pinned, &unread, &empty];
        let snap = list_snapshot(&view, true, Some("a"));
        assert_eq!(snap.selected.as_deref(), Some("a"));
        assert_eq!(snap.rows.len(), 2);
        assert_eq!(
            snap.rows,
            vec![
                ListRow {
                    id: "a".into(),
                    title: "ZuluDesk".into(),
                    key: "d".into(),
                    pin: true,
                    state: "idle",
                    host: "local".into(),
                    backend: "stopped",
                },
                ListRow {
                    id: "b".into(),
                    title: "AlphaDesk".into(),
                    key: "s".into(),
                    pin: false,
                    state: "unread",
                    host: "local".into(),
                    backend: "stopped",
                },
            ]
        );
        // Serialized shape matches the public JSON contract.
        let v = serde_json::to_value(&snap).unwrap();
        assert_eq!(v["selected"], "a");
        assert_eq!(
            v["rows"][0],
            serde_json::json!({ "id": "a", "title": "ZuluDesk", "key": "d", "pin": true, "state": "idle", "host": "local", "backend": "stopped" })
        );
        assert_eq!(
            v["rows"][1],
            serde_json::json!({ "id": "b", "title": "AlphaDesk", "key": "s", "pin": false, "state": "unread", "host": "local", "backend": "stopped" })
        );

        // Single filtered row uses jump_hints(1) == ["s"].
        let filtered = list_snapshot(&[&unread], true, Some("b"));
        assert_eq!(filtered.selected.as_deref(), Some("b"));
        assert_eq!(filtered.rows.len(), 1);
        assert_eq!(filtered.rows[0].key, "s");
    }

    #[test]
    fn list_snapshot_returns_null_selected_for_empty_or_blank_only_views() {
        let empty = blank_row("empty", 0);
        let snap_empty = list_snapshot(&[], true, None);
        assert_eq!(snap_empty, ListSnapshot { selected: None, rows: vec![] });
        assert_eq!(serde_json::to_value(&snap_empty).unwrap(), serde_json::json!({ "selected": null, "rows": [] }));

        // A blank empty-group placeholder is never reported as a selected session id.
        let snap_blank = list_snapshot(&[&empty], true, Some(empty.name.as_str()));
        assert_eq!(snap_blank, ListSnapshot { selected: None, rows: vec![] });
    }
}
