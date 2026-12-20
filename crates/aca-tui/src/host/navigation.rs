//! Registered rows can live on a different backend than the surface drawing the list.
//! Resolve once more before dispatch, without changing ACA_BACKEND or the host.
use super::{DirectOpen, HostSurface, OpenEffects, OpenOutcome, OpenRequest, Session};
use aca_core::{backend::Kind, session, t};

fn open_tern(req: &OpenRequest<'_>, id: &str, effects: &mut OpenEffects) -> Result<(), String> {
    super::tern::cli::show_here_in_tern(id)?;
    effects.confirmed_id = Some(id.to_owned());
    if let Some((key, text)) = req.fill {
        let pane = req.row_pane.ok_or(t!("目标窗格已关闭", "the target pane is gone"))?;
        crate::data::paste_into_on(Kind::Tern, pane, text)?;
        effects.filled_key = Some(key.to_owned());
    }
    Ok(())
}

pub fn open(host: &dyn HostSurface, req: &OpenRequest<'_>) -> OpenOutcome {
    let Some(id) = req.reg_id else { return host.open_session(req) };
    let stay = |effects| OpenOutcome::Stayed { effects, refresh: true };
    let failed = |msg: String| stay(OpenEffects { flash: Some(msg), ..Default::default() });
    let (kind, pane) = match session::locate_live(id) {
        Ok(Some(loc)) => loc,
        Ok(None) => return failed(t!("会话已停止，请刷新", "session stopped, refresh the list").into()),
        Err(e) => return failed(e),
    };
    if req.target_backend.is_some_and(|k| k != kind)
        || req.row_pane.is_some_and(|p| p != pane.pane)
        || !req.target.is_empty() && req.target != pane.sid
    {
        return failed(t!("会话位置已变化，请刷新", "session location changed, refresh the list").into());
    }
    let exact = OpenRequest { target_backend: Some(kind), target: &pane.sid, row_pane: Some(&pane.pane), ..*req };
    if host.displays(kind) {
        return host.open_session(&exact);
    }
    if req.focus.is_some_and(|p| p != pane.pane) {
        return failed(t!("请在所属后端进入辅助窗格", "open the auxiliary pane in its own backend").into());
    }
    let mut effects = OpenEffects::default();
    let result = match kind {
        Kind::Tmux => return super::tmux::foreground(&exact),
        Kind::Tern => open_tern(&exact, id, &mut effects),
        Kind::Rex => super::rex::open_external(&exact, &mut effects),
    };
    if let Err(e) = result {
        effects.flash = Some(e);
    }
    stay(effects)
}

pub fn direct(host: &dyn HostSurface, row: &Session) -> DirectOpen {
    if row.state == crate::data::State::Unavailable {
        return DirectOpen::Fallback;
    }
    if row.deck_id.is_empty() || row.backend.is_none_or(|kind| host.displays(kind)) {
        return host.direct_open(row);
    }
    if row.pane.is_empty() || row.sub.is_some() || row.backend == Some(Kind::Tmux) {
        return DirectOpen::Fallback;
    }
    let req = OpenRequest {
        name: &row.name,
        target: &row.tmux,
        reg_id: Some(&row.deck_id),
        target_backend: row.backend,
        focus: Some(&row.pane),
        row_pane: Some(&row.pane),
        fill: None,
    };
    match open(host, &req) {
        OpenOutcome::Stayed { effects, .. } if effects.flash.is_none() => DirectOpen::Handled,
        _ => DirectOpen::Fallback,
    }
}
