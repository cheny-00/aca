//! Compare the original launch signature with the current offerings.

use std::path::Path;

use super::{Catalog, ResolveCtx, cache::auto_on};
use crate::plugin::{MCP_AGENTS, offer, read_manifest};
use crate::runtime::{self, Attempt, Confirmation, MountState, PendingMount};
use crate::store::Store;
use crate::{backend, paths, proc};

/// What this tool and this session should get now, as one line (without touching Codex's copies or link): recorded at
/// start and compared later; a difference means the running session needs a restart to get it. Only what goes to the
/// agent counts (directories, whether the agent may use their commands on its own, MCP, tools, gateway on or off);
/// plugins with only event hooks don't
pub fn signature(catalog: &Catalog, ctx: &ResolveCtx<'_>) -> String {
    let kind = ctx.kind;
    let peer_enabled = ctx.role.is_none()
        && crate::plugin::PEER_AGENTS.contains(&kind)
        && catalog.eligible(ctx).any(|e| e.id == super::PEER_PLUGIN);
    let peer_part = peer_enabled.then(|| {
        if super::peer_bin_available() { "aca.peer:enabled" } else { "aca.peer:missing-bin" }
    });
    if !MCP_AGENTS.contains(&kind) {
        return peer_part.unwrap_or_default().to_string();
    }
    let mut parts = vec![];
    for e in catalog.eligible(ctx) {
        let mut p = vec![];
        if e.agents.contains_key(kind) {
            p.push("dir".to_string());
            if kind == "claude" && read_manifest(Path::new(&e.path)).is_ok_and(|(m, _)| auto_on(e, &m)) {
                p.push("auto".to_string());
            }
        }
        if let Some(m) = offer::for_agent(e, kind, |_| {}) {
            p.push(format!("mcp-{}", if m.via.is_empty() { "auto" } else { &m.via }));
        }
        let given = e.tools_for(catalog.wants.get(&e.id), ctx.role);
        if !given.is_empty() {
            p.push(format!("tools-{}", given.join("+")));
        }
        if !p.is_empty() {
            parts.push(format!("{}:{}", e.id, p.join(":")));
        }
    }
    if !parts.is_empty() && catalog.gateway_enabled {
        parts.push("gateway".into());
    }
    if matches!(kind, "claude" | "codex" | "pi" | "omp") {
        parts.extend(catalog.selected_skills(ctx).map(|(id, _)| format!("skill:{id}")));
        parts.extend(
            catalog
                .eligible(ctx)
                .filter(|e| e.skill_exports.as_ref().is_some_and(|s| s.targets.iter().any(|k| k == kind)))
                .map(|e| format!("skills:{}", e.id)),
        );
    }
    if let Some(pp) = peer_part {
        parts.push(pp.into());
    }
    parts.join(" ")
}

impl Attempt {
    pub(crate) fn rollback_start(&self, id: &str, store: &Store) -> paths::Res<Confirmation> {
        runtime::update_mount_record(id, |record| {
            let Some(p) = record.pending.as_ref().filter(|p| self.matches(p)) else { return Ok(Confirmation::Ignored) };
            let old = &p.pre_start_fields;
            runtime::try_update_with(id, |r| {
                if old.had_store_conv && store.get(id)?.conv == old.staged_conv {
                    store.set_conv(id, &old.store_conv)?;
                }
                if r.run_gen == self.run_gen {
                    old.restore(r);
                }
                Ok(())
            })?;
            record.pending = None;
            Ok(Confirmation::RolledBack)
        })
    }
}

impl PendingMount {
    /// The runner can be alive before spawn. Only the child (or tmux pane process) carries this instance's identity.
    fn liveness(&self, id: &str, pane: Option<&backend::Pane>, image: impl Fn(u32) -> Option<proc::Image>) -> Option<bool> {
        let matches = |pid| {
            image(pid).is_some_and(|image| {
                image.var("ACA_SESSION_ID") == Some(id)
                    && image.var("ACA_INSTANCE_TOKEN") == Some(self.instance_token.as_str())
                    && image.var("ACA_RUN_GEN").and_then(|g| g.parse::<u64>().ok()) == Some(self.run_gen)
            })
        };
        let live = pane.filter(|p| p.agent && p.id == id && !p.dead);
        if self.backend_kind == "tmux" {
            if let Some(p) = live {
                return matches(p.pid).then_some(true);
            }
        } else {
            let runner = runtime::try_load(id).ok()?.backend.filter(|b| b.kind == self.backend_kind).and_then(|b| b.runner_pid);
            if let Some(pid) = runner.filter(|p| proc::alive(*p)) {
                // A restored runner with no queued command owns the pane but hasn't spawned any child yet.
                if pid == std::process::id() {
                    return Some(false);
                }
                return proc::fg_kids().get(&pid)?.iter().any(|(child, _)| matches(*child)).then_some(true);
            }
            if live.is_some() {
                return None;
            }
        }
        // A delayed open may have no pane yet. Missing data from an unreachable backend is not an exit.
        if paths::now().saturating_sub(self.prepared_at) < 30 || backend::get().reachable().is_err() {
            return None;
        }
        Some(false)
    }

    pub(crate) fn reconcile(&self, store: &Store, id: &str, pane: Option<&backend::Pane>) -> paths::Res<()> {
        let backend = backend::get();
        if self.backend_kind != backend.kind() {
            return Ok(());
        }
        let endpoint = backend.server();
        let expected = if self.backend_kind == "tmux" {
            std::env::var("ACA_TMUX_SOCKET").unwrap_or_default()
        } else {
            endpoint.clone().unwrap_or_default()
        };
        if self.backend_endpoint != expected {
            return Ok(());
        }
        match self.liveness(id, pane, proc::image) {
            Some(true) => {
                self.attempt().commit_start(id, endpoint)?;
            }
            Some(false) => {
                self.attempt().rollback_start(id, store)?;
            }
            None => {}
        }
        Ok(())
    }
}

/// Running sessions whose plugin offerings differ from what they started with (a restart is needed to get them): (id, title)
pub fn stale() -> Vec<(String, String)> {
    let Ok(store) = Store::open() else { return vec![] };
    stale_in(&store)
}

/// Like [`stale`], scoped to the sessions visible in `store`.
pub fn stale_in(store: &Store) -> Vec<(String, String)> {
    let mut out = vec![];
    running_mounts(store, |s, changed, _| {
        if changed {
            out.push((s.id.clone(), s.title.clone()));
        }
    });
    out
}

/// Reconcile once before checking both the static receipt and the relay.
pub(crate) fn running_mounts(store: &Store, mut visit: impl FnMut(&crate::store::Session, bool, bool)) {
    let cfg = crate::config::load();
    let Ok(mut catalog) = Catalog::load() else { return };
    let panes = crate::backend::get().panes();
    for s in store.sessions(false).unwrap_or_default() {
        let pane = backend::agent_pane(&panes, &s.id);
        let mut record = runtime::load_mount_record(&s.id);
        if let Ok(Some(m)) = &record
            && let Some(pending) = &m.pending
        {
            let _ = pending.reconcile(store, &s.id, pane);
            record = runtime::load_mount_record(&s.id);
        }
        if pane.is_none_or(|p| p.dead) {
            continue;
        }
        let kind = crate::agent::tool(&cfg, &s.tool).map(|t| t.kind).unwrap_or_default();
        let Ok(role) = store.router_role(&s.id) else { continue };
        catalog.select_group(store, &s, role);
        let root = crate::worktree::worktree_root(Path::new(&s.dir)).ok();
        let ctx = ResolveCtx { kind: &kind, tool: &s.tool, account: &s.account, role, project_root: root.as_deref() };
        let relay = record
            .as_ref()
            .ok()
            .and_then(|r| r.as_ref())
            .and_then(|m| m.committed.as_ref())
            .is_some_and(|c| c.receipt.state == MountState::Committed && c.receipt.has_relay);
        let changed = match record {
            Ok(Some(m)) if m.pending.is_none() => match m.committed.map(|c| c.receipt) {
                Some(r) if r.state == MountState::Committed => super::resolve(&catalog, &ctx).receipt(&catalog, &kind, None) != r,
                Some(r) => matches!(r.state, MountState::Legacy | MountState::Unknown),
                None => true,
            },
            Ok(None) if runtime::mount_state(&s.id) == MountState::Legacy => {
                let legacy = runtime::load(&s.id).mounts;
                legacy.is_empty() || signature(&catalog, &ctx) != legacy
            }
            _ => true,
        };
        visit(&s, changed, relay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_pane_must_belong_to_the_pending_instance() {
        let image = |pid: u32| {
            (pid == 41).then(|| proc::Image {
                argv: vec![],
                env: vec![
                    ("ACA_SESSION_ID".into(), "test".into()),
                    ("ACA_RUN_GEN".into(), "4".into()),
                    ("ACA_INSTANCE_TOKEN".into(), "expected".into()),
                ],
            })
        };
        let pane = backend::Pane { pid: 41, agent: true, id: "test".into(), ..Default::default() };
        let mut p = PendingMount {
            backend_kind: "tmux".into(),
            instance_token: "other".into(),
            run_gen: 4,
            prepared_at: paths::now(),
            ..Default::default()
        };
        assert_eq!(p.liveness("test", Some(&pane), image), None);
        p.instance_token = "expected".into();
        assert_eq!(p.liveness("test", Some(&pane), image), Some(true));
        assert_eq!(p.liveness("test", None, image), None);
    }

    #[test]
    fn changing_downstream_servers_does_not_change_a_static_receipt() {
        use crate::mount::{Plan, ResolvedMcp, Route};
        let mut catalog = Catalog::default();
        let mut plan = Plan { gateway_enabled: true, ..Default::default() };
        plan.mcps.push(ResolvedMcp { id: "dynamic-a".into(), plugin: false, route: Route::Gateway, digest: None });
        let receipt = plan.receipt(&catalog, "claude", None);
        assert!(receipt.has_relay && receipt.direct_mcps.is_empty());
        plan.mcps[0].id = "dynamic-b".into();
        assert_eq!(receipt, plan.receipt(&catalog, "claude", None));
        plan.mcps.push(ResolvedMcp { id: "stable".into(), plugin: true, route: Route::Direct, digest: None });
        let direct = plan.receipt(&catalog, "claude", None);
        assert_ne!(receipt, direct);
        catalog.wants.entry("stable".into()).or_default().settings.insert("mode".into(), "a".into());
        assert_ne!(direct, plan.receipt(&catalog, "claude", None));
    }
}
