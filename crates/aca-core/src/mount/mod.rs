//! Mounting: what plugins give an agent, brought in when it starts. Holds for that launch only; doesn't change the
//! account's config files or write into your repository.
//!
//! - **Claude**: plugin directories via `--plugin-dir` (several allowed); MCP servers written into an `--mcp-config` file
//!   (see agent/claude.rs). While the on/off setting named by the manifest's `[agent] auto` is on, what's given is a copy
//!   in `claude-plugins/<name>/v-<hash>/` with manual invocation restrictions lifted. Otherwise Claude uses the native
//!   plugin directory. User skills get a minimal plugin shell.
//! - **Codex**: it only knows plugins installed in the plugin cache under `CODEX_HOME`, and has no flag to name a directory
//!   per launch (0.162 source: the `-c` layer yields no skill roots). So aca keeps a copy Codex understands in its own data
//!   directory, `codex-plugins/<name>/local/`: the plugin directory copied as is, slash commands turned into skills (Codex
//!   has no custom slash commands), no `.mcp.json` (MCP goes through `-c`); each account's `CODEX_HOME/plugins/cache/aca`
//!   links to `codex-plugins` (created once, config.toml untouched), and launching with
//!   `-c plugins.<name>@aca.enabled=true` turns it on for that launch only. This relies on Codex's internal cache layout,
//!   not a public interface: when something else is already there and the link can't be made, only MCP is mounted, with
//!   the reason in `plugin-logs/mount.log`. MCP is made into copies too: one plugin holding only a `.mcp.json` per server,
//!   `codex-plugins/mcp-<name>/local/`, also turned on per session (see [`codex_mcp_copy`], which also says why not
//!   `-c mcp_servers`). Only when the link can't be made is it `-c mcp_servers.<name>={…}`; that passes only allowlisted
//!   variables to the MCP child process, so the session id has to be written in `env`
//! - **pi / omp**: selected skills and converted commands via managed `--skill` paths. **agy** uses an opt-in global
//!   skills index. **opencode** has no skills projection.
//! - **pi / omp / opencode**: MCP without a plugin directory. For
//!   pi, aca's extension calls `registerMcpServer` for each one when it starts (that list's path is in `ACA_PI_MCP`, see
//!   agent/pi.rs); omp gets them in the `.mcp.json` of a directory passed with `-e`, which it reads as an extension package
//!   (see agent/omp.rs); for opencode they're written into `mcp` of the config layered on at launch (see agent/opencode.rs)
//! - For every agent a plugin's MCP server is `aca plugin mcp <plugin id>`: aca changes to the plugin directory, adds the
//!   plugin's environment (settings, session), then replaces itself with its command
//! - Direct user servers use `aca mcp exec <name> --digest <digest>`. Only the authenticated wrapper reads their environment.
//! - Commands exposed to agents (`expose = ["agent"]`) are wrapped as tools by aca's own `aca plugin tools`; this MCP
//!   server is called `aca`
//! - With the gateway on: plugins' MCP servers (those whose via isn't direct) and commands all
//!   belong to the gateway, and the agent gets just one `aca`, a bridge to the gateway (`aca plugin gateway connect`);
//!   via = direct ones are still attached directly
//!
//! By default nothing is brought: when no enabled plugin gives this session anything, its command line has not one extra
//! argument.

pub mod agy;
mod cache;
mod catalog;
mod claude;
mod codex;
mod exec;
mod names;
mod resolve;
mod skills;
mod stale;

use std::path::Path;

use crate::{paths, plugin};

pub use cache::{MCP_ENV, codex_mcp_copy, gc_sweep, materialize};
pub(crate) use cache::{lease, note};
pub use catalog::Catalog;
pub(crate) use catalog::{GATEWAY_PLUGIN, PEER_PLUGIN, server_names};
pub use claude::{claude_copy, claude_root};
pub use codex::{codex_copy, codex_link, codex_root};
pub use exec::exec_mcp;
pub(crate) use names::Conflicts;
pub(crate) use resolve::resolve_tools;
pub use resolve::{Plan, ResolveCtx, ResolvedMcp, ResolvedSkill, Route, mcp_spec_digest, resolve, resolve_mcps};
pub use skills::sync_skills;
pub(crate) use stale::running_mounts;
pub use stale::{signature, stale, stale_in};

/// Both the gateway relay and the direct commands server use this tool prefix.
pub const RELAY_SERVER: &str = "aca";

pub(crate) use crate::paths::peer_bin_available;
#[cfg(test)]
pub(crate) use crate::paths::with_peer_bin_for_test;

/// Recognize aca's plugin directories when adopting an existing launch.
pub fn owns_path(path: &Path) -> bool {
    if path.components().any(|c| c == std::path::Component::ParentDir) {
        return false;
    }
    // Compare the injected spelling, not the symlink target of a user-supplied alias.
    path.starts_with(claude_root())
        || path.starts_with(codex_root())
        || path.starts_with(paths::data_dir().join("skill-links"))
        || path.starts_with(paths::data_dir().join("agy-plugins"))
        || plugin::read_registry_ro().is_ok_and(|reg| reg.iter().any(|e| e.agents.values().any(|dir| Path::new(dir) == path)))
}
