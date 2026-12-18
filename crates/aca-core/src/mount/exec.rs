//! Authenticated stdio entry point for a direct user MCP server.

use std::env;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use super::{Catalog, ResolveCtx, Route, resolve_mcps};
use crate::paths::{self, Res};
use crate::runtime::{self, MountState};
use crate::store::Store;
use crate::{agent, config, plugin, tr, worktree};

fn denied() -> String {
    tr!("MCP 会话身份无效或已撤销", "invalid or revoked MCP session identity")
}

/// A child may ask for its servers before the runner has acknowledged spawn.
fn backend(id: &str, generation: u64, token: &str) -> Res<String> {
    let record = runtime::load_mount_record(id).map_err(|_| denied())?.ok_or_else(denied)?;
    if let Some(c) = &record.committed
        && c.receipt.state == MountState::Committed
        && c.run_gen == generation
        && c.instance_token == token
    {
        return Ok(c.backend_kind.clone());
    }
    if let Some(p) = record.pending
        && !p.attempt_id.is_empty()
        && record.committed.is_none_or(|c| c.run_gen < p.run_gen)
        && p.receipt.state == MountState::Committed
        && p.run_gen == generation
        && p.instance_token == token
    {
        return Ok(p.backend_kind);
    }
    Err(denied())
}

pub fn exec_mcp(name: &str, digest: &str) -> Res<i32> {
    let required = |key| env::var(key).ok().filter(|s| !s.trim().is_empty()).ok_or_else(denied);
    let id = required("ACA_SESSION_ID")?;
    let generation = required("ACA_RUN_GEN")?.parse::<u64>().ok().filter(|g| *g > 0).ok_or_else(denied)?;
    let token = required("ACA_INSTANCE_TOKEN")?;
    let store = Store::open()?;
    let s = store.get(&id).map_err(|_| denied())?;
    if s.id != id || s.archived > 0 {
        return Err(denied());
    }
    backend(&id, generation, &token)?;
    let changed = || {
        tr!("MCP {name} 的配置或授权已改变，请执行 aca restart {id}", "MCP {name} configuration or access changed, run aca restart {id}")
    };
    let dir = Path::new(&s.dir).canonicalize().map_err(|_| changed())?;
    let root = worktree::worktree_root(&dir).map_err(|_| changed())?;
    // The Git probe can block. Re-read mutable authorization data after it.
    let current = store.get(&id).map_err(|_| denied())?;
    if current.id != id || current.archived > 0 || current.dir != s.dir {
        return Err(denied());
    }
    let s = current;
    let cfg = config::load_ro().map_err(|_| changed())?.unwrap_or_default();
    let (agent, _) = agent::of(&cfg, &s).map_err(|_| changed())?;
    let account = agent::account(&cfg, &*agent, &s.account).map_err(|_| changed())?;
    if !plugin::MCP_AGENTS.contains(&agent.name()) || cfg.sandbox.get(&account.sandbox).is_some_and(|b| b.cage()) {
        return Err(changed());
    }
    let role = store.start_role(&s)?;
    let mut catalog = Catalog::from_config(cfg)?;
    catalog.select_group(&store, &s, role);
    let ctx = ResolveCtx { kind: agent.name(), tool: &s.tool, account: &s.account, role, project_root: Some(&root) };
    let allowed = resolve_mcps(&catalog, &ctx)
        .into_iter()
        .any(|m| !m.plugin && m.id == name && m.route == Route::Direct && m.digest.as_deref() == Some(digest));
    if !allowed {
        return Err(changed());
    }
    let def = &catalog.mcps[name];
    if !def.stdio() || def.env.keys().any(|k| k.is_empty() || k.contains(['=', '\0'])) {
        return Err(changed());
    }
    let mut cmd = Command::new(paths::expand(&def.command));
    cmd.args(&def.args).current_dir(dir).env_clear();
    for (key, value) in env::vars_os() {
        let Some(k) = key.to_str() else { continue };
        if matches!(k, "HOME" | "ACA_HOME" | "PATH" | "LANG" | "TMPDIR") || k.starts_with("LC_") {
            cmd.env(key, value);
        }
    }
    for (key, value) in &def.env {
        if !super::MCP_ENV.contains(&key.as_str()) {
            cmd.env(key, paths::expand(value));
        }
    }
    let err = cmd
        .env("ACA_SESSION_ID", &id)
        .env("ACA_RUN_GEN", generation.to_string())
        .env("ACA_BACKEND", backend(&id, generation, &token)?)
        .env("ACA_INSTANCE_TOKEN", token)
        .env("ACA_TOOL", &s.tool)
        .env("ACA_BIN", agent::self_exe())
        .exec();
    Err(tr!("无法启动 MCP {name}：{err}", "cannot start MCP {name}: {err}"))
}
