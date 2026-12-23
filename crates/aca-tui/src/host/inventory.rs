//! Pick which backend inventories to read and which panes may enter a TUI snapshot.
//! Only registered rows travel across hosts. Raw terminals stay in their host's scope.
use std::collections::{HashMap, HashSet};
use aca_core::backend::{
    self, Kind, Pane,
    route::{self, Owner, Probe, SessionRef},
};
use aca_core::{
    runtime::{self, BackendState},
    store,
};

pub(crate) type Batch = (Kind, Vec<Pane>, HashSet<String>);

pub(crate) struct Inventory {
    local: &'static [Kind],
    records: HashMap<String, Result<Option<BackendState>, String>>,
}

impl Inventory {
    pub fn new(sessions: &[store::Session]) -> Self {
        let local = super::current().managed_backends();
        let records = sessions.iter().map(|s| (s.id.clone(), runtime::try_load(&s.id).map(|r| r.backend))).collect();
        Self { local, records }
    }

    pub fn backends(&self) -> Vec<Kind> {
        let mut kinds = self.local.to_vec();
        // Legacy tmux marks have no run-file backend.
        for kind in std::iter::once(Kind::Tmux).chain(self.records.values().filter_map(|r| Kind::parse(&r.as_ref().ok()?.as_ref()?.kind))) {
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        kinds
    }

    /// This is a cheap inventory check. Mutating actions and Enter revalidate
    /// the exact process using session::locate_live at the point of use.
    pub fn reconcile(&self, batches: &mut [Batch]) -> HashSet<String> {
        let mut unavailable = HashSet::new();
        let mut owners = HashMap::new();
        let servers: Vec<_> = batches.iter().map(|(kind, _, _)| super::adapter(*kind).inventory_server()).collect();
        let probes: Vec<_> = batches
            .iter()
            .zip(&servers)
            .map(|((kind, panes, _), server)| Probe {
                host: "local",
                kind: kind.as_str(),
                server: server.as_ref().ok().and_then(|s| s.as_deref()),
                panes: server.is_ok().then_some(panes.as_slice()),
            })
            .collect();
        let mut claims = HashMap::new();
        for m in self.records.values().filter_map(|r| r.as_ref().ok()?.as_ref()) {
            if backend::rex::manage::adoption_ended(m) {
                continue;
            }
            *claims.entry((&m.kind, &m.pane)).or_insert(0) += 1;
        }
        for (id, state) in &self.records {
            let locate = || {
                let target = SessionRef::parse(id).filter(|s| s.id == id)?;
                let mut mark = state.as_ref().ok()?.clone();
                let kind = match &mark {
                    Some(m) => Kind::parse(&m.kind)?,
                    None => Kind::Tmux,
                };
                // Failure of an unrelated server cannot hide a healthy row.
                let mut relevant = vec![*probes.iter().find(|p| p.kind == Kind::Tmux.as_str())?];
                if kind != Kind::Tmux {
                    relevant.push(*probes.iter().find(|p| p.kind == kind.as_str())?);
                }
                if let Some(m) = &mut mark {
                    let native = relevant.last_mut()?;
                    let panes = native.panes?;
                    if kind == Kind::Rex && !backend::rex::manage::normalize_mark(m, native.server) {
                        return None;
                    }
                    if backend::rex::manage::adoption_ended(m) {
                        // After the adopted process exits the shell belongs to its user again.
                        native.panes = Some(&[]);
                        m.agent_pid = None;
                    } else if claims.get(&(&m.kind, &m.pane)) != Some(&1) {
                        return None;
                    } else if !panes.iter().any(|p| p.pane == m.pane) {
                        let alive = |&pid: &u32| pid <= i32::MAX as u32 && aca_core::proc::alive(pid);
                        m.runner_pid = m.runner_pid.filter(alive);
                        m.agent_pid = m.agent_pid.filter(alive);
                    }
                }
                match route::locate(target, mark.as_ref(), &relevant) {
                    Owner::Live(loc) => Some(loc.kind),
                    Owner::Stopped => Some(kind),
                    Owner::Unknown => None,
                }
            };
            if let Some(kind) = locate() {
                owners.insert(id.as_str(), kind);
            } else {
                unavailable.insert(id.clone());
            }
        }
        for (kind, panes, _) in batches {
            let local = self.local.contains(kind);
            panes.retain(|p| match owners.get(p.id.as_str()) {
                Some(k) => k == kind,
                None => local && !unavailable.contains(&p.id),
            });
        }
        unavailable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str) -> (String, Result<Option<BackendState>, String>) {
        (
            id.into(),
            Ok(Some(BackendState {
                kind: "tern".into(),
                pane: "7".into(),
                runner_pid: Some(42),
                agent_pid: None,
                server: backend::tern::server(),
            })),
        )
    }

    #[test]
    fn a_missing_probe_or_duplicate_block_claim_cannot_authorize_a_preview() {
        let mut inventory = Inventory { local: &[Kind::Tmux], records: HashMap::from([record("a")]) };
        let pane = Pane { pane: "7".into(), id: "a".into(), agent: true, ..Default::default() };
        let native = || (Kind::Tern, vec![pane.clone()], HashSet::new());
        let legacy = || (Kind::Tmux, vec![], HashSet::new());
        let mut ok = [native(), legacy()];
        assert!(inventory.reconcile(&mut ok).is_empty());
        assert_eq!(ok[0].1.len(), 1);
        let mut partial = [native()];
        assert!(inventory.reconcile(&mut partial).contains("a"));
        assert!(partial[0].1.is_empty());
        inventory.records.extend([record("b")]);
        let mut duplicate = [native(), legacy()];
        assert_eq!(inventory.reconcile(&mut duplicate), HashSet::from(["a".to_owned(), "b".to_owned()]));
        assert!(duplicate[0].1.is_empty());
    }
}
