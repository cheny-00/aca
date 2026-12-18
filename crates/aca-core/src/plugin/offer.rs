//! Which enabled plugins, MCP servers and tools a session can use.

use super::{Entry, McpEntry, decl::Want};
use crate::store::RouterRole;
use crate::tr;

/// The router plugin's tools only the desk gets: it looks across every project, a project's router only at its own (listing
/// the projects; bringing sessions back after a restart, stopping them)
const DESK_ONLY: &[&str] = &["groups", "restore", "stop"];

impl Entry {
    pub fn for_role(&self, role: Option<RouterRole>) -> bool {
        match self.role.as_str() {
            "router" => role.is_some(),
            "desk" => role == Some(RouterRole::Desk),
            _ => role.is_none(),
        }
    }

    pub fn offers_action(&self, action: &str, role: Option<RouterRole>) -> bool {
        self.for_role(role) && (self.id != "aca.router" || !DESK_ONLY.contains(&action) || role == Some(RouterRole::Desk))
    }

    pub fn reaches(&self, role: Option<RouterRole>, want: Option<&Want>, tool: &str, kind: &str, account: &str) -> bool {
        self.enabled && self.for_role(role) && want.is_none_or(|w| w.reaches(tool, kind, account))
    }

    pub fn tools_for(&self, want: Option<&Want>, role: Option<RouterRole>) -> Vec<String> {
        let mut tools = agent_tools(self, want);
        tools.retain(|id| self.offers_action(id, role));
        tools
    }
}

impl Want {
    /// Whether this session gets it: `tool` is the session's tool name (the one after `aca new`), `kind` is which built-in
    /// tool it starts as (claude / codex); either matches. `account` is the account name
    pub fn reaches(&self, tool: &str, kind: &str, account: &str) -> bool {
        let named = |t: &str| t == tool || t == kind;
        self.agents.is_empty()
            || self.agents.iter().any(|a| match a.split_once(':') {
                Some((t, "*")) => named(t),
                Some((t, acc)) => named(t) && acc == account,
                None => named(a),
            })
    }
}

/// The tools this plugin gives agents now (command ids, in manifest order)
pub fn agent_tools(e: &Entry, w: Option<&Want>) -> Vec<String> {
    match w.and_then(|w| w.tools.as_ref()) {
        None => e.tools.clone(),
        Some(l) => e.tools.iter().chain(&e.tools_ask).filter(|t| l.contains(t)).cloned().collect(),
    }
}

/// Keep translation outside resolution: choosing a language may read config.toml.
pub(crate) fn check_mcp(via: &str, scope: &str, lazy: bool) -> Result<(), &'static str> {
    match (scope, lazy) {
        ("project", _) if via == "direct" => Err("via = direct + scope = project"),
        (_, true) if via == "direct" => Err("via = direct + lazy = true"),
        _ => Ok(()),
    }
}

pub(crate) fn mcp_warning(id: &str, mode: &str) -> String {
    tr!("{id} 的 MCP 暂不挂载，{mode} 尚未启用", "skipping MCP for {id}, {mode} is not supported yet")
}

pub(crate) fn supported_mcp(e: &Entry, warn: impl FnOnce(&'static str)) -> Option<&McpEntry> {
    let m = e.mcp.as_ref()?;
    if let Err(mode) = check_mcp(&m.via, &m.scope, e.mcp_ext.as_ref().is_some_and(|x| x.lazy)) {
        warn(mode);
        return None;
    }
    Some(m)
}

pub fn targets(m: &McpEntry, kind: &str) -> bool {
    m.targets.is_empty() || m.targets.iter().any(|t| t == kind)
}

pub(crate) fn for_agent<'a>(e: &'a Entry, kind: &str, warn: impl FnOnce(&'static str)) -> Option<&'a McpEntry> {
    supported_mcp(e, warn).filter(|m| targets(m, kind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::safe;
    use std::path::Path;

    #[test]
    fn unsupported_mcp_modes_do_not_reach_direct_mounts_or_signatures() {
        for (scope, lazy) in [("project", false), ("shared", true), ("session", true), ("session", false)] {
            let (m, warnings) = super::super::parse(&format!(
                "id = 'x'\nname = 'X'\nversion = '1'\n[agent.mcp]\ncommand = ['x']\nvia = 'direct'\nscope = '{scope}'\nlazy = {lazy}\nidle_minutes = 5"
            )).unwrap();
            assert!(warnings.is_empty());
            let mut e = super::super::derived(Path::new("."), &m, &mut vec![]).unwrap();
            let mut note = String::new();
            let skipped = scope == "project" || lazy;
            assert_eq!(for_agent(&e, "pi", |s| note.push_str(s)).is_none(), skipped);
            assert_eq!(note.contains(if lazy { "lazy" } else { "project" }), skipped);
            for via in ["", "auto", "gateway"] {
                e.mcp.as_mut().unwrap().via = via.into();
                assert!(for_agent(&e, "pi", |_| {}).is_some());
            }
        }
    }

    #[test]
    fn ids_become_names_codex_and_mcp_accept() {
        assert_eq!(safe("aca.delegate"), "aca-delegate");
        assert_eq!(safe("owner/gh:glance_1"), "owner-gh-glance_1");
    }
}
