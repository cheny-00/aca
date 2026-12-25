# Configuration

English | [简体中文](configuration.zh-CN.md)

What you can set in aca's configuration file, and where each part is explained.

Everything is optional. aca works with no configuration file at all.

Settings live in `~/.config/aca/config.toml`. aca reads changes as needed. A Claude router picks up its model and effort at the start of its next shift. If the
file is not valid TOML, aca says so and carries on as if it were empty. You rarely need to edit it by
hand: the settings page (`Ctrl+S`) changes most things and writes this file for you, and `e` on that page
opens the file in your editor.

An example with the settings people change most:

```toml
[tools.claude]
account = "work"                          # the account `aca new claude` uses when you don't name one
args = ["--model", "opus"]                # arguments added every time it starts (also p on the accounts page)

[tools.codex]
hook_trust = "bypass"                     # don't ask "Hooks need review" (see Getting started)

[trust]
folder = true                             # answer "do you trust this folder?" for you

[idle]
stop_after = "3h"                         # while the interface is open, stop ordinary sessions idle this long (they
                                          # resume their conversation with ⏎); idle agents still use CPU
history_after = "5d"                      # move stopped sessions to History after this long (default: 5d; "never"
                                          # disables; accepts the legacy remove_after key). Pinned sessions, ones
                                          # with a note, and ones with open dispatched workers stay in the main list

[router]                                  # Claude project routers and the desk; defaults shown
model = "sonnet"
effort = "high"                           # low, medium, high, xhigh or max
idle = "1h"                               # "never" turns off idle shift changes
compact_at = 50                           # a session whose context is this full (percent of its window) is marked
                                          # "needs compacting" in aca ls / show; routers compact it before handing
                                          # it new work. 0 = never marked

[keys]
next = "M-n"                              # Alt+N instead of Ctrl+Alt+N for "next session waiting for you"

[login]
browsers = ["Firefox", "Safari"]          # the browsers offered for a login link (default: the ones installed)

[ui]
lang = "en"                               # "en" or "zh"
menu = ["work", "personal"]               # who comes first in the menu that n opens

[tools.aider]                             # another agent, declared without writing code
resume = ["--session", "{conv}"]
busy = ['Working\.\.\.']
```

Set `idle = "never"` under `[router]` to keep an idle Claude router running. Starting it manually after a stop still opens a new conversation. A router waiting for an answer or with someone attached stays up. An invalid router setting falls back to its default and is flagged on the settings page.

`aca ls` and `aca show` say how full each Claude and Codex session's context is ("context 62%"). Codex reports its window itself. For Claude, aca follows Claude Code's own rule: the window listed for the model in the catalog Claude Code keeps in the account's config directory. Where that isn't found, only the tokens are shown ("context 674k") and no session is marked; set `context_window = <tokens>` under that tool's `[tools.<name>]` to count against a window of your own. A `compact_at` or `context_window` written wrong is said on the command line, and the default is used.

Every section, and where to read more:

| Section | What it is for | More |
|---|---|---|
| `[accounts.claude]` `[accounts.codex]` | Extra accounts | [Accounts](accounts.md) |
| `[tools.<name>]` | Defaults for the built-in Claude, Codex and shell (account, arguments, environment, a wrapper command); variants you name yourself; other agents declared without writing code | `aca help config` |
| `[trust]` | Answer "do you trust this folder?" for you | [Getting started](onboarding.md#two-questions-you-will-be-asked-the-first-time) |
| `[idle]` | Stop sessions that have been idle for a while | `aca help stop` |
| `[context]` | Inject backend-aware `SessionStart` context into Codex and Claude Code | [Backend SessionStart context](#backend-sessionstart-context) |
| `[router]` | Model and effort at the start of each Claude router shift. The interface and incoming messages check its own idle limit. How full a session's context has to be before routers compact it ahead of new work | [Router shifts](many-sessions.md#let-one-session-dispatch-for-you) |
| `[inbox]` | What a session that was handed work tells the session that handed it over: done, failed, and so on | `aca help msg` |
| `[keys]` | The key aca binds in tmux to go to the next session waiting for you | [Keys](keys.md) |
| `[login]` | Which browsers a login link can open in; logging in on another device when you are on SSH | `aca help config` |
| `[ui]` | Language; order of the `n` menu, and entries hidden from it | `aca help config` |
| `[sandbox.<name>]` | A cage reached over ssh, with directories of this Mac mounted at the same path; an account bound to it starts only inside | [Accounts](accounts.md#an-account-kept-in-a-sandbox) |
| `[skills.<name>]` | A local skill or directory of skills | [Skills and MCP servers](#skills-and-mcp-servers) |
| `[mcps.<name>]` | A server you can share across sessions or attach directly | [Skills and MCP servers](#skills-and-mcp-servers) |
| `[theme]` `[ime]` `[new_group]` | Theme, input method switching (macOS only), default directory for new groups | Set on the settings page (`Ctrl+S`) |

- `aca help config` shows every setting with an example, and `aca names` the account and tool names you can
  use right now.
- Plugin settings are kept apart, in `~/.config/aca/plugins.toml`, and changed on the plugins page (`P`). See
  [docs/plugins.md](plugins.md).
- Environment variables win over the file for one terminal: `ACA_LANG` (`en` / `zh`), `ACA_THEME`, `ACA_IME`.
  `ACA_HOME` moves all of aca's files to another directory, which is handy for trying things out.

## Backend SessionStart context

When `[context]` is unset, aca injects nothing. Set `presets` or per-backend text to pass backend-aware
`additionalContext` on `SessionStart` to Codex and Claude Code sessions (via `aca hook-context`):

```toml
[context]
presets = ["mermaid"]            # built-in presets ("mermaid": Tern preview via `tern open` vs non-Tern limits)
tools = ["codex", "claude"]      # limit to specific tools (empty = all supported tools); enabled = false disables all
tern = "..."                     # per-backend override (`tern`, `tmux`, `rex`, or `default` fallback; "" suppresses presets)
extra = "..."                    # extra text appended across every backend
```

## Skills and MCP servers

Suppose the `team` group uses a review checklist and a search server. Install and enable `aca.gateway` for the
server in this example. Put these two entries in `~/.config/aca/config.toml` and bind them to the group.

```toml
[skills.review]
path = "~/skills/review"
global = false
agents = ["claude:work", "codex"]

[mcps.search]
description = "Search this checkout"
command = "~/bin/search-mcp"
args = ["--stdio"]
env = { INDEX_MODE = "local" }
global = false
agents = ["claude:work", "codex"]
via = "auto"
scope = "project"
lazy = true
idle_minutes = 5
```

```sh
aca skill bind review team
aca mcp bind search team
aca skill sync
aca show <id> --mounts
```

Use `aca skill ls` and `aca mcp ls` to see the catalog. Use `unbind` in place of `bind` to remove a binding.
In the interface, press `M` to change bindings. These changes leave the project's `.mcp.json` alone.

A skill's `path` can point at a directory containing `SKILL.md` and its assets, or a collection of skill
directories. `aca skill sync` checks the sources and rebuilds managed copies. For MCP, `description` is the
label, `command` the executable, `args` a list of arguments and `env` a table of strings. A server with
`url` uses HTTP or SSE. Keep it in the client's native configuration. aca mounts stdio servers only.

### How aca picks a mount

1. **Select it.** `global = true` makes an entry available in every group. With `global = false`, only an
   explicit binding in the session's exact group counts. A parent group's bindings don't carry over.
   Omitting `global` works like false for skills. For an unbound MCP with `global` omitted, the old
   `[plugins."aca.gateway"] settings.servers` list in `plugins.toml` still selects it for the gateway alone.
   Explicit false overrides that list. In all cases `agents` limits access to the tool or agent kind and,
   optionally, account (`claude`, `claude:work`, `claude:*`). Empty or omitted allows all supported agents.
   Routers and the desk use their role-specific plugins.
2. **Check the definition.** Invalid entries are reported individually. `via = "direct"` conflicts with
   `lazy = true`, `scope = "project"` and selection solely through the old gateway list.
3. **Choose one route.** `via = "gateway"` requires the gateway. `"direct"` starts a separate server for
   each client. The default `"auto"` uses the gateway when enabled and otherwise attaches directly.
   Project scope, lazy discovery and entries selected only by the old list stay unavailable when the
   gateway is off. To make a legacy entry direct, remove it from the list and bind it or set `global = true`.

Gateway `scope` is `"shared"` (one process), `"project"` (one per worktree root) or `"session"` (one per
session). The connected idle limits in minutes default to 10, 5 and 0 respectively. Zero disables the
connected timeout. `lazy` defaults to false. With a valid cached schema, true lets clients list tools
without starting the server. See [gateway controls and timeouts](plugins.md#mcp-gateway).

Claude, pi, omp and opencode can refresh a connected gateway's tool list in place. A client stays marked
as waiting until it fetches the new list. For Codex run `aca restart <id>`. Restart any client after
a change to skills, direct servers or the relay itself. Check `aca show <id> --mounts` for the reason.

### Upgrading and recovering

aca upgrades `~/.local/share/aca/aca.db` to SQLite schema v8 on open. Back up the database while aca is
closed before a downgrade. The transactional upgrade keeps existing groups, sessions and v7 History timestamps. It adds
`groups.mounts` for skill and MCP bindings, `v1_forbidden` to prevent tokenless reconnects after a
session has used v2 or been released, and `group_restores` to make interrupted restores safe to retry.
Reopen aca after an interruption. Leave the tables and old `servers` list in place. Session switches in
`<state>/gateway/off/<id>.json` survive archiving and moves to History. They are removed on `rm` or `release`.

Once a day at most, the interface or a regular CLI command cleans up unreferenced aca copies and staging
directories at least 30 days old, plus invalid or expired tool schemas. The default `<state>` is
`~/.local/state/aca`. The sweep leaves source directories and native agent caches alone. If a running
session has an unknown mount record, restart it to rebuild the record before the next sweep.

- **Codex.** `aca setup` shows the status of each account's `CODEX_HOME/plugins/cache/aca` link to
  `~/.local/share/aca/codex-plugins`. Launch creates a missing link or repairs a dangling one. For a
  conflict, inspect and back up the existing file or directory before moving it aside. Relaunch Codex
  and check the link again. Until then, only MCP servers can be attached there.
- **Codex sandbox writable roots and tmux socket boundary.** On non-bare Codex launches, aca preserves
  the user's existing `sandbox_workspace_write.writable_roots` and adds `<ACA_HOME>/state/inbox` while
  filtering out sensitive directories (`CODEX_HOME`, `data/`, `cache/`, `state/hooks`, `state/run`,
  `state/peer-caps`). `<ACA_HOME>/state/peer` is added only when the optional `aca.peer` plugin is enabled
  for that session. All injections use temporary per-launch `-c` flags and never modify `~/.codex*` or
  project config files. When `TMUX_TMPDIR` is set to an existing directory, aca passes `TMUX_TMPDIR` into
  the sandbox and includes it in `writable_roots` so sandboxed processes can reach the host tmux socket and
  ask the host to run delivery commands; mounted plugin `.mcp.json` copies keep the 8 `ACA_*` keys in
  `MCP_ENV` and omit `TMUX_TMPDIR`.
- **Peer collaboration state (SQLite v8 compatible).** Installing `aca.peer` adds `pair_bindings` on demand
  inside `aca.db` without bumping schema v8 (no unused `session_caps` table). Pair scope and default round
  limits (`[plugins."aca.peer"]` `agents` and `settings.max_rounds`) live in `plugins.toml`. See
  [Peer collaboration](plugins.md#peer-collaboration-acapeer).
- **Antigravity (agy).** The global bridge is off by default. `aca setup --agy-skills on` adds an
  `inherits` entry to `~/.gemini/config/skills.json` pointing to `<data_dir>/agy-skills.json`. All agy
  projects see the index. Only global skills allowing agy without an account restriction and explicitly
  exported plugin skills qualify. Group bindings and `agy:work` alone never grant global access.
- **Undo or recover.** Run `aca setup --agy-skills off`. With no subsequent edits aca restores the
  original bytes or removes the file it created. After unrelated edits it removes just its own entry.
  A pre-existing reference stays yours. After an interrupted write, retry the desired switch with the
  same home directories. If aca reports a conflict, back up both `~/.gemini/config/skills.json` and
  `<state>/setup/agy-skills.json`. Compare the target, `original_bytes_backup` and `inserted_entry_json`
  before reconciling the entry and retrying `off`. Keep later edits and any user-supplied filters.
  If the record is damaged, restore a known-good backup of it before retrying.
