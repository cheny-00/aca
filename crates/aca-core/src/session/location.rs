//! Resolve a registered session before operating on it. Backends supply evidence,
//! route::locate decides ownership, and callers choose what to do with a stopped
//! session. A view belongs to one observation (one list, or one action check).
use super::*;
use backend::{
    Kind, rex,
    route::{self, Owner, Probe, SessionRef},
    tern,
};
use runtime::BackendState;
use std::cell::OnceCell;

mod native;
use native::Native;

/// A verified target, including the generation in case a runner is reused on restart.
#[derive(Debug)]
pub(crate) struct LiveLoc {
    pub kind: Kind,
    pub pane: Pane,
    server: Option<String>,
    generation: u64,
}

impl LiveLoc {
    /// Take a fresh view after any wait, status read or prompt check.
    pub(crate) fn recheck(&self) -> Res<()> {
        let id = &self.pane.id;
        let LocalSlot::Live(now) = locate_local(id, self.kind)? else {
            return Err(t!("会话未运行", "the session isn't running").into());
        };
        if !self.same_runner(&now) {
            return Err(location_conflict(id));
        }
        Ok(())
    }

    fn same_runner(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.server == other.server
            && self.generation == other.generation
            && self.pane.id == other.pane.id
            && self.pane.pane == other.pane.pane
            && self.pane.pid == other.pane.pid
    }

    pub(super) fn send(&self, source: backend::Paste<'_>) -> Res<()> {
        self.recheck()?;
        backend::of(self.kind).paste_and_enter(&self.pane.pane, source)
    }
}

pub(crate) enum LocalSlot {
    Live(LiveLoc),
    /// At most one reusable dead pane on the requested backend.
    Stopped(Option<Pane>),
}

impl LocalSlot {
    pub(crate) fn live(self) -> Option<LiveLoc> {
        match self {
            Self::Live(loc) => Some(loc),
            Self::Stopped(_) => None,
        }
    }

    pub(crate) fn on(self, preferred: Kind) -> (Kind, Option<Pane>) {
        match self {
            Self::Live(loc) => (loc.kind, Some(loc.pane)),
            Self::Stopped(dead) => (preferred, dead),
        }
    }
}

/// Only tmux can have unrecorded agent marks. Native backends are queried
/// lazily, once per view, including when the first query fails.
#[derive(Default)]
pub(crate) struct View {
    tmux: OnceCell<Res<Vec<Pane>>>,
    tern: OnceCell<Res<Native<tern::World>>>,
    rex: OnceCell<Res<Native<rex::World>>>,
}

fn cached<T>(cell: &OnceCell<Res<T>>, load: impl FnOnce() -> Res<T>) -> Res<&T> {
    cell.get_or_init(load).as_ref().map_err(Clone::clone)
}

impl View {
    pub(super) fn tmux(&self) -> Res<&[Pane]> {
        cached(&self.tmux, backend::tmux::try_panes).map(Vec::as_slice)
    }

    fn tern(&self) -> Res<&Native<tern::World>> {
        cached(&self.tern, Native::<tern::World>::read)
    }

    fn rex(&self) -> Res<&Native<rex::World>> {
        cached(&self.rex, Native::<rex::World>::read)
    }

    pub(crate) fn resolve(&self, id: &str, current: Kind, run: &Run) -> Res<LocalSlot> {
        let target = SessionRef::parse(id).filter(|s| s.id == id).ok_or_else(|| location_conflict(id))?;
        let tmux = self.tmux()?;
        let mut recorded = run.backend.clone();
        let mut probes = vec![Probe { host: target.host, kind: Kind::Tmux.as_str(), server: None, panes: Some(tmux) }];
        let native = if let Some(mark) = recorded.as_mut() {
            if mark.pane.trim().is_empty() || mark.server.as_deref().is_some_and(|s| s.trim().is_empty()) {
                return Err(location_conflict(id));
            }
            match Kind::parse(&mark.kind).ok_or_else(|| location_conflict(id))? {
                Kind::Tmux => None,
                Kind::Tern => {
                    let live_tmux = tmux.iter().any(|p| p.id == id && !p.dead);
                    self.tern()?.verify(id, mark, current, live_tmux, run.stopped_at != 0)?
                }
                Kind::Rex => self.rex()?.verify(id, mark)?,
            }
        } else {
            None
        };
        if let Some(mark) = recorded.as_ref().filter(|m| m.kind != Kind::Tmux.as_str()) {
            probes.push(Probe { host: target.host, kind: &mark.kind, server: mark.server.as_deref(), panes: Some(native.as_slice()) });
        }
        match route::locate(target, recorded.as_ref(), &probes) {
            Owner::Live(loc) => {
                let p = probes
                    .iter()
                    .find(|q| q.kind == loc.kind.as_str())
                    .and_then(|q| q.panes)
                    .and_then(|ps| ps.iter().find(|p| p.id == id && p.agent && !p.dead && p.pane == loc.pane))
                    .ok_or_else(|| location_conflict(id))?;
                Ok(LocalSlot::Live(LiveLoc {
                    kind: loc.kind,
                    server: loc.server.map(str::to_owned),
                    pane: p.clone(),
                    generation: run.run_gen,
                }))
            }
            Owner::Stopped => {
                let mut dead = probes
                    .iter()
                    .filter(|q| q.kind == current.as_str())
                    .filter_map(|q| q.panes)
                    .flatten()
                    .filter(|p| p.id == id && p.agent && p.dead);
                let pane = dead.next().cloned();
                if dead.next().is_some() {
                    return Err(location_conflict(id));
                }
                Ok(LocalSlot::Stopped(pane))
            }
            Owner::Unknown => Err(location_conflict(id)),
        }
    }

    pub(super) fn tern_resource(&self, id: &str, pane: &str) -> Res<(&[Pane], &tern::TernBlock)> {
        let snap = self.tern()?;
        Ok((&snap.panes, snap.block(id, pane)?))
    }
}

pub(crate) fn preferred(run: &Run, fallback: Kind) -> Kind {
    run.backend.as_ref().and_then(|b| Kind::parse(&b.kind)).unwrap_or(fallback)
}

pub(super) fn locate_local(id: &str, current: Kind) -> Res<LocalSlot> {
    View::default().resolve(id, current, &runtime::try_load(id)?)
}

pub(crate) fn live(id: &str) -> Res<Option<LiveLoc>> {
    Ok(locate_local(id, backend::current_kind())?.live())
}

pub(crate) fn owned(id: &str) -> Res<(Kind, Option<Pane>)> {
    let run = runtime::try_load(id)?;
    let kind = preferred(&run, backend::current_kind());
    Ok(View::default().resolve(id, kind, &run)?.on(kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent() -> Pane {
        Pane { id: "abcdef12".into(), pane: "%3".into(), agent: true, pid: 42, ..Pane::default() }
    }

    #[test]
    fn a_legacy_mark_only_needs_tmux_even_if_the_caller_is_native() {
        let view = View::default();
        view.tmux.set(Ok(vec![agent()])).unwrap();
        let run = Run { run_gen: 7, ..Run::default() };
        for caller in [Kind::Tmux, Kind::Tern, Kind::Rex] {
            let found = view.resolve("abcdef12", caller, &run).unwrap().live().unwrap();
            assert_eq!((found.kind, found.generation), (Kind::Tmux, 7));
        }
        assert!(view.tern.get().is_none() && view.rex.get().is_none());
        assert!(view.resolve("abcdef12@other", Kind::Rex, &run).is_err());
    }

    #[test]
    fn a_failed_probe_is_sticky_only_for_this_observation_and_its_backend() {
        let view = View::default();
        view.tmux.set(Ok(vec![agent()])).unwrap();
        assert!(view.rex.set(Err("unavailable".into())).is_ok());
        let run =
            Run { backend: Some(BackendState { kind: "rex".into(), pane: "block:1".into(), ..Default::default() }), ..Run::default() };
        for _ in 0..2 {
            assert_eq!(view.resolve("ff000001", Kind::Tmux, &run).err().as_deref(), Some("unavailable"));
        }
        assert!(view.resolve("abcdef12", Kind::Rex, &Run::default()).unwrap().live().is_some());
        assert!(View::default().rex.get().is_none());
    }

    #[test]
    fn an_in_place_restart_invalidates_a_previously_verified_target() {
        let live = || LiveLoc { kind: Kind::Rex, server: Some("test".into()), generation: 7, pane: agent() };
        let mut current = live();
        assert!(live().same_runner(&current));
        current.generation += 1;
        assert!(!live().same_runner(&current));
        assert!(!live().same_runner(&LiveLoc { server: Some("other".into()), ..live() }));
        assert!(!live().same_runner(&LiveLoc { pane: Pane { pid: 43, ..agent() }, ..live() }));
    }
}
