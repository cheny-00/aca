//! Rex host surface, backend adapter, and jump-key bridge.
//!
//! Ready to host future resident Rex TUI lifecycle and return-origin support without modifying generic TUI modules.

pub mod keys;

use std::collections::HashSet;

use aca_core::backend::{self, Kind, Pane};
use aca_core::{t, tr};

use crate::data::Session;
use crate::host::{BackendAdapter, DirectOpen, HiddenFilter, HostSurface, OpenOutcome, OpenRequest, filter_hidden_panes};

pub struct RexHost;
pub struct RexAdapter;

/// True when running directly inside a Rex terminal block (excluding nested tmux panes/popups).
pub fn in_rex_pane() -> bool {
    std::env::var_os("REX_BLOCK").is_some_and(|v| !v.is_empty()) && !super::tmux::in_tmux()
}

/// True when Rex is configured or the UI runs directly inside a Rex block on the default tmux backend.
pub fn is_active() -> bool {
    backend::current_kind() == Kind::Rex || (backend::current_kind() == Kind::Tmux && in_rex_pane())
}

impl HostSurface for RexHost {
    fn managed_backends(&self) -> &'static [Kind] {
        static REX: [Kind; 1] = [Kind::Rex];
        &REX
    }

    fn default_new_backend(&self) -> Kind {
        Kind::Rex
    }

    fn open_session(&self, req: &OpenRequest<'_>) -> OpenOutcome {
        super::plain::open_non_resident(req)
    }

    fn direct_open(&self, session: &Session) -> DirectOpen {
        super::plain::direct_attach(session)
    }
}

impl BackendAdapter for RexAdapter {
    fn kind(&self) -> Kind {
        Kind::Rex
    }

    fn filter_key(&self) -> char {
        'r'
    }

    fn filter_only_label(&self) -> &'static str {
        t!("仅 Rex", "Rex only")
    }

    fn unregistered_group_label(&self) -> &'static str {
        t!("其他 Rex 标签页", "Other Rex tabs")
    }

    fn hop_unsupported_msg(&self) -> &'static str {
        t!("Rex 会话不支持切换后端", "Rex sessions can't switch backends")
    }

    fn next_create_backend(&self) -> Kind {
        Kind::Tern
    }

    fn unregistered_row_identity(&self, pane: &Pane, own_title: &str) -> (String, String) {
        (pane.session.clone(), if own_title.is_empty() { pane.session.clone() } else { own_title.to_string() })
    }

    fn collect_panes(&self, hidden: Option<&HiddenFilter<'_>>) -> Result<(Vec<Pane>, HashSet<String>), String> {
        let world = backend::rex::read_world(true)?;
        let mut panes = backend::rex::panes_in(&world, &backend::rex::marks(), &backend::rex::alive);
        filter_hidden_panes(&mut panes, hidden);
        let attached =
            panes.iter().filter(|p| world.clients.iter().any(|c| c.session_ids.contains(&p.space))).map(|p| p.sid.clone()).collect();
        Ok((panes, attached))
    }

    fn remove_unregistered_note(&self) -> &'static str {
        t!("Rex 标签页:将直接关闭,无法撤销", "a Rex tab: closed for good, no undo")
    }

    fn close_pane(&self, pane: &str) -> Result<(), String> {
        backend::of(Kind::Rex).kill_pane(pane).map_err(|e| crate::create::first_line(e.as_bytes()))
    }

    fn close_unregistered(&self, key: &str) -> Result<(), String> {
        let b = backend::of(Kind::Rex);
        b.kill_session(&b.session_named(key)).map_err(|e| crate::create::first_line(e.as_bytes()))
    }

    fn adopt_target(&self, s: &Session) -> String {
        if s.sub.is_some() { s.pane.clone() } else { s.tmux.clone() }
    }

    fn adopt_rename_note(&self, title: &str) -> String {
        tr!("Rex 标签页名改为「{title}」", "Rex tab renamed to “{title}”")
    }

    fn fill_target(&self, target_sid: &str, focus_pane: Option<&str>, row_pane: Option<&str>, _reg_id: Option<&str>) -> Option<String> {
        focus_pane
            .filter(|p| !p.is_empty())
            .or(row_pane.filter(|p| !p.is_empty()))
            .map(str::to_owned)
            .or_else(|| (!target_sid.is_empty()).then(|| target_sid.to_owned()))
    }

    fn resolve_origin(&self, sessions: &[Session], target: &str) -> Option<usize> {
        sessions
            .iter()
            .position(|s| s.sub.is_none() && s.subagent.is_none() && !s.blank && s.backend == Some(Kind::Rex) && s.pane == target)
    }

    fn focus_marks_seen(&self) -> bool {
        true
    }

    fn annotate_jump_keys(&self, rows: &mut [serde_json::Value], panes: &[Pane]) {
        use aca_core::backend::rex::{self, keys};
        let held = keys::sessions_in(panes);
        for v in rows.iter_mut() {
            let id = v["id"].as_str().unwrap_or_default().to_string();
            v["key"] = serde_json::json!(held.get(&id).map(|c| c.to_string()).unwrap_or_default());
        }
        if let Some(w) = rex::last_world() {
            let _ = keys::relabel(&w);
        }
    }

    fn jump_by_key(&self, store: &aca_core::store::Store, cfg: &aca_core::config::Config, c: char) -> serde_json::Value {
        use aca_core::backend::rex::{self, keys};
        let world = rex::world();
        if c.is_ascii_lowercase() {
            let Some(id) = keys::sessions(&world).into_iter().find(|(_, k)| *k == c).map(|(id, _)| id) else {
                return serde_json::Value::Null;
            };
            let Ok(s) = store.get(&id) else { return serde_json::Value::Null };
            let panes = rex::panes_in(&world, &rex::marks(), &rex::alive);
            let Some(p) = backend::agent_pane(&panes, &id) else { return serde_json::Value::Null };
            let mut v = crate::jump::attach_json(store, cfg, &s, p);
            v["key"] = serde_json::json!(c.to_string());
            return v;
        }
        if !c.is_ascii_uppercase() {
            return serde_json::Value::Null;
        }
        let groups = if store.is_owner() {
            keys::relabel(&world).unwrap_or_else(|_| keys::groups(&world))
        } else {
            keys::groups(&world)
        };
        match keys::group_of(&world, &groups, c) {
            Some((group, held)) if store.can_see_group(&group).unwrap_or(false) => {
                serde_json::json!({ "key": c.to_string(), "group": group, "session": held, "window": "" })
            }
            _ => serde_json::Value::Null,
        }
    }
}
