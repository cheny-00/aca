//! Tern host surface, backend adapter, resident-home lifecycle, and `aca tern` plugin bridge.

mod bridge;
pub mod cli;

use std::collections::HashSet;
use std::thread;

use aca_core::backend::{self, Kind, Pane};
use aca_core::config::Config;
use aca_core::store::Store;
use aca_core::{paths, proc, t, tr};

use crate::data::Session;
use crate::host::control::{ControlServer, EndpointKey};
use crate::host::{
    BackendAdapter, DirectOpen, HiddenFilter, HomeGuard, HostSurface, OpenEffects, OpenOutcome, OpenRequest, ReturnOrigin,
    filter_hidden_panes, is_resident,
};

pub struct TernHost;
pub struct TernAdapter;

/// True when running directly inside a Tern terminal pane (excluding nested tmux panes/popups).
pub fn in_tern_pane() -> bool {
    std::env::var_os("TERN_PANE").is_some_and(|v| !v.is_empty()) && !super::tmux::in_tmux() && !crate::data::in_popup()
}

/// True when Tern should be managed alongside tmux: either Tern is configured, or the UI runs inside a Tern pane
/// while using the default tmux backend.
pub fn is_active() -> bool {
    backend::current_kind() == Kind::Tern || (backend::current_kind() == Kind::Tmux && in_tern_pane())
}

fn endpoint_key() -> EndpointKey {
    EndpointKey::new(Kind::Tern, backend::tern::server().as_deref(), backend::tern::window())
}

fn endpoint() -> std::io::Result<EndpointKey> {
    // Resolve the same canonical state root as later clients even on a fresh ACA_HOME.
    std::fs::create_dir_all(paths::state_dir())?;
    Ok(endpoint_key())
}

fn register_home(pane: &str) -> std::io::Result<Option<ControlServer>> {
    let key = endpoint()?;
    ControlServer::bind(&key, pane, |instance| {
        let path = backend::tern::tui_home_path_for(key.server.as_deref(), key.surface.as_deref());
        let record = backend::tern::TuiHome {
            v: 1,
            instance: instance.into(),
            phase: "ready".into(),
            pid: std::process::id(),
            pane: pane.into(),
            window: key.surface.clone().unwrap_or_default(),
            server: key.server.clone(),
            ts: paths::now(),
        };
        paths::write_private(&path, &serde_json::to_string(&record)?)?;
        Ok(path)
    })
}

/// Tern block ids currently running an interactive tmux client on the active Tern daemon.
/// Unregistered Tern tabs hosting a tmux viewer are hidden from the list because their tmux sessions are listed directly.
fn viewer_blocks() -> HashSet<String> {
    let ours = backend::tern::server();
    let mut out = HashSet::new();
    for (pid, _tty) in backend::tmux::client_pids() {
        let Some(im) = proc::image(pid) else { continue };
        let Some(block) = im.var("TERN_PANE").filter(|b| !b.is_empty()) else { continue };
        let im_server = im.var("TERN_DAEMON_SOCKET").filter(|v| !v.is_empty());
        let server_ok = match (im_server, ours.as_deref()) {
            (Some(a), Some(b)) => a == b || paths::real(a) == paths::real(b),
            (None, None) => true,
            _ => false,
        };
        if server_ok {
            out.insert(block.to_string());
        }
    }
    out
}

/// Filters unregistered Tern panes that should not appear as standalone rows: detached plugin overlays,
/// the TUI's own pane, and live tmux-viewer blocks.
fn filter_unregistered(panes: &mut Vec<Pane>, self_pane: Option<&str>, viewers: &HashSet<String>) {
    panes.retain(|p| {
        if !p.id.is_empty() {
            return true;
        }
        if p.sid.starts_with("alone:") {
            return false;
        }
        if self_pane == Some(p.pane.as_str()) {
            return false;
        }
        if viewers.contains(&p.pane) {
            return false;
        }
        true
    });
}

impl HostSurface for TernHost {
    fn managed_backends(&self) -> &'static [Kind] {
        static BOTH: [Kind; 2] = [Kind::Tern, Kind::Tmux];
        &BOTH
    }

    fn default_new_backend(&self) -> Kind {
        Kind::Tern
    }

    fn displays(&self, kind: Kind) -> bool {
        kind == Kind::Tern || (kind == Kind::Tmux && is_resident())
    }

    fn control_endpoint(&self) -> Option<EndpointKey> {
        Some(endpoint_key())
    }

    fn enter_home(&self, temporary: bool) -> HomeGuard {
        let pane = (!temporary && in_tern_pane()).then(|| std::env::var("TERN_PANE").ok().filter(|v| !v.is_empty())).flatten();
        let Some(pane) = pane else { return HomeGuard::non_resident() };
        match register_home(&pane) {
            Ok(Some(server)) => HomeGuard::resident(server),
            Ok(None) => HomeGuard::non_resident(),
            Err(e) => {
                eprintln!("{}", tr!("无法登记常驻界面:{e}", "couldn't register resident TUI: {e}"));
                HomeGuard::non_resident()
            }
        }
    }

    fn take_return_origin(&self) -> Option<ReturnOrigin> {
        if !is_resident() {
            return None;
        }
        backend::tern::take_tui_origin().map(|target| ReturnOrigin { kind: Kind::Tern, target })
    }

    fn open_session(&self, req: &OpenRequest<'_>) -> OpenOutcome {
        if !is_resident() {
            return super::plain::open_non_resident(req);
        }
        // Resident Tern mode: never suspend or exit `aca-tui` on Enter; focus the target Tern tab directly or show
        // a tmux session through a Tern tmux viewer tab so Ctrl+Q always returns to this running TUI.
        let mut effects = OpenEffects::default();
        let target_backend = req.target_backend.unwrap_or(Kind::Tmux);
        if let Some((key, text)) = req.fill {
            let dst = super::adapter(target_backend).fill_target(req.target, req.focus, req.row_pane, req.reg_id);
            if let Some(dst) = dst.filter(|d| !d.is_empty())
                && crate::data::paste_into_on(target_backend, &dst, text).is_ok()
            {
                effects.filled_key = Some(key.to_string());
            }
        }
        match target_backend {
            Kind::Tern => {
                if let Some(id) = req.reg_id {
                    match cli::show_here_in_tern(id) {
                        Ok(_) => {
                            effects.confirmed_id = Some(id.to_string());
                            if !aca_core::runtime::try_load(id).is_ok_and(|r| r.is_migrated()) {
                                effects.mark_seen = true;
                            }
                        }
                        Err(e) => effects.flash = Some(tr!("无法进入:{e}", "can't go in: {e}")),
                    }
                } else {
                    let pane = req
                        .focus
                        .filter(|p| !p.is_empty())
                        .or(req.row_pane.filter(|p| !p.is_empty()))
                        .unwrap_or_default();
                    if pane.is_empty() {
                        effects.flash = Some(t!("无法进入:会话可能刚结束", "can't go in: the session may have just ended").into());
                    } else if let Err(e) = backend::of(Kind::Tern).try_focus(pane) {
                        effects.flash = Some(tr!("无法进入:{e}", "can't go in: {e}"));
                    } else {
                        effects.mark_seen = true;
                    }
                }
            }
            _ => {
                backend::of(Kind::Tmux).ensure_keys(&aca_core::plugin::hotkey_binds);
                if let Some(id) = req.reg_id {
                    match cli::show_tmux_in_tern(id, "") {
                        Ok(_) => {
                            effects.confirmed_id = Some(id.to_string());
                            if !aca_core::runtime::try_load(id).is_ok_and(|r| r.is_migrated()) {
                                effects.mark_seen = true;
                            }
                        }
                        Err(e) => effects.flash = Some(tr!("无法进入:{e}", "can't go in: {e}")),
                    }
                } else if req.target.is_empty() {
                    effects.flash = Some(t!("无法进入:会话可能刚结束", "can't go in: the session may have just ended").into());
                } else {
                    match cli::show_unregistered_tmux_in_tern(req.target, req.focus, "") {
                        Ok(_) => effects.mark_seen = true,
                        Err(e) => effects.flash = Some(tr!("无法进入:{e}", "can't go in: {e}")),
                    }
                }
            }
        }
        OpenOutcome::Stayed { effects, refresh: true }
    }

    fn direct_open(&self, session: &Session) -> DirectOpen {
        if session.backend == Some(Kind::Tern) {
            let res = if !session.deck_id.is_empty() {
                cli::show_here_in_tern(&session.deck_id).map(drop)
            } else {
                backend::of(Kind::Tern).try_focus(&session.pane)
            };
            return if res.is_ok() { DirectOpen::Handled } else { DirectOpen::Fallback };
        }
        if in_tern_pane() {
            let res = if !session.deck_id.is_empty() {
                cli::show_tmux_in_tern(&session.deck_id, "").map(drop)
            } else {
                cli::show_unregistered_tmux_in_tern(&session.tmux, (!session.pane.is_empty()).then_some(session.pane.as_str()), "").map(drop)
            };
            return if res.is_ok() { DirectOpen::Handled } else { DirectOpen::Fallback };
        }
        super::plain::direct_attach(session)
    }
}

impl BackendAdapter for TernAdapter {
    fn kind(&self) -> Kind {
        Kind::Tern
    }

    fn filter_key(&self) -> char {
        't'
    }

    fn filter_always_listed(&self) -> bool {
        true
    }

    fn filter_only_label(&self) -> &'static str {
        t!("仅 Tern", "Tern only")
    }

    fn accent_badge(&self) -> bool {
        true
    }

    fn unregistered_group_label(&self) -> &'static str {
        t!("其他标签页", "Other tabs")
    }

    fn parse_unregistered_key<'a>(&self, key: &'a str) -> Option<&'a str> {
        key.strip_prefix("tern:")
    }

    fn owns_key(&self, key: &str) -> bool {
        key.starts_with("tern:")
    }

    fn owns_pane(&self, pane: &str) -> bool {
        !pane.is_empty() && pane.chars().all(|c| c.is_ascii_digit())
    }

    fn unregistered_row_identity(&self, pane: &Pane, own_title: &str) -> (String, String) {
        let title = if !own_title.is_empty() {
            own_title.to_string()
        } else if !pane.session.is_empty() {
            pane.session.clone()
        } else if !pane.cmd.is_empty() {
            aca_core::agent::by_comm(&pane.cmd).map_or_else(|| pane.cmd.clone(), String::from)
        } else {
            format!("Tern #{}", pane.pane)
        };
        (format!("tern:{}", pane.pane), title)
    }

    fn tracks_attached(&self) -> bool {
        false
    }

    fn inventory_server(&self) -> Result<Option<String>, String> {
        Ok(backend::tern::server())
    }

    fn collect_panes(&self, hidden: Option<&HiddenFilter<'_>>) -> Result<(Vec<Pane>, HashSet<String>), String> {
        let self_pane = std::env::var("TERN_PANE").ok().filter(|v| !v.is_empty());
        let (world, viewers) = thread::scope(|s| {
            let p = s.spawn(backend::tern::try_world);
            let v = s.spawn(viewer_blocks);
            (p.join().unwrap(), v.join().unwrap_or_default())
        });
        let mut panes = backend::tern::panes_in(&world?, &backend::tern::marks(), &backend::tern::alive);
        filter_hidden_panes(&mut panes, hidden);
        filter_unregistered(&mut panes, self_pane.as_deref(), &viewers);
        Ok((panes, HashSet::new()))
    }

    fn lazy_screen_capture(&self) -> bool {
        true
    }

    fn can_rename_unregistered(&self) -> bool {
        true
    }

    fn rename_unregistered(&self, key: &str, to: &str) -> Result<(), String> {
        let block = self.parse_unregistered_key(key).ok_or_else(|| tr!("无效的 Tern 标签页:{key}", "invalid Tern tab: {key}"))?;
        backend::of(Kind::Tern).rename_pane(block, to)
    }

    fn park_unregistered_blocked(&self) -> Option<&'static str> {
        Some(t!("Tern 标签页请用 d 关闭", "use d to close a Tern tab"))
    }

    fn stop_closes_dead_pane(&self) -> bool {
        true
    }

    fn remove_unregistered_note(&self) -> &'static str {
        t!("Tern 标签页:将直接关闭,无法撤销", "a Tern tab: closed for good, no undo")
    }

    fn close_pane(&self, pane: &str) -> Result<(), String> {
        backend::of(Kind::Tern).kill_pane(pane).map_err(|e| crate::create::first_line(e.as_bytes()))
    }

    fn close_unregistered(&self, key: &str) -> Result<(), String> {
        let block = self.parse_unregistered_key(key).ok_or_else(|| tr!("无效的 Tern 标签页:{key}", "invalid Tern tab: {key}"))?;
        self.close_pane(block)
    }

    fn adopt_target(&self, s: &Session) -> String {
        format!("tern:{}", s.pane)
    }

    fn adopt_plan(&self, store: &Store, cfg: &Config, target: &str) -> Option<Result<aca_core::adopt::Plan, String>> {
        let block = self.parse_unregistered_key(target)?;
        Some(aca_core::adopt::plan_on(store, cfg, Kind::Tern, block, &aca_core::adopt::Opts::default()))
    }

    fn adopt_rename_note(&self, title: &str) -> String {
        tr!("Tern 标签页名改为「{title}」", "Tern tab renamed to “{title}”")
    }

    fn fill_target(&self, _target_sid: &str, focus_pane: Option<&str>, row_pane: Option<&str>, reg_id: Option<&str>) -> Option<String> {
        focus_pane
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .or_else(|| row_pane.filter(|p| !p.is_empty()).map(str::to_owned))
            .or_else(|| reg_id.and_then(|id| aca_core::session::locate_live(id).ok().flatten()).map(|(_, p)| p.pane))
    }

    fn resolve_origin(&self, sessions: &[Session], block: &str) -> Option<usize> {
        sessions
            .iter()
            .position(|s| s.sub.is_none() && s.subagent.is_none() && !s.blank && s.backend == Some(Kind::Tern) && s.pane == block)
            .or_else(|| {
                sessions
                    .iter()
                    .position(|s| s.subagent.is_none() && !s.blank && s.backend == Some(Kind::Tern) && s.pane == block)
            })
            .or_else(|| {
                let (sid, pane) = cli::tmux_session_in_tern_block(block)?;
                sessions
                    .iter()
                    .position(|s| {
                        s.sub.is_none()
                            && s.subagent.is_none()
                            && !s.blank
                            && s.backend == Some(Kind::Tmux)
                            && !pane.is_empty()
                            && s.pane == pane
                    })
                    .or_else(|| {
                        sessions.iter().position(|s| {
                            s.sub.is_none() && s.subagent.is_none() && !s.blank && s.backend == Some(Kind::Tmux) && s.tmux == sid
                        })
                    })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_tern_unregistered_drops_self_alone_and_tmux_viewers_but_keeps_registered_and_regular_tabs() {
        let mut panes = vec![
            Pane { id: "reg1".into(), sid: "tab:1".into(), pane: "10".into(), ..Default::default() },
            Pane { id: String::new(), sid: "tab:2".into(), pane: "11".into(), ..Default::default() },
            Pane { id: String::new(), sid: "alone:12".into(), pane: "12".into(), ..Default::default() },
            Pane { id: String::new(), sid: "tab:3".into(), pane: "13".into(), ..Default::default() },
            Pane { id: String::new(), sid: "tab:4".into(), pane: "14".into(), ..Default::default() },
        ];
        let viewers: HashSet<String> = ["14".into()].into();
        filter_unregistered(&mut panes, Some("13"), &viewers);
        let kept_panes: Vec<&str> = panes.iter().map(|p| p.pane.as_str()).collect();
        assert_eq!(kept_panes, ["10", "11"]);
    }
}
