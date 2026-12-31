//! Read-only inputs for launch and gateway resolution.

use std::collections::BTreeMap;
use std::path::Path;

use crate::config::{self, Mcp, Skill};
use crate::paths::Res;
use crate::plugin::{self, Entry, decl};
use crate::store::{GroupMounts, RouterRole, Session, Store};

pub(crate) const GATEWAY_PLUGIN: &str = "aca.gateway";
pub(crate) const PEER_PLUGIN: &str = "aca.peer";

#[derive(Default)]
pub struct Catalog {
    pub entries: Vec<Entry>,
    pub wants: BTreeMap<String, decl::Want>,
    pub gateway_enabled: bool,
    pub skills: BTreeMap<String, Skill>,
    pub mcps: BTreeMap<String, Mcp>,
    pub diagnostics: Vec<String>,
    pub legacy_servers: Vec<String>,
    /// Only the exact group's bindings, supplied by the caller with session identity.
    pub group_mounts: GroupMounts,
}

pub(crate) fn server_names(settings: &toml::Table) -> Vec<String> {
    settings
        .get("servers")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

impl Catalog {
    pub fn load() -> Res<Self> {
        Self::from_config(config::load_ro()?.unwrap_or_default())
    }

    pub(crate) fn from_config(cfg: config::Config) -> Res<Self> {
        let entries = plugin::read_registry_ro()?;
        let wants = decl::wants()?;
        let gateway = entries.iter().find(|e| e.id == GATEWAY_PLUGIN);
        let gateway_enabled = gateway.is_some_and(|e| e.enabled);
        let names = match wants.get(GATEWAY_PLUGIN).map(|w| &w.settings).filter(|s| s.contains_key("servers")) {
            Some(settings) => server_names(settings),
            None => gateway
                .and_then(|e| plugin::read_manifest(Path::new(&e.path)).ok())
                .map(|(m, _)| server_names(&m.defaults()))
                .unwrap_or_default(),
        };
        let mut catalog = Self {
            entries,
            wants,
            gateway_enabled,
            skills: cfg.skills,
            mcps: cfg.mcps,
            diagnostics: cfg.diagnostics,
            legacy_servers: names,
            group_mounts: GroupMounts::default(),
        };
        catalog.diagnostics.extend(catalog.conflicts(true).notes.iter().map(|n| super::names::warning(n)));
        for problem in &catalog.diagnostics {
            eprintln!("{problem}");
        }
        Ok(catalog)
    }

    /// Reset between sessions even when the new group is missing or corrupt.
    pub(crate) fn select_group(&mut self, store: &Store, s: &Session, role: Option<RouterRole>) {
        self.group_mounts = if !s.group.is_empty() && role.is_none() {
            store.group_mounts(&s.group).unwrap_or_else(|err| {
                super::note(&err);
                GroupMounts::default()
            })
        } else {
            GroupMounts::default()
        };
    }
}
