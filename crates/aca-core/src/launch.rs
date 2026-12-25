//! How a session's agent is started: the account layer on top of the tool, what enabled plugins bring it, the opening
//! message, the relay, and an account bound to a cage started inside it over ssh ([`launch`]); `aca run`, one of the tool's
//! own commands with only the account's environment ([`direct`]), with logins kept off the default browser ([`quiet_login`]).
//!
//! Each agent only says how its own command line looks ([`Agent::argv`]); bringing in plugins and sandboxes happens here.

use std::path::Path;

use crate::agent::{
    Agent, FOREIGN, How, LOGIN_LINK, Launch, OURS, account, account_env, base, extra, layered_env, of, pick, remote, self_exe, which,
    without,
};
use crate::config::{Account, Config, Tool};
use crate::mount;
use crate::paths::{self, Res};
use crate::runtime::{self, Attempt, MountReceipt, MountState};
use crate::store::{RouterRole, Session};
use crate::tr;

pub(crate) struct Rendered {
    pub launch: Launch,
    pub receipt: MountReceipt,
    pub signature: String,
    pub mail: Vec<crate::inbox::Msg>,
}

/// prepare_start borrows the staging data before the caller moves out the command.
pub(crate) struct PreparedLaunch {
    pub launch: Launch,
    staged: Rendered,
    _lease: Option<std::fs::File>,
}

impl std::ops::Deref for PreparedLaunch {
    type Target = Rendered;

    fn deref(&self) -> &Rendered {
        &self.staged
    }
}

impl Rendered {
    fn prepare(mut self, lease: Option<std::fs::File>) -> PreparedLaunch {
        // Stage only the handoff and the queue identity, without duplicating argv or credentials.
        let launch = std::mem::take(&mut self.launch);
        self.launch.env.extend(launch.env.iter().filter(|(k, _)| k == "ACA_QUEUE_LAUNCH").cloned());
        self.launch.handoff.clone_from(&launch.handoff);
        PreparedLaunch { launch, staged: self, _lease: lease }
    }
}

impl Attempt {
    pub(crate) fn next(id: &str) -> Res<Self> {
        let previous = runtime::mounts_for_start(id)?.and_then(|m| m.committed).map_or(0, |c| c.run_gen);
        let run_gen = runtime::try_load(id)?
            .run_gen
            .max(previous)
            .checked_add(1)
            .ok_or_else(|| tr!("会话 {id} 的启动代次已用尽", "launch generation exhausted for {id}"))?;
        Ok(Self { id: runtime::new_attempt_id(), run_gen, token: runtime::new_instance_token() })
    }

    fn identity(&self, backend: &str) -> [(String, String); 3] {
        [
            ("ACA_BACKEND".into(), backend.into()),
            ("ACA_RUN_GEN".into(), self.run_gen.to_string()),
            ("ACA_INSTANCE_TOKEN".into(), self.token.clone()),
        ]
    }
}

/// How to start this session this time: the account layer on top of the tool, the command resolved to a full path and
/// prefixed with an env that removes other sessions' identity, and the session id in the environment
///
/// `say` = the opening message: if this tool takes it as a startup argument ([`Agent::opening`]) it goes into a file, and
/// the command is prefixed with `aca exec-saying <file>`, which reads it and appends it last ([`crate::agent::exec_saying`]); otherwise
/// `Launch::said` is false
pub fn launch(cfg: &Config, s: &Session, how: &How, say: Option<&str>) -> Res<Launch> {
    launch_on(cfg, s, how, say, crate::backend::get().kind())
}

/// [`launch`] targeting an explicit backend kind (so a multi-backend TUI can launch Tern or tmux sessions without
/// changing the process-wide `ACA_BACKEND`).
pub fn launch_on(cfg: &Config, s: &Session, how: &How, say: Option<&str>, backend: &str) -> Res<Launch> {
    Ok(render(cfg, s, how, say, backend, &Attempt::next(&s.id)?)?.launch)
}

pub(crate) fn render(cfg: &Config, s: &Session, how: &How, say: Option<&str>, backend: &str, attempt: &Attempt) -> Res<PreparedLaunch> {
    let (agent, mut tool) = of(cfg, s)?;
    let layer = account(cfg, &*agent, &s.account)?;
    let store = crate::store::Store::open()?;
    let role = store.start_role(s)?;
    let claude_role = role.filter(|_| agent.name() == "claude");
    if claude_role.is_some() {
        crate::router::check_account(cfg, agent.name(), &s.account)?;
    }
    if role.is_some() {
        crate::plugin::ensure_router()?;
    }
    // A sandbox on this Mac starts like any account: the layer already carries its env and config directory
    if cfg.sandbox.get(&layer.sandbox).is_some_and(|b| b.cage()) {
        let mut launch = inside_on(cfg, s, how, &*agent, tool, &layer, backend)?;
        launch.env.extend(attempt.identity(backend));
        return Ok(Rendered {
            launch,
            receipt: MountReceipt { version: 1, state: MountState::Sandbox, ..Default::default() },
            signature: String::new(),
            mail: vec![],
        }
        .prepare(None));
    }
    // The account's arguments go after the tool's; each tool includes them when building its command ([`extra`])
    if claude_role.is_some() {
        tool.args.clear();
    }
    tool.args.extend(layer.args.iter().cloned());
    let mut opening = None;
    let mut handoff_mail = Vec::new();
    if let Some(role) = claude_role {
        let mail = crate::inbox::pending(&s.id);
        let (dir, text) = crate::router::handoff(&store, role, s, paths::now(), say, &mail)?;
        let home = crate::agent::home(cfg, &s.tool, &s.account)?.unwrap_or_else(|| paths::home().join(".claude"));
        crate::agent::configure_router(&mut tool, &cfg.router, role, dir.into(), home);
        handoff_mail = mail;
        opening = Some(text);
    } else if role.is_some() && agent.name() == "agy" {
        crate::agent::configure_agy_router(&mut tool, &cfg.router);
    }
    let say = say.filter(|_| opening.is_none());
    // The config's first, aca's own after: on a name clash the later one wins
    let mut env = layered_env(&*agent, &tool, &layer)?;
    // What enabled plugins give it (plugin directories, MCP servers; Codex also needs a copy it recognizes prepared)
    let codex_home = (agent.name() == "codex").then(|| codex_home(&env));
    // Refresh registrations at launch, before taking the read-only snapshot.
    if agent.name() == "agy" {
        // Registry refresh can repair old entries, but must never replace an unreadable snapshot.
        crate::plugin::read_registry_ro()?;
        crate::plugin::first_party::refresh();
        crate::plugin::registry();
        mount::agy::sync_agy_global_if_bridged()?;
    } else if crate::plugin::AGENTS.contains(&agent.name()) || matches!(agent.name(), "pi" | "omp") {
        crate::plugin::first_party::refresh();
    } else {
        crate::plugin::registry();
    }
    let mut catalog = mount::Catalog::load()?;
    catalog.select_group(&store, s, role);
    let root = crate::worktree::worktree_root(Path::new(&s.dir)).ok();
    let ctx = mount::ResolveCtx { kind: agent.name(), tool: &s.tool, account: &s.account, role, project_root: root.as_deref() };
    let plan = mount::resolve(&catalog, &ctx);
    let needs_cache = matches!(agent.name(), "claude" | "codex" | "pi" | "omp")
        && (!plan.dirs.is_empty() || !plan.skills.is_empty() || codex_home.is_some() && (plan.needs_relay() || !plan.mcps.is_empty()));
    let lease = needs_cache.then(mount::lease).transpose()?;
    let receipt = plan.receipt(&catalog, agent.name(), Some((&mut tool.bindings, codex_home.as_deref())));
    if tool.bindings.peer_enabled && !tool.bare {
        std::fs::create_dir_all(paths::peer_dir())
            .map_err(|e| tr!("无法创建对等协作目录 {}:{e}", "can't create peer directory {}: {e}", paths::peer_dir().display()))?;
        crate::peer::issue_cap(&s.id, attempt.run_gen, &attempt.token, agent.name())?;
    } else {
        let _ = crate::peer::revoke_cap(&s.id);
    }
    if let Some(role) = claude_role {
        validate_router(s, role, &catalog, &plan, &tool.bindings)?;
    }
    let signature = mount::signature(&catalog, &ctx);
    // Codex builds its fallback MCP environment while rendering argv.
    if codex_home.is_some() {
        tool.env.extend(attempt.identity(backend));
    }
    if agent.name() == "codex" && !tool.bare {
        // Ensure ONLY `state/inbox` exists before merging into Codex's bwrap `writable_roots`
        // (bwrap fails with ENOENT if a writable root does not exist on disk). Keep `data/`,
        // `state/hooks/`, `state/run/`, `cache/`, and `CODEX_HOME` strictly out of writable_roots.
        let inbox = paths::inbox_dir();
        std::fs::create_dir_all(&inbox)
            .map_err(|e| tr!("无法创建收件箱目录 {}:{e}", "can't create inbox directory {}: {e}", inbox.display()))?;
        tool.codex_home = codex_home.clone();
    }
    let aca = self_exe();
    let mut cmd = agent.argv(&tool, s, how, &aca)?;
    cmd[0] = which(&cmd[0]).ok_or_else(|| tr!("PATH 中找不到 {}", "{} isn't on PATH", cmd[0]))?;
    let lead = say.and_then(|text| Some((agent.opening(text)?, text)));
    let said = lead.is_some();
    if let Some((lead, text)) = lead {
        if backend == "tmux" {
            let file = opening_file(&s.id, text)?;
            cmd = [aca.clone(), "exec-saying".to_string(), file].into_iter().chain(cmd).chain(lead).collect();
        } else {
            // Runner commands already travel in a private file. Spawn the agent itself to observe exec errors.
            cmd.extend(lead);
            cmd.push(text.to_string());
        }
    }
    let more = agent.env(&tool, &aca, &env)?;
    env.extend(more);
    if opening.is_some() {
        env.push(("ACA_ROUTER_SHIFT".into(), s.conv.clone()));
    }
    env.extend(attempt.identity(backend));
    env.extend([
        ("ACA_SESSION_ID".to_string(), s.id.clone()),
        ("ACA_TOOL".to_string(), s.tool.clone()),
        ("ACA_BIN".to_string(), aca.clone()),
    ]);
    // With another directory / another tmux server (tests) / another backend, the session's hooks must write to the same
    // place and ask the same backend too
    for k in PASSED {
        if let Some(v) = std::env::var(k).ok().filter(|v| !v.is_empty()) {
            env.push((k.to_string(), v));
        }
    }
    if agent.delivery() == crate::agent::Delivery::Queue {
        env.push(("ACA_QUEUE_LAUNCH".into(), paths::uuid4()));
    }
    let argv = session_command(backend, &env, cmd);
    let launch = Launch { argv: relayed_on(backend, agent.name(), &tool, &aca, argv), env, said, handoff: opening };
    Ok(Rendered { launch, receipt, signature, mail: handoff_mail }.prepare(lease))
}

fn validate_router(
    s: &Session,
    role: RouterRole,
    catalog: &mount::Catalog,
    plan: &mount::Plan<'_>,
    bindings: &crate::config::LaunchBindings,
) -> Res<()> {
    let unavailable = || tr!("账号未挂载 aca.router", "aca.router is unavailable for this account");
    let eligible = |e: &crate::plugin::Entry| e.reaches(Some(role), catalog.wants.get(&e.id), &s.tool, "claude", &s.account);
    let permitted = |id: &str| catalog.entries.iter().any(|e| e.id == id && eligible(e));
    if plan.dirs.iter().any(|(e, _)| !eligible(e))
        || plan.mcps.iter().any(|m| !m.plugin || !permitted(&m.id))
        || plan.tools.iter().any(|(id, _)| !permitted(id))
        || bindings.plugin_dirs.len() != plan.dirs.len()
        || !bindings.skill_dirs.is_empty()
    {
        return Err(unavailable());
    }
    let index = plan.dirs.iter().position(|(e, _)| e.id == "aca.router").ok_or_else(unavailable)?;
    let (entry, source) = plan.dirs[index];
    let dir = Path::new(&bindings.plugin_dirs[index]);
    let agent = match role {
        RouterRole::Desk => crate::t!("desk", "desk-en"),
        RouterRole::Project => crate::t!("router", "router-en"),
    };
    let plugin = std::fs::read(dir.join(".claude-plugin/plugin.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let copy = dir.parent() == Some(mount::claude_root().join("aca-router").as_path())
        && dir.file_name().is_some_and(|s| s.to_string_lossy().starts_with("v-"));
    if (dir != Path::new(source) && !copy)
        || !plugin.is_some_and(|p| p["name"] == "aca-router")
        || !dir.join("agents").join(format!("{agent}.md")).is_file()
    {
        return Err(unavailable());
    }
    let allowed = entry.tools_for(catalog.wants.get(&entry.id), Some(role));
    let route: &[&str] = if plan.gateway_enabled { &["plugin", "gateway", "connect"] } else { &["plugin", "tools"] };
    if allowed.is_empty()
        || !plan.tools.iter().any(|(id, tools)| id == &entry.id && *tools == allowed)
        || !bindings.mcp.iter().any(|(name, args)| name == mount::RELAY_SERVER && args.as_slice() == route)
        || (plan.gateway_enabled && !crate::gateway::seen_by(&s.id).iter().any(|(spec, off)| spec.tools && !off))
    {
        return Err(unavailable());
    }
    let actual = crate::plugin::tools::router_tools(s, role);
    if !allowed.iter().all(|tool| actual.contains(tool)) {
        return Err(unavailable());
    }
    Ok(())
}

/// [`launch`] for an account bound to a cage (see [`crate::sandbox`]): the tool's own command, run inside over ssh. The
/// opening message isn't passed as an argument (`said` is false): it's typed in once it's up
fn inside_on(cfg: &Config, s: &Session, how: &How, agent: &dyn Agent, mut tool: Tool, layer: &Account, backend: &str) -> Res<Launch> {
    let name = &layer.sandbox;
    let b = &cfg.sandbox[name];
    let shell = agent.name() == "shell";
    let held = b.holds(Path::new(&s.dir));
    // A terminal goes in from anywhere: outside the mounted directories it starts in the sandbox's home, as `ssh` does
    if !held && !shell {
        return Err(tr!(
            "{} 不在沙箱 {name} 挂载的目录中([sandbox.{name}] 的 dirs,或 workspace 下的 worktrees/)",
            "{} isn't in a directory mounted into sandbox {name} (its dirs, or worktrees/ in its workspace)",
            s.dir
        ));
    }
    tool.args.extend(layer.args.iter().cloned());
    // Found on its PATH by name: the tool's `cmd` and `env` are written for this Mac
    (tool.cmd, tool.bare) = (vec![], true);
    let aca = self_exe();
    let env = layered_env(agent, &Tool::default(), layer)?;
    let dir = held.then_some(s.dir.as_str());
    // A terminal: the sandbox's own shell, not this Mac's $SHELL
    let line = if shell {
        crate::sandbox::remote_shell(dir, &env, &extra(&tool, s))
    } else {
        crate::sandbox::remote(dir, &env, &agent.argv(&tool, s, how, &aca)?)
    };
    let argv = vec![aca.clone(), "exec-sandbox".into(), name.clone(), line];
    let mut here =
        vec![("ACA_SESSION_ID".to_string(), s.id.clone()), ("ACA_TOOL".to_string(), s.tool.clone()), ("ACA_BIN".to_string(), aca.clone())];
    for k in PASSED {
        if let Some(v) = std::env::var(k).ok().filter(|v| !v.is_empty()) {
            here.push((k.to_string(), v));
        }
    }
    let argv = session_command(backend, &here, argv);
    Ok(Launch { argv: relayed_on(backend, agent.name(), &tool, &aca, argv), env: here, ..Default::default() })
}

fn session_command(backend: &str, env: &[(String, String)], argv: Vec<String>) -> Vec<String> {
    if backend == "tmux" { without(&[FOREIGN, &["ACA_ROUTER_SHIFT"]], env, argv) } else { argv }
}

/// What a session's agent (its hooks, its MCP servers) gets from the aca that starts it, when set: where aca keeps its things,
/// which tmux server, and tmux socket dir
const PASSED: [&str; 3] = ["ACA_HOME", "ACA_TMUX_SOCKET", "TMUX_TMPDIR"];

/// The agents known to report their own state (OSC 7501): Claude Code (2.1.322 on, after the terminal answers its query),
/// Codex (0.167 on, without asking) and omp (19.5.0, without asking). Only these get the relay by default; for the others it
/// would be one more layer for nothing
const REPORTING: &[&str] = &["claude", "codex", "omp"];

/// The agent behind aca's relay (`aca pty -- …`, see [`crate::relay`]), so the state it reports itself reaches aca. By default
/// only the agents known to report ([`REPORTING`]); `program_status = true` puts any other one behind it too (one that learned
/// it later), `false` none. Never shell: the list follows a shell's working directory through tmux, which would then only see
/// the relay's. Never under Rex or Tern: there `aca rex-run` / `aca tern-run` runs every agent behind the relay already ([`crate::rex_run`],
/// [`crate::tern_run`])
#[cfg(test)]
fn relayed(name: &str, tool: &Tool, aca: &str, argv: Vec<String>) -> Vec<String> {
    relayed_on(crate::backend::get().kind(), name, tool, aca, argv)
}

fn relayed_on(backend: &str, name: &str, tool: &Tool, aca: &str, argv: Vec<String>) -> Vec<String> {
    let on = backend != "rex" && backend != "tern" && name != "shell" && tool.program_status.unwrap_or(REPORTING.contains(&name));
    if !on {
        return argv;
    }
    [aca.to_string(), "pty".into(), "--".into()].into_iter().chain(argv).collect()
}

/// Which config directory this Codex uses: the account's `CODEX_HOME`, else the one in the environment, else `~/.codex`
fn codex_home(env: &[(String, String)]) -> std::path::PathBuf {
    let from_env = env.iter().rev().find(|(k, _)| k == "CODEX_HOME").map(|(_, v)| v.clone());
    let home = from_env.or_else(|| std::env::var("CODEX_HOME").ok().filter(|v| !v.is_empty()));
    home.map(std::path::PathBuf::from).unwrap_or_else(|| paths::home().join(".codex"))
}

/// The opening message is kept in `state/opening/<session id>`, readable only by us, and [`crate::agent::exec_saying`] deletes it after
/// reading. Not written into the command directly: the command goes through tmux, which caps a command at a dozen-odd KB,
/// too small for a brief
fn opening_file(id: &str, text: &str) -> Res<String> {
    use std::os::unix::fs::PermissionsExt;
    let path = paths::state_dir().join("opening").join(id);
    paths::write_atomic(&path, text).map_err(|e| tr!("无法写入 {}:{e}", "can't write {}: {e}", path.display()))?;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    Ok(path.to_string_lossy().into_owned())
}

/// `aca run`: no session, just run the tool's own command as-is (`login`, `mcp`, `doctor`…), with only the account layer's
/// **environment** — the same as typing `CODEX_HOME=~/.codex2 codex login` in a terminal, minus typing the directory again.
/// The arguments are only yours: the tool's and account's `args` are for starting sessions, and management commands may
/// not accept them (Codex's `login` errors out with `--profile`), so add them yourself after. No hooks either
pub fn direct(cfg: &Config, spec: &str, args: &[String]) -> Res<Launch> {
    let p = pick(cfg, spec)?;
    // Bound to a cage: run it inside (logging in there too), with the account's own environment
    if let Some((name, _)) = crate::sandbox::cage_of(cfg, p.agent.name(), &p.account) {
        let layer = account(cfg, &*p.agent, &p.account)?;
        let env = layered_env(&*p.agent, &Tool::default(), &layer)?;
        let mut cmd: Vec<String> = std::iter::once(p.agent.program()).chain(args.iter().cloned()).collect();
        // Nothing inside opens a browser. Codex's login waits in there for the browser's callback on 127.0.0.1:1455: this Mac's
        // port is forwarded to it for the login, so the browser here finishes it (a ChatGPT Business workspace may not allow
        // device codes). Nobody at this machine (see [`remote`]): that browser is elsewhere, so a device code. Claude, finding
        // no browser there, shows the link whose code you paste back by itself
        let mut argv = vec![self_exe(), "exec-sandbox".into()];
        if p.agent.name() == "codex" && browser_login("codex", args) {
            match remote(cfg) {
                true => cmd.push("--device-auth".into()),
                false => argv.extend(["--forward".into(), crate::sandbox::CODEX_LOGIN_PORT.to_string()]),
            }
        }
        argv.extend([name.to_string(), crate::sandbox::remote(None, &env, &cmd)]);
        return Ok(Launch {
            argv: without(&[FOREIGN, &["ACA_INSTANCE_TOKEN", "ACA_ATTEMPT_ID", "ACA_ROUTER_SHIFT"], OURS], &[], argv),
            ..Default::default()
        });
    }
    let mut cmd = base(&p.def, &p.agent.program());
    cmd[0] = which(&cmd[0]).ok_or_else(|| tr!("PATH 中找不到 {}", "{} isn't on PATH", cmd[0]))?;
    cmd.extend(args.iter().cloned());
    let mut env = account_env(cfg, spec)?;
    let argv = without(&[FOREIGN, &["ACA_INSTANCE_TOKEN", "ACA_ATTEMPT_ID", "ACA_ROUTER_SHIFT"], OURS], &env, cmd);
    let asked = std::env::var_os(LOGIN_LINK).is_some();
    let theirs = std::env::var_os("BROWSER").is_some_and(|b| !b.is_empty());
    let argv = quiet_login(p.agent.name(), args, Seat { asked, theirs, remote: remote(cfg) }, &mut env, argv);
    Ok(Launch { argv, env, ..Default::default() })
}

/// Circumstances of a login: asked = started by the aca interface (with [`LOGIN_LINK`]); theirs = BROWSER set outside;
/// remote see [`remote`]
#[derive(Clone, Copy, Default)]
struct Seat {
    asked: bool,
    theirs: bool,
    remote: bool,
}

/// On macOS Codex opens links only through the system's open and ignores `$BROWSER`: run it in a sandbox that blocks only
/// "open another program" (callbacks to this machine still arrive)
const SANDBOX: &str = "/usr/bin/sandbox-exec";
const NO_OPEN: &str = "(version 1) (allow default) (deny lsopen)";

/// The tool's own browser login: `claude auth login`, `codex login` (not with a key / token, device code, status check or help)
fn browser_login(family: &str, args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let help = |rest: &[&str]| rest.iter().any(|x| matches!(*x, "-h" | "--help" | "help"));
    match family {
        "claude" => a.starts_with(&["auth", "login"]) && !help(&a[2..]),
        "codex" => {
            a.first() == Some(&"login")
                && !help(&a[1..])
                && !a[1..].iter().any(|x| matches!(*x, "status" | "--with-api-key" | "--with-access-token" | "--device-auth"))
        }
        _ => false,
    }
}

/// Logging in doesn't open your default browser for you (the user, 2026-10-14: this account isn't necessarily logged in from
/// the default browser, and switching over by hand is a pain). Both tools print the link on screen themselves; Claude opens
/// links with `$BROWSER`, which points back at aca (see [`crate::agent::login_link`]); Codex ignores it, so it's sandboxed to block that.
/// Started by the aca interface (asked): done whatever is run (a new account starts the tool itself), overriding a BROWSER
/// set outside, since the link must go to the interface; typed by you: only login commands, and a BROWSER set outside
/// (theirs) is yours to use. A BROWSER set in the account always wins.
/// Remote (the user's pick, 2026-10-14): switch to a login that can finish on another device — Claude gets BROWSER=`true`,
/// so it opens nothing and shows the link whose code you paste back; Codex gets `--device-auth` (a fixed link + a one-time
/// code), with no callback to this machine
fn quiet_login(family: &str, args: &[String], seat: Seat, env: &mut Vec<(String, String)>, mut argv: Vec<String>) -> Vec<String> {
    let login = browser_login(family, args);
    if !seat.asked && !login {
        return argv;
    }
    if !env.iter().any(|(k, _)| k == "BROWSER") && (seat.asked || !seat.theirs) {
        let opener = if seat.remote { "true".to_string() } else { self_exe() };
        env.push(("BROWSER".into(), opener));
    }
    if family == "codex" && seat.remote && login {
        argv.push("--device-auth".into());
    }
    if family == "codex" && cfg!(target_os = "macos") && std::path::Path::new(SANDBOX).exists() {
        return [SANDBOX.to_string(), "-p".into(), NO_OPEN.into()].into_iter().chain(argv).collect();
    }
    argv
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::home;
    use crate::config;
    use std::path::PathBuf;

    #[test]
    fn staging_borrows_the_handoff_and_keeps_the_lease_until_the_command_leaves() {
        use std::fs::{File, TryLockError};
        use std::time::{Duration, Instant};
        let path = std::env::temp_dir().join(paths::uuid4());
        let lease = File::options().create_new(true).read(true).write(true).open(&path).unwrap();
        let gc = File::open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        lease.lock_shared().unwrap();
        let launch = Launch { argv: vec!["agent".into()], handoff: Some("opening".into()), ..Default::default() };
        let command = {
            let rendered = Rendered { launch, receipt: MountReceipt::default(), signature: String::new(), mail: vec![] };
            let mut prepared = rendered.prepare(Some(lease));
            let staged: &Rendered = &prepared;
            assert_eq!(staged.launch.handoff.as_deref(), Some("opening"));
            assert!(matches!(gc.try_lock(), Err(TryLockError::WouldBlock)));
            prepared.launch.env.push(("ACA_ATTEMPT_ID".into(), "test".into()));
            prepared.launch
        };
        // A parallel test's child can inherit the lease between fork and exec.
        let start = Instant::now();
        loop {
            match gc.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if start.elapsed() < Duration::from_millis(500) => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("GC could not acquire the lock after staging: {e:?}"),
            }
        }
        assert_eq!(command.argv, ["agent"]);
        assert_eq!(command.handoff.as_deref(), Some("opening"));
    }

    #[test]
    fn only_agents_known_to_report_their_state_go_behind_the_relay() {
        let argv = || vec!["/usr/bin/env".to_string(), "/bin/x".to_string()];
        let behind =
            |name: &str, on: Option<bool>| relayed(name, &Tool { program_status: on, ..Default::default() }, "/aca", argv())[0] == "/aca";
        assert!(behind("claude", None) && behind("codex", None) && behind("omp", None));
        assert_eq!(relayed("claude", &Tool::default(), "/aca", argv())[..3], ["/aca", "pty", "--"]);
        assert!(!behind("pi", None) && !behind("opencode", None) && !behind("aider", None));
        // Turned on for one that learned it later, off for one that does report
        assert!(behind("pi", Some(true)) && !behind("claude", Some(false)));
        // Never shell
        assert!(!behind("shell", Some(true)));
    }

    #[test]
    fn under_rex_no_agent_gets_a_relay_of_its_own() {
        // aca rex-run already runs it behind one, passing its reports on to Rex
        let argv = vec!["/usr/bin/env".to_string(), "/bin/claude".to_string()];
        assert_eq!(relayed_on("rex", "claude", &Tool { program_status: Some(true), ..Default::default() }, "/aca", argv.clone()), argv);
        assert_eq!(relayed_on("tern", "claude", &Tool::default(), "/aca", argv.clone()), argv);
        assert_eq!(relayed_on("tmux", "claude", &Tool::default(), "/aca", argv)[..3], ["/aca", "pty", "--"]);
    }

    #[test]
    fn the_account_layer_goes_on_top_of_the_tool_at_launch() {
        let dir = std::env::temp_dir().join(format!("aca-layer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("k.env");
        std::fs::write(&file, "# 公司的 key\nexport TOY_KEY=\"from file\"\nTOY_URL=https://x # 走代理\nTOY_MODE='a b'\n").unwrap();
        let cfg = config::parse(&format!(
            "[tools.toy]\ncmd = [\"/bin/sh\", \"toy.sh\"]\nhome_var = \"TOY_HOME\"\nargs = [\"--yolo\"]\nenv = {{ TOY_URL = \"tool\", TOY_KEEP = \"1\" }}\n\
             [accounts.toy]\nwork = {{ home = \"/h/.toy-work\", env_file = \"{}\", env = {{ TOY_MODE = \"inline\" }}, args = [\"--profile\", \"w\"] }}\n",
            file.display()
        ));
        let s =
            Session { id: "ab12".into(), tool: "toy".into(), account: "work".into(), args: vec!["--mine".into()], ..Default::default() };
        let l = launch(&cfg, &s, &How::Fresh, None).unwrap();
        // Arguments: the tool's, the account's, the session's own
        assert_eq!(l.argv[l.argv.len() - 6..], ["/bin/sh", "toy.sh", "--yolo", "--profile", "w", "--mine"]);
        // Environment: on a name clash later overrides earlier, the last one counts
        let last = |k: &str| l.env.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(
            (last("TOY_KEEP"), last("TOY_KEY"), last("TOY_URL"), last("TOY_MODE"), last("TOY_HOME")),
            (Some("1"), Some("from file"), Some("https://x"), Some("inline"), Some("/h/.toy-work"))
        );
        assert_eq!((last("ACA_SESSION_ID"), last("ACA_TOOL")), (Some("ab12"), Some("toy")));

        // No account: aca adds nothing
        let bare = launch(&cfg, &Session { account: String::new(), ..s.clone() }, &How::Fresh, None).unwrap();
        assert!(bare.env.iter().all(|(k, _)| !matches!(k.as_str(), "TOY_HOME" | "TOY_KEY" | "TOY_MODE")));
        // Unregistered, written as a directory: just the config directory
        let adhoc = launch(&cfg, &Session { account: "/h/.toy-new".into(), ..s.clone() }, &How::Fresh, None).unwrap();
        assert_eq!(adhoc.env.iter().find(|(k, _)| k == "TOY_HOME").map(|(_, v)| v.as_str()), Some("/h/.toy-new"));
        assert_eq!(adhoc.argv[adhoc.argv.len() - 4..], ["/bin/sh", "toy.sh", "--yolo", "--mine"]);

        // Opening message: a declared tool doesn't take it as a startup argument, so the command is unchanged and whoever starts
        // it waits for it to come up and types it in
        let told = launch(&cfg, &s, &How::Fresh, Some("先看一下 README")).unwrap();
        assert_eq!((told.said, &told.argv), (false, &l.argv));

        // `aca run`: the tool's program + your arguments, the account only adds environment; no session-start arguments, no
        // session identity
        let d = direct(&cfg, "toy:work", &["login".to_string()]).unwrap();
        assert_eq!(d.argv[d.argv.len() - 4..], ["ACA_TOOL", "/bin/sh", "toy.sh", "login"]);
        assert!(d.argv.windows(2).any(|w| w == ["-u", "ACA_SESSION_ID"]) && d.argv.windows(2).any(|w| w == ["-u", "CLAUDECODE"]));
        assert!(d.env.iter().any(|(k, v)| k == "TOY_HOME" && v == "/h/.toy-work") && d.env.iter().all(|(k, _)| !k.starts_with("ACA_")));

        // env_file missing / broken: say where, without leaking the content
        std::fs::write(&file, "TOY_KEY=k\n这行不对 sk-secret\n").unwrap();
        let err = launch(&cfg, &s, &How::Fresh, None).unwrap_err();
        assert!(err.contains("第 2 行") && !err.contains("sk-secret"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(launch(&cfg, &s, &How::Fresh, None).unwrap_err().contains("env_file"));
    }

    #[test]
    fn an_account_bound_to_a_sandbox_starts_inside_over_ssh() {
        let root = std::env::temp_dir().join(format!("aca-sandbox-{}", std::process::id()));
        std::fs::create_dir_all(root.join("app")).unwrap();
        let app = root.join("app").canonicalize().unwrap();
        let ws = root.join("ws");
        let cfg_text = format!(
            "[tools.claude]\nargs = [\"--model\", \"opus\"]\nenv = {{ MAC_ONLY = \"1\" }}\ncmd = [\"/mac/wrapper\"]\n\
             [sandbox.work]\nssh = \"work\"\ndirs = [\"{}\"]\nworkspace = \"{}\"\n\
             [accounts.claude]\nteam = {{ sandbox = \"work\", env = {{ TZ = \"Asia/Shanghai\" }} }}\n\
             lost = {{ sandbox = \"nope\" }}\nboth = {{ sandbox = \"work\", home = \"/h/.c\" }}\n\
             [accounts.codex]\ncx = {{ sandbox = \"work\" }}\n[accounts.opencode]\noc = {{ sandbox = \"work\" }}\n",
            app.display(),
            ws.display()
        );
        let cfg = config::parse(&cfg_text);
        let s = Session {
            id: "ab12".into(),
            tool: "claude".into(),
            account: "team".into(),
            dir: app.to_string_lossy().into_owned(),
            conv: "c-1".into(),
            ..Default::default()
        };
        // Behind the relay, the step that reaches the sandbox, and the command for its shell: the tool's own program and
        // arguments, the account's environment; nothing of this Mac (the tool's cmd and env, hooks, aca's files)
        let l = launch(&cfg, &s, &How::Fresh, Some("先看一下 README")).unwrap();
        let n = l.argv.len();
        assert_eq!(l.argv[1..3], ["pty", "--"]);
        assert_eq!(l.argv[n - 3..n - 1], ["exec-sandbox", "work"]);
        assert_eq!(
            l.argv[n - 1],
            format!("cd '{}' && exec env 'TZ=Asia/Shanghai' 'claude' '--session-id' 'c-1' '--model' 'opus'", app.display())
        );
        // The opening message is typed in once it's up; only aca's own / tmux-passed variables stay here
        assert!(!l.said && l.env.iter().all(|(k, _)| k.starts_with("ACA_") || k == "TMUX_TMPDIR"));
        assert!(l.argv.windows(2).any(|w| w == ["-u", "CLAUDECODE"]));
        // Only in the directories mounted into it
        let out = launch(&cfg, &Session { dir: root.to_string_lossy().into_owned(), ..s.clone() }, &How::Fresh, None).unwrap_err();
        assert!(out.contains("sandbox work") || out.contains("沙箱 work"), "{out}");
        // Bound wrong: said where
        let err = |account: &str, tool: &str| {
            launch(&cfg, &Session { account: account.into(), tool: tool.into(), ..s.clone() }, &How::Fresh, None).unwrap_err()
        };
        assert!(err("lost", "claude").contains("[sandbox.nope]"));
        assert!(err("both", "claude").contains("home"));
        assert!(err("oc", "opencode").contains("Codex"));
        // Codex too, with only its own arguments: no hooks, session variables or plugins (files and commands of this Mac)
        let cx = Session { tool: "codex".into(), account: "cx".into(), conv: String::new(), ..s.clone() };
        let l = launch(&cfg, &cx, &How::Fresh, None).unwrap();
        assert_eq!(l.argv[l.argv.len() - 1], format!("cd '{}' && exec 'codex'", app.display()));
        let l = launch(&cfg, &cx, &How::Resume("th-1".into()), None).unwrap();
        assert!(l.argv[l.argv.len() - 1].ends_with("exec 'codex' 'resume' 'th-1'"));
        // Logging in inside: the browser here finishes it, its callback forwarded in; nobody at this machine, a device code
        let login =
            |cfg: &Config, args: &[&str]| direct(cfg, "codex:cx", &args.iter().map(|a| a.to_string()).collect::<Vec<_>>()).unwrap().argv;
        let here = config::parse(&format!("{cfg_text}[login]\nremote = \"no\"\n"));
        let l = login(&here, &["login"]);
        assert_eq!(l[l.len() - 5..l.len() - 1], ["exec-sandbox", "--forward", "1455", "work"]);
        assert!(l.last().unwrap().ends_with("exec 'codex' 'login'"));
        let away = config::parse(&format!("{cfg_text}[login]\nremote = \"yes\"\n"));
        let l = login(&away, &["login"]);
        assert_eq!(l[l.len() - 3..l.len() - 1], ["exec-sandbox", "work"]);
        assert!(l.last().unwrap().ends_with("exec 'codex' 'login' '--device-auth'"));
        let l = login(&here, &["login", "status"]);
        assert_eq!(l[l.len() - 3..l.len() - 1], ["exec-sandbox", "work"]);
        assert!(l.last().unwrap().ends_with("exec 'codex' 'login' 'status'"));
        assert_eq!(home(&cfg, "codex", "cx").unwrap(), Some(ws.join("codex")));
        // A terminal inside, named by the sandbox: its own login shell; from outside the mounted directories, in its home
        let sh = Session { tool: "shell".into(), account: "work".into(), conv: String::new(), ..s.clone() };
        let l = launch(&cfg, &sh, &How::Fresh, None).unwrap();
        assert_eq!(l.argv[l.argv.len() - 3..], ["exec-sandbox", "work", &format!("cd '{}' && exec \"$SHELL\" -l", app.display())]);
        let far = launch(&cfg, &Session { dir: root.to_string_lossy().into_owned(), ..sh.clone() }, &How::Fresh, None).unwrap();
        assert_eq!(far.argv.last().unwrap(), "exec \"$SHELL\" -l");
        assert_eq!(crate::sandbox::of(&cfg, "shell", "work").map(|(n, _)| n), Some("work"));
        assert!(pick(&cfg, "shell:nope").is_err() && crate::sandbox::of(&cfg, "shell", "nope").is_none());
        // `aca run` runs it inside too (logging in there); its config directory is the one it uses inside
        let d = direct(&cfg, "claude:team", &["auth".to_string(), "status".to_string()]).unwrap();
        assert_eq!(d.argv[d.argv.len() - 3..], ["exec-sandbox", "work", "exec env 'TZ=Asia/Shanghai' 'claude' 'auth' 'status'"]);
        assert!(d.env.is_empty());
        assert_eq!(home(&cfg, "claude", "team").unwrap(), Some(ws.join("claude")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_sandbox_on_this_mac_starts_like_any_account_with_its_env_and_config_dir() {
        let cfg = config::parse(
            "[tools.codex]\ncmd = [\"/bin/sh\"]\n\
             [sandbox.unis]\nworkspace = \"/w/unis\"\nenv = { TZ = \"America/Los_Angeles\", HTTPS_PROXY = \"http://127.0.0.1:28888\" }\n\
             [sandbox.bare]\nenv = { TZ = \"UTC\" }\n\
             [accounts.codex]\ntu = { sandbox = \"unis\", env = { TZ = \"Asia/Tokyo\" } }\nnows = { sandbox = \"bare\" }\n\
             [accounts.opencode]\noc = { sandbox = \"unis\" }\n",
        );
        // `aca run` runs it here, no ssh: its env under the account's own, its config directory in the workspace
        let d = direct(&cfg, "codex:tu", &["login".to_string(), "status".to_string()]).unwrap();
        assert!(!d.argv.iter().any(|a| a == "exec-sandbox"), "{:?}", d.argv);
        let get = |k: &str| d.env.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(
            (get("TZ"), get("HTTPS_PROXY"), get("CODEX_HOME")),
            (Some("Asia/Tokyo"), Some("http://127.0.0.1:28888"), Some("/w/unis/codex"))
        );
        assert_eq!(home(&cfg, "codex", "tu").unwrap(), Some(PathBuf::from("/w/unis/codex")));
        // Not a cage: none of what keeps one apart applies
        assert_eq!(crate::sandbox::of(&cfg, "codex", "tu").map(|(n, _)| n), Some("unis"));
        assert!(crate::sandbox::cage_of(&cfg, "codex", "tu").is_none());
        // A terminal in it; any tool can be bound; without a workspace there's nowhere for its login
        assert!(pick(&cfg, "shell:unis").is_ok() && pick(&cfg, "opencode:oc").is_ok());
        assert!(pick(&cfg, "codex:nows").err().is_some_and(|e| e.contains("workspace")));
    }

    #[test]
    fn the_outer_sessions_login_is_stripped_unless_the_account_asks_for_it() {
        let cfg = config::parse(
            "[tools.claude]\ncmd = [\"/bin/sh\"]\n[accounts.claude]\nfirm = \"/h/.cd\"\n\
             shared = { home = \"/h/.cd\", env = { CLAUDE_SECURESTORAGE_CONFIG_DIR = \"/h/.c\" } }\n\
             console = { env = { ANTHROPIC_PROFILE = \"work\" } }\n",
        );
        let unset = |spec: &str, var: &str| direct(&cfg, spec, &[]).unwrap().argv.windows(2).any(|w| w == ["-u", var]);
        // "Where to get credentials" left in the environment by an outer Claude: if not removed, firm's session uses the outer
        // account's login
        assert!(unset("claude:firm", "CLAUDE_SECURESTORAGE_CONFIG_DIR") && unset("claude", "CLAUDE_SECURESTORAGE_CONFIG_DIR"));
        // Set in the account itself: you meant it, so keep it
        assert!(!unset("claude:shared", "CLAUDE_SECURESTORAGE_CONFIG_DIR") && unset("claude:shared", "CLAUDECODE"));
        // Same for a profile named outside: if not removed, firm uses that profile's login; one the account names itself is kept
        assert!(unset("claude:firm", "ANTHROPIC_PROFILE") && unset("claude", "ANTHROPIC_PROFILE"));
        assert!(!unset("claude:console", "ANTHROPIC_PROFILE") && unset("claude:console", "CLAUDE_SECURESTORAGE_CONFIG_DIR"));
    }

    #[test]
    fn logins_aca_runs_dont_open_the_default_browser() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Recognizes both tools' browser logins; not with a key, device code, status check or help
        assert!(browser_login("claude", &s(&["auth", "login"])) && browser_login("claude", &s(&["auth", "login", "--console"])));
        assert!(!browser_login("claude", &s(&["auth", "status"])) && !browser_login("claude", &s(&["auth", "login", "-h"])));
        assert!(!browser_login("claude", &[]) && !browser_login("toy", &s(&["login"])));
        assert!(browser_login("codex", &s(&["login"])) && !browser_login("codex", &s(&["login", "status"])));
        assert!(!browser_login("codex", &s(&["login", "--with-api-key"])) && !browser_login("codex", &s(&["login", "--device-auth"])));

        let login = s(&["auth", "login"]);
        let argv = s(&["/usr/bin/env", "-u", "CLAUDECODE", "/bin/claude", "auth", "login"]);
        let here = Seat::default();
        let run = |args: &[String], seat: Seat, env: &[(&str, &str)]| {
            let mut env: Vec<(String, String)> = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            let out = quiet_login("claude", args, seat, &mut env, argv.clone());
            (out, env.into_iter().find(|(k, _)| k == "BROWSER").map(|(_, v)| v))
        };
        // A login typed by you: BROWSER points back at aca, the command is unchanged
        assert_eq!(run(&login, here, &[]), (argv.clone(), Some(self_exe())));
        // A BROWSER set outside is yours to use; one set in the account wins, also when started by the interface
        assert_eq!(run(&login, Seat { theirs: true, ..here }, &[]).1, None);
        assert_eq!(run(&login, Seat { asked: true, ..here }, &[("BROWSER", "/x/ff")]).1.as_deref(), Some("/x/ff"));
        // Started by the interface: done even when it isn't a login command (a new account starts claude itself), overriding an
        // outside BROWSER
        assert_eq!(run(&[], Seat { asked: true, theirs: true, ..here }, &[]).1, Some(self_exe()));
        // Other commands: unchanged
        assert_eq!(run(&s(&["-p", "hi"]), here, &[]), (argv.clone(), None));
        // Remote: Claude opens nothing (BROWSER=true) and shows the link to paste a code from; one set outside is still yours
        let far = Seat { remote: true, ..here };
        assert_eq!(run(&login, far, &[]), (argv.clone(), Some("true".into())));
        assert_eq!(run(&[], Seat { asked: true, ..far }, &[]).1.as_deref(), Some("true"));
        assert_eq!(run(&login, Seat { theirs: true, ..far }, &[]).1, None);

        // Codex ignores BROWSER: on macOS it's sandboxed, blocking only opening other programs
        let cx = s(&["/usr/bin/env", "/bin/codex", "login"]);
        let sandboxed = cfg!(target_os = "macos") && std::path::Path::new(SANDBOX).exists();
        let strip = |out: Vec<String>| if sandboxed { out[3..].to_vec() } else { out };
        let out = quiet_login("codex", &s(&["login"]), here, &mut vec![], cx.clone());
        if sandboxed {
            assert_eq!(out[..3], s(&[SANDBOX, "-p", NO_OPEN])[..]);
        }
        assert_eq!(strip(out), cx);
        assert_eq!(quiet_login("codex", &s(&["login", "status"]), here, &mut vec![], cx.clone()), cx);
        // Remote: use the device code, no callback to this machine; nothing added when it isn't a login
        assert_eq!(
            strip(quiet_login("codex", &s(&["login"]), far, &mut vec![], cx.clone())),
            s(&["/usr/bin/env", "/bin/codex", "login", "--device-auth"])
        );
        assert_eq!(quiet_login("codex", &s(&["login", "status"]), far, &mut vec![], cx.clone()), cx);
    }

    #[test]
    fn codex_fallback_env_takes_launch_identity_over_the_process_environment() {
        use std::process::Command;

        const TEST_NAME: &str = "launch::tests::codex_fallback_env_takes_launch_identity_over_the_process_environment";
        assert!(!mount::MCP_ENV.contains(&"TMUX_TMPDIR"));
        assert_eq!(mount::MCP_ENV.len(), 8);

        let Some(child_mode) = std::env::var_os("ACA_TEST_CODEX_FALLBACK_MODE") else {
            for mode in ["with_tmux", "empty_tmux"] {
                let root = std::env::temp_dir().join(format!("aca-cx-fb-env-{mode}-{}", paths::short_id()));
                std::fs::create_dir_all(&root).unwrap();
                let tmux_dir = root.join("tmux-sockets");
                std::fs::create_dir_all(&tmux_dir).unwrap();
                let mut cmd = Command::new(std::env::current_exe().unwrap());
                cmd.args(["--exact", TEST_NAME, "--test-threads=1"])
                    .env_clear()
                    .env("TMPDIR", std::env::temp_dir())
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", &root)
                    .env("ACA_HOME", &root)
                    .env("CODEX_HOME", root.join("codex-home"))
                    .env("ACA_TEST_CODEX_FALLBACK_MODE", mode)
                    .env("ACA_TMUX_SOCKET", "sock-from-caller")
                    // Deliberately poison caller process identity variables; launch identity must win.
                    .env("ACA_SESSION_ID", "caller-stale-session")
                    .env("ACA_TOOL", "claude")
                    .env("ACA_BACKEND", "rex")
                    .env("ACA_RUN_GEN", "999")
                    .env("ACA_INSTANCE_TOKEN", "caller-stale-instance-token-0000");
                if mode == "with_tmux" {
                    cmd.env("TMUX_TMPDIR", &tmux_dir);
                } else {
                    cmd.env("TMUX_TMPDIR", "");
                }
                let out = cmd.output().unwrap();
                let _ = std::fs::remove_dir_all(&root);
                assert!(
                    out.status.success(),
                    "child ({mode}) failed:\nstdout={}\nstderr={}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            return;
        };

        let mode = child_mode.to_string_lossy();
        let home = paths::home().canonicalize().unwrap();
        let codex_home = PathBuf::from(std::env::var_os("CODEX_HOME").unwrap());
        let custom_root = home.join("custom-writable");
        let app_dir = home.join("app");
        let ws_dir = home.join("cage-ws");
        std::fs::create_dir_all(&codex_home).unwrap();
        std::fs::create_dir_all(&custom_root).unwrap();
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(
            codex_home.join("config.toml"),
            format!(
                "[sandbox_workspace_write]\nwritable_roots = [{:?}, {:?}, {:?}]\n",
                custom_root.display().to_string(),
                codex_home.display().to_string(),
                paths::data_dir().display().to_string()
            ),
        )
        .unwrap();

        let plugin_dir = home.join("sample-plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("aca-plugin.toml"),
            "id='sample.mcp'\nname='Sample'\nversion='1'\n[agent.mcp]\ncommand=['true']\n",
        )
        .unwrap();
        crate::plugin::link(plugin_dir.to_str().unwrap()).unwrap();

        let cfg = config::parse(&format!(
            "[tools.codex]\ncmd = [\"/bin/true\"]\n\
             [sandbox.cage]\nssh = \"cage-host\"\ndirs = [{:?}]\nworkspace = {:?}\n\
             [accounts.codex]\ncaged = {{ sandbox = \"cage\" }}\n",
            app_dir.canonicalize().unwrap().display().to_string(),
            ws_dir.display().to_string()
        ));

        let env_val = |pairs: &[(String, String)], key: &str| -> Option<String> {
            pairs.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.clone())
        };

        // (1) Bare / cage mode: zero `-c` flag injection in argv, while outer Launch.env carries fresh launch identity + non-empty PASSED.
        let bare_sess = Session {
            id: "bare1122".into(),
            tool: "codex".into(),
            account: "caged".into(),
            dir: app_dir.canonicalize().unwrap().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let bare_launch = launch_on(&cfg, &bare_sess, &How::Fresh, None, "tmux").unwrap();
        assert!(
            !bare_launch.argv.iter().any(|a| {
                a.starts_with("shell_environment_policy.set.")
                    || a.starts_with("mcp_servers.")
                    || a.contains("@aca.enabled=true")
                    || a.starts_with("sandbox_workspace_write.writable_roots=")
                    || a.starts_with("hooks.")
            }),
            "bare launch must inject zero -c overrides: {:?}",
            bare_launch.argv
        );
        assert_eq!(env_val(&bare_launch.env, "ACA_SESSION_ID").as_deref(), Some("bare1122"));
        assert_eq!(env_val(&bare_launch.env, "ACA_BACKEND").as_deref(), Some("tmux"));
        assert_eq!(env_val(&bare_launch.env, "ACA_RUN_GEN").as_deref(), Some("1"));
        let bare_token = env_val(&bare_launch.env, "ACA_INSTANCE_TOKEN").unwrap();
        assert_eq!(bare_token.len(), 32);
        assert_ne!(bare_token, "caller-stale-instance-token-0000");

        // Also verify direct bare `Agent::argv` produces zero `-c` flags.
        let (codex_agent, mut bare_tool) = of(&cfg, &Session { id: "bare3344".into(), tool: "codex".into(), ..Default::default() }).unwrap();
        bare_tool.bare = true;
        let raw_bare_argv = codex_agent
            .argv(&bare_tool, &Session { id: "bare3344".into(), tool: "codex".into(), ..Default::default() }, &How::Fresh, "/bin/aca")
            .unwrap();
        assert_eq!(raw_bare_argv, ["/bin/true"]);

        // (2) Failure to create `state/inbox` must abort non-bare Codex launch with an explicit error,
        // while bare Codex launch stays unaffected.
        let sess = Session { id: "c0de5566".into(), tool: "codex".into(), ..Default::default() };
        let inbox_path = paths::inbox_dir();
        if inbox_path.is_dir() {
            std::fs::remove_dir_all(&inbox_path).unwrap();
        }
        std::fs::create_dir_all(inbox_path.parent().unwrap()).unwrap();
        std::fs::write(&inbox_path, "not-a-directory").unwrap();
        let inbox_err = launch_on(&cfg, &sess, &How::Fresh, None, "tmux").unwrap_err();
        assert!(
            inbox_err.contains("inbox") || inbox_err.contains("收件箱"),
            "expected explicit inbox creation error, got: {inbox_err}"
        );
        assert!(launch_on(&cfg, &bare_sess, &How::Fresh, None, "tmux").is_ok());
        std::fs::remove_file(&inbox_path).unwrap();

        // (3) Normal plugin-copy mode first, then block `.codex/plugins/cache/aca` to exercise fallback `-c mcp_servers.*`.
        let normal = launch_on(&cfg, &sess, &How::Fresh, None, "tmux").unwrap();
        let normal_token = env_val(&normal.env, "ACA_INSTANCE_TOKEN").unwrap();
        assert_eq!(normal_token.len(), 32);
        assert_ne!(normal_token, "caller-stale-instance-token-0000");
        assert!(!normal.argv.iter().any(|a| a.contains(&normal_token)), "normal argv must never contain instance token");
        let mcp_json = std::fs::read_to_string(paths::data_dir().join("codex-plugins/mcp-aca-sample-mcp/local/.mcp.json")).unwrap();
        assert!(!mcp_json.contains("TMUX_TMPDIR") && !mcp_json.contains(&normal_token));

        let cache_link = codex_home.join("plugins/cache/aca");
        std::fs::remove_file(&cache_link).unwrap();
        std::fs::create_dir_all(&cache_link).unwrap();

        let fb = launch_on(&cfg, &sess, &How::Fresh, None, "tmux").unwrap();
        assert!(paths::inbox_dir().is_dir(), "state/inbox must be created before building writable_roots");
        let fb_token = env_val(&fb.env, "ACA_INSTANCE_TOKEN").unwrap();
        assert_eq!(fb_token.len(), 32);
        assert_ne!(fb_token, "caller-stale-instance-token-0000");
        assert_eq!(env_val(&fb.env, "ACA_BACKEND").as_deref(), Some("tmux"));
        assert_eq!(env_val(&fb.env, "ACA_RUN_GEN").as_deref(), Some("1"));

        // `shell_environment_policy.set.*` must exclude `ACA_INSTANCE_TOKEN` and take launch identity over poisoned caller env.
        let shell_set = |key: &str| -> Option<String> {
            let prefix = format!("shell_environment_policy.set.{key}=");
            let raw = fb.argv.iter().find_map(|a| a.strip_prefix(&prefix))?;
            let parsed: toml::Table = toml::from_str(&format!("v={raw}")).unwrap();
            Some(parsed["v"].as_str().unwrap().to_string())
        };
        assert_eq!(shell_set("ACA_INSTANCE_TOKEN"), None, "shell_environment_policy.set must exclude ACA_INSTANCE_TOKEN");
        assert_eq!(shell_set("ACA_SESSION_ID").as_deref(), Some("c0de5566"));
        assert_eq!(shell_set("ACA_TOOL").as_deref(), Some("codex"));
        assert_eq!(shell_set("ACA_BACKEND").as_deref(), Some("tmux"));
        assert_eq!(shell_set("ACA_RUN_GEN").as_deref(), Some("1"));
        assert_eq!(shell_set("ACA_TMUX_SOCKET").as_deref(), Some("sock-from-caller"));
        assert!(shell_set("ACA_HOME").is_some());

        // Fallback `-c mcp_servers.<name>.env` must carry all three launch identity keys + non-empty TMUX_TMPDIR.
        let mcp_raw = fb.argv.iter().find_map(|a| a.strip_prefix("mcp_servers.aca-sample-mcp=")).expect("fallback mcp flag present");
        let parsed_mcp: toml::Table = toml::from_str(&format!("server={mcp_raw}")).unwrap();
        let mcp_env = parsed_mcp["server"]["env"].as_table().unwrap();
        assert_eq!(mcp_env.get("ACA_SESSION_ID").and_then(|v| v.as_str()), Some("c0de5566"));
        assert_eq!(mcp_env.get("ACA_BACKEND").and_then(|v| v.as_str()), Some("tmux"));
        assert_eq!(mcp_env.get("ACA_RUN_GEN").and_then(|v| v.as_str()), Some("1"));
        assert_eq!(mcp_env.get("ACA_INSTANCE_TOKEN").and_then(|v| v.as_str()), Some(fb_token.as_str()));
        assert_eq!(mcp_env.get("ACA_TMUX_SOCKET").and_then(|v| v.as_str()), Some("sock-from-caller"));

        // `writable_roots` preserves configured roots, adds `state/inbox` (+ `TMUX_TMPDIR` when non-empty), and excludes sensitive dirs.
        let roots_raw = fb
            .argv
            .iter()
            .find_map(|a| a.strip_prefix("sandbox_workspace_write.writable_roots="))
            .expect("writable_roots override present");
        let parsed_roots: toml::Table = toml::from_str(&format!("roots={roots_raw}")).unwrap();
        let roots: Vec<String> =
            parsed_roots["roots"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert!(roots.iter().any(|r| paths::real(r) == paths::real(&custom_root.to_string_lossy())));
        assert!(roots.iter().any(|r| paths::real(r) == paths::real(&paths::inbox_dir().to_string_lossy())));
        for forbidden in [paths::data_dir(), paths::state_dir(), codex_home.clone(), home.join("cache")] {
            assert!(!roots.iter().any(|r| paths::real(r) == paths::real(&forbidden.to_string_lossy())));
        }

        if mode == "with_tmux" {
            let expected_tmux = paths::home().join("tmux-sockets");
            assert_eq!(env_val(&bare_launch.env, "TMUX_TMPDIR").as_deref(), Some(expected_tmux.to_string_lossy().as_ref()));
            assert_eq!(env_val(&fb.env, "TMUX_TMPDIR").as_deref(), Some(expected_tmux.to_string_lossy().as_ref()));
            assert_eq!(shell_set("TMUX_TMPDIR").as_deref(), Some(expected_tmux.to_string_lossy().as_ref()));
            assert_eq!(
                mcp_env.get("TMUX_TMPDIR").and_then(|v| v.as_str()),
                Some(expected_tmux.to_string_lossy().as_ref())
            );
            assert!(roots.iter().any(|r| paths::real(r) == paths::real(&expected_tmux.to_string_lossy())));
        } else {
            assert_eq!(env_val(&bare_launch.env, "TMUX_TMPDIR"), None);
            assert_eq!(env_val(&fb.env, "TMUX_TMPDIR"), None);
            assert_eq!(shell_set("TMUX_TMPDIR"), None);
            assert!(mcp_env.get("TMUX_TMPDIR").is_none());
        }
    }
}
