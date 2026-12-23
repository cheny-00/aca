//! Rex host surface, backend adapter, and jump-key bridge.
//!
//! Only the dedicated overview is resident. Ordinary invocations keep their CLI semantics.

mod home;
mod viewer;
pub(super) use home::open_external;
pub mod keys;
pub use home::command;

use std::collections::HashSet;

use aca_core::backend::{self, Kind, Pane, rex::RexClient};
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

    fn displays(&self, kind: Kind) -> bool {
        kind == Kind::Rex || (kind == Kind::Tmux && super::is_resident())
    }

    fn control_endpoint(&self) -> Option<super::control::EndpointKey> {
        Some(home::endpoint())
    }

    fn enter_home(&self, temporary: bool) -> super::HomeGuard {
        home::enter(temporary)
    }

    fn opened_by_key(&self) -> bool {
        super::is_resident()
    }

    fn open_session(&self, req: &OpenRequest<'_>) -> OpenOutcome {
        if !super::is_resident() {
            return super::plain::open_non_resident(req);
        }
        let mut effects = super::OpenEffects::default();
        let result = match (req.target_backend, req.reg_id) {
            (Some(Kind::Tmux), Some(id)) => viewer::open_tmux(req, id, &mut effects),
            _ => home::open(req, &mut effects),
        };
        if let Err(e) = result {
            effects.flash = Some(e);
        }
        OpenOutcome::Stayed { effects, refresh: true }
    }

    fn direct_open(&self, session: &Session) -> DirectOpen {
        if session.backend == Some(Kind::Tmux) {
            return DirectOpen::Fallback;
        }
        super::plain::direct_attach(session)
    }
}

fn attached_elsewhere<'a>(clients: &'a [RexClient], viewer: Option<&str>, here: Option<&str>) -> HashSet<&'a str> {
    let online = clients.iter().filter(|c| c.connection_state == "connected");
    // Before Ctrl+Q registers the viewer, only a unique client on our own session identifies us.
    let viewer = viewer.or_else(|| {
        let here = here?;
        let mut local = online.clone().filter(|c| c.session_ids.iter().any(|s| s == here));
        let first = local.next()?;
        local.next().is_none().then_some(first.client_id.as_str())
    });
    online.filter(|c| Some(c.client_id.as_str()) != viewer).flat_map(|c| c.session_ids.iter().map(String::as_str)).collect()
}

impl BackendAdapter for RexAdapter {
    fn pane_env_vars(&self) -> &'static [&'static str] {
        &["REX_BLOCK", "ACA_REX_RESIDENT"]
    }

    fn lazy_screen_capture(&self) -> bool {
        true
    }

    fn preserve_origin_view(&self) -> bool {
        true
    }

    fn owns_pane(&self, pane: &str) -> bool {
        pane.starts_with("block:")
    }

    fn owns_key(&self, key: &str) -> bool {
        key.starts_with("window:")
    }

    fn parse_unregistered_key<'a>(&self, key: &'a str) -> Option<&'a str> {
        self.owns_pane(key).then_some(key)
    }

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
        t!("其他 Rex 窗格", "Other Rex blocks")
    }

    fn unregistered_row_identity(&self, pane: &Pane, own_title: &str) -> (String, String) {
        // Window labels may be empty, duplicated or renamed between selection and confirmation.
        let title = [own_title, &pane.session, &pane.cmd].into_iter().find(|s| !s.trim().is_empty()).unwrap_or("Shell");
        (pane.pane.clone(), title.to_owned())
    }

    fn inventory_server(&self) -> Result<Option<String>, String> {
        backend::rex::manage::endpoint()
    }

    fn collect_panes(&self, hidden: Option<&HiddenFilter<'_>>) -> Result<(Vec<Pane>, HashSet<String>), String> {
        let world = backend::rex::read_world(true)?;
        let mut panes = backend::rex::panes_in(&world, &backend::rex::marks(), &backend::rex::alive);
        let block = std::env::var("REX_BLOCK").ok().filter(|_| in_rex_pane() && super::current().displays(Kind::Rex));
        let here = block.as_ref().and_then(|b| panes.iter().find(|p| p.pane == *b)).map(|p| p.space.as_str());
        let home = block.filter(|_| super::is_resident());
        let viewer = home.as_ref().and_then(|_| home::source().ok()).map(|(client, _)| client);
        let elsewhere = attached_elsewhere(&world.clients, viewer.as_deref(), here);
        if let Some(home) = home {
            panes.retain(|p| p.pane != home);
        }
        if let Some(viewer) = viewer::recorded() {
            panes.retain(|p| !p.id.is_empty() || p.pane != viewer);
        }
        filter_hidden_panes(&mut panes, hidden);
        let attached = panes.iter().filter(|p| elsewhere.contains(p.space.as_str())).map(|p| p.sid.clone()).collect();
        Ok((panes, attached))
    }

    fn closes_single_block(&self) -> bool {
        true
    }

    fn stop_closes_dead_pane(&self) -> bool {
        true
    }

    fn remove_unregistered_note(&self) -> &'static str {
        t!("只关闭此 Rex 窗格，无法撤销", "Close only this Rex block. This cannot be undone.")
    }

    fn close_pane(&self, pane: &str) -> Result<(), String> {
        backend::rex::manage::close_block(pane).map_err(|e| crate::create::first_line(e.as_bytes()))
    }

    fn close_unregistered(&self, key: &str) -> Result<(), String> {
        self.close_pane(key)
    }

    fn adopt_target(&self, s: &Session) -> String {
        s.pane.clone()
    }

    fn adopt_plan(
        &self,
        store: &aca_core::store::Store,
        cfg: &aca_core::config::Config,
        target: &str,
    ) -> Option<Result<aca_core::adopt::Plan, String>> {
        let block = self.parse_unregistered_key(target)?;
        Some(aca_core::adopt::plan_on(store, cfg, Kind::Rex, block, &Default::default()))
    }

    fn adopt_rename_note(&self, title: &str) -> String {
        tr!("ACA 中显示为「{title}」，保留原窗格", "shown as “{title}” in ACA, keeping the original block")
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
        let groups = if store.is_owner() { keys::relabel(&world).unwrap_or_else(|_| keys::groups(&world)) } else { keys::groups(&world) };
        match keys::group_of(&world, &groups, c) {
            Some((group, held)) if store.can_see_group(&group).unwrap_or(false) => {
                serde_json::json!({ "key": c.to_string(), "group": group, "session": held, "window": "" })
            }
            _ => serde_json::Value::Null,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_elsewhere_excludes_this_app_and_lost_connections() {
        let mut clients = vec![
            RexClient { client_id: "mac".into(), connection_state: "connected".into(), session_ids: vec!["home".into(), "work".into()] },
            RexClient { client_id: "phone".into(), connection_state: "lost".into(), session_ids: vec!["work".into()] },
        ];
        assert!(attached_elsewhere(&clients, Some("mac"), None).is_empty());
        assert!(attached_elsewhere(&clients, None, Some("home")).is_empty());
        // A Tern or tmux overview has no local Rex client.
        assert_eq!(attached_elsewhere(&clients, None, None), HashSet::from(["home", "work"]));
        clients[1].connection_state = "connected".into();
        assert_eq!(attached_elsewhere(&clients, Some("mac"), Some("home")), HashSet::from(["work"]));
        clients[1].session_ids = vec!["home".into()];
        assert_eq!(attached_elsewhere(&clients, Some("mac"), Some("home")), HashSet::from(["home"]));
        assert_eq!(attached_elsewhere(&clients, None, Some("home")), HashSet::from(["home", "work"]));
    }

    #[test]
    fn unregistered_rows_keep_their_block_id_even_with_duplicate_titles() {
        for block in ["block:first", "block:second"] {
            let p = Pane { sid: "window:1".into(), pane: block.into(), session: "same".into(), ..Pane::default() };
            let (key, title) = RexAdapter.unregistered_row_identity(&p, "");
            assert_eq!(title, "same");
            assert_eq!(key, block);
            assert_eq!(crate::host::adapter_for_key(&key).kind(), Kind::Rex);
            assert_eq!(crate::host::unregistered_pane_from_key(&key), Some(block));
        }
    }
}
