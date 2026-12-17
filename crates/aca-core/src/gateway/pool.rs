//! Instance keys contain launch credentials. Only the public server and session names leave the pool.
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use super::down::Down;
use super::schema::{SchemaCacheKey, digest};
use super::serve::Client;
use super::{SessionContext, Spec, dir};
use crate::config::Scope;
use crate::store::Session;
use crate::{agent, mount, plugin, runtime, worktree};

pub(super) fn base() -> &'static BTreeMap<OsString, OsString> {
    static BASE: OnceLock<BTreeMap<OsString, OsString>> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut env: BTreeMap<_, _> = std::env::vars_os()
            .filter(|(k, _)| {
                matches!(k.to_str(), Some("HOME" | "ACA_HOME" | "LANG" | "TMPDIR" | "USER" | "LOGNAME"))
                    || k.as_encoded_bytes().starts_with(b"LC_")
            })
            .collect();
        if let Some(home) = env.get_mut(std::ffi::OsStr::new("ACA_HOME"))
            && !home.is_empty()
            && let Ok(abs) = std::path::absolute(&*home)
        {
            *home = abs.into();
        }
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        let mut path = std::env::join_paths(std::env::split_paths(&path).filter(|p| p.is_absolute())).unwrap();
        if path.is_empty() {
            path = "/usr/bin:/bin".into();
        }
        env.insert("PATH".into(), path);
        env.insert("ACA_BIN".into(), agent::self_exe().into());
        env
    })
}

pub(super) fn serve_command() -> Command {
    let mut cmd = Command::new(agent::self_exe());
    cmd.arg0("aca-gateway").args(["plugin", "gateway", "serve"]).current_dir(dir()).env_clear().envs(base());
    if cfg!(debug_assertions)
        && let Some(unit) = std::env::var_os("ACA_GATEWAY_IDLE_UNIT_MS")
    {
        cmd.env("ACA_GATEWAY_IDLE_UNIT_MS", unit);
    }
    cmd
}

pub(super) fn allowed(key: &str) -> bool {
    !key.is_empty()
        && !key.contains(['=', '\0'])
        && !mount::MCP_ENV.contains(&key)
        && !matches!(
            key,
            "ACA_ATTEMPT_ID"
                | "ACA_ROUTER_SHIFT"
                | "ACA_ROUTER_GROUP"
                | "ACA_PLUGIN_DIR"
                | "ACA_PLUGIN_ROOT"
                | "ACA_GATEWAY_TOOLS"
                | "ACA_GATEWAY_IDLE_UNIT_MS"
                | "TERN_PANE"
                | "TERN_SOCK"
                | "TERN_DAEMON_SOCKET"
                | "REX_SESSION"
                | "REX_SERVER"
        )
}

#[derive(Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(super) struct BackendHandle {
    pub kind: String,
    pub endpoint: String,
}

impl BackendHandle {
    pub fn apply(&self, cmd: &mut Command) {
        if !self.kind.is_empty() {
            cmd.env("ACA_BACKEND", &self.kind);
        }
        if !self.endpoint.is_empty() {
            let key = match self.kind.as_str() {
                "rex" => "REX_SERVER",
                "tern" => {
                    cmd.env("TERN_SOCK", &self.endpoint);
                    "TERN_DAEMON_SOCKET"
                }
                _ => "ACA_TMUX_SOCKET",
            };
            cmd.env(key, &self.endpoint);
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize)]
pub(super) enum InstanceScope {
    Shared,
    Project(PathBuf),
    Session { id: String, run_gen: u64, instance_token: String },
}

impl InstanceScope {
    pub fn session(&self) -> &str {
        match self {
            Self::Session { id, .. } => id,
            _ => "",
        }
    }

    pub fn apply(&self, cmd: &mut Command, backend: &BackendHandle) {
        if let Self::Session { id, run_gen, instance_token } = self {
            cmd.env("ACA_SESSION_ID", id).env("ACA_GATEWAY_TOOLS", "1");
            if *run_gen != 0 {
                cmd.env("ACA_RUN_GEN", run_gen.to_string()).env("ACA_INSTANCE_TOKEN", instance_token);
            }
            backend.apply(cmd);
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct InstanceKey {
    pub server_id: String,
    pub scope: InstanceScope,
    pub spec_digest: String,
    pub schema: SchemaCacheKey,
}

impl InstanceKey {
    pub fn resolve(spec: &Spec, ctx: &SessionContext, client: &Client) -> Option<Self> {
        let dir = Path::new(&ctx.session.dir);
        let scope = match spec.scope {
            Scope::Shared => InstanceScope::Shared,
            _ if client.session.is_empty() || !dir.is_absolute() => return None,
            Scope::Project => InstanceScope::Project(worktree::worktree_root(dir).ok()?),
            Scope::Session => client.instance(),
        };
        let project = match &scope {
            InstanceScope::Project(root) => Some(root.as_path()),
            _ => None,
        };
        let schema = SchemaCacheKey::for_spec(spec, &ctx.session, &client.backend, project)?;
        let spec_digest = digest((&schema, spec.lazy, spec.idle_minutes));
        Some(Self { server_id: spec.name.clone(), scope, spec_digest, schema })
    }
}

impl SchemaCacheKey {
    fn for_spec(spec: &Spec, s: &Session, backend: &BackendHandle, project: Option<&Path>) -> Option<Self> {
        let (cwd, session) = match spec.scope {
            Scope::Shared => (String::new(), None),
            Scope::Project => (project?.to_str()?.to_owned(), None),
            Scope::Session => (Path::new(&s.dir).canonicalize().ok()?.to_str()?.into(), Some((&s.id, backend, &s.parent))),
        };
        // The plugin wrapper argv alone doesn't change when a linked manifest or its settings change.
        let mut schema = SchemaCacheKey {
            provider_id: spec.provider_id.clone(),
            scope_kind: match spec.scope {
                Scope::Shared => "shared",
                Scope::Project => "project",
                Scope::Session => "session",
            }
            .into(),
            effective_canonical_cwd: cwd,
            context_digest: digest(session),
            env_digest: digest(spec.env.iter().map(|(k, v)| (k, v)).collect::<BTreeMap<_, _>>()),
            ..SchemaCacheKey::new()
        };
        let plugin = if let Some(id) = &spec.plugin {
            let e = plugin::read_registry_ro().ok()?.into_iter().find(|e| &e.id == id)?;
            let (m, _) = plugin::read_manifest(Path::new(&e.path)).ok()?;
            schema.settings_digest = digest(plugin::decl::settings(id, &m));
            schema.plugin_version = m.version;
            let mcp = m.agent.mcp?;
            if mcp.lazy != spec.lazy
                || mcp.idle_minutes != spec.idle_minutes
                || mcp.via == "direct"
                || super::plugin_scope(&mcp.scope) != spec.scope
            {
                return None;
            }
            Some((Path::new(&e.path).canonicalize().ok()?, e.path, mcp.command))
        } else {
            None
        };
        schema.effective_cmd_digest = digest((&spec.command, &spec.args, plugin));
        Some(schema)
    }
}

/// Reuse the negotiated protocol in the cache without starting a gateway or a downstream.
pub(crate) fn live_schema_keys(
    catalog: &mount::Catalog,
    ctx: &mount::ResolveCtx<'_>,
    s: &Session,
    record: Option<&runtime::SessionMountRecord>,
) -> Vec<String> {
    if !catalog.gateway_enabled || dir().is_symlink() || !dir().join("schemas").symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return vec![];
    }
    let mut backends = vec![];
    if let Some(c) = record.and_then(|r| r.committed.as_ref()) {
        // A committed tmux endpoint is the server identity, not the relay's socket label.
        let endpoint = if c.backend_kind == "tmux" || c.backend_kind.is_empty() {
            std::env::var("ACA_TMUX_SOCKET").unwrap_or_default()
        } else {
            c.backend_endpoint.clone()
        };
        backends.push(BackendHandle { kind: c.backend_kind.clone(), endpoint });
    }
    if let Some(p) = record.and_then(|r| r.pending.as_ref()) {
        backends.push(BackendHandle { kind: p.backend_kind.clone(), endpoint: p.backend_endpoint.clone() });
    }
    if backends.is_empty() {
        backends.push(BackendHandle::default());
    }
    let specs = if s.id.is_empty() { super::catalog_specs(catalog) } else { super::available(catalog, ctx) };
    let project = if !s.id.is_empty() && specs.iter().any(|spec| spec.scope == Scope::Project) {
        worktree::worktree_root(Path::new(&s.dir)).ok()
    } else {
        None
    };
    let mut keys = vec![];
    for spec in specs.into_iter().filter(|spec| !spec.tools) {
        for backend in &backends {
            if let Some(schema) = SchemaCacheKey::for_spec(&spec, s, backend, project.as_deref()).and_then(|key| key.load()) {
                keys.push(schema.key_hash);
            }
        }
    }
    keys
}

#[derive(Default)]
pub(super) struct Pool {
    pub stopping: bool,
    pub clients: Vec<Arc<Client>>,
    pub downs: HashMap<InstanceKey, Arc<Down>>,
}

impl Pool {
    pub fn remove(&mut self, client: &Client) -> Vec<Arc<Down>> {
        self.clients.retain(|c| c.id != client.id);
        self.downs.extract_if(|_, d| d.detach(client.id)).map(|(_, d)| d).collect()
    }
}
