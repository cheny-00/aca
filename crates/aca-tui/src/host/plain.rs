//! Plain-terminal host surface (running `aca-tui` outside a multiplexer popup or resident host tab).

use aca_core::backend::{self, Here, Kind};

use crate::data::Session;
use crate::host::{DirectOpen, DisplayReceipt, HostSurface, OpenEffects, OpenOutcome, OpenRequest};

pub struct PlainHost;

impl HostSurface for PlainHost {
    fn managed_backends(&self) -> &'static [Kind] {
        static TMUX: [Kind; 1] = [Kind::Tmux];
        &TMUX
    }

    fn default_new_backend(&self) -> Kind {
        backend::current_kind()
    }

    fn open_session(&self, req: &OpenRequest<'_>) -> OpenOutcome {
        open_non_resident(req)
    }

    fn direct_open(&self, session: &Session) -> DirectOpen {
        direct_attach(session)
    }
}

/// Non-resident open flow shared by plain terminals and non-resident backends:
/// - If already inside a non-tmux backend (`Here::Pane` / `Here::Popup`), focuses, fills, switches, and exits.
/// - Otherwise (`Here::Outside`), prepares foreground `Visit` (plus a tmux viewport receipt when tmux is active).
pub(crate) fn open_non_resident(req: &OpenRequest<'_>) -> OpenOutcome {
    let b = backend::get();
    let mut effects = OpenEffects::default();

    if b.here() != Here::Outside {
        if let Some(p) = req.focus.filter(|p| !p.is_empty()) {
            crate::data::focus_pane(p);
        }
        if let Some((key, text)) = req.fill {
            let dst = req.focus.filter(|p| !p.is_empty()).map(str::to_owned).unwrap_or_else(|| format!("{}:", req.target));
            if crate::data::paste_into(&dst, text).is_ok() {
                effects.filled_key = Some(key.to_string());
            }
        }
        effects.mark_seen = true;
        b.ensure_keys(&aca_core::plugin::hotkey_binds);
        if let Err(e) = crate::data::switch_to(req.target) {
            effects.flash = Some(aca_core::tr!("无法进入:{e}", "can't go in: {e}"));
            return OpenOutcome::Stayed { effects, refresh: true };
        }
        return OpenOutcome::Exit { effects };
    }

    if let Some(p) = req.focus.filter(|p| !p.is_empty()) {
        crate::data::focus_pane(p);
    }
    if let Some((key, text)) = req.fill {
        let dst = req.focus.filter(|p| !p.is_empty()).map(str::to_owned).unwrap_or_else(|| format!("{}:", req.target));
        if crate::data::paste_into(&dst, text).is_ok() {
            effects.filled_key = Some(key.to_string());
        }
    }
    let entry = crate::data::prepare(req.target);
    let receipt: Option<Result<Box<dyn DisplayReceipt>, String>> =
        super::tmux::begin_receipt(req.reg_id, req.target, req.focus, false).map(|r| r.map(|rc| Box::new(rc) as Box<dyn DisplayReceipt>));
    OpenOutcome::Foreground { effects, entry, receipt }
}

/// Direct single-match attach from CLI (`aca <keyword>`) when not hosted by Tern.
pub(crate) fn direct_attach(session: &Session) -> DirectOpen {
    if backend::get().here() != Here::Outside {
        backend::get().ensure_keys(&aca_core::plugin::hotkey_binds);
        let _ = crate::data::switch_to(&session.tmux);
        std::process::exit(0);
    }
    crate::data::attach(&session.tmux);
    DirectOpen::Returned
}
