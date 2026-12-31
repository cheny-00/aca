//! Pure Codex launch-argument and hook-override builders.

/// Hooked events. Of tool events only `request_user_input` (it's asking you; only in Plan mode; the same shape as Claude's
/// AskUserQuestion), and matcher is a regex: not all of them, as that would start one more process for every command run.
/// `request_user_input_async` isn't hooked: it returns right after asking and carries on, the question stays on screen,
/// and reading the screen catches it.
pub const HOOK_EVENTS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("UserPromptSubmit", None),
    ("Stop", None),
    ("Interrupt", None),
    ("PermissionRequest", None),
    ("PreCompact", None),
    ("PostCompact", None),
    ("SessionEnd", None),
    ("PreToolUse", Some("^request_user_input$")),
    ("PostToolUse", Some("^request_user_input$")),
];

/// How Codex starts or continues a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartMode<'a> {
    Fresh,
    Resume(&'a str),
    Fork(&'a str),
}

/// Pure inputs for building Codex startup arguments.
#[derive(Clone, Copy, Debug)]
pub struct LaunchPlan<'a> {
    /// Base program command (already resolved from tool config or `"codex"`).
    pub base: &'a [String],
    pub mode: StartMode<'a>,
    /// Inside a sandbox: only its own arguments, none of the hooks, env overrides, MCP servers, or plugins.
    pub bare: bool,
    /// Already shell-quoted hook command string (for example, `"'/path/to/aca' hook codex"`).
    pub hook_command: &'a str,
    /// Additional already shell-quoted commands to attach to `SessionStart` alongside `hook_command`.
    pub session_start_hooks: &'a [&'a str],
    /// Add `--dangerously-bypass-hook-trust` at startup.
    pub bypass_hook_trust: bool,
    /// Unquoted program path passed as `command` in `-c mcp_servers.<name>`.
    pub aca_bin: &'a str,
    /// Session environment variables injected into `shell_environment_policy.set.<k>` and MCP `env`.
    pub env: &'a [(String, String)],
    /// MCP servers that cannot be copied and go through `-c mcp_servers.<name>`.
    pub mcp: &'a [(String, Vec<String>)],
    /// Enabled Codex plugin names (`plugins.<p>@aca.enabled=true`).
    pub plugins: &'a [String],
    /// Merged `sandbox_workspace_write.writable_roots` injected via `-c` so sandboxed commands can reach ACA dirs.
    pub writable_roots: &'a [String],
    /// Already merged tool, account, and session arguments.
    pub extra_args: &'a [String],
}

/// One event's `-c` value: one hook written in TOML, `hooks.Stop=[{ hooks = [{ type = "command", command = "…" }] }]`,
/// with an extra `matcher` for tool events. `hook_command` must already be shell-quoted.
pub fn hook_flag(event: &str, matcher: Option<&str>, hook_command: &str) -> String {
    hook_flag_commands(event, matcher, &[hook_command])
}

/// One event's `-c` value with one or more command handlers in the same matcher group.
pub fn hook_flag_commands(event: &str, matcher: Option<&str>, commands: &[&str]) -> String {
    let handlers: Vec<toml::Value> = commands
        .iter()
        .filter(|c| !c.is_empty())
        .map(|cmd| {
            let mut handler = toml::Table::new();
            handler.insert("type".into(), "command".into());
            handler.insert("command".into(), (*cmd).into());
            toml::Value::Table(handler)
        })
        .collect();
    let mut group = toml::Table::new();
    if let Some(m) = matcher {
        group.insert("matcher".into(), m.into());
    }
    group.insert("hooks".into(), toml::Value::Array(handlers));
    format!("hooks.{event}={}", toml::Value::Array(vec![group.into()]))
}

/// The `-c` value for one MCP server on the Codex side: `mcp_servers.<name>={ command = …, args = […], env = {…} }`.
/// Used only when the copy can't be made (conversation titles will fail).
pub fn mcp_flag(name: &str, command: &str, args: &[String], env: &[(String, String)]) -> String {
    let mut t = toml::Table::new();
    t.insert("command".into(), command.into());
    t.insert("args".into(), toml::Value::Array(args.iter().map(|a| toml::Value::String(a.clone())).collect()));
    let vars: toml::Table = env.iter().map(|(k, v)| (k.clone(), toml::Value::String(v.clone()))).collect();
    t.insert("env".into(), toml::Value::Table(vars));
    format!("mcp_servers.{name}={}", toml::Value::Table(t))
}

/// Build Codex startup arguments from already-resolved base command, environment, hook command, and merged extra args.
pub fn launch_argv(plan: &LaunchPlan<'_>) -> Vec<String> {
    let mut argv = plan.base.to_vec();
    match plan.mode {
        StartMode::Fresh => {}
        StartMode::Resume(conv) => argv.extend(["resume".to_string(), conv.to_string()]),
        StartMode::Fork(from) => argv.extend(["fork".to_string(), from.to_string()]),
    }
    // Inside a sandbox: only its own arguments, none of what follows is there
    if plan.bare {
        argv.extend(plan.extra_args.iter().cloned());
        return argv;
    }
    for (ev, matcher) in HOOK_EVENTS {
        let flag = if *ev == "SessionStart" && !plan.session_start_hooks.is_empty() {
            let mut cmds = Vec::with_capacity(1 + plan.session_start_hooks.len());
            cmds.push(plan.hook_command);
            cmds.extend_from_slice(plan.session_start_hooks);
            hook_flag_commands(ev, *matcher, &cmds)
        } else {
            hook_flag(ev, *matcher, plan.hook_command)
        };
        argv.extend(["-c".to_string(), flag]);
    }
    if plan.bypass_hook_trust {
        argv.push("--dangerously-bypass-hook-trust".into());
    }
    // The commands it runs need these too (`aca msg --in` and `aca new` find the session by them): a config that inherits only a
    // few basic variables, like `shell_environment_policy.inherit = "core"`, won't pass them on from the launch environment, so
    // set them directly (verified 2026-10-29)
    // Instance tokens belong to MCP children only. The plugin path inherits them by name.
    for (k, v) in plan.env.iter().filter(|(k, _)| k != "ACA_INSTANCE_TOKEN") {
        argv.extend(["-c".to_string(), format!("shell_environment_policy.set.{k}={}", toml::Value::String(v.clone()))]);
    }
    for (name, args) in plan.mcp {
        argv.extend(["-c".to_string(), mcp_flag(name, plan.aca_bin, args, plan.env)]);
    }
    for p in plan.plugins {
        argv.extend(["-c".to_string(), format!("plugins.{p}@aca.enabled=true")]);
    }
    if !plan.writable_roots.is_empty() {
        let arr = toml::Value::Array(plan.writable_roots.iter().map(|r| toml::Value::String(r.clone())).collect());
        argv.extend(["-c".to_string(), format!("sandbox_workspace_write.writable_roots={arr}")]);
    }
    argv.extend(plan.extra_args.iter().cloned());
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_and_mcp_flags_render_valid_toml_overrides() {
        let flag = hook_flag("Stop", None, "'/a b/aca' hook codex");
        let (key, value) = flag.split_once('=').unwrap();
        assert_eq!(key, "hooks.Stop");
        let v: toml::Value = toml::from_str(&format!("x = {value}")).unwrap();
        let h = &v["x"][0]["hooks"][0];
        assert_eq!((h["type"].as_str(), h["command"].as_str()), (Some("command"), Some("'/a b/aca' hook codex")));
        assert!(v["x"][0].get("matcher").is_none());

        let tool_flag = hook_flag("PreToolUse", Some("^request_user_input$"), "'aca' hook codex");
        let (key, value) = tool_flag.split_once('=').unwrap();
        let v: toml::Value = toml::from_str(&format!("x = {value}")).unwrap();
        assert_eq!((key, v["x"][0]["matcher"].as_str()), ("hooks.PreToolUse", Some("^request_user_input$")));

        let args = vec!["plugin".to_string(), "mcp".into(), "aca.delegate".into()];
        let f = mcp_flag("aca-delegate", "/bin/aca", &args, &[("ACA_SESSION_ID".into(), "ab12".into())]);
        let (k, v) = f.split_once('=').unwrap();
        assert_eq!(k, "mcp_servers.aca-delegate");
        let t: toml::Table = toml::from_str(&format!("x = {v}")).unwrap();
        assert_eq!(t["x"]["command"].as_str(), Some("/bin/aca"));
        assert_eq!(t["x"]["args"].as_array().unwrap().len(), 3);
        assert_eq!(t["x"]["env"]["ACA_SESSION_ID"].as_str(), Some("ab12"));
    }

    #[test]
    fn launch_argv_respects_mode_bare_bypass_env_mcp_plugins_and_extra_args() {
        let base = vec!["codex".to_string()];
        let env = vec![("ACA_SESSION_ID".to_string(), "s1".to_string())];
        let mcp = vec![("aca".to_string(), vec!["plugin".to_string(), "tools".to_string()])];
        let plugins = vec!["demo".to_string()];
        let roots = vec!["/tmp/aca-data".to_string(), "/tmp/aca-state".to_string()];
        let extra = vec!["--search".to_string()];

        let argv = launch_argv(&LaunchPlan {
            base: &base,
            mode: StartMode::Resume("th-1"),
            bare: false,
            hook_command: "'aca' hook codex",
            session_start_hooks: &["'aca' hook-context"],
            bypass_hook_trust: true,
            aca_bin: "/bin/aca",
            env: &env,
            mcp: &mcp,
            plugins: &plugins,
            writable_roots: &roots,
            extra_args: &extra,
        });
        assert_eq!(argv[..3], ["codex", "resume", "th-1"]);
        assert_eq!(argv.iter().filter(|a| a.starts_with("hooks.")).count(), HOOK_EVENTS.len());
        let start_flag = argv.iter().find(|a| a.starts_with("hooks.SessionStart=")).unwrap();
        let (_, val) = start_flag.split_once('=').unwrap();
        let parsed: toml::Value = toml::from_str(&format!("x = {val}")).unwrap();
        let start_hooks = parsed["x"][0]["hooks"].as_array().unwrap();
        assert_eq!(start_hooks.len(), 2);
        assert_eq!(start_hooks[0]["command"].as_str(), Some("'aca' hook codex"));
        assert_eq!(start_hooks[1]["command"].as_str(), Some("'aca' hook-context"));
        assert!(argv.iter().any(|a| a == "--dangerously-bypass-hook-trust"));
        assert!(argv.iter().any(|a| a == "shell_environment_policy.set.ACA_SESSION_ID=\"s1\""));
        assert!(argv.iter().any(|a| a.starts_with("mcp_servers.aca=")));
        assert!(argv.iter().any(|a| a == "plugins.demo@aca.enabled=true"));
        assert!(
            argv.iter().any(|a| a == "sandbox_workspace_write.writable_roots=[\"/tmp/aca-data\", \"/tmp/aca-state\"]"),
            "{argv:?}"
        );
        assert_eq!(argv.last().unwrap(), "--search");

        let bare = launch_argv(&LaunchPlan {
            base: &base,
            mode: StartMode::Fork("th-2"),
            bare: true,
            hook_command: "'aca' hook codex",
            session_start_hooks: &["'aca' hook-context"],
            bypass_hook_trust: true,
            aca_bin: "/bin/aca",
            env: &env,
            mcp: &mcp,
            plugins: &plugins,
            writable_roots: &roots,
            extra_args: &extra,
        });
        assert_eq!(bare, ["codex", "fork", "th-2", "--search"]);
    }
}
