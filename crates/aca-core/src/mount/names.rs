//! Keep source IDs separate from MCP transport names and shared plugin cache paths.

use std::collections::{BTreeMap, BTreeSet};

use super::{Catalog, Plan, RELAY_SERVER, ResolvedMcp, ResolvedSkill, Route};
use crate::config::Via;
use crate::plugin::safe;
use crate::tr;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Source<'a> {
    Mcp(&'a str),
    PluginMcp(&'a str),
    Skill(&'a str),
    Plugin(&'a str),
    Reserved(&'static str),
}

use Source::*;

impl Source<'_> {
    fn label(&self) -> String {
        match self {
            Mcp(id) => format!("[mcps.{id}]"),
            Skill(id) => format!("[skills.{id}]"),
            PluginMcp(id) => format!("plugin[{id}].mcp"),
            Plugin(id) => format!("plugin[{id}]"),
            Reserved(name) => format!("aca[{name}]"),
        }
    }
}

pub(super) fn warning(detail: &str) -> String {
    tr!("挂载名称冲突，已跳过 {detail}", "skipping conflicting mount names {detail}")
}

#[derive(Default)]
pub(crate) struct Conflicts<'a> {
    pub(super) denied: BTreeSet<Source<'a>>,
    pub(super) notes: Vec<String>,
}

impl Conflicts<'_> {
    pub(crate) fn allows_mcp(&self, id: &str, plugin: bool) -> bool {
        !self.denied.contains(&if plugin { PluginMcp(id) } else { Mcp(id) })
    }
}

#[derive(Default)]
struct Names<'a>(BTreeMap<String, Vec<Source<'a>>>);

impl<'a> Names<'a> {
    fn claim(&mut self, key: String, source: Source<'a>) {
        self.0.entry(key).or_default().push(source);
    }

    fn plugin(&mut self, id: &'a str) {
        let name = safe(id);
        let key = format!("plugins/{name}");
        if let Some(prefix) = reserved_prefix(&name) {
            self.claim(key.clone(), Reserved(prefix));
        }
        self.claim(key, Plugin(id));
    }

    fn mcp(&mut self, id: &'a str, plugin: bool, direct: bool) {
        let source = if plugin { PluginMcp(id) } else { Mcp(id) };
        let name = safe(id);
        let key = format!("MCP/{name}");
        if let Some(reserved) = match name.as_str() {
            RELAY_SERVER => Some(RELAY_SERVER),
            "tools" => Some("tools"),
            _ => reserved_prefix(&name),
        } {
            self.claim(key.clone(), Reserved(reserved));
        }
        self.claim(key, source);
        if direct {
            let transport = direct_name(id, plugin);
            // A direct transport and its Codex cache directory are one-to-one.
            self.claim(format!("plugins/mcp-{transport}"), source);
        }
    }

    fn conflicts(self) -> Conflicts<'a> {
        let mut out = Conflicts::default();
        for (key, sources) in self.0 {
            if sources.len() > 1 && !sources.iter().all(|s| out.denied.contains(s)) {
                let labels = sources.iter().map(Source::label).collect::<Vec<_>>().join(", ");
                out.notes.push(format!("{key} ({labels})"));
                out.denied.extend(sources);
            }
        }
        out
    }
}

fn reserved_prefix(name: &str) -> Option<&'static str> {
    ["mcp-", "user-"].into_iter().find(|prefix| name.starts_with(prefix))
}

fn direct_name(id: &str, plugin: bool) -> String {
    if plugin { format!("aca-{}", safe(id)) } else { safe(id) }
}

impl ResolvedMcp {
    pub fn transport_name(&self) -> String {
        direct_name(&self.id, self.plugin && self.route == Route::Direct)
    }
}

impl Catalog {
    /// Inventory names are shared across accounts and groups. MCP-only checks never inspect skills.
    pub(crate) fn conflicts(&self, skills: bool) -> Conflicts<'_> {
        let mut names = Names::default();
        for e in &self.entries {
            names.plugin(&e.id);
            if e.enabled
                && let Some(m) = &e.mcp
            {
                names.mcp(&e.id, true, m.via == "direct" || (!self.gateway_enabled && m.via != "gateway"));
            }
        }
        for (id, m) in &self.mcps {
            names.mcp(id, false, m.via == Via::Direct || (!self.gateway_enabled && m.via == Via::Auto));
        }
        if skills {
            for id in self.skills.keys() {
                names.claim(format!("plugins/user-{}", safe(id)), Skill(id));
            }
        }
        names.conflicts()
    }
}

impl Plan<'_> {
    /// Check actual destinations again before any copy or link can overwrite another provider.
    pub(super) fn conflicts(&self) -> Conflicts<'_> {
        let mut names = Names::default();
        for (entry, _) in &self.dirs {
            names.plugin(&entry.id);
        }
        for skill in &self.skills {
            if let ResolvedSkill::User { name, .. } = skill {
                names.claim(format!("plugins/user-{}", safe(name)), Skill(name));
            }
        }
        for m in &self.mcps {
            names.mcp(&m.id, m.plugin, m.route == Route::Direct);
        }
        names.conflicts()
    }
}
