//! Codex. Hooks are passed at startup with `-c hooks.<event>=…` (its hooks have the same shape as Claude's, so the state
//! handling is shared); the conversation id waits for a hook to report it; it comes up with its title itself and writes it
//! into the pane title (`<title> | <directory>`).
//!
//! Two things to know (tested on 0.159):
//! - **Trust**: Codex asks once at startup about hooks it hasn't seen ("Hooks need review"). After "Trust all" it records
//!   the trust in that `CODEX_HOME`'s config.toml and doesn't ask again for the same hook command — one click per account,
//!   and again whenever aca's program path changes. To skip clicking: `[tools.codex] hook_trust = "bypass"`, which adds
//!   `--dangerously-bypass-hook-trust` at startup (every enabled but unreviewed hook in that run just runs, other plugins'
//!   included).
//! - **Passing `-c` means standalone mode**: Codex doesn't use its shared background server (`codex agents` doesn't show
//!   this session).
//!
//! The old `notify` isn't used: it only has "turn ended", and the call Codex makes internally to come up with a title fires
//! it too, reporting a different conversation id.
//!
//! Messages from other sessions go into its own queue (`codex queue`, since 0.152) rather than being typed into the input
//! box. Tested on 0.159.3: a window started with `-c` (standalone mode) also checks the queue every 10 seconds; idle, it
//! starts a turn; running, it picks up right after this turn ends, leaving your half-typed draft alone; after an Esc
//! interrupt queued ones don't start on their own but wait for the next turn to finish normally; once it has exited,
//! they're sent as soon as it's resumed.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::{Agent, How, Live, QueueMode, QueuePreflight, tail};
use crate::config::Tool;
use crate::key::Key;
use crate::paths::Res;
use crate::runtime::Run;
use crate::screen::Seen;
use crate::store::Session;
use crate::tr;

pub struct Codex;

#[cfg(test)]
const EVENTS: &[(&str, Option<&str>)] = aca_harness::codex::HOOK_EVENTS;

/// The startup gates (update, trusting the folder, reviewing hooks), plus confirmation prompts and questions to you while
/// running
static ASK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)enter (?:to )?(?:confirm|continue|submit)|esc to cancel|allow command\?|\[y/n\]").unwrap());
/// "• Working (1m 05s • esc to interrupt)", or when compacting "• Compacting context (4s • esc to interrupt)"
static RUNNING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\((?:(\d+)h )?(?:(\d+)m )?(\d+)s • [^)]*to interrupt\)").unwrap());
/// The line above a question to you, "Question 1/2 (2 unanswered)": the next line is the question
static QUESTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Question \d+/\d+\b").unwrap());
/// While waiting for you (a confirmation prompt, a question to you), the spinner cell at the start of the pane title turns
/// into a blinking "[ ! ] Action Required" / "[ . ] Action Required" (0.163)
static ACTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[ \S \] Action Required(?: \| |$)").unwrap());
const SPINNER: &str = "⠁⠂⠄⡀⢀⠠⠐⠈⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";

fn hook_command(aca: &str) -> String {
    super::soft_hook_cmd(aca, "hook codex")
}

#[cfg(test)]
fn hook_flag(event: &str, matcher: Option<&str>, aca: &str) -> String {
    aca_harness::codex::hook_flag(event, matcher, &hook_command(aca))
}

const TERN_VARS: [&str; 5] = ["TERN_PANE", "TERN_PANE_SOCKET", "TERN_WINDOW_KEY", "TERN_WINDOW_SOCKET", "TERN_DAEMON_SOCKET"];

fn selected_profile(args: &[String], table: &toml::Table) -> Option<String> {
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == "--profile" || a == "-p" {
            if let Some(v) = iter.next().filter(|v| !v.is_empty()) {
                return Some(v.clone());
            }
        } else if let Some(v) = a.strip_prefix("--profile=").or_else(|| a.strip_prefix("-p=")).filter(|v| !v.is_empty()) {
            return Some(v.to_string());
        }
    }
    table.get("profile").and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(String::from)
}

fn config_writable_roots(home: &Path, args: &[String]) -> Vec<String> {
    let t: toml::Table = std::fs::read_to_string(home.join("config.toml")).ok().and_then(|s| s.parse().ok()).unwrap_or_default();
    let extract = |tbl: &toml::Table| -> Option<Vec<String>> {
        let arr = tbl.get("sandbox_workspace_write")?.get("writable_roots")?.as_array()?;
        Some(arr.iter().filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from)).collect())
    };
    if let Some(profile) = selected_profile(args, &t)
        && let Some(section) = t.get("profiles").and_then(|p| p.get(&profile)).and_then(|v| v.as_table())
        && let Some(roots) = extract(section)
    {
        return roots;
    }
    extract(&t).unwrap_or_default()
}

fn lexical_abs_path(raw: &Path) -> PathBuf {
    use std::path::Component;
    if raw.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let expanded = raw.to_str().map(crate::paths::expand).map_or_else(|| raw.to_path_buf(), PathBuf::from);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir().map_or(expanded.clone(), |cwd| cwd.join(expanded))
    };
    let mut cleaned = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = cleaned.pop();
            }
            other => cleaned.push(other.as_os_str()),
        }
    }
    cleaned
}

fn resolve_path_for_policy(raw: &Path) -> PathBuf {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::path::Component;

    if raw.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let expanded = raw.to_str().map(crate::paths::expand).map_or_else(|| raw.to_path_buf(), PathBuf::from);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir().map_or(expanded.clone(), |cwd| cwd.join(expanded))
    };

    let push_components = |path: &Path, queue: &mut VecDeque<OsString>, front: bool| {
        let mut items = Vec::new();
        for comp in path.components() {
            match comp {
                Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
                Component::ParentDir => items.push(OsString::from("..")),
                Component::Normal(name) => items.push(name.to_os_string()),
            }
        }
        if front {
            for item in items.into_iter().rev() {
                queue.push_front(item);
            }
        } else {
            queue.extend(items);
        }
    };

    // Left-to-right POSIX component walk: resolves intermediate symlinked parent directories BEFORE
    // applying `..` segments or relative symlink targets (both for live and dangling symlinks).
    let mut resolved = PathBuf::from("/");
    let mut queue = VecDeque::new();
    push_components(&abs, &mut queue, false);
    let mut hops_left = 40usize;

    while let Some(comp) = queue.pop_front() {
        if comp == ".." {
            let _ = resolved.pop();
            if resolved.as_os_str().is_empty() {
                resolved.push("/");
            }
            continue;
        }
        let candidate = resolved.join(&comp);
        let is_link = std::fs::symlink_metadata(&candidate).is_ok_and(|m| m.file_type().is_symlink());
        if is_link {
            if hops_left == 0 {
                return PathBuf::new();
            }
            hops_left -= 1;
            let Ok(target) = std::fs::read_link(&candidate) else {
                return PathBuf::new();
            };
            if target.is_absolute() {
                resolved = PathBuf::from("/");
            }
            push_components(&target, &mut queue, true);
        } else {
            resolved = candidate;
        }
    }
    resolved
}

fn is_shared_temp_root(cand: &Path) -> bool {
    let tmp_env = std::env::temp_dir();
    for raw in [Path::new("/tmp"), Path::new("/var/tmp"), tmp_env.as_path()] {
        if cand == lexical_abs_path(raw) || cand == resolve_path_for_policy(raw) {
            return true;
        }
    }
    false
}

struct SensitiveRoots {
    inbox_resolved: PathBuf,
    inbox_paths: Vec<PathBuf>,
    peer_resolved: Option<PathBuf>,
    peer_paths: Vec<PathBuf>,
    state_dirs: Vec<PathBuf>,
    forbidden_trees: Vec<PathBuf>,
    explicit_roots: Vec<PathBuf>,
}

impl SensitiveRoots {
    fn push_unique(vec: &mut Vec<PathBuf>, p: PathBuf) {
        if !p.as_os_str().is_empty() && !vec.contains(&p) {
            vec.push(p);
        }
    }

    fn add_explicit_root(&mut self, raw: &Path) {
        for p in [lexical_abs_path(raw), resolve_path_for_policy(raw)] {
            Self::push_unique(&mut self.explicit_roots, p);
        }
    }

    fn add_forbidden_tree(&mut self, raw: &Path) {
        for p in [lexical_abs_path(raw), resolve_path_for_policy(raw)] {
            Self::push_unique(&mut self.forbidden_trees, p.clone());
            Self::push_unique(&mut self.explicit_roots, p);
        }
    }

    fn register_state_dir(&mut self, raw_state: &Path) {
        let lit_state = lexical_abs_path(raw_state);
        let res_state = resolve_path_for_policy(raw_state);
        for st in [&lit_state, &res_state] {
            if st.as_os_str().is_empty() {
                continue;
            }
            Self::push_unique(&mut self.state_dirs, st.clone());
            Self::push_unique(&mut self.explicit_roots, st.clone());
            // Record both literal joined paths and resolved symlink targets for known non-inbox state subpaths.
            for sub in [
                "hooks",
                "run",
                "mounts",
                "gateway",
                "ui",
                "opening",
                "plugin-logs",
                "events.jsonl",
                "events.lock",
                "moves.jsonl",
                "gc.lock",
                "gc.stamp",
            ] {
                self.add_forbidden_tree(&st.join(sub));
            }
            // Also scan any existing non-inbox entries under `state/` so custom or symlinked entries
            // resolve both their literal path and external target into `forbidden_trees`.
            if let Ok(entries) = std::fs::read_dir(st) {
                for entry in entries.flatten() {
                    if entry.file_name().to_str() == Some("inbox") {
                        continue;
                    }
                    let ep = entry.path();
                    let ep_lit = lexical_abs_path(&ep);
                    let ep_res = resolve_path_for_policy(&ep);
                    if self.inbox_paths.contains(&ep_lit)
                        || self.inbox_paths.contains(&ep_res)
                        || self.peer_paths.contains(&ep_lit)
                        || self.peer_paths.contains(&ep_res)
                    {
                        continue;
                    }
                    self.add_forbidden_tree(&ep);
                }
            }
        }
        // Derive sibling ACA / XDG directories only from the literal `state` location, never from
        // an arbitrary external symlink target's parent directory.
        if lit_state.file_name().and_then(|n| n.to_str()) == Some("state")
            && let Some(aca_root) = lit_state.parent().filter(|p| !p.as_os_str().is_empty())
        {
            for root_var in [lexical_abs_path(aca_root), resolve_path_for_policy(aca_root)] {
                Self::push_unique(&mut self.explicit_roots, root_var.clone());
                for sub in ["data", "cache", "config"] {
                    self.add_forbidden_tree(&root_var.join(sub));
                }
            }
        } else if lit_state.file_name().and_then(|n| n.to_str()) == Some("aca")
            && let Some(xdg_state) = lit_state.parent()
            && xdg_state.file_name().and_then(|n| n.to_str()) == Some("state")
            && let Some(dot_local) = xdg_state.parent()
        {
            for local_var in [lexical_abs_path(dot_local), resolve_path_for_policy(dot_local)] {
                self.add_forbidden_tree(&local_var.join("share").join("aca"));
                if let Some(user_home) = local_var.parent() {
                    for rel in [".config/aca", ".cache/aca"] {
                        self.add_forbidden_tree(&user_home.join(rel));
                    }
                }
            }
        }
    }

    fn collect(codex_home: &Path, inbox_dir: &Path, peer_dir: Option<&Path>, include_process_paths: bool) -> Self {
        let inbox_literal = lexical_abs_path(inbox_dir);
        let inbox_resolved = resolve_path_for_policy(inbox_dir);
        let mut inbox_paths = Vec::new();
        for p in [inbox_literal.clone(), inbox_resolved.clone()] {
            Self::push_unique(&mut inbox_paths, p);
        }
        let (peer_resolved, peer_paths) = match peer_dir {
            Some(pd) => {
                let lit = lexical_abs_path(pd);
                let res = resolve_path_for_policy(pd);
                let mut paths = Vec::new();
                for p in [lit, res.clone()] {
                    Self::push_unique(&mut paths, p);
                }
                (Some(res), paths)
            }
            None => (None, Vec::new()),
        };
        let mut out = Self {
            inbox_resolved,
            inbox_paths,
            peer_resolved,
            peer_paths,
            state_dirs: Vec::new(),
            forbidden_trees: Vec::new(),
            explicit_roots: Vec::new(),
        };

        out.add_forbidden_tree(codex_home);

        // Only register the parent of the literal `inbox_dir` (the actual ACA `state` directory),
        // never the external parent of a symlinked `inbox` target.
        if let Some(state) = inbox_literal.parent().filter(|p| !p.as_os_str().is_empty()) {
            out.register_state_dir(state);
        }

        if include_process_paths {
            out.register_state_dir(&crate::paths::state_dir());
            for p in [
                crate::paths::data_dir(),
                crate::paths::config_dir(),
                crate::paths::home().join(".cache").join("aca"),
            ] {
                out.add_forbidden_tree(&p);
            }
            if let Some(aca_env) = std::env::var_os("ACA_HOME").filter(|v| !v.is_empty()) {
                let raw_aca = Path::new(&aca_env);
                out.add_explicit_root(raw_aca);
                out.register_state_dir(&raw_aca.join("state"));
                for sub in ["data", "cache", "config"] {
                    out.add_forbidden_tree(&raw_aca.join(sub));
                }
            }
        }

        out
    }

    fn is_forbidden(&self, raw_candidate: &Path) -> bool {
        let cand_lit = lexical_abs_path(raw_candidate);
        let cand_res = resolve_path_for_policy(raw_candidate);
        if cand_lit.as_os_str().is_empty() || cand_res.as_os_str().is_empty() {
            return true;
        }
        let cands = [&cand_lit, &cand_res];
        let hits_real_sensitive = self
            .forbidden_trees
            .iter()
            .any(|sens| cands.iter().any(|c| c.starts_with(sens) || sens.starts_with(c)));
        // Allow the legitimate inbox directory (and its subdirectories) upfront even when `state/inbox`
        // is a symlink to an external directory named `run` or `hooks`, as long as it does not overlap
        // `CODEX_HOME` or any real sensitive tree.
        if !self.inbox_resolved.as_os_str().is_empty()
            && cand_res.starts_with(&self.inbox_resolved)
            && !hits_real_sensitive
        {
            return false;
        }
        if let Some(peer_res) = &self.peer_resolved
            && !peer_res.as_os_str().is_empty()
            && cand_res.starts_with(peer_res)
            && !hits_real_sensitive
        {
            return false;
        }
        if self.forbidden_trees.iter().any(|sens| cands.iter().any(|c| c.starts_with(sens))) {
            return true;
        }
        if self.state_dirs.iter().any(|st| cands.iter().any(|c| c.starts_with(st))) {
            return true;
        }
        if self.explicit_roots.contains(&cand_lit) || self.explicit_roots.contains(&cand_res) {
            return true;
        }
        // Reject ancestor directories encompassing sensitive subtrees (`ACA_HOME`, `$HOME`, external symlink parents, etc.),
        // while allowing standard shared temp roots (`/tmp`, `std::env::temp_dir()`) when a temporary
        // `ACA_HOME` / `CODEX_HOME` lives inside a subdirectory of `/tmp`.
        let encompasses_sensitive = self.state_dirs.iter().any(|st| cands.iter().any(|c| st.starts_with(c)))
            || self.forbidden_trees.iter().any(|sens| cands.iter().any(|c| sens.starts_with(c)));
        encompasses_sensitive && !(is_shared_temp_root(&cand_lit) && is_shared_temp_root(&cand_res))
    }
}

fn merged_writable_roots(tool: &Tool, extra_args: &[String]) -> Vec<String> {
    let home = tool
        .codex_home
        .clone()
        .or_else(|| std::env::var("CODEX_HOME").ok().filter(|v| !v.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| crate::paths::home().join(".codex"));
    let tmux_tmpdir = std::env::var("TMUX_TMPDIR").ok().filter(|v| !v.is_empty()).map(PathBuf::from);
    let peer_dir = tool.bindings.peer_enabled.then(crate::paths::peer_dir);
    merged_writable_roots_inner(&home, extra_args, crate::paths::inbox_dir(), peer_dir, tmux_tmpdir, true)
}

#[cfg(test)]
fn merged_writable_roots_with(
    home: &Path,
    extra_args: &[String],
    inbox_dir: PathBuf,
    tmux_tmpdir: Option<PathBuf>,
) -> Vec<String> {
    merged_writable_roots_inner(home, extra_args, inbox_dir, None, tmux_tmpdir, false)
}

#[cfg(test)]
pub(crate) fn merged_writable_roots_with_peer(
    home: &Path,
    extra_args: &[String],
    inbox_dir: PathBuf,
    peer_dir: Option<PathBuf>,
    tmux_tmpdir: Option<PathBuf>,
) -> Vec<String> {
    merged_writable_roots_inner(home, extra_args, inbox_dir, peer_dir, tmux_tmpdir, false)
}

fn merged_writable_roots_inner(
    home: &Path,
    extra_args: &[String],
    inbox_dir: PathBuf,
    peer_dir: Option<PathBuf>,
    tmux_tmpdir: Option<PathBuf>,
    include_process_paths: bool,
) -> Vec<String> {
    let policy = SensitiveRoots::collect(home, &inbox_dir, peer_dir.as_deref(), include_process_paths);
    let mut roots = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for existing in config_writable_roots(home, extra_args) {
        let expanded = crate::paths::expand(&existing);
        if policy.is_forbidden(Path::new(&expanded)) {
            continue;
        }
        let key = resolve_path_for_policy(Path::new(&expanded)).to_string_lossy().into_owned();
        if !key.is_empty() && seen.insert(key) {
            roots.push(existing);
        }
    }
    let mut push_existing_dir = |p: PathBuf| {
        if !p.is_dir() || policy.is_forbidden(&p) {
            return;
        }
        let resolved = resolve_path_for_policy(&p);
        let s = resolved.to_string_lossy().into_owned();
        if s.is_empty() {
            return;
        }
        if seen.insert(s.clone()) {
            roots.push(s);
        }
    };
    // Least-privilege writable roots: ONLY `<ACA_HOME>/state/inbox` and existing non-sensitive `TMUX_TMPDIR`.
    // Never grant write access to `data/`, whole `state/` (hooks/run), `cache/`, `config/`, `ACA_HOME`, or `CODEX_HOME`.
    push_existing_dir(inbox_dir);
    if let Some(pd) = peer_dir {
        push_existing_dir(pd);
    }
    if let Some(dir) = tmux_tmpdir {
        push_existing_dir(dir);
    }
    roots
}

fn plan(tool: &Tool, s: &Session, how: &How, aca: &str) -> Vec<String> {
    let base = super::base(tool, "codex");
    let mode = match how {
        How::Fresh => aca_harness::codex::StartMode::Fresh,
        How::Resume(conv) => aca_harness::codex::StartMode::Resume(conv),
        How::Fork(from) => aca_harness::codex::StartMode::Fork(from),
    };
    let extra_args = super::model::launch_args("codex", &tool.args, &s.args);
    // What enabled plugins give it: the plugin copies aca prepared (MCP servers included); only MCP servers that can't be
    // copied go through -c mcp_servers (Codex gives MCP child processes an allowlisted environment only, so the session id is
    // written into env)
    let env = if tool.bare {
        vec![]
    } else {
        let mut env =
            vec![("ACA_SESSION_ID".to_string(), s.id.clone()), ("ACA_TOOL".into(), s.tool.clone()), ("ACA_BIN".into(), aca.to_string())];
        // Only these launch-owned values belong in a fallback server, never the account's environment.
        for k in ["ACA_BACKEND", "ACA_RUN_GEN", "ACA_INSTANCE_TOKEN"] {
            if let Some(v) = tool.env.get(k) {
                env.push((k.into(), v.clone()));
            }
        }
        for k in ["ACA_HOME", "ACA_TMUX_SOCKET", "TMUX_TMPDIR"] {
            if let Some(v) = std::env::var(k).ok().filter(|v| !v.is_empty()) {
                env.push((k.to_string(), v));
            }
        }
        env
    };
    let writable_roots = if tool.bare { vec![] } else { merged_writable_roots(tool, &extra_args) };
    let hook_cmd = if tool.bare { String::new() } else { hook_command(aca) };
    let context_cmd = if tool.bare { String::new() } else { super::soft_hook_cmd(aca, "hook-context") };
    let start_hooks: Vec<&str> = (!context_cmd.is_empty()).then_some(context_cmd.as_str()).into_iter().collect();
    aca_harness::codex::launch_argv(&aca_harness::codex::LaunchPlan {
        base: &base,
        mode,
        bare: tool.bare,
        hook_command: &hook_cmd,
        session_start_hooks: &start_hooks,
        bypass_hook_trust: tool.hook_trust == "bypass",
        aca_bin: aca,
        env: &env,
        mcp: &tool.bindings.mcp,
        plugins: &tool.bindings.codex_plugins,
        writable_roots: &writable_roots,
        extra_args: &extra_args,
    })
}

/// Whether this value after `-c` was passed by aca (hooks, plugins, plugins' MCP servers, the session variables for commands)
fn ours(v: &str) -> bool {
    v.starts_with("hooks.")
        || v.strip_prefix("plugins.").and_then(|key| key.strip_suffix("@aca.enabled=true")).is_some_and(|name| {
            // Native, mcp- and user- plugins all use the same sanitized cache names.
            !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        })
        || v.starts_with("mcp_servers.aca")
        || (v.starts_with("mcp_servers.") && v.contains("ACA_INSTANCE_TOKEN") && v.contains(r#"["mcp", "exec","#))
        || v.starts_with("shell_environment_policy.set.ACA_")
        || v.starts_with("sandbox_workspace_write.writable_roots=")
        || v.strip_prefix("shell_environment_policy.set.")
            .and_then(|s| s.split_once('='))
            .is_some_and(|(k, _)| k == "TMUX_TMPDIR" || TERN_VARS.contains(&k))
}

/// Not carried over when adopting: a leading subcommand saying which conversation to resume (`resume <id>` / `fork <id>`),
/// plus the hooks aca passed itself and the trust-skipping flag (rebuilt from the config on start). `first` = this is the
/// first word after the program name
fn not_carried(rest: &[String], first: bool) -> usize {
    match rest[0].as_str() {
        "resume" | "fork" if first => 1 + usize::from(rest.get(1).is_some_and(|v| !v.starts_with('-'))),
        "--dangerously-bypass-hook-trust" => 1,
        // Flags only resume / fork accept: the subcommand isn't carried, so these can't stay either
        "--last" | "--all" => 1,
        "-c" | "--config" if rest.get(1).is_some_and(|v| ours(v)) => 2,
        _ => 0,
    }
}

const MODEL: &[&str] = &["-m", "--model"];

/// The newest record under `sessions/<year>/<month>/<day>/` whose first line (`session_meta`) says it started in `dir` at or
/// after `since`, a conversation of its own (not a subagent's): (its id, the file). The day directories go by the local time
/// where it ran, so the search stops at the first one ending over a day before `since`
fn started_in(sessions: &Path, dir: &Path, since: u64) -> Option<(String, PathBuf)> {
    let newest_first = |d: &Path| -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).collect();
        v.sort_unstable_by(|a, b| b.cmp(a));
        v
    };
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let here = real(dir);
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for y in newest_first(sessions) {
        for m in newest_first(&y) {
            for d in newest_first(&m) {
                let end = crate::paths::iso(&format!("{}-{}-{}T23:59:59Z", name(&y), name(&m), name(&d)));
                if end.is_some_and(|e| e + 86400 < since) {
                    return None;
                }
                for f in newest_first(&d) {
                    let n = name(&f);
                    if !n.starts_with("rollout-") || !n.ends_with(".jsonl") {
                        continue;
                    }
                    let mut first = String::new();
                    let Ok(file) = std::fs::File::open(&f) else { continue };
                    if std::io::BufRead::read_line(&mut std::io::BufReader::new(file), &mut first).is_err() {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&first) else { continue };
                    let p = &v["payload"];
                    let (Some(id), Some(cwd), Some(at)) = (p["id"].as_str(), p["cwd"].as_str(), p["timestamp"].as_str()) else {
                        continue;
                    };
                    if v["type"] == "session_meta"
                        && !p["source"].is_object()
                        && crate::paths::iso(at).is_some_and(|t| t >= since)
                        && real(Path::new(cwd)) == here
                    {
                        return Some((id.to_string(), f));
                    }
                }
            }
        }
    }
    None
}

/// The file named `rollout-…<tail>` within `depth` levels under `dir`
fn rollout_in(dir: &Path, tail: &str, depth: u32) -> Option<PathBuf> {
    let mut dirs = vec![];
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let kind = e.file_type().ok()?;
        if kind.is_file() && name.starts_with("rollout-") && name.ends_with(tail) {
            return Some(e.path());
        }
        if kind.is_dir() && depth > 1 {
            dirs.push(e.path());
        }
    }
    // Newer days come later: search backwards, a conversation just talked to is most likely in the latest directory
    dirs.sort();
    dirs.iter().rev().find_map(|d| rollout_in(d, tail, depth - 1))
}

/// The model used by the record's last turn (recorded in `turn_context`)
fn last_model(log: &Path) -> Option<super::ModelChoice> {
    super::model::transcript_model(log, "turn_context", |v| {
        let p = &v["payload"];
        let model = p["model"].as_str().filter(|m| !m.is_empty())?.into();
        let effort = p["effort"]
            .as_str()
            .filter(|e| !e.is_empty())
            .or_else(|| p["collaboration_mode"]["settings"]["reasoning_effort"].as_str().filter(|e| !e.is_empty()))
            .map(String::from);
        Some(super::ModelChoice { model, effort })
    })
}

/// What an account uses by default: config.toml's `model` and `model_provider` (openai if unset); with a profile selected
/// (`--profile` / `-p` in the arguments, or `profile` in config.toml), `[profiles.<it>]` is checked first
pub(super) struct Defaults {
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
    provider: String,
}

pub(super) fn defaults(home: &Path, args: &[String]) -> Defaults {
    let t: toml::Table = std::fs::read_to_string(home.join("config.toml")).ok().and_then(|t| t.parse().ok()).unwrap_or_default();
    let named = args.iter().position(|a| a == "--profile" || a == "-p").and_then(|i| args.get(i + 1)).cloned();
    let profile = named.or_else(|| t.get("profile").and_then(|v| v.as_str()).map(String::from));
    let section = profile.and_then(|p| t.get("profiles")?.get(&p)?.as_table().cloned()).unwrap_or_default();
    let get = |k: &str| section.get(k).or_else(|| t.get(k)).and_then(|v| v.as_str()).map(String::from);
    Defaults {
        model: get("model"),
        effort: get("model_reasoning_effort"),
        provider: get("model_provider").unwrap_or_else(|| "openai".into()),
    }
}

/// The reply that comes with the record's last finished turn (`last_agent_message` of `task_complete`)
fn last_reply(text: &str) -> Option<String> {
    aca_harness::codex::last_reply(text)
}

/// If the record's last turn has already ended: the event to fill in for it, with the end time `at`.
fn last_turn_end(text: &str, since: u64) -> Option<serde_json::Value> {
    aca_harness::codex::last_turn_end(text, since, super::lifecycle::error_kind)
}

/// Which conversation a running Codex is on now: (conversation id, record, title). It leaves no "which conversation this
/// process is on" file, but its log database (`logs_2.sqlite`, in config.toml's `sqlite_home`, the config directory if
/// unset) records the process (`pid:<pid>:<uuid>`) and thread on every row. Of the threads this process logged most
/// recently, the first that's a real conversation: it has a write lock (`thread-writer-locks/<id>.lock`; the thread of its
/// internal title call doesn't), and isn't a subthread it spawned (`source` is a JSON snippet in threads of the state
/// database `state_5.sqlite`). The title and record location also come from threads (`name` is the title it came up with,
/// `rollout_path`); after `/new` a conversation not talked to yet isn't in threads, only its id. Tested on 0.163
fn live_in(home: &Path, pid: u32) -> Option<(String, String, String)> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    let t: toml::Table = std::fs::read_to_string(home.join("config.toml")).ok().and_then(|t| t.parse().ok()).unwrap_or_default();
    let dir = t.get("sqlite_home").and_then(|v| v.as_str()).map_or_else(|| home.to_path_buf(), |d| PathBuf::from(crate::paths::expand(d)));
    let open = |name: &str| -> Option<Connection> {
        let db = dir.join(name);
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        db.is_file().then(|| Connection::open_with_flags(format!("file:{}?mode=ro", db.display()), flags).ok()).flatten()
    };
    let logs = open("logs_2.sqlite")?;
    // Log ids only grow: the most recently written come first. The pid is compared as a range (`pid:12:` to `pid:12;`):
    // `like 'pid:1%'` would hit `pid:12`
    let (lo, hi) = (format!("pid:{pid}:"), format!("pid:{pid};"));
    let mut st = logs
        .prepare(
            "select thread_id from logs where process_uuid >= ?1 and process_uuid < ?2 and thread_id is not null \
             group by thread_id order by max(id) desc limit 20",
        )
        .ok()?;
    let threads: Vec<String> = st.query_map([&lo, &hi], |r| r.get(0)).ok()?.flatten().collect();
    let state = open("state_5.sqlite");
    let row = |id: &str| -> Option<(String, String, String)> {
        let q = "select source, coalesce(name, ''), rollout_path from threads where id = ?1";
        state.as_ref()?.query_row(q, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().ok().flatten()
    };
    threads.into_iter().filter(|id| !id.contains('/') && home.join("thread-writer-locks").join(format!("{id}.lock")).is_file()).find_map(
        |id| match row(&id) {
            Some((source, _, _)) if source.trim_start().starts_with('{') => None,
            Some((_, name, rollout)) => Some((id, rollout, name)),
            None => Some((id, String::new(), String::new())),
        },
    )
}

/// Pane title `⠴ 修登录 | api` → `修登录` ("fix login"); with no title yet it's only the directory name, which doesn't count.
/// While waiting for you it's `[ ! ] Action Required | 修登录 | api`: that part is the spinner cell, not the title
fn pane_title(title: &str) -> Option<String> {
    let t = ACTION.replace(title.trim_start(), "");
    // While working a spinner character comes first, and before the title is ready that spot holds one too (`⠸ ⠸ | api`)
    let t = t.trim_start_matches(|c: char| c.is_whitespace() || SPINNER.contains(c));
    let (name, _dir) = t.rsplit_once(" | ")?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

impl Agent for Codex {
    fn name(&self) -> &str {
        "codex"
    }

    fn home_var(&self) -> Option<&str> {
        Some("CODEX_HOME")
    }

    fn default_home(&self) -> Option<&str> {
        Some("~/.codex")
    }

    /// The conversation record `sessions/<year>/<month>/<day>/rollout-<time>-<id>.jsonl`
    fn conv_files(&self, home: &Path, conv: &str) -> Vec<PathBuf> {
        if conv.is_empty() || conv.contains('/') {
            return vec![];
        }
        let tail = format!("-{conv}.jsonl");
        let found = rollout_in(&home.join("sessions"), &tail, 4);
        found.and_then(|f| f.strip_prefix(home).ok().map(Path::to_path_buf)).into_iter().collect()
    }

    /// Each account's config.toml has a different default model (true on this machine): if the model the conversation used
    /// isn't the new account's default, pass `-m` to keep using it. The old `-m` in the session's arguments is removed first,
    /// then we decide whether to pass one (not needed when switching back to the original account). Left alone when the tool
    /// or new account fixes the model; also left alone when the two accounts use different services (`model_provider`): the
    /// model follows the new account, with a note
    fn rehome_args(&self, args: &[String], log: &Path, from: &Path, to: &Path, fixed: &[String]) -> (Vec<String>, String) {
        let keep = || (args.to_vec(), String::new());
        if fixed.iter().enumerate().any(|(i, _)| super::valued(&fixed[i..], MODEL) > 0) {
            return keep();
        }
        let Some(was) = last_model(log).map(|c| c.model) else { return keep() };
        let (old, new) = (defaults(from, &[]), defaults(to, fixed));
        if old.provider != new.provider {
            let now = new.model.unwrap_or_default();
            return (
                args.to_vec(),
                tr!(
                    "两个账号使用的服务不同({} → {}),模型改用新账号的 {now}(原为 {was})",
                    "the accounts use different providers ({} → {}); the model is the new account's {now} (was {was})",
                    old.provider,
                    new.provider
                ),
            );
        }
        let mut out = vec![];
        let mut rest = args;
        while let Some(w) = rest.first() {
            let n = super::valued(rest, MODEL);
            if n == 0 {
                out.push(w.clone());
            }
            rest = &rest[n.max(1).min(rest.len())..];
        }
        if new.model.as_deref() == Some(was.as_str()) {
            return (out, String::new());
        }
        let note = match &new.model {
            Some(m) => tr!("已加上 -m {was}(新账号默认为 {m})", "with -m {was} (the new account defaults to {m})"),
            None => tr!("已加上 -m {was}", "with -m {was}"),
        };
        out.extend(["-m".to_string(), was]);
        (out, note)
    }

    fn can_fork(&self) -> bool {
        true
    }

    fn conv_started_in(&self, home: &Path, dir: &Path, since: u64) -> Option<(String, PathBuf)> {
        started_in(&home.join("sessions"), dir, since)
    }

    fn last_model(&self, r: &Run) -> Option<super::ModelChoice> {
        last_model(Path::new(&r.transcript))
    }

    fn argv(&self, tool: &Tool, s: &Session, how: &How, aca: &str) -> Res<Vec<String>> {
        Ok(plan(tool, s, how, aca))
    }

    fn tern_argv(&self, argv: &mut Vec<String>, env: &dyn Fn(&str) -> Option<String>) {
        // Insert beside our flags, before any prompt. Bare sandbox commands have no session flags.
        let Some(i) = argv.windows(2).position(|a| a[0] == "-c" && a[1].starts_with("shell_environment_policy.set.ACA_SESSION_ID=")) else {
            return;
        };
        let flags = TERN_VARS.into_iter().filter_map(|k| {
            let v = env(k).filter(|v| !v.is_empty())?;
            Some(["-c".to_string(), format!("shell_environment_policy.set.{k}={}", toml::Value::String(v))])
        });
        argv.splice(i..i, flags.flatten());
    }

    /// Resume if the conversation id is known (the hook only reports the id once the first message is sent; a session never
    /// talked to starts fresh)
    fn resume(&self, conv: &str, _r: &Run) -> How {
        if conv.is_empty() { How::Fresh } else { How::Resume(conv.to_string()) }
    }

    fn title_in_pane(&self) -> bool {
        true
    }

    fn title(&self, _r: &Run, title: &str) -> Option<String> {
        pane_title(title)
    }

    /// A running Codex leaves no "which conversation I'm on now" file: read its log database (see [`live_in`]), which follows
    /// it after `/new` too. When the log database can't tell (older versions, no database), only what the command line says
    /// can be recognized (`codex resume <id>`)
    fn live(&self, pid: u32, home: Option<&str>, argv: &[String], _ours: &dyn Fn(&str) -> bool) -> Live {
        let args = super::carry(argv, |rest| not_carried(rest, rest.len() + 1 == argv.len()));
        let conf = home.map_or_else(|| PathBuf::from(crate::paths::expand("~/.codex")), PathBuf::from);
        if let Some((conv, transcript, title)) = live_in(&conf, pid) {
            let transcript = match transcript.is_empty() {
                true => self.conv_files(&conf, &conv).first().map(|f| conf.join(f).to_string_lossy().into_owned()).unwrap_or_default(),
                false => transcript,
            };
            return Live { conv, transcript, title, args };
        }
        let id = argv.get(2).filter(|v| !v.starts_with('-'));
        let conv = match argv.get(1).map(String::as_str) {
            Some("resume") => id.cloned().unwrap_or_default(),
            _ => String::new(),
        };
        Live { conv, args, ..Default::default() }
    }

    fn delivery(&self) -> super::Delivery {
        super::Delivery::Queue
    }

    /// Inspect `CODEX_HOME` read-only before reserving or spawning `codex queue`:
    /// - Hold if a daemon startup/shutdown lock is held or the control socket cannot be probed within a bounded timeout.
    /// - Use `SharedDaemon` when `app-server-control/app-server-control.sock` accepts a connection.
    /// - Use `Standalone` when no control socket is listening (missing or stale `ECONNREFUSED`).
    fn queue_preflight(&self, home: Option<&Path>) -> QueuePreflight {
        queue_preflight_with_timeout(home, PROBE_TIMEOUT)
    }

    /// Zero-wait non-blocking preflight for re-checking under the mailbox lock right before reservation.
    fn queue_preflight_nonblocking(&self, home: Option<&Path>) -> QueuePreflight {
        queue_preflight_with_timeout(home, std::time::Duration::ZERO)
    }

    /// Pass a `-c`: then `codex queue` writes the queue within its own process and leaves, rather than starting a long-lived
    /// background service for this account. When that service is already running it refuses (to avoid both writing
    /// separately), so the only way is to drop `-c` and hand it to that service
    fn queue_args(&self, conv: &str, text: &str, shared: bool) -> Vec<String> {
        let mut a: Vec<String> = if shared { vec![] } else { vec!["-c".into(), "notify=[]".into()] };
        a.extend(["queue", "--thread", conv, "--message", text].map(String::from));
        a
    }

    fn prompt_mark(&self) -> Option<char> {
        Some('›')
    }

    /// `/compact`, with nothing after it: its compaction has no instructions to pass (0.172 says "summarize conversation to
    /// prevent hitting the context limit", and its hooks carry no instructions field); PreCompact reports it (0.163)
    fn compact(&self) -> Option<super::Compact> {
        Some(super::Compact { command: "/compact", hint: false })
    }

    /// The status line above the input box while it compacts: "• Compacting context (4s • esc to interrupt)"
    fn compacting(&self, lines: &[String]) -> bool {
        super::near_bottom(lines, "Compacting context")
    }

    /// "› 1. Yes, proceed (y) / 2. Yes, and don't ask again … (p) / 3. No, and tell Codex what to do differently (esc)":
    /// approve with y; deny with Esc, which stops the turn and it reports Interrupt itself (tested on 0.163)
    fn permission_keys(&self) -> Option<(Key, Key)> {
        Some((Key::Char('y'), Key::Escape))
    }

    /// "esc to interrupt": one press stops it, and it reports Interrupt itself
    fn interrupt_keys(&self) -> Option<&'static [Key]> {
        Some(&[Key::Escape])
    }

    fn reports_interrupt(&self) -> bool {
        true
    }

    fn opening(&self, text: &str) -> Option<Vec<String>> {
        super::opening_after_dashes(text)
    }

    /// "Folder access … Trust this folder? … › 1. Trust and continue / 2. Quit". The hook review gate ("2. Trust all and
    /// continue") doesn't count: that's `hook_trust`'s business
    fn trust_keys(&self, lines: &[String]) -> Option<Vec<Key>> {
        let g = crate::screen::gate(lines)?;
        let yes = g.opts.iter().position(|o| o == "Trust and continue")?;
        (g.opts.len() == 2 && g.opts.iter().any(|o| o == "Quit")).then(|| crate::screen::gate_keys(&g, yes + 1))
    }

    /// Two kinds of ending report no hook, and only leave a `task_complete` in the conversation record:
    /// - A turn errors out (rate limits, overload, a dropped stream, usage limits…, after its own few retries fail): no Stop
    ///   hook, no other hook either (0.162 source: a sampling error breaks straight out of the turn); that entry carries `error`
    /// - It finishes normally but the Stop hook isn't trusted: it doesn't run untrusted hooks, and doesn't say so. Trust is
    ///   recorded per hook, so an account can have UserPromptSubmit trusted and Stop not (seen on 0.162.1): every turn only
    ///   reports its start, never its end. The Stop hook is only run after `task_complete` is written, so if the record has it
    ///   and the hook still says running, the hook didn't run
    fn unreported_end(&self, r: &Run) -> Option<serde_json::Value> {
        last_turn_end(&tail(&r.transcript, 256 * 1024)?, r.turn)
            .filter(|end| r.prompt_id.is_empty() || end["turn_id"].is_null() || end["turn_id"] == r.prompt_id)
    }

    fn last_reply(&self, r: &Run) -> Option<String> {
        last_reply(&tail(&r.transcript, 1024 * 1024)?)
    }

    fn screen(&self, lines: &[String]) -> Seen {
        let nonempty: Vec<&str> = lines.iter().map(|l| l.as_str()).filter(|l| !l.trim().is_empty()).collect();
        let tail = &nonempty[nonempty.len().saturating_sub(14)..];
        if tail.iter().any(|l| ASK.is_match(l)) {
            // The question asked: for a question to you it's the line under "Question 1/1" (not necessarily ending in a question
            // mark); otherwise the one ending in a question mark; the startup gates have none, so take the first non-empty line in the
            // box (when logged out that screen has a braille-dot logo on top, whose last few lines fall into tail)
            let rows: Vec<&str> = tail.iter().map(|l| l.trim()).collect();
            let q = rows
                .iter()
                .rposition(|l| QUESTION.is_match(l))
                .and_then(|i| rows.get(i + 1).copied())
                .or_else(|| rows.iter().copied().find(|l| l.ends_with('?') || l.ends_with('？')))
                .or_else(|| rows.iter().copied().find(|l| l.chars().any(char::is_alphanumeric)))
                .unwrap_or("");
            return Seen::Ask(q.to_string());
        }
        for l in tail.iter().rev() {
            if let Some(c) = RUNNING.captures(l) {
                let n = |i: usize| c.get(i).and_then(|m| m.as_str().parse::<u64>().ok()).unwrap_or(0);
                return Seen::Running(n(1) * 3600 + n(2) * 60 + n(3));
            }
        }
        Seen::Quiet
    }
}

const DAEMON_LOCKS: &[&str] = &["app-server-control/app-server-startup.lock", "app-server-daemon/daemon.lock"];
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);
const PROBE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(15);

fn queue_preflight_with_timeout(home: Option<&Path>, timeout: std::time::Duration) -> QueuePreflight {
    let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) else {
        return QueuePreflight::Hold("daemon_probe_error");
    };
    if let Some(hold) = daemon_transition_check(home) {
        return hold;
    }
    let sock = home.join("app-server-control/app-server-control.sock");
    let mode = match std::fs::metadata(&sock) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => QueueMode::Standalone,
        Err(_) => return QueuePreflight::Hold("daemon_probe_error"),
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                if !meta.file_type().is_socket() {
                    return QueuePreflight::Hold("daemon_probe_error");
                }
            }
            // Codex 0.177.4 symlinks app-server-control.sock to a short path under /tmp/codex-daemon-<uid>/
            // to stay under the 108-byte Unix socket sun_path limit; resolve the symlink before connecting.
            let target = std::fs::canonicalize(&sock).unwrap_or_else(|_| sock.clone());
            match probe_control_socket_with_timeout(&target, timeout) {
                SocketProbe::Listening => QueueMode::SharedDaemon,
                SocketProbe::Stale => QueueMode::Standalone,
                SocketProbe::Vanished => return QueuePreflight::Hold("daemon_transition"),
                SocketProbe::Timeout => return QueuePreflight::Hold("daemon_probe_timeout"),
                SocketProbe::Error => return QueuePreflight::Hold("daemon_probe_error"),
            }
        }
    };
    if let Some(hold) = daemon_transition_check(home) {
        return hold;
    }
    QueuePreflight::Ready(mode)
}

#[cfg(unix)]
fn open_lock_file_nonblocking(path: &Path) -> Result<Option<std::fs::File>, ()> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => {
            let Ok(meta) = f.metadata() else { return Err(()) };
            if !meta.file_type().is_file() {
                return Err(());
            }
            Ok(Some(f))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

#[cfg(not(unix))]
fn open_lock_file_nonblocking(path: &Path) -> Result<Option<std::fs::File>, ()> {
    match std::fs::File::open(path) {
        Ok(f) => {
            let Ok(meta) = f.metadata() else { return Err(()) };
            if !meta.file_type().is_file() {
                return Err(());
            }
            Ok(Some(f))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn daemon_transition_check(home: &Path) -> Option<QueuePreflight> {
    for rel in DAEMON_LOCKS {
        let path = home.join(rel);
        let file = match open_lock_file_nonblocking(&path) {
            Ok(Some(f)) => f,
            Ok(None) => continue,
            Err(()) => return Some(QueuePreflight::Hold("daemon_probe_error")),
        };
        match file.try_lock_shared() {
            Ok(()) => {
                let _ = file.unlock();
            }
            Err(std::fs::TryLockError::WouldBlock) => return Some(QueuePreflight::Hold("daemon_transition")),
            Err(std::fs::TryLockError::Error(_)) => return Some(QueuePreflight::Hold("daemon_probe_error")),
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SocketProbe {
    Listening,
    Stale,
    Vanished,
    Timeout,
    Error,
}

#[cfg(unix)]
fn probe_control_socket_with_timeout(sock: &Path, timeout: std::time::Duration) -> SocketProbe {
    use std::os::unix::ffi::OsStrExt;
    use std::time::Instant;

    struct OwnedFd(libc::c_int);
    impl Drop for OwnedFd {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }

    let bytes = sock.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return SocketProbe::Error;
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (i, &b) in bytes.iter().enumerate() {
        addr.sun_path[i] = b as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;

    let deadline = Instant::now() + timeout;
    let mut eintr_left = 4u8;
    loop {
        #[cfg(target_os = "linux")]
        let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
        #[cfg(not(target_os = "linux"))]
        let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if raw_fd < 0 {
            return SocketProbe::Error;
        }
        let fd = OwnedFd(raw_fd);
        #[cfg(not(target_os = "linux"))]
        unsafe {
            let _ = libc::fcntl(fd.0, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd.0, libc::F_GETFL, 0);
            if flags < 0 || libc::fcntl(fd.0, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return SocketProbe::Error;
            }
        }
        let rc = unsafe { libc::connect(fd.0, (&raw const addr).cast::<libc::sockaddr>(), addr_len) };
        if rc == 0 {
            return SocketProbe::Listening;
        }
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        match err {
            libc::ECONNREFUSED => return SocketProbe::Stale,
            libc::ENOENT => return SocketProbe::Vanished,
            libc::EINTR => {
                if eintr_left == 0 {
                    return SocketProbe::Error;
                }
                eintr_left -= 1;
                continue;
            }
            libc::EINPROGRESS => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return SocketProbe::Timeout;
                };
                if rem.is_zero() {
                    return SocketProbe::Timeout;
                }
                let mut pfd = libc::pollfd { fd: fd.0, events: libc::POLLOUT, revents: 0 };
                let wait_ms = rem.as_millis().min(i32::MAX as u128) as libc::c_int;
                let prc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                if prc == 0 {
                    return SocketProbe::Timeout;
                }
                if prc < 0 {
                    let pe = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if pe == libc::EINTR && eintr_left > 0 {
                        eintr_left -= 1;
                        continue;
                    }
                    return SocketProbe::Error;
                }
                let mut so_err: libc::c_int = 0;
                let mut so_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                let grc = unsafe {
                    libc::getsockopt(fd.0, libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut so_err).cast(), &mut so_len)
                };
                if grc < 0 {
                    return SocketProbe::Error;
                }
                return match so_err {
                    0 => SocketProbe::Listening,
                    libc::ECONNREFUSED => SocketProbe::Stale,
                    libc::ENOENT => SocketProbe::Vanished,
                    e if e == libc::EAGAIN || e == libc::EWOULDBLOCK || e == libc::ETIMEDOUT => SocketProbe::Timeout,
                    _ => SocketProbe::Error,
                };
            }
            e if e == libc::EAGAIN || e == libc::EWOULDBLOCK => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return SocketProbe::Timeout;
                };
                if rem.is_zero() {
                    return SocketProbe::Timeout;
                }
                std::thread::sleep(rem.min(PROBE_BACKOFF));
            }
            _ => return SocketProbe::Error,
        }
    }
}

#[cfg(not(unix))]
fn probe_control_socket_with_timeout(_sock: &Path, _timeout: std::time::Duration) -> SocketProbe {
    SocketProbe::Error
}

/// The `-c` value for one MCP server on the Codex side: `mcp_servers.<name>={ command = …, args = […], env = {…} }`.
/// Used only when the copy can't be made (conversation titles will fail, see [`crate::mount::codex_mcp_copy`])
#[cfg(test)]
pub fn codex_mcp_flag(name: &str, aca: &str, args: &[String], env: &[(String, String)]) -> String {
    aca_harness::codex::mcp_flag(name, aca, args, env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adoption_recognizes_only_our_plugin_switches() {
        for name in ["user-my-skill", "mcp-aca", "aca-delegate", "custom_1"] {
            assert!(ours(&format!("plugins.{name}@aca.enabled=true")));
        }
        assert!(!ours("plugins.user-my-skill@another.enabled=true"));
        assert!(!ours("plugins.user-my-skill@aca.enabled=false"));
    }

    #[test]
    fn adoption_drops_a_direct_user_fallback_and_its_instance_identity_only() {
        let args = ["mcp", "exec", "demo", "--digest", "abc"].map(String::from);
        let flag = codex_mcp_flag("demo", "/bin/aca", &args, &[("ACA_INSTANCE_TOKEN".into(), "test".into())]);
        assert!(ours(&flag));
        assert!(!ours(&codex_mcp_flag("demo", "custom", &args, &[])));
        let custom = codex_mcp_flag("demo", "custom", &args[3..], &[("ACA_INSTANCE_TOKEN".into(), "test".into())]);
        assert!(!ours(&custom));
    }

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(String::from).collect()
    }

    #[test]
    fn switching_accounts_keeps_the_model_unless_the_new_one_pins_it_or_uses_another_provider() {
        let d = std::env::temp_dir().join(format!("aca-rehome-{}", std::process::id()));
        let (a, b, c) = (d.join("a"), d.join("b"), d.join("c"));
        for (dir, toml) in [
            (&a, "model = \"m-a\"\n"),
            (&b, "model = \"m-b\"\nprofile = \"fast\"\n[profiles.fast]\nmodel = \"m-fast\"\n"),
            (&c, "model = \"m-a\"\nmodel_provider = \"relay\"\n"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("config.toml"), toml).unwrap();
        }
        let log = d.join("rollout.jsonl");
        std::fs::write(
            &log,
            "{\"type\":\"turn_context\",\"payload\":{\"model\":\"m-x\"}}\n{\"type\":\"turn_context\",\"payload\":{\"model\":\"m-a\"}}\n",
        )
        .unwrap();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // b selects a profile: the default is the profile's m-fast, not the last turn's m-a, so pass it; the old -m is removed first
        let (args, note) = Codex.rehome_args(&s(&["-m", "old", "--yolo"]), &log, &a, &b, &[]);
        assert_eq!((args, note.contains("m-fast")), (s(&["--yolo", "-m", "m-a"]), true));
        // The arguments name another profile: use it (no such profile means the top-level m-b)
        assert_eq!(Codex.rehome_args(&[], &log, &a, &b, &s(&["--profile", "none"])).0, s(&["-m", "m-a"]));
        // Back to the account whose default is m-a: nothing to pass
        assert_eq!(Codex.rehome_args(&s(&["--model=m-a"]), &log, &b, &a, &[]), (vec![], String::new()));
        // The new account fixes the model: left alone
        assert_eq!(Codex.rehome_args(&s(&["--yolo"]), &log, &a, &b, &s(&["-m", "pinned"])).0, s(&["--yolo"]));
        // Not the same service: the model follows the new account, with a note
        let (args, note) = Codex.rehome_args(&s(&["-m", "m-a"]), &log, &a, &c, &[]);
        assert_eq!(args, s(&["-m", "m-a"]));
        assert!(note.contains("openai → relay"), "{note}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_rollout_is_found_by_its_thread_id_under_sessions() {
        let d = std::env::temp_dir().join(format!("aca-rollouts-{}", std::process::id()));
        let f = d.join("sessions/2026/10/14/rollout-2026-10-14T09-00-00-th-1.jsonl");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "").unwrap();
        std::fs::write(f.with_file_name("rollout-2026-10-14T09-00-00-th-10.jsonl"), "").unwrap();
        assert_eq!(Codex.conv_files(&d, "th-1"), vec![PathBuf::from("sessions/2026/10/14/rollout-2026-10-14T09-00-00-th-1.jsonl")]);
        assert!(Codex.conv_files(&d, "th-2").is_empty() && Codex.conv_files(&d, "../x").is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn inside_a_sandbox_the_conversation_is_the_newest_of_its_own_started_in_the_directory() {
        let d = std::env::temp_dir().join(format!("aca-started-{}", std::process::id()));
        let app = d.join("app");
        std::fs::create_dir_all(&app).unwrap();
        let meta = |dir: &Path, id: &str, at: &str, source: &str| {
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"timestamp\":\"{at}\",\"cwd\":\"{}\",\"source\":{source}}}}}\n{{}}\n",
                dir.display()
            )
        };
        let day = d.join("sessions/2026/11/16");
        std::fs::create_dir_all(&day).unwrap();
        let put = |name: &str, text: String| std::fs::write(day.join(format!("rollout-2026-11-16T{name}.jsonl")), text).unwrap();
        put("10-00-00-aa", meta(&app, "aa", "2026-11-16T02:00:00.100Z", "\"cli\""));
        put("11-00-00-bb", meta(&d, "bb", "2026-11-16T03:00:00.100Z", "\"cli\""));
        put("12-00-00-cc", meta(&app, "cc", "2026-11-16T04:00:00.100Z", "{\"subagent\":\"review\"}"));
        let since = |t: &str| crate::paths::iso(t).unwrap();
        // Newest first: the subagent's and the other directory's don't count
        let (id, file) = Codex.conv_started_in(&d, &app, since("2026-11-16T01:00:00Z")).unwrap();
        assert_eq!((id.as_str(), file), ("aa", day.join("rollout-2026-11-16T10-00-00-aa.jsonl")));
        // Started before the session was: not its own
        assert_eq!(Codex.conv_started_in(&d, &app, since("2026-11-16T02:30:00Z")), None);
        // Days ending over a day before are not read at all
        let old = d.join("sessions/2026/10/01");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("rollout-2026-10-01T10-00-00-zz.jsonl"), meta(&app, "zz", "2026-11-16T05:00:00.000Z", "\"cli\"")).unwrap();
        assert_eq!(Codex.conv_started_in(&d, &app, since("2026-11-16T04:30:00Z")), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_folder_trust_question_is_answered_but_the_hook_review_is_not() {
        // Copied from 0.162
        let ask = "  Folder access\n\n  /p/api\n\n  Trust this folder? Codex can read, edit, and run files here, subject to your\n  permission settings. Folder settings can run code automatically, even\n  without a model request. Continue only if you trust these files. Your trust\n  decision will be saved.\n\n› 1. Trust and continue\n  2. Quit\n\n  enter continue · esc quit\n";
        assert_eq!(Codex.trust_keys(&lines(ask)), Some(vec![Key::Enter]));
        // The cursor was moved to Quit: move it back
        let moved = ask.replace("› 1. Trust and continue\n  2. Quit", "  1. Trust and continue\n› 2. Quit");
        assert_eq!(Codex.trust_keys(&lines(&moved)), Some(vec![Key::Up, Key::Enter]));
        // The hook review gate is hook_trust's business; neither a confirmation prompt while running nor the usual input box is it
        let review = "  Hooks need review\n  6 hooks are new or changed.\n  Hooks can run outside the sandbox after you trust them.\n› 1. Review hooks\n  2. Trust all and continue\n  3. Continue without trusting (hooks won't run)\n  enter confirm · esc skip";
        assert_eq!(Codex.trust_keys(&lines(review)), None);
        assert_eq!(Codex.trust_keys(&lines("  Allow command?\n› 1. Yes\n  2. No\n")), None);
        assert_eq!(Codex.trust_keys(&lines("• 做完了\n\n› Ask Codex to do anything\n")), None);
    }

    #[test]
    fn hooks_ride_along_as_config_overrides() {
        let flag = hook_flag("Stop", None, "/a b/aca");
        let (key, value) = flag.split_once('=').unwrap();
        assert_eq!(key, "hooks.Stop");
        // The value must be TOML Codex can read: an array with one group, holding one command
        let v: toml::Value = toml::from_str(&format!("x = {value}")).unwrap();
        let h = &v["x"][0]["hooks"][0];
        assert_eq!(
            (h["type"].as_str(), h["command"].as_str()),
            (Some("command"), Some("[ -x '/a b/aca' ] || exit 0; exec '/a b/aca' hook codex"))
        );
        assert!(v["x"][0].get("matcher").is_none());
        // Of tool events only the one that asks you (matcher is a regex; tested on 0.163, running Bash doesn't trigger it)
        let (key, value) = EVENTS
            .iter()
            .find(|e| e.0 == "PreToolUse")
            .map(|e| hook_flag(e.0, e.1, "aca"))
            .unwrap()
            .split_once('=')
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .unwrap();
        let v: toml::Value = toml::from_str(&format!("x = {value}")).unwrap();
        assert_eq!((key.as_str(), v["x"][0]["matcher"].as_str()), ("hooks.PreToolUse", Some("^request_user_input$")));
        assert!(EVENTS.iter().filter(|e| e.0.ends_with("ToolUse")).all(|e| e.1.is_some()));
        assert!(EVENTS.iter().any(|e| e.0 == "PreCompact") && EVENTS.iter().any(|e| e.0 == "PostCompact"));
    }

    #[test]
    fn a_permission_is_granted_with_y_and_refused_with_escape() {
        assert_eq!(Codex.permission_keys(), Some((Key::Char('y'), Key::Escape)));
    }

    #[test]
    fn tern_shell_flags_follow_the_destination_block() {
        let env = |k: &str| match k {
            "TERN_PANE" => Some("42".into()),
            "TERN_PANE_SOCKET" => Some("/tmp/pane 42.sock".into()),
            "TERN_WINDOW_KEY" => Some(String::new()),
            "TERN_WINDOW_SOCKET" => Some("/tmp/win.sock".into()),
            "TERN_DAEMON_SOCKET" => Some("/tmp/a b.sock".into()),
            _ => panic!("{k}"),
        };
        for how in [How::Fresh, How::Resume("th".into()), How::Fork("th".into())] {
            let mut argv = plan(&Tool::default(), &Session::default(), &how, "aca");
            argv.extend(["--".into(), "prompt".into()]);
            Codex.tern_argv(&mut argv, &env);
            assert_eq!(&argv[argv.len() - 2..], ["--", "prompt"]);
            let flags: Vec<_> = argv
                .windows(2)
                .filter(|a| a[0] == "-c" && a[1].starts_with("shell_environment_policy.set.TERN_"))
                .map(|a| a[1].as_str())
                .collect();
            assert_eq!(
                flags,
                [
                    r#"shell_environment_policy.set.TERN_PANE="42""#,
                    r#"shell_environment_policy.set.TERN_PANE_SOCKET="/tmp/pane 42.sock""#,
                    r#"shell_environment_policy.set.TERN_WINDOW_SOCKET="/tmp/win.sock""#,
                    r#"shell_environment_policy.set.TERN_DAEMON_SOCKET="/tmp/a b.sock""#,
                ]
            );
        }
        let mut bare = plan(&Tool { bare: true, ..Default::default() }, &Session::default(), &How::Fresh, "aca");
        Codex.tern_argv(&mut bare, &env);
        assert_eq!(bare, ["codex"]);
    }

    #[test]
    fn it_resumes_by_thread_id_and_only_bypasses_trust_when_told_to() {
        let s = Session { id: "s1".into(), args: vec!["--search".into()], ..Default::default() };
        let argv = plan(&Tool::default(), &s, &How::Resume("th-1".into()), "aca");
        assert_eq!(argv[..3], ["codex", "resume", "th-1"]);
        assert_eq!(argv.iter().filter(|a| a.starts_with("hooks.")).count(), EVENTS.len());
        // The commands it runs get the session id too, whatever variables the config inherits
        assert!(argv.iter().any(|a| a == "shell_environment_policy.set.ACA_SESSION_ID=\"s1\""), "{argv:?}");
        assert_eq!(argv.last().unwrap(), "--search");
        assert!(!argv.iter().any(|a| a.contains("bypass")));
        let t = Tool { cmd: vec!["/w/wrapper.sh".into()], hook_trust: "bypass".into(), ..Default::default() };
        let argv = plan(&t, &Session::default(), &How::Fork("th-1".into()), "aca");
        assert_eq!(argv[..3], ["/w/wrapper.sh", "fork", "th-1"]);
        assert!(argv.iter().any(|a| a == "--dangerously-bypass-hook-trust"));
        assert_eq!(Codex.resume("", &Run::default()), How::Fresh);
        assert_eq!(Codex.resume("th", &Run::default()), How::Resume("th".into()));
    }

    #[test]
    fn a_turn_that_ended_without_a_hook_is_read_from_the_end_of_its_rollout() {
        // What 0.162 records look like: a turn starts with task_started and ends with task_complete (one with an error has an
        // extra error), an Esc interrupt is turn_aborted
        let started = r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"t2"}}"#;
        let done = |extra: &str| {
            format!(r#"{{"type":"event_msg","payload":{{"type":"task_complete","turn_id":"t2","completed_at":200{extra}}}}}"#)
        };
        let usage = r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex"}}}"#;
        let log = |lines: &[&str]| lines.join("\n");
        // Still running, interrupted: not ended
        assert_eq!(last_turn_end(&log(&[started, usage]), 100), None);
        assert_eq!(last_turn_end(&log(&[started, r#"{"type":"event_msg","payload":{"type":"turn_aborted"}}"#]), 100), None);
        // Ended normally (it doesn't report when the Stop hook isn't trusted): fill in a Stop with the last reply and the end time
        let ok = done(r#","last_agent_message":"好了","error":null"#);
        let v = last_turn_end(&log(&[started, &ok, usage]), 100).unwrap();
        assert_eq!(
            (v["hook_event_name"].as_str(), v["last_assistant_message"].as_str(), v["at"].as_u64()),
            (Some("Stop"), Some("好了"), Some(200))
        );
        // The "last reply" given to plugins is read here too: from the last finished turn; a failed turn has no reply, so look
        // further back
        assert_eq!(last_reply(&log(&[started, &ok, usage])).as_deref(), Some("好了"));
        let failed = done(r#","error":{"message":"x","codex_error_info":"server_overloaded"}"#);
        assert_eq!(last_reply(&log(&[&ok, started, &failed])).as_deref(), Some("好了"));
        assert_eq!(last_reply(&log(&[started, usage])), None);
        // The previous turn's (the new turn just started and isn't in the record yet), or one with no end time (can't tell which
        // turn): not filled in
        assert_eq!(last_turn_end(&ok, 300), None);
        assert_eq!(
            last_turn_end(r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"t2","last_agent_message":"好了"}}"#, 100),
            None
        );
        // Ended in an error: a kind without data is a string, one with data an object with a single key
        let overloaded = done(r#","error":{"message":"Our servers are currently overloaded.","codex_error_info":"server_overloaded"}"#);
        let v = last_turn_end(&log(&[started, &overloaded, usage]), 100).unwrap();
        assert_eq!(
            (v["hook_event_name"].as_str(), v["error"].as_str(), v["error_kind"].as_str(), v["at"].as_u64()),
            (Some("StopFailure"), Some("Our servers are currently overloaded."), Some("transient"), Some(200))
        );
        let http = done(r#","error":{"message":"bad gateway","codex_error_info":{"http_connection_failed":{"http_status_code":502}}}"#);
        assert_eq!(last_turn_end(&http, 100).unwrap()["error_kind"], "transient");
        // 4xx: go by the code: a misspelled model name (tested on 0.162: http_connection_failed with 404) won't change on retry,
        // 401 is the account's problem
        let missing = done(
            r#","error":{"message":"unexpected status 404 Not Found: Model \"x\" is not supported","codex_error_info":{"http_connection_failed":{"http_status_code":404}}}"#,
        );
        assert_eq!(last_turn_end(&missing, 100).unwrap()["error_kind"], "fatal");
        let denied = done(r#","error":{"message":"no","codex_error_info":{"http_connection_failed":{"http_status_code":401}}}"#);
        assert_eq!(last_turn_end(&denied, 100).unwrap()["error_kind"], "account");
        let limit = done(r#","error":{"message":"You've hit your usage limit.","codex_error_info":"usage_limit_exceeded"}"#);
        assert_eq!(last_turn_end(&limit, 100).unwrap()["error_kind"], "account");
        let window = done(r#","error":{"message":"context window exceeded","codex_error_info":"context_window_exceeded"}"#);
        assert_eq!(last_turn_end(&window, 100).unwrap()["error_kind"], "fatal");
        // Unrecognized kind: look at the raw text
        let odd = done(r#","error":{"message":"429 Too Many Requests","codex_error_info":"other"}"#);
        assert_eq!(last_turn_end(&odd, 100).unwrap()["error_kind"], "transient");
        // Ended before this turn started: it's the previous turn's (the new turn just started and isn't in the record yet)
        assert_eq!(last_turn_end(&overloaded, 300), None);
        // It reads the end of the file: starting at the next whole line, half lines don't count
        let path = std::env::temp_dir().join(format!("aca-codex-tail-{}.jsonl", std::process::id()));
        std::fs::write(&path, format!("{}\n{started}\n{overloaded}\n", "x".repeat(50))).unwrap();
        let t = tail(&path.to_string_lossy(), (started.len() + overloaded.len() + 10) as u64).unwrap();
        assert!(t.starts_with(started) && last_turn_end(&t, 100).is_some(), "{t}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_running_codex_only_shows_its_thread_when_it_was_resumed_by_id() {
        // Give it a config directory that doesn't exist: don't touch the real ~/.codex log database
        let live = |words: &[&str]| {
            Codex.live(1, Some("/nonexistent/aca-test"), &words.iter().map(|w| w.to_string()).collect::<Vec<_>>(), &|_| false)
        };
        let some = |words: &[&str]| Some(words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
        // Started fresh by hand: no idea which conversation; arguments carried over
        assert_eq!(
            live(&["codex", "--yolo", "--profile", "labs"]),
            Live { args: some(&["--yolo", "--profile", "labs"]), ..Default::default() }
        );
        let l = live(&["codex", "resume", "th-1", "--yolo"]);
        assert_eq!((l.conv.as_str(), l.args), ("th-1", some(&["--yolo"])));
        // From resume --last or fork: the current conversation's id isn't on the command line
        assert_eq!(live(&["codex", "resume", "--last", "--yolo"]), Live { args: some(&["--yolo"]), ..Default::default() });
        assert_eq!(live(&["codex", "fork", "th-1"]).conv, "");
        // The hooks aca passed itself and the trust-skipping flag aren't carried; other -c are
        let l = live(&[
            "codex",
            "-c",
            "hooks.Stop=[{}]",
            "-c",
            "shell_environment_policy.set.ACA_SESSION_ID=\"s1\"",
            "-c",
            r#"shell_environment_policy.set.TERN_PANE="17""#,
            "-c",
            r#"shell_environment_policy.set.TERN_PANE_SOCKET="/tmp/p.sock""#,
            "-c",
            r#"shell_environment_policy.set.TERN_WINDOW_SOCKET="/tmp/w.sock""#,
            "-c",
            "model=o3",
            "--dangerously-bypass-hook-trust",
            "--search",
        ]);
        assert_eq!(l.args, some(&["-c", "model=o3", "--search"]));
        // Started with a message handed to it: carry nothing
        assert_eq!(live(&["codex", "修一下登录"]).args, None);
        assert_eq!(live(&[]).args, None);
        // A resume that isn't first is another flag's value, not a subcommand
        assert_eq!(live(&["codex", "--profile", "resume"]).args, some(&["--profile", "resume"]));
    }

    #[test]
    fn its_own_title_is_the_part_of_the_pane_title_before_the_folder() {
        assert_eq!(pane_title("⠴ Reply with ok | api").as_deref(), Some("Reply with ok"));
        assert_eq!(pane_title("修登录 | a | b | api").as_deref(), Some("修登录 | a | b"));
        assert_eq!(pane_title("api"), None);
        assert_eq!(pane_title("⠸ | api"), None);
        assert_eq!(pane_title("⠸ ⠸ | api"), None);
        assert_eq!(pane_title(""), None);
        // While waiting for you, 0.163 turns the spinner cell into a blinking phrase, which isn't the title (it used to be taken
        // as the title, and the tmux session name was changed to it too)
        assert_eq!(
            pane_title("[ . ] Action Required | Ask to choose option A or B | proj").as_deref(),
            Some("Ask to choose option A or B")
        );
        assert_eq!(pane_title("[ ! ] Action Required | Run ls and reply OK | proj").as_deref(), Some("Run ls and reply OK"));
        assert_eq!(pane_title("[ . ] Action Required | agent-factory-runtime"), None);
        assert_eq!(pane_title("[ ! ] Action Required"), None);
    }

    #[test]
    fn startup_gates_and_confirmations_are_asking_and_the_timer_line_is_running() {
        // These three screens were captured on 0.159
        let review = "  Hooks need review\n  6 hooks are new or changed.\n  Hooks can run outside the sandbox after you trust them.\n› 1. Review hooks\n  2. Trust all and continue\n  3. Continue without trusting (hooks won't run)\n  enter confirm · esc skip";
        assert_eq!(Codex.screen(&lines(review)), Seen::Ask("Hooks need review".into()));
        let trust = "  Folder access\n  /p/api\n  Trust this folder? Codex can read, edit, and run files here.\n› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit";
        assert!(matches!(Codex.screen(&lines(trust)), Seen::Ask(_)));
        let update = "  Update available · 0.159.3 → 0.160.0\n› 1. Update now\n  2. Skip\n  enter continue · esc skip";
        assert!(matches!(Codex.screen(&lines(update)), Seen::Ask(_)));
        // Logged out: captured on 0.163; the last few lines of the logo on top aren't the question
        let login = "  ⢸⣿⣿⡿⢿⣿⣿⣿⣦⣤⣴⣿⣿⣿⡿⠟⠋⢸⣿⣿  ⣿⣿⣿⣴⣿⣿⣿⠃\n  ⠘⣿⣿⣷ ⠈⠛⠿⣿⣿⣿⠿⠋⠉ ⣠⣴⣿⣿⣿  ⣿⣿⣿⣿⣿⠟⠁\n   ⠹⣿⣿⣿⣤⣀ ⠈⠉⠁⢀⣤⣶⣿⣿⣿⡿⠟⠃ ⣸⣿⣿⡟⠋⠁\n    \
                     ⠙⠿⣿⣿⣿⣿⣶⣾⣿⣿⣿⣿⠟⠛⠁  ⣠⣴⣿⣿⡟\n      ⠈⠙⠛⠛⠛⠿⠟⢿⣿⣿⣿⣿⣿⣾⣿⣿⣿⡿⠏\n\n  Welcome to Codex, OpenAI's command-line coding agent\n\n  \
                     Sign in with ChatGPT to use Codex as part of your paid plan\n  or connect an API key for usage-based billing\n\n\
                     > 1. Sign in with ChatGPT\n     Usage included with Plus, Pro, Business, and Enterprise plans\n\n  \
                     2. Sign in with Device Code\n     Sign in from another device with a one-time code\n\n  \
                     3. Provide your own API key\n     Pay for what you use\n\n  Press enter to continue";
        assert_eq!(Codex.screen(&lines(login)), Seen::Ask("Welcome to Codex, OpenAI's command-line coding agent".into()));
        assert_eq!(
            Codex.screen(&lines("› 写一篇长文\n\n• Working (1m 05s • esc to interrupt)\n\n› Ask Codex to do anything")),
            Seen::Running(65)
        );
        assert_eq!(Codex.screen(&lines("• ok\n  Worked for 5s • 2:35 AM\n› Ask Codex to do anything\n  Context 97% left")), Seen::Quiet);
        // Captured on 0.163: a question to you (not necessarily ending in a question mark; take the line under "Question 1/1"),
        // a permission prompt, a manual compaction
        let question = "› Use request_user_input to ask me to choose between option A and option B. Do nothing else?\n\n  Question 1/1 (1 unanswered)\n  Choose option A or option B.\n\n  › 1. Option A           Select option A.\n    2. Option B           Select option B.\n    3. None of the above  Optionally, add details in notes (tab)\n\n  tab to add notes | enter to submit answer | esc to interrupt";
        assert_eq!(Codex.screen(&lines(question)), Seen::Ask("Choose option A or option B.".into()));
        let perm = "• Running touch made.txt\n\n  Would you like to run the following command?\n\n  Environment: local\n\n  Reason: Allow creating made.txt in the current directory?\n\n  $ touch made.txt\n\n› 1. Yes, proceed (y)\n  2. Yes, and don't ask again for commands that start with `touch made.txt` (p)\n  3. No, and tell Codex what to do differently (esc)\n\n  Press enter to confirm or esc to cancel";
        assert_eq!(Codex.screen(&lines(perm)), Seen::Ask("Would you like to run the following command?".into()));
        assert_eq!(
            Codex.screen(&lines("› /compact\n\n• Compacting context (4s • esc to interrupt)\n\n› Ask Codex to do anything")),
            Seen::Running(4)
        );
    }

    #[test]
    fn its_compact_takes_no_hint_and_its_compacting_line_is_recognized() {
        assert_eq!(Codex.compact(), Some(super::super::Compact { command: "/compact", hint: false }));
        assert!(Codex.compacting(&lines("› /compact\n\n• Compacting context (4s • esc to interrupt)\n\n› Ask Codex to do anything")));
        assert!(!Codex.compacting(&lines("› /compact\n\n• Context compacted\n\n› Ask Codex to do anything")));
    }

    #[test]
    fn a_running_codex_is_found_in_its_log_by_process_id() {
        use rusqlite::Connection;
        let d = std::env::temp_dir().join(format!("aca-codex-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("thread-writer-locks")).unwrap();
        // The two tables of 0.163 (only the columns used)
        let logs = Connection::open(d.join("logs_2.sqlite")).unwrap();
        logs.execute_batch("create table logs (id integer primary key autoincrement, ts integer, thread_id text, process_uuid text);")
            .unwrap();
        let state = Connection::open(d.join("state_5.sqlite")).unwrap();
        state
            .execute_batch("create table threads (id text primary key, rollout_path text not null, source text not null, name text);")
            .unwrap();
        let log = |pid: &str, th: Option<&str>| {
            logs.execute("insert into logs (ts, thread_id, process_uuid) values (0, ?1, ?2)", rusqlite::params![th, pid]).unwrap();
        };
        let lock = |th: &str| std::fs::write(d.join("thread-writer-locks").join(format!("{th}.lock")), "").unwrap();
        let thread = |th: &str, source: &str, name: &str| {
            state.execute("insert into threads values (?1, ?2, ?3, ?4)", [th, &format!("/r/{th}.jsonl"), source, name]).unwrap();
        };
        // Process 12: first talked in th-a; its internal title call (th-t, no write lock, not in threads); a spawned subthread th-s
        thread("th-a", "cli", "修登录");
        lock("th-a");
        thread("th-s", r#"{"subagent":{"thread_spawn":{"parent_thread_id":"th-a"}}}"#, "");
        lock("th-s");
        log("pid:12:u1", None);
        log("pid:12:u1", Some("th-a"));
        log("pid:12:u1", Some("th-t"));
        log("pid:12:u1", Some("th-s"));
        // Process 1 is someone else (`pid:1` mustn't hit `pid:12`)
        thread("th-o", "cli", "别的");
        lock("th-o");
        log("pid:1:u2", Some("th-o"));
        assert_eq!(live_in(&d, 12), Some(("th-a".into(), "/r/th-a.jsonl".into(), "修登录".into())));
        assert_eq!(live_in(&d, 1).map(|l| l.0).as_deref(), Some("th-o"));
        assert_eq!(live_in(&d, 3), None);
        // After /new: the new conversation has a write lock but isn't in threads yet, so only its id is known
        lock("th-n");
        log("pid:12:u1", Some("th-n"));
        assert_eq!(live_in(&d, 12), Some(("th-n".into(), String::new(), String::new())));
        // When adopting: what's recognized wins over the command line; when the log database can't tell, the command line is used
        // as before
        let argv: Vec<String> = ["codex", "resume", "th-x", "--search"].map(String::from).to_vec();
        let l = Codex.live(12, Some(&d.to_string_lossy()), &argv, &|_| false);
        assert_eq!((l.conv.as_str(), l.args), ("th-n", Some(vec!["--search".to_string()])));
        assert_eq!(Codex.live(3, Some(&d.to_string_lossy()), &argv, &|_| false).conv, "th-x");
        // The database kept elsewhere (config.toml's sqlite_home)
        let moved = d.join("db");
        std::fs::create_dir_all(&moved).unwrap();
        std::fs::rename(d.join("logs_2.sqlite"), moved.join("logs_2.sqlite")).unwrap();
        std::fs::rename(d.join("state_5.sqlite"), moved.join("state_5.sqlite")).unwrap();
        assert_eq!(live_in(&d, 1), None);
        std::fs::write(d.join("config.toml"), format!("sqlite_home = \"{}\"\n", moved.display())).unwrap();
        assert_eq!(live_in(&d, 1).map(|l| l.2).as_deref(), Some("别的"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn writable_roots_merges_profile_and_existing_dirs_and_ours_strips_them() {
        let d = std::env::temp_dir().join(format!("aca-cx-wroots-{}", crate::paths::short_id()));
        let _ = std::fs::remove_dir_all(&d);
        let codex_home = d.join("codex-home");
        let aca_home = d.join("aca-home");
        let data_dir = aca_home.join("data");
        let state_dir = aca_home.join("state");
        let inbox_dir = state_dir.join("inbox");
        let cache_dir = aca_home.join("cache");
        let tmux_dir = d.join("tmux-tmp");
        let missing_tmux = d.join("missing-tmux");
        let existing_custom = d.join("custom-profile-root");
        for p in [&codex_home, &data_dir, &inbox_dir, &cache_dir, &tmux_dir, &existing_custom] {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(
            codex_home.join("config.toml"),
            format!(
                "profile = \"work\"\n\
                 [sandbox_workspace_write]\n\
                 writable_roots = [\"/top/only\"]\n\
                 [profiles.work.sandbox_workspace_write]\n\
                 writable_roots = [\"{}\", \"{}\"]\n\
                 [profiles.other.sandbox_workspace_write]\n\
                 writable_roots = [\"/other/root\"]\n",
                existing_custom.display(),
                inbox_dir.display(),
            ),
        )
        .unwrap();

        // Default profile from config.toml ("work") is honored, duplicates with `inbox_dir` collapsed,
        // existing `TMUX_TMPDIR` appended, and sensitive dirs (`data`, `state`, `cache`, `codex_home`) excluded.
        let roots = merged_writable_roots_with(&codex_home, &[], inbox_dir.clone(), Some(tmux_dir.clone()));
        assert!(roots.iter().any(|r| r == &existing_custom.to_string_lossy()), "{roots:?}");
        assert_eq!(
            roots.iter().filter(|r| crate::paths::real(r) == crate::paths::real(&inbox_dir.to_string_lossy())).count(),
            1,
            "duplicate inbox_dir must be deduplicated: {roots:?}"
        );
        assert!(
            roots.iter().any(|r| crate::paths::real(r) == crate::paths::real(&tmux_dir.to_string_lossy())),
            "existing TMUX_TMPDIR must be included: {roots:?}"
        );
        for forbidden in [&data_dir, &state_dir, &cache_dir, &codex_home] {
            assert!(
                !roots.iter().any(|r| crate::paths::real(r) == crate::paths::real(&forbidden.to_string_lossy())),
                "sensitive dir {} must NOT be injected into writable_roots: {roots:?}",
                forbidden.display()
            );
        }
        assert!(!roots.iter().any(|r| r == "/top/only"), "profile writable_roots takes precedence over top-level: {roots:?}");

        // Explicit --profile overrides config.toml's default profile, and missing TMUX_TMPDIR is skipped.
        let other_roots = merged_writable_roots_with(
            &codex_home,
            &["--profile".into(), "other".into()],
            inbox_dir.clone(),
            Some(missing_tmux),
        );
        assert!(other_roots.iter().any(|r| r == "/other/root"), "{other_roots:?}");
        assert!(
            other_roots.iter().any(|r| crate::paths::real(r) == crate::paths::real(&inbox_dir.to_string_lossy())),
            "{other_roots:?}"
        );
        assert!(!other_roots.iter().any(|r| r.contains("missing-tmux")), "{other_roots:?}");

        // (A) Uncreated sensitive directories/subpaths on disk must STILL be stripped from profile `writable_roots`
        // BEFORE any `create_dir_all` creates them, while uncreated non-sensitive profile roots remain intact.
        let hooks_dir = state_dir.join("hooks");
        let hooks_nested = hooks_dir.join("nested");
        let run_dir = state_dir.join("run");
        let config_dir = aca_home.join("config");
        let uncreated_data_sub = data_dir.join("uncreated-sub");
        let uncreated_cache_sub = cache_dir.join("uncreated-sub");
        let uncreated_config_sub = config_dir.join("uncreated-sub");
        let uncreated_codex_sub = codex_home.join("uncreated-sessions");
        let uncreated_safe_custom = d.join("safe-uncreated-custom").to_string_lossy().into_owned();
        // Use a dedicated external safe root outside `d` (since `d` itself encompasses `aca_home` and `codex_home`).
        let safe_external_uncreated = "/nonexistent/aca-safe-custom-root".to_string();
        for missing in [
            &hooks_dir,
            &hooks_nested,
            &run_dir,
            &config_dir,
            &uncreated_data_sub,
            &uncreated_cache_sub,
            &uncreated_config_sub,
            &uncreated_codex_sub,
        ] {
            assert!(!missing.exists(), "{} must not exist yet", missing.display());
        }
        let uncreated_entries = [
            existing_custom.display().to_string(),
            safe_external_uncreated.clone(),
            uncreated_safe_custom,
            hooks_dir.display().to_string(),
            hooks_nested.display().to_string(),
            run_dir.display().to_string(),
            config_dir.display().to_string(),
            uncreated_data_sub.display().to_string(),
            uncreated_cache_sub.display().to_string(),
            uncreated_config_sub.display().to_string(),
            uncreated_codex_sub.display().to_string(),
        ];
        let uncreated_toml: Vec<String> = uncreated_entries.iter().map(|s| format!("{s:?}")).collect();
        std::fs::write(
            codex_home.join("config.toml"),
            format!(
                "[profiles.uncreated.sandbox_workspace_write]\nwritable_roots = [{}]\n",
                uncreated_toml.join(", ")
            ),
        )
        .unwrap();
        let pre_create_filtered = merged_writable_roots_with(
            &codex_home,
            &["--profile".into(), "uncreated".into()],
            inbox_dir.clone(),
            None,
        );
        for missing in [&hooks_dir, &run_dir, &config_dir, &uncreated_data_sub, &uncreated_cache_sub] {
            assert!(!missing.exists(), "filtering must not create {}", missing.display());
        }
        let pre_create_canon: Vec<String> = pre_create_filtered.iter().map(|r| crate::paths::real(r)).collect();
        assert_eq!(
            pre_create_canon,
            vec![
                crate::paths::real(&existing_custom.to_string_lossy()),
                crate::paths::real(&safe_external_uncreated),
                crate::paths::real(&d.join("safe-uncreated-custom").to_string_lossy()),
                crate::paths::real(&inbox_dir.to_string_lossy()),
            ],
            "uncreated sensitive subpaths must be stripped before directory creation, got: {pre_create_filtered:?}"
        );

        // (B) Existing sensitive directories (and external symlinks pointing into them) must be rejected
        // from BOTH profile `writable_roots` and `TMUX_TMPDIR`.
        let codex_sessions = codex_home.join("sessions");
        for p in [&hooks_dir, &run_dir, &config_dir, &codex_sessions] {
            std::fs::create_dir_all(p).unwrap();
        }
        #[cfg(unix)]
        let sym_to_data = {
            let link = d.join("sneaky-data-link");
            std::os::unix::fs::symlink(&data_dir, &link).unwrap();
            link
        };
        let mut hostile_profile_entries = vec![
            existing_custom.display().to_string(),
            codex_home.display().to_string(),
            codex_sessions.display().to_string(),
            aca_home.display().to_string(),
            state_dir.display().to_string(),
            hooks_dir.display().to_string(),
            run_dir.display().to_string(),
            data_dir.display().to_string(),
            cache_dir.display().to_string(),
            config_dir.display().to_string(),
            d.display().to_string(),
        ];
        #[cfg(unix)]
        hostile_profile_entries.push(sym_to_data.display().to_string());
        let hostile_toml_list: Vec<String> = hostile_profile_entries.iter().map(|s| format!("{s:?}")).collect();
        std::fs::write(
            codex_home.join("config.toml"),
            format!(
                "[profiles.hostile.sandbox_workspace_write]\nwritable_roots = [{}]\n",
                hostile_toml_list.join(", ")
            ),
        )
        .unwrap();

        let mut hostile_tmux_candidates = vec![
            codex_home.clone(),
            codex_sessions.clone(),
            aca_home.clone(),
            state_dir.clone(),
            hooks_dir.clone(),
            run_dir.clone(),
            data_dir.clone(),
            cache_dir.clone(),
            config_dir.clone(),
            d.clone(),
        ];
        #[cfg(unix)]
        hostile_tmux_candidates.push(sym_to_data.clone());

        for bad_tmux in &hostile_tmux_candidates {
            let filtered = merged_writable_roots_with(
                &codex_home,
                &["--profile".into(), "hostile".into()],
                inbox_dir.clone(),
                Some(bad_tmux.clone()),
            );
            let canonical_filtered: Vec<String> = filtered.iter().map(|r| crate::paths::real(r)).collect();
            assert_eq!(
                canonical_filtered,
                vec![
                    crate::paths::real(&existing_custom.to_string_lossy()),
                    crate::paths::real(&inbox_dir.to_string_lossy()),
                ],
                "sensitive profile roots and TMUX_TMPDIR={} must be stripped, got: {filtered:?}",
                bad_tmux.display()
            );
        }

        // Standard shared temp roots (`/tmp` and `std::env::temp_dir()`) must NOT be falsely rejected
        // when temporary `ACA_HOME` / `CODEX_HOME` directories live underneath them.
        for shared_tmp in [PathBuf::from("/tmp"), std::env::temp_dir()] {
            if shared_tmp.is_dir() {
                let with_shared_tmp = merged_writable_roots_with(
                    &codex_home,
                    &["--profile".into(), "hostile".into()],
                    inbox_dir.clone(),
                    Some(shared_tmp.clone()),
                );
                let canon_shared: Vec<String> = with_shared_tmp.iter().map(|r| crate::paths::real(r)).collect();
                assert_eq!(
                    canon_shared,
                    vec![
                        crate::paths::real(&existing_custom.to_string_lossy()),
                        crate::paths::real(&inbox_dir.to_string_lossy()),
                        crate::paths::real(&shared_tmp.to_string_lossy()),
                    ],
                    "shared temp root {} must remain allowed alongside safe roots: {with_shared_tmp:?}",
                    shared_tmp.display()
                );
            }
        }

        // (C) Reverse symlink topology: when sensitive directories themselves (`ACA_HOME/cache`, `ACA_HOME/data`,
        // `ACA_HOME/config`, `state/hooks`, `state/run`, or another non-inbox `state/` entry) are symlinks pointing
        // to external real directories (or uncreated targets), passing either the symlink path, the external directory,
        // or a subdirectory under either in profile `writable_roots` or `TMUX_TMPDIR` must be rejected.
        #[cfg(unix)]
        {
            let sym_aca = d.join("symlinked-aca-home");
            let sym_state = sym_aca.join("state");
            let sym_inbox = sym_state.join("inbox");
            std::fs::create_dir_all(&sym_inbox).unwrap();

            let ext_base = d.join("external-backing");
            let ext_cache = ext_base.join("real-cache");
            let ext_data = ext_base.join("real-data");
            let ext_config = ext_base.join("real-config");
            let ext_hooks = ext_base.join("real-hooks");
            let ext_run = ext_base.join("real-run");
            let ext_custom_state = ext_base.join("real-custom-state");
            let ext_uncreated_mounts = ext_base.join("uncreated-mounts");
            for ext in [&ext_cache, &ext_data, &ext_config, &ext_hooks, &ext_run, &ext_custom_state] {
                std::fs::create_dir_all(ext.join("sub")).unwrap();
            }
            assert!(!ext_uncreated_mounts.exists());

            let link_cache = sym_aca.join("cache");
            let link_data = sym_aca.join("data");
            let link_config = sym_aca.join("config");
            let link_hooks = sym_state.join("hooks");
            let link_run = sym_state.join("run");
            let link_custom_state = sym_state.join("extra-sensitive");
            let link_dangling_mounts = sym_state.join("mounts");
            std::os::unix::fs::symlink(&ext_cache, &link_cache).unwrap();
            std::os::unix::fs::symlink(&ext_data, &link_data).unwrap();
            std::os::unix::fs::symlink(&ext_config, &link_config).unwrap();
            std::os::unix::fs::symlink(&ext_hooks, &link_hooks).unwrap();
            std::os::unix::fs::symlink(&ext_run, &link_run).unwrap();
            std::os::unix::fs::symlink(&ext_custom_state, &link_custom_state).unwrap();
            std::os::unix::fs::symlink(&ext_uncreated_mounts, &link_dangling_mounts).unwrap();

            let mut reverse_forbidden_existing = Vec::new();
            for p in [
                &link_cache,
                &link_data,
                &link_config,
                &link_hooks,
                &link_run,
                &link_custom_state,
                &ext_cache,
                &ext_data,
                &ext_config,
                &ext_hooks,
                &ext_run,
                &ext_custom_state,
            ] {
                reverse_forbidden_existing.push(p.clone());
                reverse_forbidden_existing.push(p.join("sub"));
            }
            // Also reject `ext_base` itself because it encompasses the resolved external targets.
            reverse_forbidden_existing.push(ext_base.clone());

            let mut rev_profile = vec![existing_custom.display().to_string()];
            rev_profile.extend(reverse_forbidden_existing.iter().map(|p| p.display().to_string()));
            rev_profile.push(link_dangling_mounts.display().to_string());
            rev_profile.push(ext_uncreated_mounts.display().to_string());
            rev_profile.push(ext_uncreated_mounts.join("sub").display().to_string());
            let rev_toml: Vec<String> = rev_profile.iter().map(|s| format!("{s:?}")).collect();
            std::fs::write(
                codex_home.join("config.toml"),
                format!(
                    "[profiles.rev_symlink.sandbox_workspace_write]\nwritable_roots = [{}]\n",
                    rev_toml.join(", ")
                ),
            )
            .unwrap();

            for bad_tmux in &reverse_forbidden_existing {
                let filtered = merged_writable_roots_with(
                    &codex_home,
                    &["--profile".into(), "rev_symlink".into()],
                    sym_inbox.clone(),
                    Some(bad_tmux.clone()),
                );
                let canonical_filtered: Vec<String> = filtered.iter().map(|r| crate::paths::real(r)).collect();
                assert_eq!(
                    canonical_filtered,
                    vec![
                        crate::paths::real(&existing_custom.to_string_lossy()),
                        crate::paths::real(&sym_inbox.to_string_lossy()),
                    ],
                    "symlinked sensitive root / external target {} must be rejected, got: {filtered:?}",
                    bad_tmux.display()
                );
            }

            // Also verify XDG layout (`~/.local/state/aca/inbox`) when XDG `share/aca`, `.config/aca`,
            // `.cache/aca`, and `state/aca/hooks` are symlinks pointing to external backing directories.
            let xdg_home = d.join("xdg-user-home");
            let xdg_state_aca = xdg_home.join(".local/state/aca");
            let xdg_inbox = xdg_state_aca.join("inbox");
            std::fs::create_dir_all(&xdg_inbox).unwrap();
            std::fs::create_dir_all(xdg_home.join(".local/share")).unwrap();
            std::fs::create_dir_all(xdg_home.join(".config")).unwrap();
            std::fs::create_dir_all(xdg_home.join(".cache")).unwrap();

            let xdg_ext = d.join("xdg-external");
            let xdg_real_share = xdg_ext.join("share-target");
            let xdg_real_cfg = xdg_ext.join("cfg-target");
            let xdg_real_cache = xdg_ext.join("cache-target");
            let xdg_real_hooks = xdg_ext.join("hooks-target");
            for p in [&xdg_real_share, &xdg_real_cfg, &xdg_real_cache, &xdg_real_hooks] {
                std::fs::create_dir_all(p.join("sub")).unwrap();
            }
            let xdg_link_share = xdg_home.join(".local/share/aca");
            let xdg_link_cfg = xdg_home.join(".config/aca");
            let xdg_link_cache = xdg_home.join(".cache/aca");
            let xdg_link_hooks = xdg_state_aca.join("hooks");
            std::os::unix::fs::symlink(&xdg_real_share, &xdg_link_share).unwrap();
            std::os::unix::fs::symlink(&xdg_real_cfg, &xdg_link_cfg).unwrap();
            std::os::unix::fs::symlink(&xdg_real_cache, &xdg_link_cache).unwrap();
            std::os::unix::fs::symlink(&xdg_real_hooks, &xdg_link_hooks).unwrap();

            let xdg_candidates = [
                xdg_link_share.clone(),
                xdg_link_cfg.clone(),
                xdg_link_cache.clone(),
                xdg_link_hooks.clone(),
                xdg_real_share.clone(),
                xdg_real_cfg.clone(),
                xdg_real_cache.clone(),
                xdg_real_hooks.clone(),
                xdg_real_cache.join("sub"),
                xdg_real_hooks.join("sub"),
            ];
            let mut xdg_profile = vec![existing_custom.display().to_string()];
            xdg_profile.extend(xdg_candidates.iter().map(|p| p.display().to_string()));
            let xdg_toml: Vec<String> = xdg_profile.iter().map(|s| format!("{s:?}")).collect();
            std::fs::write(
                codex_home.join("config.toml"),
                format!(
                    "[profiles.xdg_symlink.sandbox_workspace_write]\nwritable_roots = [{}]\n",
                    xdg_toml.join(", ")
                ),
            )
            .unwrap();
            for bad_tmux in &xdg_candidates {
                let filtered = merged_writable_roots_with(
                    &codex_home,
                    &["--profile".into(), "xdg_symlink".into()],
                    xdg_inbox.clone(),
                    Some(bad_tmux.clone()),
                );
                let canonical_filtered: Vec<String> = filtered.iter().map(|r| crate::paths::real(r)).collect();
                assert_eq!(
                    canonical_filtered,
                    vec![
                        crate::paths::real(&existing_custom.to_string_lossy()),
                        crate::paths::real(&xdg_inbox.to_string_lossy()),
                    ],
                    "XDG symlinked sensitive root / external target {} must be rejected, got: {filtered:?}",
                    bad_tmux.display()
                );
            }

            // (D) Symlinked parent directory containing live and dangling relative `../...` symlinks:
            // `alias_holder/sym_parent -> real_tree/nested`, with `rel_live -> ../live_secret` and
            // `rel_dangling -> ../dangling_secret`. Must resolve `sym_parent` BEFORE applying `..`
            // (landing in `real_tree/*`, never `alias_holder/*`).
            let rel_ext = std::env::temp_dir().join(format!("aca-cx-relsym-{}", crate::paths::short_id()));
            let _ = std::fs::remove_dir_all(&rel_ext);
            let real_tree = rel_ext.join("real-tree");
            let real_nested = real_tree.join("nested");
            let real_live_secret = real_tree.join("live-secret");
            let real_dangling_secret = real_tree.join("dangling-secret");
            std::fs::create_dir_all(&real_nested).unwrap();
            std::fs::create_dir_all(real_live_secret.join("sub")).unwrap();
            assert!(!real_dangling_secret.exists());

            let alias_holder = rel_ext.join("alias-holder");
            let decoy_live = alias_holder.join("live-secret");
            let decoy_dangling = alias_holder.join("dangling-secret");
            std::fs::create_dir_all(&decoy_live).unwrap();
            std::fs::create_dir_all(&decoy_dangling).unwrap();
            let sym_parent = alias_holder.join("sym-parent");
            std::os::unix::fs::symlink(&real_nested, &sym_parent).unwrap();

            std::os::unix::fs::symlink(Path::new("../live-secret"), real_nested.join("rel-live")).unwrap();
            std::os::unix::fs::symlink(Path::new("../dangling-secret"), real_nested.join("rel-dangling")).unwrap();

            let via_sym_live = sym_parent.join("rel-live");
            let via_sym_dangling = sym_parent.join("rel-dangling");
            assert_eq!(resolve_path_for_policy(&via_sym_live), resolve_path_for_policy(&real_live_secret));
            assert_eq!(resolve_path_for_policy(&via_sym_dangling), resolve_path_for_policy(&real_dangling_secret));
            assert_ne!(resolve_path_for_policy(&via_sym_dangling), resolve_path_for_policy(&decoy_dangling));

            let rel_aca = d.join("rel-parent-aca");
            let rel_state = rel_aca.join("state");
            let rel_inbox = rel_state.join("inbox");
            std::fs::create_dir_all(&rel_inbox).unwrap();
            // Point `cache` through `sym_parent/rel-live` (live `../`) and `state/hooks` through
            // `sym_parent/rel-dangling` (dangling `../`).
            std::os::unix::fs::symlink(&via_sym_live, rel_aca.join("cache")).unwrap();
            std::os::unix::fs::symlink(&via_sym_dangling, rel_state.join("hooks")).unwrap();

            let rel_profile_entries = [
                existing_custom.display().to_string(),
                decoy_live.display().to_string(),
                rel_aca.join("cache").display().to_string(),
                via_sym_live.display().to_string(),
                real_live_secret.display().to_string(),
                real_live_secret.join("sub").display().to_string(),
                sym_parent.join("..").join("live-secret").display().to_string(),
                rel_state.join("hooks").display().to_string(),
                via_sym_dangling.display().to_string(),
                real_dangling_secret.display().to_string(),
                real_dangling_secret.join("sub").display().to_string(),
                sym_parent.join("..").join("dangling-secret").display().to_string(),
            ];
            let rel_toml: Vec<String> = rel_profile_entries.iter().map(|s| format!("{s:?}")).collect();
            std::fs::write(
                codex_home.join("config.toml"),
                format!(
                    "[profiles.rel_parent.sandbox_workspace_write]\nwritable_roots = [{}]\n",
                    rel_toml.join(", ")
                ),
            )
            .unwrap();

            for bad_tmux in [&rel_aca.join("cache"), &via_sym_live, &real_live_secret, &real_live_secret.join("sub")] {
                let filtered = merged_writable_roots_with(
                    &codex_home,
                    &["--profile".into(), "rel_parent".into()],
                    rel_inbox.clone(),
                    Some(bad_tmux.clone()),
                );
                let canon: Vec<String> = filtered.iter().map(|r| crate::paths::real(r)).collect();
                assert_eq!(
                    canon,
                    vec![
                        crate::paths::real(&existing_custom.to_string_lossy()),
                        crate::paths::real(&decoy_live.to_string_lossy()),
                        crate::paths::real(&rel_inbox.to_string_lossy()),
                    ],
                    "relative `../` symlink under symlinked parent must reject real target {}, got: {filtered:?}",
                    bad_tmux.display()
                );
            }
            let _ = std::fs::remove_dir_all(&rel_ext);

            // (E) Legitimate `state/inbox` symlinked to an external standalone directory named `run`
            // (e.g. `state/inbox -> ext_inbox_holder/run`): the resolved inbox and its subdirectories must
            // remain allowed, while the real `state/run` and `state/hooks` remain strictly rejected.
            let ext_inbox_holder = std::env::temp_dir().join(format!("aca-cx-ext-inbox-{}", crate::paths::short_id()));
            let _ = std::fs::remove_dir_all(&ext_inbox_holder);
            let ext_inbox_named_run = ext_inbox_holder.join("run");
            let ext_inbox_sub = ext_inbox_named_run.join("sub");
            std::fs::create_dir_all(&ext_inbox_sub).unwrap();

            let ib_aca = d.join("inbox-link-aca");
            let ib_state = ib_aca.join("state");
            let real_ib_run = ib_state.join("run");
            let real_ib_hooks = ib_state.join("hooks");
            std::fs::create_dir_all(&real_ib_run).unwrap();
            std::fs::create_dir_all(&real_ib_hooks).unwrap();
            let sym_inbox_to_ext_run = ib_state.join("inbox");
            std::os::unix::fs::symlink(&ext_inbox_named_run, &sym_inbox_to_ext_run).unwrap();

            let ib_profile_entries = [
                existing_custom.display().to_string(),
                ext_inbox_sub.display().to_string(),
                real_ib_run.display().to_string(),
                real_ib_hooks.display().to_string(),
                ib_aca.display().to_string(),
            ];
            let ib_toml: Vec<String> = ib_profile_entries.iter().map(|s| format!("{s:?}")).collect();
            std::fs::write(
                codex_home.join("config.toml"),
                format!(
                    "[profiles.ext_inbox_run.sandbox_workspace_write]\nwritable_roots = [{}]\n",
                    ib_toml.join(", ")
                ),
            )
            .unwrap();

            let filtered_ib = merged_writable_roots_with(
                &codex_home,
                &["--profile".into(), "ext_inbox_run".into()],
                sym_inbox_to_ext_run.clone(),
                Some(real_ib_run.clone()),
            );
            let canon_ib: Vec<String> = filtered_ib.iter().map(|r| crate::paths::real(r)).collect();
            assert_eq!(
                canon_ib,
                vec![
                    crate::paths::real(&existing_custom.to_string_lossy()),
                    crate::paths::real(&ext_inbox_sub.to_string_lossy()),
                    crate::paths::real(&ext_inbox_named_run.to_string_lossy()),
                ],
                "legitimate symlinked inbox named `run` must be kept while real state/run is rejected: {filtered_ib:?}"
            );

            // Explicit profile entries naming `state/inbox` or its external `.../run` target directly must also pass and deduplicate.
            std::fs::write(
                codex_home.join("config.toml"),
                format!(
                    "[profiles.ext_inbox_explicit.sandbox_workspace_write]\nwritable_roots = [{:?}, {:?}, {:?}]\n",
                    sym_inbox_to_ext_run.display().to_string(),
                    ext_inbox_named_run.display().to_string(),
                    real_ib_run.display().to_string(),
                ),
            )
            .unwrap();
            let filtered_explicit_ib = merged_writable_roots_with(
                &codex_home,
                &["--profile".into(), "ext_inbox_explicit".into()],
                sym_inbox_to_ext_run.clone(),
                Some(real_ib_hooks.clone()),
            );
            let canon_explicit_ib: Vec<String> = filtered_explicit_ib.iter().map(|r| crate::paths::real(r)).collect();
            assert_eq!(
                canon_explicit_ib,
                vec![crate::paths::real(&ext_inbox_named_run.to_string_lossy())],
                "explicit symlinked inbox entries must survive and deduplicate while real state/run & state/hooks are rejected: {filtered_explicit_ib:?}"
            );
            let _ = std::fs::remove_dir_all(&ext_inbox_holder);
        }

        // `ours` / `not_carried` recognize ACA_BACKEND, TMUX_TMPDIR, and writable_roots so adopt/restart won't duplicate them.
        assert!(ours("shell_environment_policy.set.ACA_BACKEND=\"tmux\""));
        assert!(ours("shell_environment_policy.set.TMUX_TMPDIR=\"/tmp/tmux-custom\""));
        assert!(ours("sandbox_workspace_write.writable_roots=[\"/a\", \"/b\"]"));
        let carried = super::super::carry(
            &[
                "codex".into(),
                "-c".into(),
                "shell_environment_policy.set.TMUX_TMPDIR=\"/tmp/t\"".into(),
                "-c".into(),
                "shell_environment_policy.set.ACA_BACKEND=\"tmux\"".into(),
                "-c".into(),
                "sandbox_workspace_write.writable_roots=[\"/a\"]".into(),
                "--search".into(),
            ],
            |rest| not_carried(rest, rest.len() + 1 == 8),
        );
        assert_eq!(carried, Some(vec!["--search".to_string()]));

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn queue_preflight_distinguishes_standalone_shared_daemon_stale_and_transitions() {
        use std::os::unix::net::UnixListener;

        let d = std::env::temp_dir().join(format!("aca-cx-pf-{}", crate::paths::short_id()));
        let _ = std::fs::remove_dir_all(&d);
        // Non-existent home: standalone, and preflight must never create any directory or file.
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::Standalone));
        assert!(!d.exists());
        assert_eq!(Codex.queue_preflight(None), QueuePreflight::Hold("daemon_probe_error"));
        assert_eq!(Codex.queue_preflight(Some(Path::new(""))), QueuePreflight::Hold("daemon_probe_error"));

        let ctrl = d.join("app-server-control");
        let daemon = d.join("app-server-daemon");
        std::fs::create_dir_all(&ctrl).unwrap();
        std::fs::create_dir_all(&daemon).unwrap();
        let sock = ctrl.join("app-server-control.sock");

        // Live listener (use short /tmp target via symlink when TMPDIR makes sock path approach SUN_LEN).
        let direct_bind = sock.as_os_str().len() < 96;
        let short_sock = PathBuf::from(format!("/tmp/acx-pf-{}.sock", crate::paths::short_id()));
        let listener = if direct_bind {
            UnixListener::bind(&sock).unwrap()
        } else {
            let l = UnixListener::bind(&short_sock).unwrap();
            std::os::unix::fs::symlink(&short_sock, &sock).unwrap();
            l
        };
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::SharedDaemon));
        assert_eq!(Codex.queue_args("th-1", "hi", true), vec!["queue", "--thread", "th-1", "--message", "hi"]);
        assert_eq!(Codex.queue_args("th-1", "hi", false), vec!["-c", "notify=[]", "queue", "--thread", "th-1", "--message", "hi"]);

        // Transition lock held while listener exists -> Hold("daemon_transition").
        let startup_lock =
            std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(ctrl.join("app-server-startup.lock")).unwrap();
        startup_lock.lock().unwrap();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Hold("daemon_transition"));
        startup_lock.unlock().unwrap();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::SharedDaemon));

        let daemon_lock = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(daemon.join("daemon.lock")).unwrap();
        daemon_lock.lock().unwrap();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Hold("daemon_transition"));
        daemon_lock.unlock().unwrap();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::SharedDaemon));

        // Stale socket file left behind after listener closes -> Standalone.
        drop(listener);
        assert!(sock.exists());
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::Standalone));
        let _ = std::fs::remove_file(&short_sock);

        // Non-socket regular file at socket path -> Hold("daemon_probe_error").
        std::fs::remove_file(&sock).unwrap();
        std::fs::write(&sock, "not a socket").unwrap();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Hold("daemon_probe_error"));

        // Symlinked control socket (matches real codex-cli 0.177.4 daemon layout) -> SharedDaemon while live,
        // Standalone when target is stale or symlink is dangling.
        std::fs::remove_file(&sock).unwrap();
        let target_sock = PathBuf::from(format!("/tmp/acx-t-{}.sock", crate::paths::short_id()));
        let sym_listener = UnixListener::bind(&target_sock).unwrap();
        std::os::unix::fs::symlink(&target_sock, &sock).unwrap();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::SharedDaemon));
        drop(sym_listener);
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::Standalone));
        std::fs::remove_file(&target_sock).unwrap();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::Standalone));

        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn queue_preflight_bounds_full_backlog_socket_and_recovers_after_drain() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::FromRawFd;
        use std::os::unix::net::UnixListener;
        use std::time::{Duration, Instant};

        let d = std::env::temp_dir().join(format!("aca-cx-bl-{}", crate::paths::short_id()));
        let _ = std::fs::remove_dir_all(&d);
        let ctrl = d.join("app-server-control");
        std::fs::create_dir_all(&ctrl).unwrap();
        let sock_link = ctrl.join("app-server-control.sock");
        let short_sock = PathBuf::from(format!("/tmp/acx-bl-{}.sock", crate::paths::short_id()));
        let _ = std::fs::remove_file(&short_sock);

        #[cfg(target_os = "linux")]
        let srv_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        #[cfg(not(target_os = "linux"))]
        let srv_fd = unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            if fd >= 0 {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            fd
        };
        assert!(srv_fd >= 0);
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = short_sock.as_os_str().as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            addr.sun_path[i] = b as libc::c_char;
        }
        let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
        assert_eq!(unsafe { libc::bind(srv_fd, (&raw const addr).cast::<libc::sockaddr>(), addr_len) }, 0);
        assert_eq!(unsafe { libc::listen(srv_fd, 1) }, 0);
        let listener = unsafe { UnixListener::from_raw_fd(srv_fd) };
        std::os::unix::fs::symlink(&short_sock, &sock_link).unwrap();

        let t0 = Instant::now();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::SharedDaemon));
        assert!(t0.elapsed() < Duration::from_millis(150));

        listener.set_nonblocking(true).unwrap();
        while listener.accept().is_ok() {}
        let mut held_clients: Vec<libc::c_int> = Vec::new();
        for _ in 0..64 {
            #[cfg(target_os = "linux")]
            let cfd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
            #[cfg(not(target_os = "linux"))]
            let cfd = unsafe {
                let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
                if fd >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    let flags = libc::fcntl(fd, libc::F_GETFL, 0);
                    libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
                fd
            };
            assert!(cfd >= 0);
            let rc = unsafe { libc::connect(cfd, (&raw const addr).cast::<libc::sockaddr>(), addr_len) };
            if rc == 0 {
                held_clients.push(cfd);
            } else {
                unsafe { libc::close(cfd) };
                break;
            }
        }
        assert!(!held_clients.is_empty(), "expected at least one pending connection to fill backlog");

        #[cfg(target_os = "macos")]
        let expected_full = QueuePreflight::Ready(QueueMode::Standalone);
        #[cfg(not(target_os = "macos"))]
        let expected_full = QueuePreflight::Hold("daemon_probe_timeout");

        for _ in 0..2 {
            let start = Instant::now();
            assert_eq!(Codex.queue_preflight(Some(&d)), expected_full);
            assert!(start.elapsed() < Duration::from_millis(500), "preflight took {:?}", start.elapsed());
        }

        let nb_start = Instant::now();
        assert_eq!(Codex.queue_preflight_nonblocking(Some(&d)), expected_full);
        assert!(nb_start.elapsed() < Duration::from_millis(50), "nonblocking took {:?}", nb_start.elapsed());

        while let Ok((conn, _)) = listener.accept() {
            drop(conn);
        }
        for cfd in held_clients {
            unsafe { libc::close(cfd) };
        }
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::SharedDaemon));
        while let Ok((conn, _)) = listener.accept() {
            drop(conn);
        }
        assert_eq!(Codex.queue_preflight_nonblocking(Some(&d)), QueuePreflight::Ready(QueueMode::SharedDaemon));

        drop(listener);
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Ready(QueueMode::Standalone));

        let _ = std::fs::remove_file(&short_sock);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn daemon_transition_check_rejects_fifo_directory_and_symlink_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::time::{Duration, Instant};

        let d = std::env::temp_dir().join(format!("aca-cx-lock-kind-{}", crate::paths::short_id()));
        let daemon_dir = d.join("app-server-daemon");
        std::fs::create_dir_all(&daemon_dir).unwrap();
        let lock_path = daemon_dir.join("daemon.lock");

        // 1. Directory at daemon.lock -> must NOT be misclassified as unlocked lock file.
        std::fs::create_dir_all(&lock_path).unwrap();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Hold("daemon_probe_error"));
        std::fs::remove_dir(&lock_path).unwrap();

        // 2. FIFO (named pipe) with no writer at daemon.lock -> O_NONBLOCK prevents hanging, fstat rejects non-file.
        let cpath = CString::new(lock_path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
        let start = Instant::now();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Hold("daemon_probe_error"));
        assert!(start.elapsed() < Duration::from_millis(100), "FIFO check blocked for {:?}", start.elapsed());
        std::fs::remove_file(&lock_path).unwrap();

        // 3. Live symlink at daemon.lock -> O_NOFOLLOW rejects immediately.
        let target = d.join("real-target.lock");
        std::fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, &lock_path).unwrap();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Hold("daemon_probe_error"));
        std::fs::remove_file(&lock_path).unwrap();

        // 4. Dangling symlink at daemon.lock -> O_NOFOLLOW rejects immediately.
        std::os::unix::fs::symlink(d.join("nonexistent-target.lock"), &lock_path).unwrap();
        assert_eq!(Codex.queue_preflight(Some(&d)), QueuePreflight::Hold("daemon_probe_error"));

        let _ = std::fs::remove_dir_all(&d);
    }
}
