//! Pure session selection. Only materialization reads directories, writes copies or reports skipped servers.

use std::path::Path;

use sha2::{Digest, Sha256};

use super::names::{Conflicts, Source as Provider};
use super::{Catalog, GATEWAY_PLUGIN};
use crate::config::{Mcp, Scope, Skill, Via};
use crate::plugin::{Entry, decl, offer};
use crate::store::RouterRole;

#[derive(Clone, Copy, Debug, Default)]
pub struct ResolveCtx<'a> {
    pub kind: &'a str,
    /// Empty for a gateway client without a session.
    pub tool: &'a str,
    pub account: &'a str,
    pub role: Option<RouterRole>,
    /// Resolved before selection. Missing or unmappable roots never imply HOME.
    pub project_root: Option<&'a Path>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Direct,
    Gateway,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedMcp {
    pub id: String,
    pub plugin: bool,
    pub route: Route,
    pub digest: Option<String>,
}

/// JSON frames the fields unambiguously. Mcp.env is a BTreeMap, sorted by key.
pub fn mcp_spec_digest(def: &Mcp) -> String {
    let spec = (&def.command, &def.args, &def.env, def.via, def.scope, def.lazy, def.idle_minutes);
    format!("{:x}", Sha256::digest(serde_json::to_vec(&spec).unwrap()))
}

pub enum ResolvedSkill<'a> {
    User { name: &'a str, skill: &'a Skill },
    Plugin { entry: &'a Entry, items: Option<&'a [String]> },
}

#[derive(Default)]
pub struct Plan<'a> {
    pub dirs: Vec<(&'a Entry, &'a str)>,
    pub skills: Vec<ResolvedSkill<'a>>,
    pub notes: Vec<String>,
    pub mcps: Vec<ResolvedMcp>,
    pub tools: Vec<(String, Vec<String>)>,
    pub gateway_enabled: bool,
    pub peer_enabled: bool,
    pub(super) skipped: Vec<(&'a str, Option<&'static str>)>,
}

impl Plan<'_> {
    pub fn needs_relay(&self) -> bool {
        self.mcps.iter().any(|m| m.route == Route::Gateway) || !self.tools.is_empty()
    }
}

impl Catalog {
    pub(super) fn eligible(&self, ctx: &ResolveCtx<'_>) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(move |e| {
            let want = if ctx.tool.is_empty() && ctx.kind.is_empty() { None } else { self.wants.get(&e.id) };
            e.reaches(ctx.role, want, ctx.tool, ctx.kind, ctx.account)
        })
    }
}

pub fn resolve<'a>(catalog: &'a Catalog, ctx: &ResolveCtx<'_>) -> Plan<'a> {
    let mut skipped = vec![];
    let conflicts = catalog.conflicts(true);
    let mcps = catalog.mcps_for(ctx, &conflicts, |id, mode| skipped.push((id, mode)));
    let mut dirs = vec![];
    let mut skills = vec![];
    for entry in catalog.eligible(ctx).filter(|e| !conflicts.denied.contains(&Provider::Plugin(&e.id))) {
        if let Some(dir) = entry.agents.get(ctx.kind) {
            dirs.push((entry, dir.as_str()));
        }
        if let Some(exports) = &entry.skill_exports
            && exports.targets.iter().any(|kind| kind == ctx.kind)
        {
            skills.push(ResolvedSkill::Plugin { entry, items: exports.items.get(ctx.kind).map(Vec::as_slice) });
        }
    }
    for (name, skill) in catalog.selected_skills(ctx) {
        if !conflicts.denied.contains(&Provider::Skill(name)) {
            skills.push(ResolvedSkill::User { name, skill });
        }
    }
    let tools = resolve_tools(catalog, ctx);
    let peer_enabled =
        ctx.role.is_none() && crate::plugin::PEER_AGENTS.contains(&ctx.kind) && catalog.eligible(ctx).any(|e| e.id == super::PEER_PLUGIN);
    Plan { dirs, skills, notes: conflicts.notes, mcps, tools, gateway_enabled: catalog.gateway_enabled, peer_enabled, skipped }
}

pub(crate) fn resolve_tools(catalog: &Catalog, ctx: &ResolveCtx<'_>) -> Vec<(String, Vec<String>)> {
    catalog
        .eligible(ctx)
        .filter_map(|e| {
            let tools = e.tools_for(catalog.wants.get(&e.id), ctx.role);
            (!tools.is_empty()).then(|| (e.id.clone(), tools))
        })
        .collect()
}

pub fn resolve_mcps(catalog: &Catalog, ctx: &ResolveCtx<'_>) -> Vec<ResolvedMcp> {
    catalog.mcps_for(ctx, &catalog.conflicts(false), |_, _| {})
}

impl Catalog {
    pub(crate) fn mcps_for<'a>(
        &'a self,
        ctx: &ResolveCtx<'_>,
        conflicts: &Conflicts<'_>,
        mut skip: impl FnMut(&'a str, Option<&'static str>),
    ) -> Vec<ResolvedMcp> {
        let mut out = vec![];
        for e in self.eligible(ctx).filter(|e| conflicts.allows_mcp(&e.id, true)) {
            let Some(m) = offer::for_agent(e, ctx.kind, |mode| skip(&e.id, Some(mode))) else { continue };
            let route = match (m.via.as_str(), self.gateway_enabled) {
                ("direct", _) => Route::Direct,
                (_, false) if m.via == "gateway" || m.scope == "project" || e.mcp_ext.as_ref().is_some_and(|x| x.lazy) => {
                    skip(&e.id, None);
                    continue;
                }
                (_, true) if e.id == GATEWAY_PLUGIN => continue,
                (_, true) => Route::Gateway,
                (_, false) => Route::Direct,
            };
            out.push(ResolvedMcp { id: e.id.clone(), plugin: true, route, digest: None });
        }
        out.extend(self.user_mcps(Some(ctx), conflicts, skip));
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Explicit,
    LegacyGatewayOnly,
}

fn reaches(agents: &[String], ctx: &ResolveCtx<'_>) -> bool {
    ctx.role.is_none()
        && (agents.is_empty() || decl::Want { agents: agents.to_vec(), ..Default::default() }.reaches(ctx.tool, ctx.kind, ctx.account))
}

impl Catalog {
    pub fn selected_skills(&self, ctx: &ResolveCtx<'_>) -> impl Iterator<Item = (&String, &crate::config::Skill)> {
        self.skills
            .iter()
            .filter(move |(name, skill)| (skill.global || self.group_mounts.skills.contains(*name)) && reaches(&skill.agents, ctx))
    }

    /// A missing context lists the gateway inventory, before per-session agent filtering.
    pub(crate) fn user_mcps<'a>(
        &'a self,
        ctx: Option<&ResolveCtx<'_>>,
        conflicts: &Conflicts<'_>,
        mut skip: impl FnMut(&'a str, Option<&'static str>),
    ) -> Vec<ResolvedMcp> {
        let mut seen = std::collections::BTreeSet::new();
        let mut out = vec![];
        for name in self.legacy_servers.iter().chain(self.mcps.keys()) {
            if !seen.insert(name) || !conflicts.allows_mcp(name, false) {
                continue;
            }
            let Some(m) = self.mcps.get(name) else { continue };
            let source = if m.global == Some(true) || self.group_mounts.mcps.contains(name) {
                Source::Explicit
            } else if m.global.is_none() && self.legacy_servers.contains(name) {
                Source::LegacyGatewayOnly
            } else {
                continue;
            };
            if ctx.is_some_and(|ctx| !reaches(&m.agents, ctx)) {
                continue;
            }
            match user_route(m, source, self.gateway_enabled) {
                Ok(Some(route)) => {
                    let digest = (route == Route::Direct).then(|| mcp_spec_digest(m));
                    out.push(ResolvedMcp { id: name.clone(), plugin: false, route, digest });
                }
                Ok(None) => {}
                Err(mode) => skip(name, mode),
            }
        }
        out
    }
}

/// As for plugin MCPs, None as a skip reason means the required gateway is off.
fn user_route(m: &Mcp, source: Source, gateway: bool) -> Result<Option<Route>, Option<&'static str>> {
    if !m.stdio() {
        return Err(Some("HTTP/SSE (.mcp.json)"));
    }
    if m.via == Via::Direct && (m.lazy || m.scope == Some(Scope::Project)) {
        return Err(Some("via = direct + lazy / scope = project"));
    }
    if source == Source::LegacyGatewayOnly && m.via == Via::Direct {
        return Err(Some("settings.servers + via = direct"));
    }
    if !gateway && (m.lazy || m.scope == Some(Scope::Project)) {
        return Err(None);
    }
    match (source, m.via, gateway) {
        (Source::LegacyGatewayOnly, _, false) => Ok(None),
        (Source::Explicit, Via::Direct, _) | (Source::Explicit, Via::Auto, false) => Ok(Some(Route::Direct)),
        (_, _, true) => Ok(Some(Route::Gateway)),
        (Source::Explicit, Via::Gateway, false) => Err(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{McpEntry, McpExt, SkillSpec};

    #[test]
    fn digest_tracks_the_stdio_spec_and_receipt_but_not_eligibility() {
        let def = Mcp {
            command: "cmd".into(),
            args: vec!["a".into(), "b".into()],
            env: [("Z".into(), "test-secret".into()), ("A".into(), "1".into())].into(),
            global: Some(true),
            ..Default::default()
        };
        let digest = mcp_spec_digest(&def);
        assert_eq!(digest.len(), 64);
        let mut other = def.clone();
        other.env = def.env.clone().into_iter().rev().collect();
        other.agents.push("claude".into());
        other.global = Some(false);
        assert_eq!(mcp_spec_digest(&other), digest);
        let receipt = |m| {
            let cat = Catalog { mcps: [("demo".into(), m)].into(), ..Default::default() };
            resolve(&cat, &ResolveCtx { kind: "claude", ..Default::default() }).receipt(&cat, "claude", None)
        };
        let original = receipt(def.clone());
        assert!(!serde_json::to_string(&original).unwrap().contains("test-secret"));
        for changed in [
            Mcp { command: "other".into(), ..def.clone() },
            Mcp { args: vec!["ab".into()], ..def.clone() },
            Mcp { env: [("Z".into(), "new".into()), ("A".into(), "1".into())].into(), ..def.clone() },
            Mcp { via: Via::Direct, ..def.clone() },
            Mcp { scope: Some(Scope::Session), ..def.clone() },
            Mcp { lazy: true, ..def.clone() },
            Mcp { idle_minutes: Some(1), ..def.clone() },
        ] {
            assert_ne!(mcp_spec_digest(&changed), digest);
            assert_ne!(receipt(changed), original);
        }
    }

    #[test]
    fn skill_exports_and_selected_user_sources_respect_the_agent_and_role() {
        let exports = SkillSpec { targets: vec!["pi".into()], items: [("pi".into(), vec!["go".into()])].into() };
        let entry = Entry { id: "pack".into(), enabled: true, skill_exports: Some(exports), ..Default::default() };
        let mut cat = Catalog { entries: vec![entry], ..Default::default() };
        for name in ["bound", "global", "other"] {
            cat.skills.insert(name.into(), Skill { global: name == "global", path: name.into(), agents: vec!["pi:work".into()] });
        }
        cat.group_mounts.skills.extend(["bound".into(), "global".into()]);
        let ctx = ResolveCtx { tool: "custom", kind: "pi", account: "work", ..Default::default() };
        let plan = resolve(&cat, &ctx);
        let [
            ResolvedSkill::Plugin { entry, items: Some(items) },
            ResolvedSkill::User { name: "bound", .. },
            ResolvedSkill::User { name: "global", .. },
        ] = plan.skills.as_slice()
        else {
            panic!("wrong skill selection")
        };
        assert_eq!(entry.id, "pack");
        assert_eq!(*items, ["go"]);
        assert!(resolve(&cat, &ResolveCtx { role: Some(RouterRole::Project), ..ctx }).skills.is_empty());
        assert!(resolve(&cat, &ResolveCtx { kind: "omp", ..ctx }).skills.is_empty());
        assert_eq!(resolve(&cat, &ResolveCtx { account: "personal", ..ctx }).skills.len(), 1);
    }

    #[test]
    fn conflicting_sources_are_all_excluded_before_routing_or_writing() {
        let ctx = ResolveCtx { kind: "codex", tool: "codex", ..Default::default() };
        let mut cat = Catalog::default();
        for id in ["foo.bar", "foo-bar", "tools", "aca", "mcp.x", "user-y", "plug-in", "aca-alias", "cache", "valid"] {
            cat.mcps.insert(id.into(), Mcp { command: "x".into(), global: Some(true), via: Via::Direct, ..Default::default() });
        }
        for id in ["foo.bar", "foo-bar", "book"] {
            cat.skills.insert(id.into(), Skill { global: true, ..Default::default() });
        }
        for id in ["plug.in", "alias", "user.book", "mcp.cache", "dup.same", "dup-same"] {
            let dir = id != "plug.in" && id != "alias";
            cat.entries.push(Entry {
                id: id.into(),
                enabled: true,
                agents: if dir { [("codex".into(), "src".into())].into() } else { Default::default() },
                mcp: (!dir).then(|| McpEntry { via: "direct".into(), ..Default::default() }),
                ..Default::default()
            });
        }
        for gateway in [false, true] {
            cat.gateway_enabled = gateway;
            let plan = resolve(&cat, &ctx);
            assert_eq!(plan.mcps, resolve_mcps(&cat, &ctx));
            assert_eq!(plan.mcps.len(), 1);
            assert_eq!(plan.mcps[0].id, "valid");
            assert!(plan.skills.is_empty() && plan.dirs.is_empty());
            for (a, b) in [
                ("foo.bar", "foo-bar"),
                ("plug.in", "plug-in"),
                ("[skills.book]", "user.book"),
                ("[mcps.aca-alias]", "plugin[alias]"),
                ("[mcps.cache]", "mcp.cache"),
                ("dup.same", "dup-same"),
                ("[mcps.tools]", "aca[tools]"),
                ("[mcps.aca]", "aca[aca]"),
                ("mcp.x", "aca[mcp-]"),
                ("user-y", "aca[user-]"),
            ] {
                assert!(plan.notes.iter().any(|n| n.contains(a) && n.contains(b)), "{a} {b}: {:?}", plan.notes);
            }
        }
    }

    #[test]
    fn user_routes_cover_every_eligibility_and_gateway_combination() {
        let ctx = ResolveCtx { tool: "custom", kind: "claude", account: "work", ..Default::default() };
        for global in [None, Some(false), Some(true)] {
            for bound in [false, true] {
                for legacy in [false, true] {
                    for gateway in [false, true] {
                        for via in [Via::Auto, Via::Direct, Via::Gateway] {
                            let mut cat = Catalog { gateway_enabled: gateway, ..Default::default() };
                            let m = Mcp { command: "test".into(), global, via, ..Default::default() };
                            cat.mcps.insert("x".into(), m);
                            if legacy {
                                cat.legacy_servers = vec!["x".into(), "x".into()];
                            }
                            if bound {
                                cat.group_mounts.mcps.insert("x".into());
                            }
                            let explicit = bound || global == Some(true);
                            let inherited = !bound && global.is_none() && legacy;
                            let expected = if explicit && (via == Via::Direct || (via == Via::Auto && !gateway)) {
                                Some(Route::Direct)
                            } else if (explicit || inherited) && via != Via::Direct && gateway {
                                Some(Route::Gateway)
                            } else {
                                None
                            };
                            let routes: Vec<_> = resolve_mcps(&cat, &ctx).into_iter().map(|m| m.route).collect();
                            assert_eq!(routes, expected.into_iter().collect::<Vec<_>>(), "{global:?} {bound} {legacy} {gateway} {via:?}");
                            if expected == Some(Route::Direct) {
                                let plan = resolve(&cat, &ctx);
                                assert_eq!(plan.mcps, resolve_mcps(&cat, &ctx));
                                assert!(plan.skipped.is_empty());
                                let digest = mcp_spec_digest(&cat.mcps["x"]);
                                let mounted = crate::mount::materialize(&plan, None);
                                assert_eq!(mounted.mcp.len(), 1);
                                assert_eq!(mounted.mcp[0].0, "x");
                                assert_eq!(mounted.mcp[0].1, ["mcp", "exec", "x", "--digest", &digest]);
                            }
                            let mut warnings = vec![];
                            cat.user_mcps(Some(&ctx), &cat.conflicts(false), |_, why| warnings.push(why));
                            assert_eq!(
                                !warnings.is_empty(),
                                (inherited && via == Via::Direct) || (explicit && via == Via::Gateway && !gateway)
                            );
                            cat.mcps.get_mut("x").unwrap().lazy = true;
                            let plan = resolve(&cat, &ctx);
                            let lazy = expected.filter(|r| *r == Route::Gateway);
                            assert_eq!(plan.mcps.iter().map(|m| m.route).collect::<Vec<_>>(), lazy.into_iter().collect::<Vec<_>>());
                            assert_eq!(plan.skipped.len(), usize::from((explicit || inherited) && lazy.is_none()));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn user_scope_filters_and_stage_guards_are_checked_before_routing() {
        let ctx = ResolveCtx { tool: "custom", kind: "claude", account: "work", ..Default::default() };
        let mut cat = Catalog { gateway_enabled: true, ..Default::default() };
        let mut m = Mcp { global: Some(true), agents: vec!["claude:work".into()], command: "x".into(), ..Default::default() };
        cat.skills.insert("s".into(), crate::config::Skill { agents: vec!["custom:*".into()], ..Default::default() });
        assert_eq!(cat.selected_skills(&ctx).count(), 0);
        cat.group_mounts.skills.insert("s".into());
        assert_eq!(cat.selected_skills(&ctx).count(), 1);
        cat.mcps.insert("x".into(), m.clone());
        for excluded in [ResolveCtx { account: "other", ..ctx }, ResolveCtx { role: Some(RouterRole::Desk), ..ctx }] {
            assert!(resolve_mcps(&cat, &excluded).is_empty());
        }
        assert_eq!(resolve_mcps(&cat, &ctx).len(), 1);
        for via in [Via::Auto, Via::Gateway, Via::Direct] {
            for gateway in [true, false] {
                for (scope, lazy) in [(Some(Scope::Project), false), (None, true)] {
                    m.via = via;
                    m.scope = scope;
                    m.lazy = lazy;
                    cat.gateway_enabled = gateway;
                    cat.mcps.insert("x".into(), m.clone());
                    let plan = resolve(&cat, &ctx);
                    if via != Via::Direct {
                        if gateway {
                            assert!(plan.needs_relay() && plan.skipped.is_empty());
                            assert_eq!(plan.mcps[0].route, Route::Gateway);
                        } else {
                            assert!(plan.mcps.is_empty() && !plan.needs_relay());
                            assert_eq!(plan.skipped, [("x", None)]);
                        }
                        continue;
                    }
                    assert!(!plan.needs_relay() && plan.mcps.is_empty());
                    let [(id, Some(mode))] = &plan.skipped[..] else { panic!("missing stage diagnostic") };
                    assert_eq!(*id, "x");
                    crate::i18n::with(crate::i18n::Lang::En, || {
                        assert!(offer::mcp_warning(id, mode).contains("not supported yet"));
                    });
                    assert!(resolve_mcps(&cat, &ctx).is_empty());
                }
            }
        }
        cat.mcps.insert("x".into(), Mcp { global: Some(true), url: Some("https://example.org".into()), ..Default::default() });
        assert!(resolve(&cat, &ctx).skipped[0].1.unwrap().contains(".mcp.json"));
    }

    #[test]
    fn unsupported_or_unreachable_servers_never_request_a_relay_or_fall_back_to_direct() {
        let ctx = ResolveCtx { kind: "claude", tool: "claude", ..Default::default() };
        for (via, scope, lazy, gateway_enabled) in [
            ("gateway", "shared", false, false),
            ("auto", "project", false, false),
            ("direct", "project", false, true),
            ("direct", "shared", true, true),
            ("auto", "session", true, false),
            ("gateway", "shared", true, false),
        ] {
            let e = Entry {
                id: "x".into(),
                enabled: true,
                mcp: Some(McpEntry { via: via.into(), scope: scope.into(), ..Default::default() }),
                mcp_ext: Some(McpExt { lazy, ..Default::default() }),
                ..Default::default()
            };
            let catalog = Catalog { gateway_enabled, entries: vec![e], ..Default::default() };
            let plan = resolve(&catalog, &ctx);
            assert!(plan.mcps.is_empty() && !plan.needs_relay());
            assert_eq!(plan.skipped.len(), 1);
            assert!(resolve_mcps(&catalog, &ctx).is_empty());
        }
    }

    #[test]
    fn only_tools_visible_to_the_role_count_toward_the_relay() {
        let router =
            Entry { id: "aca.router".into(), enabled: true, role: "router".into(), tools: vec!["groups".into()], ..Default::default() };
        let mut catalog = Catalog { entries: vec![router], ..Default::default() };
        let project = ResolveCtx { kind: "claude", tool: "claude", role: Some(RouterRole::Project), ..Default::default() };
        let desk = ResolveCtx { role: Some(RouterRole::Desk), ..project };
        for gateway in [false, true] {
            catalog.gateway_enabled = gateway;
            assert!(!resolve(&catalog, &project).needs_relay());
            let plan = resolve(&catalog, &desk);
            assert!(plan.needs_relay() && plan.mcps.is_empty());
            let bindings = crate::mount::materialize(&plan, None);
            assert_eq!(bindings.mcp[0].1[1], if gateway { "gateway" } else { "tools" });
        }
    }
}
