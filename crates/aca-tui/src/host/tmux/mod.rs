//! tmux host surface, backend adapter, status bar, and tmux.conf management.

pub mod bar;
pub mod conf;

use std::collections::HashSet;
use std::io::Write;
use std::process::{Command, Stdio};

use aca_core::backend::{self, Here, Kind, Pane};
use aca_core::{t, tr};

use crate::data::Session;
use crate::host::{
    BackendAdapter, DirectOpen, DisplayReceipt, HiddenFilter, HostSurface, OpenEffects, OpenOutcome, OpenRequest, ReceiptOutcome,
    filter_hidden_panes,
};

pub struct TmuxHost;
pub struct TmuxAdapter;

/// True when this process runs inside any tmux pane or popup (`$TMUX` is set and non-empty).
pub fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some_and(|v| !v.is_empty())
}

/// True when `aca-tui` is running inside a tmux pane or popup on the tmux backend.
pub fn is_active() -> bool {
    backend::current_kind() == Kind::Tmux && backend::of(Kind::Tmux).here() != Here::Outside
}

/// Strips tmux's `prefix ` marker from a hotkey spec (`prefix b` -> `Some("b")`).
pub fn strip_prefix_key(key: &str) -> Option<&str> {
    key.strip_prefix(backend::tmux::PREFIX_KEY)
}

/// Current tmux prefix key (`C-b`, `C-a`, etc.).
pub fn key_prefix() -> String {
    backend::tmux::prefix()
}

/// Copies `text` through tmux (`tmux load-buffer -w`) when `$TMUX` is set.
pub fn copy_clipboard(text: &str, remote: bool) -> Option<Result<&'static str, String>> {
    std::env::var_os("TMUX")?;
    let res = (|| -> Result<&'static str, String> {
        pipe(backend::tmux::yours().args(["load-buffer", "-w", "-"]), text)?;
        if !remote {
            let _ = pipe(&mut Command::new("pbcopy"), text);
        }
        Ok("tmux")
    })();
    Some(res)
}

fn pipe(cmd: &mut Command, text: &str) -> Result<(), String> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    child.stdin.take().unwrap().write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    let st = child.wait().map_err(|e| e.to_string())?;
    st.success().then_some(()).ok_or_else(|| tr!("退出码 {st}", "{st}"))
}

/// tmux-specific CLI commands (`aca tmux-status`, `aca next`, `aca tmux`).
pub fn command(name: &str, args: &[String]) -> Option<i32> {
    Some(match name {
        "tmux-status" => bar::run(args),
        "next" => bar::next(args),
        "tmux" => conf::run(args),
        _ => return None,
    })
}

/// Local tmux viewport receipt captured before switching or attaching and confirmed only on verified display.
pub(crate) struct TmuxReceipt {
    view: backend::route::Viewport,
    receipt: aca_core::marks::Receipt,
    id: String,
    sid: String,
    pane: String,
}

/// Captures a read-only tmux receipt before switching or attaching for a registered session's live agent pane.
///
/// When `direct_pane` is true (in-tmux switch without a prior `focus_pane`), probes `focus` directly instead of assuming
/// the session's active window already points at that pane.
pub(crate) fn begin_receipt(
    reg_id: Option<&str>,
    target: &str,
    focus: Option<&str>,
    direct_pane: bool,
) -> Option<Result<TmuxReceipt, String>> {
    let b = backend::of(Kind::Tmux);
    if target.is_empty() {
        return None;
    }
    let id = reg_id?;
    let focus = focus.filter(|p| !p.is_empty());
    let probe = match focus {
        Some(fp) if direct_pane => fp.to_owned(),
        _ => b.session_pane(target),
    };
    let pane = b.pane(&probe).ok()?;
    if pane.dead || !pane.agent || pane.id != id || pane.sid != target || focus.is_some_and(|fp| pane.pane != fp) {
        return None;
    }
    let (server, mut view) = if direct_pane {
        let (server, client) = backend::tmux::switch_origin(crate::data::client()).ok()?;
        (Some(server), backend::route::Viewport::new(&client.name))
    } else {
        (b.server(), backend::route::Viewport::new("ui"))
    };
    let loc = backend::route::Location {
        session: backend::route::SessionRef { host: "local", id },
        kind: Kind::Tmux,
        server: server.as_deref(),
        pane: &pane.pane,
    };
    Some(
        aca_core::marks::request(&mut view, loc)
            .map(|receipt| TmuxReceipt { view, receipt, id: id.to_owned(), sid: target.to_owned(), pane: pane.pane }),
    )
}

fn confirm_receipt(mut rc: TmuxReceipt, pane: &Pane) -> ReceiptOutcome {
    if pane.id != rc.id || pane.sid != rc.sid || pane.pane != rc.pane || !pane.agent {
        rc.view.cancel(&rc.receipt.ticket);
        return ReceiptOutcome::default();
    }
    let observed_server = backend::of(Kind::Tmux).server();
    let observed = backend::route::Location {
        session: backend::route::SessionRef { host: "local", id: &rc.id },
        kind: Kind::Tmux,
        server: observed_server.as_deref(),
        pane: &pane.pane,
    };
    match aca_core::marks::confirm(&mut rc.view, &rc.receipt, observed) {
        Ok(true) => ReceiptOutcome { confirmed_id: Some(rc.id), err: None },
        Ok(false) => {
            rc.view.cancel(&rc.receipt.ticket);
            ReceiptOutcome::default()
        }
        Err(e) => ReceiptOutcome { confirmed_id: None, err: Some(e) },
    }
}

/// Confirms an in-tmux switch receipt only when the target client is actually displaying the verified target pane.
fn finish_client_receipt(pending: Option<Result<TmuxReceipt, String>>) -> ReceiptOutcome {
    let mut rc = match pending {
        Some(Ok(rc)) => rc,
        Some(Err(e)) => return ReceiptOutcome { confirmed_id: None, err: Some(e) },
        None => return ReceiptOutcome::default(),
    };
    let b = backend::of(Kind::Tmux);
    let client_ok = b.clients().iter().any(|c| !c.control && c.name == rc.view.client() && c.session == rc.sid && c.pane == rc.pane);
    if !client_ok {
        rc.view.cancel(&rc.receipt.ticket);
        return ReceiptOutcome::default();
    }
    let Ok(pane) = b.pane(&rc.pane) else {
        rc.view.cancel(&rc.receipt.ticket);
        return ReceiptOutcome::default();
    };
    if pane.dead {
        rc.view.cancel(&rc.receipt.ticket);
        return ReceiptOutcome::default();
    }
    confirm_receipt(rc, &pane)
}

impl DisplayReceipt for TmuxReceipt {
    fn cancel(mut self: Box<Self>) {
        self.view.cancel(&self.receipt.ticket);
    }

    fn finish_foreground(mut self: Box<Self>, target: &str, left: Option<&str>) -> ReceiptOutcome {
        let Some(left_sid) = left else {
            self.view.cancel(&self.receipt.ticket);
            return ReceiptOutcome::default();
        };
        if left_sid != target {
            self.view.cancel(&self.receipt.ticket);
            return ReceiptOutcome::default();
        }
        let b = backend::of(Kind::Tmux);
        let Ok(pane) = b.pane(&b.session_pane(&self.sid)) else {
            self.view.cancel(&self.receipt.ticket);
            return ReceiptOutcome::default();
        };
        confirm_receipt(*self, &pane)
    }
}

/// A non-resident native terminal may temporarily hand its tty to tmux.
pub(super) fn foreground(req: &OpenRequest<'_>) -> OpenOutcome {
    let mut effects = OpenEffects::default();
    let b = backend::of(Kind::Tmux);
    if let Some(pane) = req.row_pane {
        b.focus(pane);
        if let Some((key, text)) = req.fill
            && crate::data::paste_into_on(Kind::Tmux, pane, text).is_ok()
        {
            effects.filled_key = Some(key.to_owned());
        }
    }
    let receipt = begin_receipt(req.reg_id, req.target, req.row_pane, false).map(|r| r.map(|rc| Box::new(rc) as Box<dyn DisplayReceipt>));
    let entry = crate::data::prepare_on(Kind::Tmux, req.target);
    OpenOutcome::Foreground { effects, entry, receipt }
}

impl HostSurface for TmuxHost {
    fn managed_backends(&self) -> &'static [Kind] {
        static TMUX: [Kind; 1] = [Kind::Tmux];
        &TMUX
    }

    fn default_new_backend(&self) -> Kind {
        Kind::Tmux
    }

    fn open_session(&self, req: &OpenRequest<'_>) -> OpenOutcome {
        let b = backend::get();
        if b.here() == Here::Outside {
            return super::plain::open_non_resident(req);
        }
        // Already in tmux: switch this client directly to the target pane without mutating global focus,
        // read state, or drafts before the switch is verified.
        if req.target.is_empty() {
            return OpenOutcome::Stayed {
                effects: OpenEffects {
                    flash: Some(t!("无法进入:会话可能刚结束", "can't go in: the session may have just ended").into()),
                    ..OpenEffects::default()
                },
                refresh: true,
            };
        }
        let receipt = begin_receipt(req.reg_id, req.target, req.focus, true);
        b.ensure_keys(&aca_core::plugin::hotkey_binds);
        if let Err(e) = crate::data::switch_to_pane(req.target, req.focus) {
            if let Some(Ok(mut rc)) = receipt {
                rc.view.cancel(&rc.receipt.ticket);
            }
            return OpenOutcome::Stayed {
                effects: OpenEffects { flash: Some(tr!("无法进入:{e}", "can't go in: {e}")), ..OpenEffects::default() },
                refresh: true,
            };
        }
        let mut effects = OpenEffects::default();
        let rc_out = finish_client_receipt(receipt);
        let confirmed = rc_out.confirmed_id.is_some();
        effects.confirmed_id = rc_out.confirmed_id;
        match req.reg_id {
            None => effects.mark_seen = true,
            Some(id) if confirmed && !aca_core::runtime::try_load(id).is_ok_and(|r| r.is_migrated()) => {
                effects.mark_seen = true;
            }
            Some(_) => {}
        }
        if let Some((key, text)) = req.fill {
            let dst = req.focus.filter(|p| !p.is_empty()).map(str::to_owned).unwrap_or_else(|| format!("{}:", req.target));
            if crate::data::paste_into(&dst, text).is_ok() {
                effects.filled_key = Some(key.to_string());
            }
        }
        if let Some(e) = rc_out.err {
            effects.flash = Some(tr!("已读状态保存失败:{e}", "failed to save read state: {e}"));
        }
        OpenOutcome::Exit { effects }
    }

    fn direct_open(&self, session: &Session) -> DirectOpen {
        super::plain::direct_attach(session)
    }
}

impl BackendAdapter for TmuxAdapter {
    fn kind(&self) -> Kind {
        Kind::Tmux
    }

    fn filter_key(&self) -> char {
        'm'
    }

    fn filter_always_listed(&self) -> bool {
        true
    }

    fn filter_only_label(&self) -> &'static str {
        t!("仅 tmux", "tmux only")
    }

    fn unregistered_group_label(&self) -> &'static str {
        t!("其他 tmux 会话", "Other tmux sessions")
    }

    fn owns_key(&self, key: &str) -> bool {
        key.starts_with('$')
    }

    fn owns_pane(&self, pane: &str) -> bool {
        pane.starts_with('%')
    }

    fn unregistered_row_identity(&self, pane: &Pane, own_title: &str) -> (String, String) {
        (pane.session.clone(), if own_title.is_empty() { pane.session.clone() } else { own_title.to_string() })
    }

    fn pane_env_vars(&self) -> &'static [&'static str] {
        &["TMUX_PANE"]
    }

    fn collect_panes(&self, hidden: Option<&HiddenFilter<'_>>) -> Result<(Vec<Pane>, HashSet<String>), String> {
        let mut panes = backend::tmux::try_panes()?;
        filter_hidden_panes(&mut panes, hidden);
        let attached = crate::data::humans(&backend::tmux::try_clients()?);
        Ok((panes, attached))
    }

    fn remove_unregistered_note(&self) -> &'static str {
        t!("普通 tmux 会话:将直接关闭,无法撤销", "a plain tmux session: closed for good, no undo")
    }

    fn close_pane(&self, pane: &str) -> Result<(), String> {
        // tmux closing a pane only sends SIGHUP; reap processes that ignore it first (see park.rs).
        crate::park::close(pane)
    }

    fn close_unregistered(&self, key: &str) -> Result<(), String> {
        crate::park::close_session(key);
        let b = backend::of(Kind::Tmux);
        b.kill_session(&b.session_named(key)).map_err(|e| crate::create::first_line(e.as_bytes()))
    }

    fn adopt_target(&self, s: &Session) -> String {
        if s.sub.is_some() { s.pane.clone() } else { s.tmux.clone() }
    }

    fn adopt_plan(
        &self,
        store: &aca_core::store::Store,
        cfg: &aca_core::config::Config,
        target: &str,
    ) -> Option<Result<aca_core::adopt::Plan, String>> {
        (self.owns_pane(target) || self.owns_key(target))
            .then(|| aca_core::adopt::plan_on(store, cfg, Kind::Tmux, target, &Default::default()))
    }

    fn adopt_rename_note(&self, title: &str) -> String {
        tr!("tmux 会话名改为「{title}」", "tmux session renamed to “{title}”")
    }

    fn fill_target(&self, target_sid: &str, focus_pane: Option<&str>, _row_pane: Option<&str>, _reg_id: Option<&str>) -> Option<String> {
        Some(focus_pane.filter(|p| !p.is_empty()).map(str::to_owned).unwrap_or_else(|| format!("{target_sid}:")))
    }

    fn resolve_origin(&self, sessions: &[Session], target: &str) -> Option<usize> {
        sessions
            .iter()
            .position(|s| s.sub.is_none() && s.subagent.is_none() && !s.blank && s.backend == Some(Kind::Tmux) && s.pane == target)
            .or_else(|| {
                sessions
                    .iter()
                    .position(|s| s.sub.is_none() && s.subagent.is_none() && !s.blank && s.backend == Some(Kind::Tmux) && s.tmux == target)
            })
    }

    fn refresh_config(&self) {
        conf::refresh();
    }

    fn copy_clipboard(&self, text: &str, remote: bool) -> Option<Result<&'static str, String>> {
        copy_clipboard(text, remote)
    }

    fn strip_prefix_key<'a>(&self, key: &'a str) -> Option<&'a str> {
        strip_prefix_key(key)
    }

    fn key_prefix(&self) -> Option<String> {
        Some(key_prefix())
    }

    fn command(&self, name: &str, args: &[String]) -> Option<i32> {
        command(name, args)
    }
}
