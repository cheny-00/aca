//! `~/.config/aca/config.toml`: accounts and tools. All optional; it works with nothing written at all (claude / codex use their
//! own default configuration directories).
//!
//! ```toml
//! [accounts.claude]            # account = the extra things added when starting it, in the tool's own terms.
//!                              # A string just changes the configuration directory
//! work = "~/.claude-work"
//! personal = "~/.claude-personal"
//! bedrock = { env = { CLAUDE_CODE_USE_BEDROCK = "1", AWS_PROFILE = "work" } }
//!
//! team = { sandbox = "work" } # only ever started inside the sandbox `work` (see [`crate::sandbox`]); its config directory
//!                              # is that sandbox's, no home here
//!
//! [accounts.codex]
//! work = "~/.codex-work"
//! team = { home = "~/.codex2", args = ["--profile", "team"] } # arguments on top of the directory
//! api = { env_file = "~/.secrets/openai.env" }                # same directory, different key
//!
//! [tools.claude]               # defaults for a built-in tool
//! account = "work"             # the account used when none is named
//! args = ["--dangerously-skip-permissions"]
//! mod = true                   # start it with aca's mod: limits without the status bar
//!                              # (off when unset; the API is early, see agent/claude_mod.rs)
//!
//! [tools.ccx]                  # a tool you name yourself: `aca new ccx`
//! kind = "claude"              # which built-in tool it starts as and takes hooks from (claude / codex / pi / omp / opencode / agy / shell)
//! cmd = ["claude"]             # unset = that tool's command
//! args = ["--model", "opus"]
//! account = "personal"
//! env = { ANTHROPIC_BASE_URL = "https://…" }   # environment variables added at start; any kind of tool can have them
//!
//! [tools.codex]
//! hook_trust = "bypass"        # unset: Codex asks "Hooks need review" once per account, and stops asking after "Trust all"
//!
//! [inbox]                      # passing messages between sessions
//! notify = ["done", "failed"]  # which events a worker tells the session that delegated it about; all = every one, unset = none
//!
//! [trust]
//! folder = true                # answer "do you trust this folder?" for you when a session starts (Claude and Codex both ask the
//!                              # first time in a folder); unset = don't answer for you
//!
//! [idle]                       # idle sessions
//! stop_after = "3d"            # default idle limit (the agent exits, the pane stays, marked ☾ in the list;
//!                              # ⏎ / aca start resumes). Write 30m, 3h, 1d, 1h30m or never.
//!                              # Checked every 5 minutes while the aca interface is open; not stopped: mid-turn,
//!                              # someone attached, background tasks running, etc. (see session::stop_idle)
//! history_after = "5d"         # time stopped before moving to History. Accepts the legacy remove_after key.
//!
//! [keys]                       # keys aca binds in tmux itself (no prefix, only caught in aca's sessions;
//!                              # nothing written to your tmux.conf)
//! next = "C-M-n"               # go to the next session that needs you (`aca next`). This is the default; "" = unbound
//! ref = "prefix b"             # pick a session and put its reference where you're typing (`aca ui --ref`): the prefix key,
//!                              # then b. Default; "" = unbound; a key without the prefix like "C-M-b" works too
//!
//! [login]                      # logins aca starts (⏎ on the accounts page, aca run … login): no default browser
//!                              # opened for you, the link pops up to pick from
//! browsers = ["Firefox", { name = "Chrome 工作", cmd = ["google-chrome", "--profile-directory=Profile 1"] }]
//!                              # unset: found automatically (.app on Mac, .desktop on Linux). A string: the App's
//!                              # name on Mac, a command on Linux; a table: name + command, the link goes last
//!                              # (or wherever {url} is in the arguments)
//! remote = "auto"              # whether to act as remote (no browsers listed, a login finishable on another device):
//!                              # auto looks at SSH and whether Linux has a GUI; yes / no fixes it
//!
//! [sandbox.work]               # a cage reached over ssh (see crate::sandbox)
//! ssh = "work"                 # the Host in ~/.ssh/config
//! up = "~/cage/up"             # run first when ssh can't connect
//! dirs = ["~/work/app"]        # the directories mounted into it, at the same path; its sessions start in one of them
//! workspace = "~/cages/work"   # also mounted at the same path: claude/ is its Claude's config dir, worktrees/ its worktrees
//! space = "3"                  # the interface's workspace its sessions go to unless you send them elsewhere
//!
//! [tools.aider]                # no kind and not a built-in name: a declared tool; the keys below tell aca
//!                              # how to treat it (see agent/declared.rs)
//! cmd = ["aider"]              # unset = the tool name
//! home_var = "AIDER_HOME"      # which environment variable gets the account's home; unset = accounts can only use env / args
//! resume = ["--session", "{conv}"]   # how to start it resuming a conversation; {conv} becomes the conversation id
//!                                    # (the hook reports the id)
//! fork = ["--fork", "{conv}"]
//! busy = ['Working\.\.\.']     # running when this shows on the screen (regex)
//! ask = ['\(y/n\)']            # needs you when this shows on the screen (regex)
//! title = "pane"               # the title comes from the pane title; unset = only what the hook reports
//! ```

pub mod edit;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{paths, tr};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    #[default]
    Auto,
    Gateway,
    Direct,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    #[default]
    Shared,
    Project,
    Session,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Skill {
    pub path: String,
    #[serde(default)]
    pub global: bool,
    #[serde(default)]
    pub agents: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Mcp {
    #[serde(deserialize_with = "lenient")]
    pub description: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    #[serde(rename = "type")]
    pub transport: Option<String>,
    pub url: Option<String>,
    pub via: Via,
    pub scope: Option<Scope>,
    pub lazy: bool,
    pub idle_minutes: Option<u64>,
    pub global: Option<bool>,
    pub agents: Vec<String>,
}

impl Mcp {
    pub fn stdio(&self) -> bool {
        self.url.is_none() && self.transport.as_deref().is_none_or(|t| t == "stdio") && !self.command.trim().is_empty()
    }
}

fn valid_agents(agents: &[String]) -> bool {
    agents.iter().all(|a| {
        let (tool, account) = a.split_once(':').unwrap_or((a, "*"));
        !tool.is_empty() && !account.is_empty() && !account.contains(':') && !a.contains(char::is_whitespace)
    })
}

/// An invalid entry must not discard other capabilities or the account and tool settings.
/// Never print the TOML parser's source excerpt here: it can contain credentials.
fn capabilities<T: serde::de::DeserializeOwned>(
    key: &str,
    value: Option<toml::Value>,
    diagnostics: &mut Vec<String>,
    valid: impl Fn(&T) -> bool,
) -> BTreeMap<String, T> {
    let Some(value) = value else { return BTreeMap::new() };
    let toml::Value::Table(table) = value else {
        diagnostics.push(tr!("config.toml 的 [{key}] 必须是表，已跳过", "expected a table for [{key}] in config.toml, skipped"));
        return BTreeMap::new();
    };
    table
        .into_iter()
        .filter_map(|(name, value)| match value.try_into::<T>() {
            Ok(entry) if !name.trim().is_empty() && !name.contains(char::is_control) && valid(&entry) => Some((name, entry)),
            _ => {
                diagnostics.push(tr!("config.toml 的 [{key}.{name}] 配置无效，已跳过", "invalid [{key}.{name}] in config.toml, skipped"));
                None
            }
        })
        .collect()
}

/// Prepared for one launch. MCP arguments are always handed to aca.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LaunchBindings {
    pub plugin_dirs: Vec<String>,
    pub skill_dirs: Vec<String>,
    pub mcp: Vec<(String, Vec<String>)>,
    pub codex_plugins: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Tool {
    /// Which built-in tool; empty = a declared tool
    pub kind: String,
    pub cmd: Vec<String>,
    pub args: Vec<String>,
    pub account: String,
    pub env: BTreeMap<String, String>,
    /// Codex: `"bypass"` = add `--dangerously-bypass-hook-trust` at start, so it doesn't ask "Hooks need review"
    pub hook_trust: String,
    /// Claude: `true` = start it with aca's mod (`--plugin-dir`); limits come from the mod, not the status bar. See agent/claude_mod.rs
    #[serde(rename = "mod")]
    pub mods: bool,
    /// Whether to start it behind aca's relay (`aca pty`, see [`crate::relay`]), which receives the state it reports itself (OSC
    /// 7501). Unset = only Claude and Codex (the ones known to report); `true` = this one too; `false` = not this one (screen +
    /// hooks only). Never shell
    pub program_status: Option<bool>,
    // The keys below are only for declared tools; the built-in tools each have their own way and ignore them
    pub home_var: String,
    pub resume: Vec<String>,
    pub fork: Vec<String>,
    pub busy: Vec<String>,
    pub ask: Vec<String>,
    pub title: String,
    /// Claude: the context window to count its usage against, in tokens, ahead of what aca works out (see
    /// [`crate::agent::context`]). Kept as written and read by [`Tool::context_window`]: a value of the wrong type mustn't
    /// make the whole file count as broken
    pub context_window: Option<toml::Value>,
    #[serde(skip)]
    pub bindings: LaunchBindings,
    /// Started inside a sandbox: only the tool's own arguments, no hooks, aca's mod, plugin directories or MCP servers (all
    /// files on this Mac). Set at start
    #[serde(skip)]
    pub bare: bool,
    /// Only for a Claude router launch: project and account directories used by its settings.
    #[serde(skip)]
    pub router_dirs: Option<(std::path::PathBuf, std::path::PathBuf)>,
}

impl Tool {
    /// `context_window` as a whole number of tokens above zero; unset or written wrong = None (see [`context_problem_in`])
    pub fn context_window(&self) -> Option<u64> {
        self.context_window.as_ref()?.as_integer().filter(|n| *n > 0).map(|n| n as u64)
    }
}

/// Account: one more layer on top of the tool when starting an agent. Authentication is the harness's own business (its config
/// directory, its login, its key); aca just passes these along as they are every time, without knowing or caring whether it's a
/// subscription, an API key or a Codex profile
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(from = "AccountDef")]
pub struct Account {
    /// Configuration directory (full path): passed in the environment variable this tool reads (`CLAUDE_CONFIG_DIR` / `CODEX_HOME` /
    /// a declared tool's `home_var`)
    pub home: String,
    pub env: BTreeMap<String, String>,
    /// A file with one `KEY=value` per line, read fresh at each start (where the key lives; aca doesn't store its contents)
    pub env_file: String,
    /// Arguments added every time, such as Codex's `--profile team`
    pub args: Vec<String>,
    /// Bound to this sandbox (`[sandbox.<it>]`): started only in it, see [`crate::sandbox`]; empty = on this Mac as it is
    pub sandbox: String,
    /// The bound sandbox's `env`, under the account's own (env_file, env). Never written in config.toml: filled when the account
    /// is resolved ([`crate::agent::account`])
    pub sandbox_env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AccountDef {
    /// Shorthand: only changes the configuration directory
    Dir(String),
    Layer(Layer),
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Layer {
    home: String,
    env: BTreeMap<String, String>,
    env_file: String,
    args: Vec<String>,
    sandbox: String,
}

impl From<AccountDef> for Account {
    fn from(d: AccountDef) -> Account {
        match d {
            AccountDef::Dir(home) => Account { home: dir(&home), ..Default::default() },
            AccountDef::Layer(l) => Account {
                home: dir(&l.home),
                env: l.env,
                env_file: paths::expand(l.env_file.trim()),
                args: l.args,
                sandbox: l.sandbox.trim().to_string(),
                sandbox_env: BTreeMap::new(),
            },
        }
    }
}

/// A directory written in the config: ~ expanded, trailing / removed
pub(crate) fn dir(p: &str) -> String {
    let d = paths::expand(p.trim());
    if d.len() > 1 { d.trim_end_matches('/').to_string() } else { d }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// tool → account name → that layer
    pub accounts: BTreeMap<String, BTreeMap<String, Account>>,
    pub tools: BTreeMap<String, Tool>,
    #[serde(skip)]
    pub skills: BTreeMap<String, Skill>,
    #[serde(skip)]
    pub mcps: BTreeMap<String, Mcp>,
    #[serde(skip)]
    pub diagnostics: Vec<String>,
    /// `[sandbox.<name>]`
    pub sandbox: BTreeMap<String, Sandbox>,
    pub inbox: Inbox,
    pub trust: Trust,
    pub keys: Keys,
    #[serde(deserialize_with = "lenient")]
    pub login: Login,
    #[serde(deserialize_with = "idle_section")]
    pub idle: Idle,
    #[serde(deserialize_with = "lenient")]
    pub router: Router,
    #[serde(deserialize_with = "lenient")]
    pub context: Context,
}

/// `[sandbox.<name>]`, a special environment (see [`crate::sandbox`]): with `ssh`, a cage reached over ssh, with directories of
/// this Mac mounted into it at the same path; without, this Mac with its `env` set. Paths as written, `~` expanded when used
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Sandbox {
    /// The name ssh connects to (a Host in ~/.ssh/config); empty = it runs on this Mac
    pub ssh: String,
    /// Variables every session in it gets (a time zone, a proxy), under the account's own
    pub env: BTreeMap<String, String>,
    /// The command that starts it, run when ssh can't connect; empty = none
    pub up: String,
    /// The project directories mounted into it
    pub dirs: Vec<String>,
    /// Its own directory (mounted too, in a cage): `claude/` / `codex/` are its accounts' config directories, `worktrees/`
    /// holds a cage's sessions' worktrees
    pub workspace: String,
    /// The interface's workspace (one key, `3`) its sessions go to unless sent elsewhere; empty = like any other session
    pub space: String,
    /// Other sessions may start its sessions (delegating) and send them messages; their workers' notices come back out
    /// as usual. Off = closed (see [`crate::sandbox`])
    pub delegate: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Router {
    tool: Option<toml::Value>,
    model: Option<toml::Value>,
    effort: Option<toml::Value>,
    idle: Option<toml::Value>,
    compact_at: Option<toml::Value>,
}

/// `[router] compact_at` when unset or written wrong: a session whose context is half full gets the mark
const COMPACT_AT: u64 = 50;

impl Router {
    fn valid_tool(&self) -> Option<&str> {
        self.tool.as_ref()?.as_str().map(str::trim).filter(|s| !s.is_empty() && !s.starts_with('-') && !s.contains(char::is_whitespace))
    }

    fn valid_model(&self) -> Option<&str> {
        self.model.as_ref()?.as_str().map(str::trim).filter(|s| !s.is_empty() && !s.starts_with('-') && !s.contains(char::is_whitespace))
    }

    fn valid_effort(&self) -> Option<&str> {
        self.effort.as_ref()?.as_str().filter(|s| matches!(*s, "low" | "medium" | "high" | "xhigh" | "max"))
    }

    pub fn tool(&self) -> Option<&str> {
        self.valid_tool()
    }

    pub fn raw_model(&self) -> Option<&str> {
        self.valid_model()
    }

    pub fn raw_effort(&self) -> Option<&str> {
        self.valid_effort()
    }

    pub fn model(&self) -> &str {
        self.valid_model().unwrap_or("sonnet")
    }
    pub fn effort(&self) -> &str {
        self.valid_effort().unwrap_or("high")
    }
    fn idle_limit(&self) -> Result<Option<u64>, ()> {
        let Some(v) = &self.idle else { return Ok(Some(3600)) };
        let value = v.as_str().ok_or(())?.trim();
        if value == "never" {
            return Ok(None);
        }
        span(value).filter(|n| *n > 0).map(Some).ok_or(())
    }

    pub fn idle(&self) -> Option<u64> {
        self.idle_limit().unwrap_or(Some(3600))
    }

    /// A whole percentage from 0 to 100 ("50%" written as a string reads too); unset = the default
    fn compact_limit(&self) -> Result<u64, ()> {
        let n = match &self.compact_at {
            None => return Ok(COMPACT_AT),
            Some(toml::Value::Integer(n)) => *n,
            Some(toml::Value::String(s)) => s.trim().trim_end_matches('%').trim_end().parse::<i64>().map_err(drop)?,
            Some(_) => return Err(()),
        };
        u64::try_from(n).ok().filter(|n| *n <= 100).ok_or(())
    }

    /// How full a session's context (percent of its window) has to be for `aca ls` / `show` to mark it for compacting before
    /// it's handed new work; 0 = never marked. Written wrong: the default, [`COMPACT_AT`]
    pub fn compact_at(&self) -> u64 {
        self.compact_limit().unwrap_or(COMPACT_AT)
    }
}

pub fn router_problem_in(text: &str) -> Option<String> {
    let (key, default) = match toml::from_str::<toml::Value>(text).ok()?.get("router")?.clone().try_into::<Router>() {
        Err(_) => return Some(crate::tr!("router 设置格式有误,已使用默认值", "Invalid router settings, using defaults")),
        Ok(r) if r.tool.is_some() && r.valid_tool().is_none() => ("tool", "claude"),
        Ok(r) if r.model.is_some() && r.valid_model().is_none() => ("model", "sonnet"),
        Ok(r) if r.effort.is_some() && r.valid_effort().is_none() => ("effort", "high"),
        Ok(r) if r.idle_limit().is_err() => ("idle", "1h"),
        Ok(r) if r.compact_limit().is_err() => ("compact_at", "50"),
        _ => return None,
    };
    Some(crate::tr!("router {key} 无效,使用 {default}", "Invalid router {key}, using {default}"))
}

/// What's wrong with the settings for how full a context is: `[router] compact_at` (the default is used then) or a tool's
/// `context_window` (unset then). For the commands people type to remind them, as `[idle]` does
pub fn context_problem() -> Option<String> {
    context_problem_in(&std::fs::read_to_string(paths::config_dir().join("config.toml")).ok()?)
}

pub fn context_problem_in(text: &str) -> Option<String> {
    let t = toml::from_str::<toml::Value>(text).ok()?;
    let router = t.get("router").cloned().and_then(|r| r.try_into::<Router>().ok()).unwrap_or_default();
    if router.compact_limit().is_err() {
        return Some(crate::tr!(
            "[router] compact_at 应为 0 到 100 的整数(百分比,0 = 不提示),已使用 {COMPACT_AT}",
            "[router] compact_at takes a whole number from 0 to 100 (a percentage, 0 = never), using {COMPACT_AT}"
        ));
    }
    let tools = t.get("tools").and_then(|v| v.as_table())?;
    let (name, _) = tools.iter().find(|(_, v)| v.get("context_window").is_some_and(|w| !w.as_integer().is_some_and(|n| n > 0)))?;
    Some(crate::tr!(
        "[tools.{name}] context_window 应为大于 0 的整数(token 数),已忽略",
        "[tools.{name}] context_window takes a whole number of tokens above 0; ignored"
    ))
}

/// Default duration stopped before moving a session to History (`5d`).
pub const DEFAULT_HISTORY_AFTER: u64 = 5 * 86400;

/// `[idle]`: idle sessions (see [`crate::session::stop_idle`])
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Idle {
    /// Stop after idle this long; kept as written, read by [`Idle::stop_after`] when used
    pub stop_after: Option<toml::Value>,
    /// Move to history after this much time stopped.
    pub history_after: Option<toml::Value>,
    /// Legacy spelling of history_after.
    pub remove_after: Option<toml::Value>,
}

impl Idle {
    fn disabled() -> Self {
        Self { stop_after: Some("never".into()), history_after: Some("never".into()), remove_after: None }
    }

    /// Seconds idle before stopping; no auto-stop = `Ok(None)`, unreadable = Err saying why (nothing is stopped then either)
    pub fn stop_after(&self) -> Result<Option<u64>, String> {
        if self.stop_after.is_none() {
            return Ok(Some(3 * 86400));
        }
        after("stop_after", "3h", &self.stop_after)
    }

    pub fn history_after(&self) -> Result<Option<u64>, String> {
        if self.history_after.is_some() {
            after("history_after", "5d", &self.history_after)
        } else if self.remove_after.is_some() {
            self.remove_after()
        } else {
            Ok(Some(DEFAULT_HISTORY_AFTER))
        }
    }

    pub fn remove_after(&self) -> Result<Option<u64>, String> {
        after("remove_after", "30d", &self.remove_after)
    }

    fn problem(&self) -> Option<String> {
        self.stop_after().err().or_else(|| self.history_after().err()).or_else(|| self.remove_after().err())
    }
}

/// One duration in `[idle]`: never, empty, 0 or unset = don't (None); eg is the example given when it's wrong
fn after(name: &str, eg: &str, v: &Option<toml::Value>) -> Result<Option<u64>, String> {
    match v {
        None => Ok(None),
        Some(toml::Value::String(s)) if s.trim().eq_ignore_ascii_case("never") || s.trim() == "0" => Ok(None),
        Some(toml::Value::String(s)) => span(s).map(|n| (n > 0).then_some(n)).ok_or_else(|| {
            crate::tr!(
                "{name} 应写为 30m、3h、1d、1h30m 或 never,无法识别 \"{s}\"",
                "write {name} like 30m, 3h, 1d, 1h30m or never, not \"{s}\""
            )
        }),
        Some(v) => Err(crate::tr!(
            "{name} 应为带单位的字符串,如 \"{eg}\",无法识别 {v}",
            "{name} takes a string with a unit, like \"{eg}\", not {v}"
        )),
    }
}

/// Duration: one or more "number + unit" written together, units s / m / h / d (`90m`, `1h30m`). Empty = 0; unreadable = None
pub fn span(text: &str) -> Option<u64> {
    let (mut total, mut num) = (0u64, None::<u64>);
    for c in text.trim().to_ascii_lowercase().chars() {
        match c {
            '0'..='9' => num = Some(num.unwrap_or(0).checked_mul(10)?.checked_add(c as u64 - '0' as u64)?),
            's' | 'm' | 'h' | 'd' => {
                let unit = match c {
                    's' => 1,
                    'm' => 60,
                    'h' => 3600,
                    _ => 86400,
                };
                total = total.checked_add(num.take()?.checked_mul(unit)?)?;
            }
            _ => return None,
        }
    }
    // The last number has no unit
    num.is_none().then_some(total)
}

/// `[login]`: logins aca starts, and how the link reaches you (see `agent::quiet_login` and the interface's browser.rs)
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Login {
    /// Which browsers to list when the link pops up; unset = found automatically, set = only these
    pub browsers: Vec<Browser>,
    pub remote: Remote,
}

/// One browser: the name shown in the table, and the command that opens the link (the link goes last; or wherever `{url}` is in
/// the arguments)
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(from = "BrowserDef")]
pub struct Browser {
    pub name: String,
    pub cmd: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BrowserDef {
    /// Shorthand: the App's name on Mac (`open -a`), a command elsewhere
    Short(String),
    Full {
        #[serde(default)]
        name: String,
        cmd: Vec<String>,
    },
}

impl From<BrowserDef> for Browser {
    fn from(d: BrowserDef) -> Browser {
        // When it's a path, the table only shows the file name (`/opt/x/firefox` → firefox, `/Applications/Arc.app` → Arc)
        let base = |s: &str| s.trim_end_matches('/').rsplit('/').next().unwrap_or(s).trim_end_matches(".app").to_string();
        match d {
            BrowserDef::Short(s) if cfg!(target_os = "macos") => Browser { name: base(&s), cmd: vec!["open".into(), "-a".into(), s] },
            BrowserDef::Short(s) => Browser { name: base(&s), cmd: vec![paths::expand(&s)] },
            BrowserDef::Full { name, mut cmd } => {
                if let Some(c) = cmd.first_mut() {
                    *c = paths::expand(c);
                }
                let name = if name.trim().is_empty() { cmd.first().map(|c| base(c)).unwrap_or_default() } else { name };
                Browser { name, cmd }
            }
        }
    }
}

/// `[login] remote`: whether to act as remote (see `agent::remote`). `"auto"` (unset) / `"yes"` / `"no"`; true / false work too
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(try_from = "toml::Value")]
pub enum Remote {
    #[default]
    Auto,
    Yes,
    No,
}

impl TryFrom<toml::Value> for Remote {
    type Error = String;
    fn try_from(v: toml::Value) -> Result<Remote, String> {
        match &v {
            toml::Value::Boolean(b) => return Ok(if *b { Remote::Yes } else { Remote::No }),
            toml::Value::String(s) => match s.trim() {
                "" | "auto" => return Ok(Remote::Auto),
                "yes" | "true" => return Ok(Remote::Yes),
                "no" | "false" => return Ok(Remote::No),
                _ => {}
            },
            _ => {}
        }
        Err(crate::tr!("remote 只能为 auto / yes / no,无法识别 {v}", "remote takes auto / yes / no, not {v}"))
    }
}

/// A malformed section must not enable the automatic defaults.
fn idle_section<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Idle, D::Error> {
    let value = toml::Value::deserialize(d)?;
    Ok(value.try_into().unwrap_or_else(|_| Idle::disabled()))
}

/// A wrong section counts as unset without dragging the rest down.
fn lenient<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned + Default>(d: D) -> Result<T, D::Error> {
    Ok(toml::Value::deserialize(d)?.try_into().unwrap_or_default())
}

/// The key when `[keys] next` is unset: Ctrl+Alt+N
pub const NEXT_KEY: &str = "C-M-n";
/// The key when `[keys] ref` is unset: tmux's prefix key, then b (`B` copies the reference in the list). Not Ctrl+Alt+letter
/// like `next`: window managers take those (Rectangle's default shortcuts are Ctrl+Option ones), and after the prefix key
/// nothing outside tmux gets in the way
pub const REF_KEY: &str = "prefix b";

/// `[keys]`: keys aca binds in tmux itself, the same way as Ctrl+Q and plugin hotkeys (see [`crate::plugin::bind_hotkeys`])
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Keys {
    /// Go to the next session that needs you (`aca next`): a tmux key name. Unset = [`NEXT_KEY`], `""` = unbound
    pub next: Option<String>,
    /// Pick a session from the list and put its reference where you're typing (`aca ui --ref`). Unset = [`REF_KEY`], `""` = unbound
    #[serde(rename = "ref")]
    pub refer: Option<String>,
}

impl Keys {
    /// Which key to bind; none = `Ok(None)`. One that can't be a hotkey isn't bound, and Err says why
    pub fn next_key(&self) -> Result<Option<String>, String> {
        own_key(self.next.as_deref(), NEXT_KEY)
    }

    /// The same for `[keys] ref`
    pub fn ref_key(&self) -> Result<Option<String>, String> {
        own_key(self.refer.as_deref(), REF_KEY)
    }
}

fn own_key(set: Option<&str>, default: &str) -> Result<Option<String>, String> {
    let k = set.unwrap_or(default).trim();
    if k.is_empty() {
        return Ok(None);
    }
    crate::backend::get().hotkey_ok(k).map(|_| Some(k.to_string()))
}

/// `[trust]`: the "do you trust …" questions agents ask when they start
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Trust {
    /// `true` = after a session starts, when "do you trust this folder?" shows on the screen, choose trust for you (see [`crate::trust`]).
    /// The folder's own configuration (hooks, MCP servers) then runs without asking: only turn it on where you pick the folders yourself
    pub folder: bool,
}

/// `[inbox]`: passing messages between sessions
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Inbox {
    /// Which events a worker tells the session that delegated it about: done (finished a turn) / failed (error) / exited / waiting
    /// (waiting for a confirmation). `all` = all four; unset = none (no word, nobody woken); `aca new --notify` sets it per session
    pub notify: Vec<String>,
}

/// `[context]`: per-backend `SessionStart` `additionalContext` injected into supporting agents (Codex, Claude Code).
/// Resolution rules and named presets live in [`crate::hook::context`].
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default)]
pub struct Context {
    /// Master switch (default: true; injects nothing unless `presets` or a text field below is configured).
    pub enabled: bool,
    /// Optional tool filter (e.g. `["codex"]` or `["codex", "claude"]`). Empty = all supported tools.
    pub tools: Vec<String>,
    /// Named built-in templates to enable (e.g. `["mermaid"]`). Empty by default.
    pub presets: Vec<String>,
    /// Override text for Tern (`""` suppresses preset text on Tern).
    pub tern: Option<String>,
    /// Override text for tmux (`""` suppresses preset text on tmux).
    pub tmux: Option<String>,
    /// Override text for Rex (`""` suppresses preset text on Rex).
    pub rex: Option<String>,
    /// Fallback override text for non-Tern backends when no backend-specific key is set.
    pub default: Option<String>,
    /// Optional extra text appended across every backend when non-empty.
    pub extra: String,
}

impl Default for Context {
    fn default() -> Self {
        Self {
            enabled: true,
            tools: Vec::new(),
            presets: Vec::new(),
            tern: None,
            tmux: None,
            rex: None,
            default: None,
            extra: String::new(),
        }
    }
}

/// Relative scratch directories are resolved from home, as in the new-session dialog.
pub fn scratch_dir_in(text: &str) -> String {
    let table = text.parse::<toml::Table>().ok();
    let Some(dir) = table.as_ref().and_then(|t| t.get("scratch")?.get("dir")?.as_str()).map(str::trim).filter(|d| !d.is_empty()) else {
        return String::new();
    };
    let path = paths::home().join(paths::expand(dir));
    let path = path.to_string_lossy();
    if path.trim_end_matches('/').is_empty() { "/".into() } else { path.trim_end_matches('/').into() }
}

/// The default path for a new group, shared by the picker and the desk's project list.
pub fn new_group_dir_in(text: &str, workspace: bool) -> String {
    let t = text.parse::<toml::Table>().ok();
    t.as_ref()
        .and_then(|t| t.get("new_group")?.get("default_path")?.as_str())
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or(if workspace { "~/workspace" } else { "~" })
        .to_string()
}

pub fn new_group_dir() -> String {
    let text = std::fs::read_to_string(paths::config_dir().join("config.toml")).unwrap_or_default();
    new_group_dir_in(&text, paths::home().join("workspace").is_dir())
}

pub fn scratch_dir() -> String {
    std::fs::read_to_string(paths::config_dir().join("config.toml")).map(|s| scratch_dir_in(&s)).unwrap_or_default()
}

pub fn load() -> Config {
    load_ro().map(Option::unwrap_or_default).unwrap_or_else(|_| Config { idle: Idle::disabled(), ..Default::default() })
}

/// None means no file. A valid empty catalog is Some, and a broken file is an error.
pub fn load_ro() -> paths::Res<Option<Config>> {
    read_config(&paths::config_dir().join("config.toml"))
}

fn read_config(path: &std::path::Path) -> paths::Res<Option<Config>> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_ro(&text).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(tr!("无法读取 config.toml：{e}", "can't read config.toml: {e}")),
    }
}

/// If config.toml is broken, where. [`load`] stays quiet (hooks mustn't fail because of it); the CLI uses this to mention it
pub fn problem() -> Option<String> {
    let text = std::fs::read_to_string(paths::config_dir().join("config.toml")).ok()?;
    problem_in(&text)
}

pub fn problem_in(text: &str) -> Option<String> {
    toml::from_str::<Config>(text).err().map(|e| e.to_string())
}

/// If `[login]` is wrong, what's wrong: that section alone counts as unset (see [`lenient`]), the rest is used as usual
pub fn login_problem() -> Option<String> {
    login_problem_in(&std::fs::read_to_string(paths::config_dir().join("config.toml")).ok()?)
}

pub fn login_problem_in(text: &str) -> Option<String> {
    let login = toml::from_str::<toml::Value>(text).ok()?.get("login")?.clone();
    login.try_into::<Login>().err().map(|e| e.to_string().trim().to_string())
}

/// If `[idle]` is wrong, what's wrong (no auto-stop then)
pub fn idle_problem() -> Option<String> {
    idle_problem_in(&std::fs::read_to_string(paths::config_dir().join("config.toml")).ok()?)
}

pub fn idle_problem_in(text: &str) -> Option<String> {
    let idle = toml::from_str::<toml::Value>(text).ok()?.get("idle")?.clone();
    match idle.try_into::<Idle>() {
        Ok(i) => i.problem(),
        Err(e) => Some(e.to_string().trim().to_string()),
    }
}

/// A broken config counts as empty: neither creating sessions nor hooks should fail because of it
pub fn parse(text: &str) -> Config {
    parse_ro(text).unwrap_or_default()
}

pub(crate) fn parse_ro(text: &str) -> paths::Res<Config> {
    let invalid = |_| tr!("config.toml 格式有误", "invalid config.toml");
    let mut table = text.parse::<toml::Table>().map_err(invalid)?;
    let skills = table.remove("skills");
    let mcps = table.remove("mcps");
    let mut cfg = toml::Value::Table(table).try_into::<Config>().map_err(invalid)?;
    cfg.skills = capabilities("skills", skills, &mut cfg.diagnostics, |s: &Skill| !s.path.trim().is_empty() && valid_agents(&s.agents));
    cfg.mcps = capabilities("mcps", mcps, &mut cfg.diagnostics, |m: &Mcp| {
        valid_agents(&m.agents) && (m.stdio() || m.url.as_ref().is_some_and(|url| !url.trim().is_empty()))
    });
    Ok(cfg)
}

/// Validates a `[keys]` tmux hotkey name without invoking tmux or coupling callers to a backend kind.
pub fn validate_hotkey(k: &str) -> paths::Res<()> {
    crate::backend::of(crate::backend::Kind::Tmux).hotkey_ok(k)
}

/// Resolves a `[router] tool` value (optionally `tool:account`) to its effective kind
/// from `[tools.*]` and built-in tool names without depending on `crate::agent`.
pub fn router_tool_supported(cfg: &Config, raw: &str) -> bool {
    let tool = raw.split_once(':').map_or(raw, |(t, _)| t).trim();
    if tool.is_empty() {
        return false;
    }
    let kind = match cfg.tools.get(tool) {
        Some(t) if !t.kind.is_empty() => t.kind.as_str(),
        _ if matches!(tool, "claude" | "codex" | "pi" | "omp" | "opencode" | "agy" | "shell") => tool,
        _ => "",
    };
    matches!(kind, "claude" | "codex" | "agy")
}

/// Resolves whether `[router] tool` names a supported router kind directly from the parsed
/// TOML table when `parse_ro` fails due to an unrelated section. Returns `None` if `[tools]`
/// itself is malformed for that entry so we never emit a false positive.
fn router_tool_supported_in_table(t: &toml::Table, raw: &str) -> Option<bool> {
    let tool = raw.split_once(':').map_or(raw, |(name, _)| name).trim();
    if tool.is_empty() {
        return Some(false);
    }
    let builtin = matches!(tool, "claude" | "codex" | "pi" | "omp" | "opencode" | "agy" | "shell");
    let kind: &str = match t.get("tools") {
        None => {
            if builtin { tool } else { "" }
        }
        Some(tools_val) => {
            let tools_tbl = tools_val.as_table()?;
            match tools_tbl.get(tool) {
                None => {
                    if builtin { tool } else { "" }
                }
                Some(entry_val) => {
                    let entry_tbl = entry_val.as_table()?;
                    match entry_tbl.get("kind") {
                        None => {
                            if builtin { tool } else { "" }
                        }
                        Some(kind_val) => {
                            let s = kind_val.as_str()?;
                            if !s.is_empty() {
                                s
                            } else if builtin {
                                tool
                            } else {
                                ""
                            }
                        }
                    }
                }
            }
        }
    };
    Some(matches!(kind, "claude" | "codex" | "agy"))
}

fn is_string_array(v: &toml::Value) -> bool {
    v.as_array().is_some_and(|arr| arr.iter().all(toml::Value::is_str))
}

/// Section-level diagnostics shared by the TUI settings page (`problems_in`) and
/// [`validate_all`]. Deliberately skips whole-file TOML syntax errors and `[theme]` so the
/// TUI does not duplicate `theme::problems()` or `sync_failed`.
pub fn validate_sections(text: &str) -> Vec<String> {
    let Ok(t) = text.parse::<toml::Table>() else { return vec![] };
    let mut bad = Vec::new();
    let parsed_cfg = parse_ro(text).ok();

    if let Some(ui) = t.get("ui") {
        match ui.as_table() {
            None => bad.push(crate::t!("config.toml [ui] 必须是表", "config.toml [ui]: expected a table").into()),
            Some(ui) => {
                if let Some(lang) = ui.get("lang")
                    && !lang.as_str().is_some_and(|s| !s.trim().is_empty() && crate::i18n::parse(s).is_some())
                {
                    bad.push(crate::t!("config.toml [ui] lang:只支持 zh 或 en", "config.toml [ui] lang: only zh or en").into());
                }
                if ui.get("menu").is_some_and(|v| !is_string_array(v)) {
                    bad.push(crate::t!("config.toml [ui] menu:应为字符串数组", "config.toml [ui] menu: expected an array of strings").into());
                }
                if ui.get("hide").is_some_and(|v| !is_string_array(v)) {
                    bad.push(crate::t!("config.toml [ui] hide:应为字符串数组", "config.toml [ui] hide: expected an array of strings").into());
                }
            }
        }
    }

    if let Some(ime) = t.get("ime") {
        match ime.as_table() {
            None => bad.push(crate::t!("config.toml [ime] 必须是表", "config.toml [ime]: expected a table").into()),
            Some(ime) if ime.get("auto").is_some_and(|v| !v.is_bool()) => {
                bad.push(crate::t!("config.toml [ime] auto:只能是 true 或 false", "config.toml [ime] auto: only true / false").into());
            }
            Some(_) => {}
        }
    }

    if let Some(ng) = t.get("new_group") {
        match ng.as_table() {
            None => bad.push(crate::t!("config.toml [new_group] 必须是表", "config.toml [new_group]: expected a table").into()),
            Some(ng) if ng.get("default_path").is_some_and(|v| !v.is_str()) => {
                bad.push(
                    crate::t!("config.toml [new_group] default_path:应写成 \"目录\"", "config.toml [new_group] default_path: write it as \"<dir>\"")
                        .into(),
                );
            }
            Some(_) => {}
        }
    }

    if let Some(sc) = t.get("scratch") {
        match sc.as_table() {
            None => bad.push(crate::t!("config.toml [scratch] 必须是表", "config.toml [scratch]: expected a table").into()),
            Some(sc) if sc.get("dir").is_some_and(|v| !v.is_str()) => {
                bad.push(crate::t!("config.toml [scratch] dir:应写成 \"目录\"", "config.toml [scratch] dir: write it as \"<dir>\"").into());
            }
            Some(_) => {}
        }
    }

    if let Some(be) = t.get("backend") {
        match be.as_table() {
            None => bad.push(crate::t!("config.toml [backend] 必须是表", "config.toml [backend]: expected a table").into()),
            Some(be) => {
                if let Some(kind) = be.get("kind") {
                    if !kind.is_str() {
                        bad.push(
                            crate::t!(
                                "config.toml [backend] kind:应为字符串(auto / tmux / rex / tern)",
                                "config.toml [backend] kind: expected a string (auto / tmux / rex / tern)"
                            )
                            .into(),
                        );
                    } else if let Err(unknown) = crate::backend::chosen_with(None, Some(text), None) {
                        bad.push(tr!(
                            "config.toml [backend] kind:没有后端「{unknown}」(可选 auto / tmux / rex / tern)",
                            "config.toml [backend] kind: unknown backend \"{unknown}\" (auto / tmux / rex / tern)"
                        ));
                    }
                }
            }
        }
    }

    if let Some(e) = login_problem_in(text) {
        bad.push(tr!("config.toml [login] 已忽略:{e}", "config.toml [login] is ignored: {e}"));
    }

    let router_err = router_problem_in(text);
    let router_reported_compact = router_err.as_deref().is_some_and(|e| e.contains("compact_at"));
    if let Some(e) = router_err {
        bad.push(e);
    }
    if let Some(router_val) = t.get("router")
        && let Ok(r) = router_val.clone().try_into::<Router>()
        && let Some(raw_tool) = r.tool()
    {
        let supported = match parsed_cfg.as_ref() {
            Some(cfg) => Some(router_tool_supported(cfg, raw_tool)),
            None => router_tool_supported_in_table(&t, raw_tool),
        };
        if supported == Some(false) {
            bad.push(tr!(
                "config.toml [router] tool:「{raw_tool}」不是支持的 router 工具(仅支持 claude / codex / agy)",
                "config.toml [router] tool: \"{raw_tool}\" is not a supported router tool (claude / codex / agy only)"
            ));
        }
    }

    if let Some(e) = idle_problem_in(text) {
        bad.push(tr!("config.toml [idle] 已忽略,不会自动停止:{e}", "config.toml [idle] is ignored, nothing is auto-stopped: {e}"));
    }

    if let Some(e) = context_problem_in(text)
        && (!router_reported_compact || !e.contains("compact_at"))
    {
        bad.push(e);
    }

    if let Some(ctx) = t.get("context")
        && let Err(e) = ctx.clone().try_into::<Context>()
    {
        bad.push(tr!("config.toml [context] 已忽略:{}", "config.toml [context] is ignored: {}", e.message().trim()));
    }

    if let Some(kv) = t.get("keys")
        && let Ok(keys) = kv.clone().try_into::<Keys>()
    {
        // Type errors in `[keys]` already fail `toml::from_str::<Config>` (`problem_in` / `parse_ro`),
        // so only value and same-key conflict checks belong here to avoid duplicate diagnostics.
        let tmux = crate::backend::of(crate::backend::Kind::Tmux);
        let check = |name: &str, raw: Option<&str>, default: &str, bad: &mut Vec<String>| -> Option<String> {
            let k = raw.unwrap_or(default).trim();
            if k.is_empty() {
                return None;
            }
            match tmux.hotkey_ok(k) {
                Ok(()) => Some(k.to_string()),
                Err(e) => {
                    bad.push(tr!("config.toml [keys] {name}:{e}", "config.toml [keys] {name}: {e}"));
                    None
                }
            }
        };
        let next_k = check("next", keys.next.as_deref(), NEXT_KEY, &mut bad);
        let ref_k = check("ref", keys.refer.as_deref(), REF_KEY, &mut bad);
        if let (Some(n), Some(r)) = (next_k, ref_k)
            && n == r
        {
            bad.push(tr!(
                "config.toml [keys] ref:{r} 与 next 相同,「插入引用」未绑定",
                "config.toml [keys] ref: {r} is the same as next; “insert a reference” isn't bound"
            ));
        }
    }

    if let Some(inbox) = t.get("inbox")
        && let Ok(inbox) = inbox.clone().try_into::<Inbox>()
    {
        // Type errors in `[inbox]` already fail `toml::from_str::<Config>` (`problem_in` / `parse_ro`);
        // validate event names strictly without trimming to match `inbox::wanted` exact comparison.
        for ev in &inbox.notify {
            if !matches!(ev.as_str(), "done" | "failed" | "exited" | "waiting" | "all") {
                bad.push(tr!(
                    "config.toml [inbox] notify:未知事件「{ev}」(可选 done / failed / exited / waiting / all)",
                    "config.toml [inbox] notify: unknown event \"{ev}\" (done / failed / exited / waiting / all)"
                ));
            }
        }
    }

    if let Some(cfg) = parsed_cfg {
        bad.extend(cfg.diagnostics);
    }

    bad
}

/// Full standalone validation across all 18 `config.toml` sections: whole-file TOML syntax,
/// `parse_ro` structural check, `[theme]` key validation, and [`validate_sections`].
pub fn validate_all(text: &str) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let table = match text.parse::<toml::Table>() {
        Ok(t) => t,
        Err(e) => {
            return vec![tr!(
                "config.toml 格式有误:{}",
                "config.toml is malformed: {}",
                e.message().trim()
            )];
        }
    };
    let mut bad = Vec::new();
    if let Err(e) = parse_ro(text) {
        bad.push(e);
    }
    if let Some(theme) = table.get("theme") {
        match theme.as_table() {
            None => bad.push(crate::t!("config.toml [theme]:只支持 name = \"主题名\"", "config.toml [theme]: only name = \"<theme>\"").into()),
            Some(th) => {
                for (k, v) in th {
                    if !matches!((k.as_str(), v), ("name", toml::Value::String(_))) {
                        bad.push(tr!(
                            "config.toml [theme] {k}:只支持 name = \"主题名\"",
                            "config.toml [theme] {k}: only name = \"<theme>\""
                        ));
                    }
                }
            }
        }
    }
    bad.extend(validate_sections(text));
    bad
}

impl Config {
    /// A registered account; none = None
    pub fn account(&self, kind: &str, name: &str) -> Option<&Account> {
        self.accounts.get(kind)?.get(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{names, tool};

    #[test]
    fn capability_errors_are_local_and_read_only_loading_distinguishes_absence() {
        let file = std::env::temp_dir().join(format!("aca-config-{}", paths::uuid4()));
        assert_eq!(read_config(&file).unwrap(), None);
        std::fs::write(&file, "[broken").unwrap();
        assert!(read_config(&file).is_err());
        std::fs::write(&file, "[skills]\n[mcps]\n").unwrap();
        assert_eq!(read_config(&file).unwrap(), Some(Config::default()));
        std::fs::write(
            &file,
            r#"
            [accounts.claude]
            work = "/work"
            [tools.custom]
            kind = "claude"
            [skills.bad]
            path = 1
            [skills.good]
            path = "~/source"
            [mcps.bad]
            command = "x"
            via = "invalid-secret"
            [mcps.bad_agents]
            command = "x"
            agents = ["foo:x:y"]
            [mcps.web]
            command = "web"
            agents = ["custom:work", "claude:*"]
            idle_minutes = 5
            [mcps.explicit]
            command = "x"
            scope = "shared"
            global = false
        "#,
        )
        .unwrap();
        let c = read_config(&file).unwrap().unwrap();
        assert_eq!(c.tools["custom"].kind, "claude");
        assert_eq!(c.accounts["claude"]["work"].home, "/work");
        assert_eq!(c.skills.len(), 1);
        assert!(!c.skills["good"].global);
        assert_eq!(c.mcps.len(), 2);
        assert_eq!(c.mcps["web"].idle_minutes, Some(5));
        assert_eq!((c.mcps["web"].global, c.mcps["web"].scope), (None, None));
        assert_eq!((c.mcps["explicit"].global, c.mcps["explicit"].scope), (Some(false), Some(Scope::Shared)));
        let problems = c.diagnostics.join(" ");
        assert!(problems.contains("[skills.bad]") && problems.contains("[mcps.bad]") && problems.contains("bad_agents"));
        assert!(!problems.contains("invalid-secret"));
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn router_settings_fall_back_per_field_and_keep_other_sections() {
        let r = parse("").router;
        assert_eq!((r.model(), r.effort(), r.idle()), ("sonnet", "high", Some(3600)));
        let r = parse("[router]\nmodel='haiku'\neffort='medium'\nidle='never'").router;
        assert_eq!((r.model(), r.effort(), r.idle()), ("haiku", "medium", None));
        let txt = "[router]\nmodel='opus'\neffort=10\nidle='3h'\n[tools.f]\nkind='claude'";
        let c = parse(txt);
        assert_eq!((c.router.model(), c.router.effort(), c.router.idle()), ("opus", "high", Some(10800)));
        assert_eq!(c.tools["f"].kind, "claude");
        assert!(router_problem_in(txt).unwrap().contains("effort"));
        for (key, value) in [("model", "[]"), ("effort", "'nope'"), ("idle", "'bad'")] {
            assert!(router_problem_in(&format!("[router]\n{key}={value}")).unwrap().contains(key));
        }
        assert!(router_problem_in("router=6").is_some());
        assert_eq!(router_problem_in("[router]\nidle='never'"), None);
        let agy_cfg = parse("[router]\ntool='agy'\nmodel='gemini-4-hydrogen-high'\neffort='high'").router;
        assert_eq!((agy_cfg.tool(), agy_cfg.raw_model(), agy_cfg.raw_effort()), (Some("agy"), Some("gemini-4-hydrogen-high"), Some("high")));
        assert!(router_problem_in("[router]\ntool='bad space'").unwrap().contains("tool"));
    }

    #[test]
    fn compact_at_is_a_percentage_where_0_turns_the_mark_off_and_a_mistake_uses_50() {
        let at = |text: &str| parse(&format!("[router]\n{text}\n")).router.compact_at();
        assert_eq!(
            (parse("").router.compact_at(), at("compact_at = 70"), at("compact_at = 0"), at("compact_at = \" 65% \"")),
            (50, 70, 0, 65)
        );
        for bad in ["compact_at = 101", "compact_at = -5", "compact_at = 0.5", "compact_at = \"half\"", "compact_at = true"] {
            assert_eq!(at(bad), 50, "{bad}");
            assert!(router_problem_in(&format!("[router]\n{bad}")).is_some_and(|e| e.contains("compact_at")), "{bad}");
            assert!(context_problem_in(&format!("[router]\n{bad}")).is_some_and(|e| e.contains("compact_at")), "{bad}");
        }
        // The rest of [router] is used as written
        let r = parse("[router]\nmodel = 'haiku'\ncompact_at = 'x'\n").router;
        assert_eq!((r.model(), r.compact_at()), ("haiku", 50));
        assert_eq!((router_problem_in("[router]\ncompact_at = 0"), context_problem_in("[router]\ncompact_at = 30")), (None, None));
        // A tool's context_window: tokens above 0; anything else is ignored and said, the rest of the file still counts
        let c = parse("[tools.claude]\ncontext_window = 400000\n[tools.ccx]\nkind = \"claude\"\ncontext_window = \"1m\"\n");
        assert_eq!(
            (c.tools["claude"].context_window(), c.tools["ccx"].context_window(), c.tools["ccx"].kind.as_str()),
            (Some(400000), None, "claude")
        );
        assert!(context_problem_in("[tools.ccx]\ncontext_window = \"1m\"\n").is_some_and(|e| e.contains("[tools.ccx] context_window")));
        assert!(context_problem_in("[tools.ccx]\ncontext_window = 0\n").is_some());
        assert_eq!(context_problem_in("[tools.claude]\ncontext_window = 1000000\n[tools.codex]\nargs = []\n"), None);
    }

    #[test]
    fn builtin_tools_exist_without_any_config_and_custom_ones_name_their_kind() {
        let c = parse("");
        assert_eq!(tool(&c, "claude").unwrap().kind, "claude");
        assert!(tool(&c, "ccx").is_none());
        let c = parse(
            "[accounts.claude]\nsub = \"~/.claude-subscription/\"\n[tools.claude]\naccount = \"sub\"\n\
             [tools.ccx]\nkind = \"claude\"\nargs = [\"--model\", \"opus\"]\n",
        );
        assert_eq!(tool(&c, "claude").unwrap().account, "sub");
        assert_eq!(
            tool(&c, "ccx").unwrap(),
            Tool { kind: "claude".into(), args: vec!["--model".into(), "opus".into()], ..Default::default() }
        );
        assert!(c.account("claude", "sub").unwrap().home.ends_with("/.claude-subscription"));
        assert!(c.account("claude", "nope").is_none());
        assert_eq!(names(&c), ["claude", "codex", "pi", "omp", "opencode", "agy", "shell", "ccx", "claude:sub"]);
        // A broken file doesn't blow up
        assert_eq!(parse("[accounts\nx"), Config::default());
    }

    #[test]
    fn own_keys_have_a_default_can_be_changed_or_turned_off_and_a_bad_one_is_not_bound() {
        assert_eq!(parse("").keys.next_key(), Ok(Some(NEXT_KEY.to_string())));
        assert_eq!(parse("[keys]\nnext = \"M-n\"\n").keys.next_key(), Ok(Some("M-n".to_string())));
        assert_eq!(parse("[keys]\nnext = \"\"\n").keys.next_key(), Ok(None));
        assert!(parse("[keys]\nnext = \"n\"\n").keys.next_key().is_err());
        assert!(parse("[keys]\nnext = \"C-q\"\n").keys.next_key().is_err());
        assert_eq!(parse("").keys.ref_key(), Ok(Some(REF_KEY.to_string())));
        assert_eq!(parse("[keys]\nref = \"F6\"\n").keys.ref_key(), Ok(Some("F6".to_string())));
        assert_eq!(parse("[keys]\nref = \"\"\n").keys.ref_key(), Ok(None));
        // After the prefix key a plain character is fine; it still has to be one key
        assert_eq!(parse("[keys]\nnext = \"prefix N\"\n").keys.next_key(), Ok(Some("prefix N".to_string())));
        assert!(parse("[keys]\nref = \"prefix \"\n").keys.ref_key().is_err());
        assert!(parse("[keys]\nref = \"prefix b c\"\n").keys.ref_key().is_err());
    }

    #[test]
    fn a_tool_that_names_no_builtin_kind_is_declared() {
        let c = parse(
            "[tools.aider]\nresume = [\"--session\", \"{conv}\"]\nbusy = ['Working\\.\\.\\.']\nenv = { A = \"1\" }\n\
             [tools.claude]\nenv = { B = \"2\" }\n",
        );
        let t = tool(&c, "aider").unwrap();
        assert_eq!((t.kind.as_str(), t.resume.len(), t.busy[0].as_str(), t.env["A"].as_str()), ("", 2, r"Working\.\.\.", "1"));
        // A built-in tool with other keys set still has itself as kind
        assert_eq!((tool(&c, "claude").unwrap().kind.as_str(), tool(&c, "claude").unwrap().env["B"].as_str()), ("claude", "2"));
        assert_eq!(names(&c), ["claude", "codex", "pi", "omp", "opencode", "agy", "shell", "aider"]);
    }

    #[test]
    fn an_account_is_a_directory_or_a_layer_in_the_harness_own_words() {
        let c = parse(
            "[accounts.codex]\ncorp = \"~/.corp-cx/\"\nlabs = { home = \"~/.labs\", args = [\"--profile\", \"labs\"] }\n\
             api = { env_file = \"~/k.env\", env = { OPENAI_BASE_URL = \"https://x\" } }\n",
        );
        let home = paths::expand("~");
        assert_eq!(c.account("codex", "corp").unwrap(), &Account { home: format!("{home}/.corp-cx"), ..Default::default() });
        let labs = c.account("codex", "labs").unwrap();
        assert_eq!(
            (labs.home.as_str(), labs.args.as_slice()),
            (format!("{home}/.labs").as_str(), ["--profile".to_string(), "labs".to_string()].as_slice())
        );
        // An account that keeps the directory: home is empty
        let api = c.account("codex", "api").unwrap();
        assert_eq!(
            (api.home.as_str(), api.env_file.as_str(), api.env["OPENAI_BASE_URL"].as_str()),
            ("", format!("{home}/k.env").as_str(), "https://x")
        );
        assert_eq!(names(&c), ["claude", "codex", "pi", "omp", "opencode", "agy", "shell", "codex:api", "codex:corp", "codex:labs"]);
    }

    #[test]
    fn login_lists_its_browsers_and_a_mistake_there_only_drops_that_section() {
        assert_eq!(parse("").login, Login::default());
        let c = parse(
            "[accounts.claude]\nsub = \"~/.cs\"\n[login]\nremote = \"no\"\n\
             browsers = [\"Firefox\", { name = \"Chrome 工作\", cmd = [\"google-chrome\", \"--profile-directory=Profile 1\"] }, { cmd = [\"~/bin/zen\", \"{url}\"] }]\n",
        );
        assert_eq!(c.login.remote, Remote::No);
        let b = &c.login.browsers;
        // A string: the App's name on Mac, a command elsewhere
        let firefox = if cfg!(target_os = "macos") { vec!["open", "-a", "Firefox"] } else { vec!["Firefox"] };
        assert_eq!((b[0].name.as_str(), b[0].cmd.iter().map(String::as_str).collect::<Vec<_>>()), ("Firefox", firefox));
        assert_eq!(b[1], Browser { name: "Chrome 工作".into(), cmd: vec!["google-chrome".into(), "--profile-directory=Profile 1".into()] });
        // No name: the command's file name; ~ expanded
        assert_eq!(b[2].name, "zen");
        assert!(b[2].cmd[0].ends_with("/bin/zen") && !b[2].cmd[0].starts_with('~'));
        // Shorthand as a path: the table also shows only the file name
        let b = parse("[login]\nbrowsers = [\"/opt/x/work-chrome\", \"/Applications/Arc.app\"]\n").login.browsers;
        assert_eq!((b[0].name.as_str(), b[1].name.as_str()), ("work-chrome", "Arc"));
        assert_eq!(parse("[login]\nremote = true\n").login.remote, Remote::Yes);
        assert_eq!(parse("[login]\nremote = \"auto\"\n").login.remote, Remote::Auto);
        // Written wrong: only [login] counts as unset, accounts are used as usual; it can say what's wrong
        let c = parse("[accounts.claude]\nsub = \"~/.cs\"\n[login]\nremote = \"maybe\"\nbrowsers = [\"Firefox\"]\n");
        assert!(c.account("claude", "sub").is_some() && c.login == Login::default());
        assert!(login_problem_in("[login]\nremote = \"maybe\"\n").is_some_and(|e| e.contains("auto / yes / no")));
        assert!(login_problem_in("[login]\nbrowsers = \"firefox\"\n").is_some());
        assert_eq!(login_problem_in("[login]\nremote = \"yes\"\n"), None);
        assert_eq!(login_problem_in("[ui]\nlang = \"zh\"\n"), None);
    }

    #[test]
    fn idle_stop_after_is_a_span_with_units_and_a_mistake_there_only_turns_it_off() {
        assert_eq!(parse("").idle.stop_after(), Ok(Some(3 * 86400)));
        assert_eq!(parse("[idle]\nstop_after = \"3h\"\n").idle.stop_after(), Ok(Some(3 * 3600)));
        assert_eq!(parse("[idle]\nstop_after = \" 1H30m \"\n").idle.stop_after(), Ok(Some(5400)));
        assert_eq!(parse("[idle]\nstop_after = \"\"\n").idle.stop_after(), Ok(None));
        assert_eq!(parse("[idle]\nstop_after = \"0m\"\n").idle.stop_after(), Ok(None));
        assert_eq!((span("2d"), span("45s"), span("90m")), (Some(172800), Some(45), Some(5400)));
        // Not accepted: a last number with no unit, other words, a unit with no number before it
        assert_eq!((span("3"), span("3h20"), span("3 小时"), span("h"), span("99999999999999999999d")), (None, None, None, None, None));
        // Written wrong: no auto-stop, it can say what's wrong; the rest is used as usual
        let c = parse("[accounts.claude]\nsub = \"~/.cs\"\n[idle]\nstop_after = 180\n");
        assert!(c.account("claude", "sub").is_some() && c.idle.stop_after().is_err());
        assert!(idle_problem_in("[idle]\nstop_after = 180\n").is_some_and(|e| e.contains("\"3h\"")));
        assert!(idle_problem_in("[idle]\nstop_after = \"3 hours\"\n").is_some_and(|e| e.contains("3 hours")));
        assert!(idle_problem_in("idle = 3\n").is_some());
        assert_eq!(idle_problem_in("[idle]\nstop_after = \"3h\"\n"), None);
        assert_eq!(idle_problem_in("[keys]\nnext = \"\"\n"), None);
    }

    #[test]
    fn history_uses_the_legacy_duration_only_when_unset() {
        assert_eq!(parse("idle = 3").idle.stop_after(), Ok(None));
        assert_eq!(parse("idle = 3").idle.history_after(), Ok(None));
        let idle = |text: &str| parse(&format!("[idle]\n{text}\n")).idle;
        assert_eq!(idle("").history_after(), Ok(Some(5 * 86400)));
        assert_eq!(idle("remove_after = '2d'").history_after(), Ok(Some(2 * 86400)));
        assert_eq!(idle("remove_after = 'never'").history_after(), Ok(None));
        assert_eq!(idle("history_after = '4d'\nremove_after = 'never'").history_after(), Ok(Some(4 * 86400)));
        for off in ["never", "", "0"] {
            let i = idle(&format!("stop_after = '{off}'\nhistory_after = '{off}'\nremove_after = '1h'"));
            assert_eq!((i.stop_after(), i.history_after()), (Ok(None), Ok(None)));
        }
        assert!(idle("history_after = 'oops'").problem().unwrap().contains("history_after"));
        assert!(idle("history_after = '1h'\nremove_after = 3").problem().unwrap().contains("remove_after"));
    }

    #[test]
    fn never_turns_either_one_off_and_remove_after_reads_like_stop_after() {
        let idle = |text: &str| parse(&format!("[idle]\n{text}\n")).idle;
        assert_eq!(idle("stop_after = \"never\"").stop_after(), Ok(None));
        assert_eq!(idle("stop_after = \" Never \"").stop_after(), Ok(None));
        assert_eq!(idle("remove_after = \"never\"").remove_after(), Ok(None));
        assert_eq!(idle("").remove_after(), Ok(None));
        assert_eq!(idle("remove_after = \"30d\"").remove_after(), Ok(Some(30 * 86400)));
        assert_eq!(idle_problem_in("[idle]\nstop_after = \"never\"\nremove_after = \"never\"\n"), None);
        // It can say which of the two is wrong; the other is used as usual
        let i = idle("stop_after = \"1d\"\nremove_after = \"一个月\"");
        assert_eq!(i.stop_after(), Ok(Some(86400)));
        assert!(i.remove_after().is_err());
        assert!(idle_problem_in("[idle]\nremove_after = 30\n").is_some_and(|e| e.contains("remove_after") && e.contains("\"30d\"")));
        assert!(idle_problem_in("[idle]\nremove_after = \"一个月\"\n").is_some_and(|e| e.contains("never")));
    }

    #[test]
    fn context_section_parses_cleanly_and_is_lenient_when_malformed() {
        let def = parse("").context;
        assert_eq!(def, Context::default());
        assert!(def.enabled && def.presets.is_empty() && def.tern.is_none());

        let parsed = parse(
            r#"
            [context]
            tools = ["codex"]
            presets = ["mermaid"]
            tern = "Use tern open"
            tmux = ""
            extra = "Always brief"
            "#,
        )
        .context;
        assert_eq!(parsed.tools, ["codex"]);
        assert_eq!(parsed.presets, ["mermaid"]);
        assert_eq!(parsed.tern.as_deref(), Some("Use tern open"));
        assert_eq!(parsed.tmux.as_deref(), Some(""));
        assert_eq!(parsed.extra, "Always brief");
        assert_eq!(parse("context = 123\n").context, Context::default());
    }

    #[test]
    fn lossless_toml_set_value_preserves_indent_and_trailing_comment() {
        let cfg = "# header\n[new_group]\n  default_path = \"~/code\"  # keep # hash\n[other]\ndefault_path = \"~/stay\"\n";
        let out = edit::set_value(cfg, &["new_group"], "default_path", &toml::Value::String("~/work".into())).unwrap();
        assert_eq!(
            out,
            "# header\n[new_group]\n  default_path = \"~/work\"  # keep # hash\n[other]\ndefault_path = \"~/stay\"\n"
        );
        // `#` inside a quoted string is not treated as a trailing comment.
        let quoted = "[tools.claude]\nargs = [\"#flag\"]\n";
        let out = edit::set_value(quoted, &["tools", "claude"], "args", &toml::Value::Array(vec!["--fast".into()])).unwrap();
        assert_eq!(out, "[tools.claude]\nargs = [\"--fast\"]\n");
    }

    #[test]
    fn lossless_toml_set_value_quoted_dotted_table_header() {
        let cfg = "[tools.\"a.b\"]\nkind = \"claude\" # tool\n";
        let out = edit::set_value(cfg, &["tools", "a.b"], "kind", &toml::Value::String("codex".into())).unwrap();
        assert_eq!(out, "[tools.\"a.b\"]\nkind = \"codex\" # tool\n");
        let parsed: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(parsed["tools"]["a.b"]["kind"].as_str(), Some("codex"));
        assert!(parsed["tools"].as_table().unwrap().get("a").is_none());
    }

    #[test]
    fn lossless_toml_set_value_skips_multiline_string_fake_key() {
        let cfg = "[context]\nextra = \"\"\"\nenabled = true\n\"\"\"\nenabled = false # real\n";
        let out = edit::set_value(cfg, &["context"], "enabled", &toml::Value::Boolean(true)).unwrap();
        assert_eq!(out, "[context]\nextra = \"\"\"\nenabled = true\n\"\"\"\nenabled = true # real\n");
        let parsed = parse(&out).context;
        assert!(parsed.enabled);
        assert_eq!(parsed.extra, "enabled = true\n");
    }

    #[test]
    fn lossless_toml_set_value_handles_comment_triple_quote_and_bracket_in_multiline() {
        let cfg = "[context]\n# \"\"\" not a multiline opener\nextra = \"\"\"\n[aca environment: tern]\n\"\"\"\nenabled = false\n";
        let out = edit::set_value(cfg, &["context"], "enabled", &toml::Value::Boolean(true)).unwrap();
        assert_eq!(
            out,
            "[context]\n# \"\"\" not a multiline opener\nextra = \"\"\"\n[aca environment: tern]\n\"\"\"\nenabled = true\n"
        );
        // Single-line literal with trailing `# """` comment stays editable and keeps comment.
        let single = "[context]\nextra = \"hi\" # \"\"\"\n";
        let out = edit::set_value(single, &["context"], "extra", &toml::Value::String("bye".into())).unwrap();
        assert_eq!(out, "[context]\nextra = \"bye\" # \"\"\"\n");
    }

    #[test]
    fn lossless_toml_set_value_refuses_multiline_value_fail_closed() {
        let ml_str = "[context]\nextra = \"\"\"hello\n# \"\"\"\n";
        assert!(matches!(
            edit::set_value(ml_str, &["context"], "extra", &toml::Value::String("single".into())),
            Err(edit::EditError::Unsupported(_))
        ));
        let ml_lit = "[context]\nextra = '''\nline1\n'''\n";
        assert!(matches!(
            edit::set_value(ml_lit, &["context"], "extra", &toml::Value::String("single".into())),
            Err(edit::EditError::Unsupported(_))
        ));
        let ml_arr = "[ui]\nmenu = [\n  \"claude\",\n]\n";
        assert!(matches!(
            edit::set_value(ml_arr, &["ui"], "menu", &toml::Value::Array(vec!["codex".into()])),
            Err(edit::EditError::Unsupported(_))
        ));
    }

    #[test]
    fn lossless_toml_set_value_refuses_dotted_key_and_inline_table_field() {
        assert!(matches!(
            edit::set_value("ime.auto = true\n", &["ime"], "auto", &toml::Value::Boolean(false)),
            Err(edit::EditError::Unsupported(_))
        ));
        assert!(matches!(
            edit::set_value("ime = { auto = true }\n", &["ime"], "auto", &toml::Value::Boolean(false)),
            Err(edit::EditError::Unsupported(_))
        ));
        assert!(matches!(
            edit::set_value("[a]\nb.c = 1\n", &["a"], "b", &toml::Value::Integer(2)),
            Err(edit::EditError::Unsupported(_))
        ));
    }

    #[test]
    fn lossless_toml_set_value_refuses_malformed_input() {
        assert!(matches!(
            edit::set_value("[ime\nbroken", &["ime"], "auto", &toml::Value::Boolean(false)),
            Err(edit::EditError::Malformed(_))
        ));
    }

    #[test]
    fn lossless_toml_unset_value_removes_key_and_is_idempotent() {
        let cfg = "[idle] # keep header comment\nstop_after = \"3h\" # bye\nhistory_after = \"5d\"\n";
        let out = edit::unset_value(cfg, &["idle"], "stop_after").unwrap();
        assert_eq!(out, "[idle] # keep header comment\nhistory_after = \"5d\"\n");
        // Removing the last key leaves the commented header intact and passes round-trip.
        let out2 = edit::unset_value(&out, &["idle"], "history_after").unwrap();
        assert_eq!(out2, "[idle] # keep header comment\n");
        // Unsetting a missing key is a no-op.
        assert_eq!(edit::unset_value(&out2, &["idle"], "history_after").unwrap(), out2);
        assert_eq!(edit::unset_value("", &["idle"], "stop_after").unwrap(), "");
    }

    #[test]
    fn lossless_toml_unset_value_refuses_multiline_dotted_and_inline() {
        assert!(matches!(
            edit::unset_value("[context]\nextra = \"\"\"\nline\n\"\"\"\n", &["context"], "extra"),
            Err(edit::EditError::Unsupported(_))
        ));
        assert!(matches!(
            edit::unset_value("ime.auto = false\n", &["ime"], "auto"),
            Err(edit::EditError::Unsupported(_))
        ));
        assert!(matches!(
            edit::unset_value("ime = { auto = false }\n", &["ime"], "auto"),
            Err(edit::EditError::Unsupported(_))
        ));
    }

    #[test]
    fn lossless_toml_section_line_ignores_multiline_fake_header_and_matches_quoted() {
        let cfg = "[context]\nextra = \"\"\"\n[ui]\n\"\"\"\nraw = '''\n[ui]\n'''\n[ ui ] # real\nlang = \"en\"\n[tools.\"a.b\"]\nkind = \"claude\"\n";
        assert_eq!(edit::section_line(cfg, &["ui"]), Some(8));
        assert_eq!(edit::section_line(cfg, &["tools", "a.b"]), Some(10));
        assert_eq!(edit::section_line(cfg, &["missing"]), None);
    }

    #[test]
    fn lossless_toml_open_at_line_implicit_parent_skips_multiline_and_comments() {
        let cfg = "[context]\nextra = \"\"\"\n[tools.fake]\ntools.fake = 1\n\"\"\"\n# [tools.comment]\n[tools.codex]\nhook_trust = \"bypass\"\n";
        assert_eq!(edit::section_line(cfg, &["tools"]), None);
        assert_eq!(edit::open_at_line(cfg, &["tools"]), Some(7));
        let single_quoted = "[context]\nraw = '''\n[tools.\"fake.sub\"]\n'''\n[tools.\"real.sub\"]\nkind = \"claude\"\n";
        assert_eq!(edit::open_at_line(single_quoted, &["tools"]), Some(5));
        let dotted_top = "extra = \"\"\"\nui.lang = \"en\"\n\"\"\"\nui.lang = \"zh\"\n";
        assert_eq!(edit::open_at_line(dotted_top, &["ui"]), Some(4));
        let dotted_nested = "[context]\nextra = \"\"\"\nui.lang = \"en\"\n\"\"\"\nui.lang = \"zh\"\n";
        assert_eq!(edit::open_at_line(dotted_nested, &["ui"]), None);
        assert_eq!(edit::open_at_line(dotted_nested, &["context", "ui"]), Some(5));
    }

    #[test]
    fn lossless_toml_parse_section_path_handles_bare_quoted_and_rejects_bad() {
        assert_eq!(edit::parse_section_path("ui"), Some(vec!["ui".into()]));
        assert_eq!(edit::parse_section_path(" tools . \"a.b\" "), Some(vec!["tools".into(), "a.b".into()]));
        assert_eq!(edit::parse_section_path("tools.'a.b'"), Some(vec!["tools".into(), "a.b".into()]));
        assert_eq!(edit::parse_section_path(""), None);
        assert_eq!(edit::parse_section_path("tools..x"), None);
        assert_eq!(edit::parse_section_path(".tools"), None);
        assert_eq!(edit::parse_section_path("tools."), None);
        assert_eq!(edit::parse_section_path("tools.\"unterminated"), None);
    }

    #[test]
    fn lossless_toml_read_strict_and_write_config_preserve_permissions_and_reject_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aca-edit-{}", paths::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        // Missing file reads as empty and creates with 0600.
        assert_eq!(edit::read_strict(&file).unwrap(), "");
        edit::write_config(&file, "[ui]\nlang = \"en\"\n").unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        // Existing file keeps its permissions on rewrite.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(edit::edit_file(&file, |t| edit::set_value(t, &["ui"], "lang", &toml::Value::String("zh".into()))).unwrap());
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(edit::read_strict(&file).unwrap(), "[ui]\nlang = \"zh\"\n");
        // Non-NotFound read error (directory) fails closed without touching the directory.
        let as_dir = dir.join("not-a-file");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert!(matches!(edit::read_strict(&as_dir), Err(edit::EditError::Io(_))));
        assert!(matches!(
            edit::edit_file(&as_dir, |t| edit::set_value(t, &["ui"], "lang", &toml::Value::String("zh".into()))),
            Err(edit::EditError::Io(_))
        ));
        assert!(as_dir.is_dir());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lossless_toml_symlinks_preserve_valid_target_and_reject_dangling() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("aca-edit-sym-{}", paths::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Valid symlink: symlink stays intact, target content updates, target permissions stay preserved.
        let actual = dir.join("actual.toml");
        std::fs::write(&actual, "[ime]\nauto = true\n").unwrap();
        std::fs::set_permissions(&actual, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.join("config.toml");
        symlink(&actual, &link).unwrap();
        assert!(edit::edit_file(&link, |t| edit::set_value(t, &["ime"], "auto", &toml::Value::Boolean(false))).unwrap());
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_link(&link).unwrap(), actual);
        assert_eq!(std::fs::read_to_string(&actual).unwrap(), "[ime]\nauto = false\n");
        assert_eq!(std::fs::metadata(&actual).unwrap().permissions().mode() & 0o777, 0o640);
        // Dangling symlink: read_strict / write_config / edit_file all fail closed, link stays intact.
        let missing = dir.join("missing.toml");
        let dangling = dir.join("dangling.toml");
        symlink(&missing, &dangling).unwrap();
        assert!(matches!(edit::read_strict(&dangling), Err(edit::EditError::Io(_))));
        assert!(matches!(edit::write_config(&dangling, "[ime]\nauto = false\n"), Err(edit::EditError::Io(_))));
        assert!(matches!(
            edit::edit_file(&dangling, |t| edit::set_value(t, &["ime"], "auto", &toml::Value::Boolean(false))),
            Err(edit::EditError::Io(_))
        ));
        assert!(std::fs::symlink_metadata(&dangling).unwrap().file_type().is_symlink());
        assert!(!missing.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lossless_toml_duplicate_headers_and_keys_fail_closed_as_unsupported() {
        let dup_key = "[ime]\nauto=true\nauto=false\n";
        let dup_hdr = "[ime]\n[ime]\nauto=true\n";
        let dup_inline = "ime={auto=true,auto=false}\n";
        let dup_bom = "\u{feff}# comment\n[ime]\nauto=true\nauto=false\n";
        for input in [dup_key, dup_hdr, dup_inline, dup_bom] {
            let err_set = edit::set_value(input, &["ime"], "auto", &toml::Value::Boolean(false)).unwrap_err();
            assert!(matches!(err_set, edit::EditError::Unsupported(_)) && err_set.to_string().contains(" e "), "{input:?} -> {err_set:?}");
            let err_unset = edit::unset_value(input, &["ime"], "auto").unwrap_err();
            assert!(matches!(err_unset, edit::EditError::Unsupported(_)) && err_unset.to_string().contains(" e "), "{input:?} -> {err_unset:?}");
        }
        // Valid UTF-8 BOM file is located at line 1 and edited/unset while preserving the BOM.
        let valid_bom = "\u{feff}[ime]\nauto=true\n";
        assert!(validate_all(valid_bom).is_empty());
        assert_eq!(edit::section_line(valid_bom, &["ime"]), Some(1));
        assert_eq!(edit::set_value(valid_bom, &["ime"], "auto", &toml::Value::Boolean(false)).unwrap(), "\u{feff}[ime]\nauto = false\n");
        assert_eq!(edit::unset_value(valid_bom, &["ime"], "auto").unwrap(), "\u{feff}[ime]\n");
        // Valid repeated sub-tables under distinct `[[array]]` elements must NOT block edits to unrelated sections.
        let arr_sub = "[[login.browsers]]\ncmd=['a']\n[login.browsers.meta]\nx=1\n[[login.browsers]]\ncmd=['b']\n[login.browsers.meta]\nx=2\n[ime]\nauto=true\n";
        assert!(validate_all(arr_sub).is_empty());
        assert_eq!(edit::section_line(arr_sub, &["ime"]), Some(9));
        let arr_set = edit::set_value(arr_sub, &["ime"], "auto", &toml::Value::Boolean(false)).unwrap();
        assert_eq!(arr_set, arr_sub.replace("auto=true", "auto = false"));
        let arr_unset = edit::unset_value(arr_sub, &["ime"], "auto").unwrap();
        assert_eq!(arr_unset, arr_sub.replace("auto=true\n", ""));
        // Genuine syntax errors remain Malformed.
        assert!(matches!(
            edit::set_value("[ime\nbroken", &["ime"], "auto", &toml::Value::Boolean(false)),
            Err(edit::EditError::Malformed(_))
        ));
        assert!(matches!(edit::unset_value("[ime]\nauto = \n", &["ime"], "auto"), Err(edit::EditError::Malformed(_))));
        // On disk, duplicate definitions leave the file untouched.
        let dir = std::env::temp_dir().join(format!("aca-edit-dup-{}", paths::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        std::fs::write(&file, dup_key).unwrap();
        assert!(matches!(
            edit::edit_file(&file, |t| edit::set_value(t, &["ime"], "auto", &toml::Value::Boolean(false))),
            Err(edit::EditError::Unsupported(_))
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), dup_key);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lossless_toml_escaped_quoted_headers_and_crlf_untouched_bytes() {
        // TOML 1.1 `\xHH` escaped quoted headers decode identically to the TOML parser.
        let escaped_sub = "# hi\n[\"\\x74ools\".\"a.b\"]\nkind = \"claude\"\n";
        assert_eq!(edit::open_at_line(escaped_sub, &["tools"]), Some(2));
        assert_eq!(edit::section_line(escaped_sub, &["tools", "a.b"]), Some(2));
        let escaped_ui = "# hi\n[\"\\x75i\"]\nlang = \"en\"\n";
        assert_eq!(edit::section_line(escaped_ui, &["ui"]), Some(2));
        // Multiline strings with escaped headers are still skipped.
        let in_ml = "[context]\nextra = \"\"\"\n[\"\\x74ools\".\"a.b\"]\n\"\"\"\n[\"\\x74ools\".\"c.d\"]\nkind = \"codex\"\n";
        assert_eq!(edit::open_at_line(in_ml, &["tools"]), Some(5));
        // CRLF and missing trailing newline in untouched bytes are preserved verbatim.
        let crlf = "[tools.claude]\r\nargs = [\"a\"] # keep\r\n[other]\r\nflag=true";
        let set_out = edit::set_value(crlf, &["tools", "claude"], "args", &toml::Value::Array(vec!["b".into()])).unwrap();
        assert_eq!(set_out, "[tools.claude]\r\nargs = [\"b\"] # keep\r\n[other]\r\nflag=true");
        let unset_out = edit::unset_value(crlf, &["tools", "claude"], "args").unwrap();
        assert_eq!(unset_out, "[tools.claude]\r\n[other]\r\nflag=true");
        // Final-line insert/append/unset preserve LF vs CRLF and presence/absence of trailing newline.
        let b = toml::Value::Boolean(false);
        assert_eq!(edit::set_value("[ime]", &["ime"], "auto", &b).unwrap(), "[ime]\nauto = false");
        assert_eq!(edit::set_value("[ime]\n", &["ime"], "auto", &b).unwrap(), "[ime]\nauto = false\n");
        assert_eq!(edit::set_value("[ime]\r\n", &["ime"], "auto", &b).unwrap(), "[ime]\r\nauto = false\r\n");
        assert_eq!(edit::set_value("[other]\r\n[ime]", &["ime"], "auto", &b).unwrap(), "[other]\r\n[ime]\r\nauto = false");
        assert_eq!(
            edit::set_value("[other]\r\nflag=true", &["ime"], "auto", &b).unwrap(),
            "[other]\r\nflag=true\r\n\r\n[ime]\r\nauto = false"
        );
        assert_eq!(
            edit::set_value("[other]\r\nflag=true\r\n", &["ime"], "auto", &b).unwrap(),
            "[other]\r\nflag=true\r\n\r\n[ime]\r\nauto = false\r\n"
        );
        assert_eq!(edit::set_value("[other]\nflag=true", &["ime"], "auto", &b).unwrap(), "[other]\nflag=true\n\n[ime]\nauto = false");
        assert_eq!(edit::set_value("[other]\nflag=true\n", &["ime"], "auto", &b).unwrap(), "[other]\nflag=true\n\n[ime]\nauto = false\n");
        assert_eq!(edit::unset_value("[ime]\r\nauto=true", &["ime"], "auto").unwrap(), "[ime]");
        assert_eq!(edit::unset_value("[ime]\r\nauto=true\r\n", &["ime"], "auto").unwrap(), "[ime]\r\n");
        assert_eq!(edit::unset_value("[ime]\nauto=true", &["ime"], "auto").unwrap(), "[ime]");
        assert_eq!(edit::unset_value("[ime]\nauto=true\n", &["ime"], "auto").unwrap(), "[ime]\n");
    }

    #[test]
    fn validate_all_reports_malformed_and_parse_ro_errors() {
        let errs = validate_all("[broken\n");
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("config.toml"), "{errs:?}");
        let errs = validate_all("[trust]\nfolder = \"yes\"\n");
        assert!(!errs.is_empty(), "parse_ro structural error must be reported");
    }

    #[test]
    fn validate_all_checks_theme_ui_and_context_sections() {
        let errs = validate_all("[theme]\nname = 1\nextra = \"x\"\n[ui]\nlang = \"\"\nmenu = \"bad\"\nhide = [1]\n[context]\nenabled = \"yes\"\n");
        assert!(errs.iter().any(|e| e.contains("[theme] name")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("[theme] extra")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("[ui] lang")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("[ui] menu")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("[ui] hide")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("[context]")), "{errs:?}");
        // TUI validate_sections intentionally skips [theme] to avoid duplicating theme::problems().
        let sec = validate_sections("[theme]\nname = 1\n");
        assert!(sec.is_empty(), "{sec:?}");
        assert!(!validate_sections("[ui]\nlang = \"fr\"\n").is_empty());
        assert!(validate_sections("[ui]\nlang = \"zh_CN\"\nmenu = [\"claude\"]\nhide = []\n").is_empty());
    }

    #[test]
    fn validate_all_checks_backend_ime_paths_login_idle_and_inbox() {
        let errs = validate_all(
            "[backend]\nkind = \"zellij\"\n[ime]\nauto = \"no\"\n[new_group]\ndefault_path = 1\n\
             [scratch]\ndir = 2\n[login]\nremote = \"maybe\"\n[idle]\nstop_after = \"soon\"\n\
             [inbox]\nnotify = [\"done\", \"bogus\"]\n",
        );
        for needle in ["[backend]", "[ime]", "[new_group]", "[scratch]", "[login]", "[idle]", "[inbox]"] {
            assert!(errs.iter().any(|e| e.contains(needle)), "missing {needle} in {errs:?}");
        }
        assert!(validate_all("[backend]\nkind = 1\n").iter().any(|e| e.contains("[backend]")));
        assert!(validate_all("[backend]\nkind = \"auto\"\n[inbox]\nnotify = [\"done\", \"failed\", \"exited\", \"waiting\", \"all\"]\n").is_empty());
    }

    #[test]
    fn validate_all_checks_router_tool_kind_and_dedupes_compact_at() {
        let errs = validate_all("[router]\ntool = \"shell\"\ncompact_at = 200\n");
        assert!(errs.iter().any(|e| e.contains("[router] tool")), "{errs:?}");
        assert_eq!(errs.iter().filter(|e| e.contains("compact_at")).count(), 1, "{errs:?}");
        let custom_bad = "[tools.mytool]\nkind = \"pi\"\n[router]\ntool = \"mytool\"\n";
        assert!(validate_all(custom_bad).iter().any(|e| e.contains("[router] tool")));
        let custom_ok = "[tools.ccx]\nkind = \"claude\"\n[router]\ntool = \"ccx:work\"\n";
        assert!(validate_all(custom_ok).is_empty());
        let cw_bad = "[tools.ccx]\nkind = \"claude\"\ncontext_window = 0\n";
        assert!(validate_all(cw_bad).iter().any(|e| e.contains("context_window")));
    }

    #[test]
    fn validate_all_checks_keys_hotkey_and_same_key_conflict() {
        let bad_key = validate_all("[keys]\nnext = \"n\"\nref = \"C-q\"\n");
        assert!(bad_key.iter().any(|e| e.contains("[keys] next")), "{bad_key:?}");
        assert!(bad_key.iter().any(|e| e.contains("[keys] ref")), "{bad_key:?}");
        // Same key as default next ("C-M-n") triggers conflict.
        let dup_default = validate_all("[keys]\nref = \"C-M-n\"\n");
        assert!(dup_default.iter().any(|e| e.contains("[keys] ref") && e.contains("C-M-n")), "{dup_default:?}");
        // Explicit identical keys trigger conflict.
        let dup_explicit = validate_all("[keys]\nnext = \"M-k\"\nref = \"M-k\"\n");
        assert!(dup_explicit.iter().any(|e| e.contains("[keys] ref") && e.contains("M-k")), "{dup_explicit:?}");
        // Unbinding both with "" is valid and conflict-free.
        assert!(validate_all("[keys]\nnext = \"\"\nref = \"\"\n").is_empty());
    }

    #[test]
    fn validate_all_includes_capability_diagnostics_and_accepts_full_valid_config() {
        let bad_cap = validate_all("[skills.bad]\npath = \"\"\n[mcps.bad]\ncommand = \"x\"\nvia = \"secret-token\"\n");
        assert!(bad_cap.iter().any(|e| e.contains("[skills.bad]")), "{bad_cap:?}");
        assert!(bad_cap.iter().any(|e| e.contains("[mcps.bad]")), "{bad_cap:?}");
        assert!(!bad_cap.join(" ").contains("secret-token"));

        let full_ok = r#"
[theme]
name = "latte"
[ui]
lang = "en"
menu = ["claude", "codex"]
hide = []
[ime]
auto = false
[new_group]
default_path = "~/code"
[scratch]
dir = "~/scratch"
[backend]
kind = "auto"
[trust]
folder = true
[idle]
stop_after = "3h"
history_after = "5d"
[router]
tool = "claude"
model = "sonnet"
effort = "high"
idle = "1h"
compact_at = 50
[inbox]
notify = ["done", "failed"]
[keys]
next = "C-M-n"
ref = "prefix b"
[login]
remote = "auto"
browsers = ["Firefox"]
[context]
enabled = true
tools = ["codex"]
presets = ["mermaid"]
tern = ""
extra = "brief"
[accounts.claude]
work = "~/.claude-work"
[tools.claude]
mod = true
[sandbox.work]
ssh = "work"
[skills.good]
path = "~/skills/good"
[mcps.web]
command = "web"
"#;
        assert!(validate_all(full_ok).is_empty(), "{:?}", validate_all(full_ok));
    }

    #[test]
    fn validate_all_strict_inbox_whitespace_no_false_router_and_no_dup_sync_failed() {
        // `inbox::wanted` compares notify entries verbatim without trimming: `" done "` must be rejected.
        let ws_notify = "[inbox]\nnotify = [\" done \"]\n";
        assert!(validate_sections(ws_notify).iter().any(|e| e.contains("[inbox] notify")));
        assert!(validate_all(ws_notify).iter().any(|e| e.contains("[inbox] notify")));

        // An unrelated strict error (`[trust] folder = 1`) fails `parse_ro`, yet `[tools.alt] kind = "codex"`
        // with `[router] tool = "alt"` must NOT trigger a false-positive unsupported router tool diagnostic.
        let unrelated = "[trust]\nfolder = 1\n[tools.alt]\nkind = \"codex\"\n[router]\ntool = \"alt\"\n";
        assert!(!validate_sections(unrelated).iter().any(|e| e.contains("[router] tool")), "{:?}", validate_sections(unrelated));
        assert!(!validate_all(unrelated).iter().any(|e| e.contains("[router] tool")), "{:?}", validate_all(unrelated));

        // Strict type errors in `[keys]` or `[inbox]` are reported once by `problem_in`/`parse_ro`,
        // never duplicated by `validate_sections`.
        for bad in ["[keys]\nnext = 4\n", "[inbox]\nnotify = 1\n", "[inbox]\nnotify = [1]\n"] {
            assert!(problem_in(bad).is_some(), "{bad}");
            assert!(validate_sections(bad).is_empty(), "{bad}: {:?}", validate_sections(bad));
            assert_eq!(validate_all(bad).len(), 1, "{bad}: {:?}", validate_all(bad));
        }
    }
}
