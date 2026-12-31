# Writing an aca plugin

English | [简体中文](plugins.zh-CN.md)

A plugin is a directory: an `aca-plugin.toml` manifest plus the programs it runs. Write them in any language; there
is no SDK. The manifest declares what the plugin brings. aca runs its programs at the right moments and passes what is
meant for agents on to them. When a plugin wants aca to do something, it calls the `aca` command line —
**the command line is the plugin API**.

A plugin adds things in two directions: to aca itself (keys, menu entries and panes in the interface, command-line
commands, event hooks, timers), and to agents (skills, slash commands, MCP tools).

The design follows [herdr](https://github.com/herdrdev/herdr)'s plugins. The last section lists the differences.

A plugin says what it would like; you decide (as in kitty, where a kitten doesn't bind its own keys, and you list
which commands each remote-control password may use). Which tools agents get and which keys go in the list's `?` are
set in `plugins.toml` (see [You decide](#you-decide)). For a small addition without making a plugin, write
`~/.config/aca/user/aca-plugin.toml` (see [Your own plugin](#your-own-plugin)).

## Your first plugin

```sh
aca plugin new ./hello            # creates a manifest and a script: one command, one key, one setting, an event hook commented out
aca plugin check ./hello          # checks without linking: is the manifest valid, are its programs and scripts there, are its needs installed
aca plugin link ./hello           # links it: script changes apply at once; after changing the manifest, link again
aca plugin run me.hello.hello     # runs it (in the interface: press : on the session list, then h)
aca plugin emit turn.done --plugin me.hello   # fakes an event: the hook runs in the foreground and prints its output, no real agent needed
aca plugin log me.hello           # where hook output normally goes
```

When it's ready, push it to GitHub, and others install it with `aca plugin install you/repo`.

Examples to copy from: [`plugins/tailnet/`](../plugins/tailnet) (`aca.tailnet`) is a whole feature in one sh + jq
script — a list view, commands with arguments, tools for agents, re-reading to confirm a change, both languages — and
not one line of code inside aca hooks it up. [`plugins/remote/`](../plugins/remote) (`aca.remote`) is the same, with
settings (one of them secret), a timer (on only while there is work) and messages into a session's inbox.
A small one: [`plugins/examples/git-glance/`](../plugins/examples/git-glance) (an event, a command, a pane and text on
the session's row).

## The manifest

```toml
id = "example.git-glance"        # letters, digits, . : _ -
name = "Git Glance"
version = "0.1.0"
api = 1                          # the plugin API version it's written for (see "The contract"); default 1. Newer than this aca: it won't load
min_aca_version = "0.1.0"        # optional; newer than this aca: it can't be linked
description = "After each turn, show a summary of the changes on the session's row"
needs = ["git"]                  # optional: outside programs it uses (looked up in PATH; "a|b" = either one). aca doesn't install them;
                                 # installing, aca plugin check, aca plugin ls and the plugins page say which are missing on this machine
requires = ["aca.core"]          # optional: plugins it needs first; only first-party plugins that ship with aca; installed along with it
                                 # (the keys above go before the first [table] header: in TOML, everything after a header belongs to that table)

[settings.max_lines]             # a setting: a default and a description; the value lives in plugins.toml and reaches programs as ACA_SETTING_MAX_LINES
default = 20                     # values are read as the default's type: typing "20x" in the interface or aca plugin setting says it must be an integer
label = "Summary lines"          # optional: what the plugins page calls it; without one it shows the setting's name (max_lines)
desc = "At most how many lines of the change summary to show"
# secret = true                  # for webhook URLs, keys and the like: masked where the interface and aca plugin setting list them
                                 # (the value is still stored in plain text in plugins.toml, so aca writes that file as 0600, readable only by you)

[[events]]                       # an event hook: runs a program when something happens, without waiting for it
on = "turn.done"                 # also "turn.*" or "*"
if = { parent = true }           # optional: when it doesn't match, no process is started (see "if on event hooks" below)
command = ["sh", "stat.sh"]

[[commands]]                     # a command (the old [[actions]] still works)
id = "refresh"                   # letters, digits, : _ - (no dots)
title = "Refresh the change summary"
desc = "Recompute this session's change summary"   # the description agents see; defaults to title
contexts = ["session"]           # session / group / global: where it makes sense
args = { path = "path?", top = "int?" }   # arguments: string / path / int / bool; a trailing ? makes one optional
expose = ["menu", "cli"]         # who can use it: menu (the interface's menu and keys), cli (aca plugin run), agent (an agent tool),
                                 # agent? (can be an agent tool but isn't by default: use it for anything that changes the machine; you opt in).
                                 # Default: menu + cli
input = "reply"                  # optional: what of the session it gets — reply: the last reply / screen: what's on screen now /
                                 # scrollback: the screen plus scrollback (commands and views read it from stdin; panes read the file in ACA_INPUT_FILE)
cwd = "session"                  # optional: run in the session's directory (for something like lazygit); default: the plugin directory.
                                 # ./x is still looked up there
command = ["sh", "stat.sh"]

[[commands]]
id = "close"                     # what the list view's key below runs
title = "Close the PR"
args = { number = "string" }
expose = ["cli"]
command = ["sh", "close.sh"]

[[commands]]
id = "fetch"                     # what the timer below runs
title = "Fetch from the remote"
expose = ["cli"]
command = ["sh", "fetch.sh"]

[[timers]]                       # a timer: runs one of the plugin's commands every so often (see "Timers" below)
run = "fetch"                    # a command id: no required arguments, and not session-only (there's no session when a timer fires)
every = "30m"                    # written like 30s / 10m / 2h / 1d; at least 1m
# manual = true                  # normally off; the plugin switches it itself with aca plugin timer on / off (on only while there's work).
                                 # Without it: on whenever the plugin is

[[commands]]
id = "watch"                     # what the service below keeps running
title = "Watch the remote"
expose = ["cli"]
command = ["sh", "watch.sh"]

[[services]]                     # a service: one of the plugin's commands kept running while the plugin is on (see "Services" below)
run = "watch"                    # a command id: no required arguments, and not session-only (there's no session while it runs)

[[panes]]                        # a pane: a terminal program
id = "diff"
title = "Changes"
contexts = ["session"]
placement = "popup"              # popup (default) / split / window
width = "90%"                    # the popup's size: in cells or as a percentage
height = "90%"
command = ["sh", "diff.sh"]

[[views]]                        # a view: a program's output shown in aca's full-screen reader (paging, copying; handy on a phone)
id = "ci"
title = "CI status"
contexts = ["session"]
command = ["sh", "ci.sh"]

[[views]]                        # a list view: the program prints JSON (see "Output of a list view"), one row per item; each row takes the keys below
id = "prs"
title = "PRs"
rows = true
command = ["sh", "prs.sh"]

[[views.keys]]
key = "enter"                    # one character, or enter; j k q are kept for the interface
title = "Copy the URL"
copy = "{url}"                   # copies: {name} in the template becomes that field of the row

[[views.keys]]
key = "x"
title = "Close"
run = "close"                    # runs one of the plugin's commands with this row (whether it's in the menu or not)
args = { number = "{id}" }       # arguments filled from the row; any other arguments the command needs are asked for in a form first
confirm = true                   # asks first; only y goes ahead
# row = false                    # doesn't need a row selected (for something like "create a new one"); templates read the list's fields

[[keys]]                         # a key in the list's ? that runs something directly (a command, pane or view id)
key = "c"
run = "ci"

[[hotkeys]]                      # a hotkey: pressed inside a session, no prefix (also while scrolled back); opens a pane. See "Hotkeys"
key = "C-M-g"                    # a tmux key name with Ctrl or Alt (C-], M-y, C-M-g), or F1–F12
run = "diff"                     # a pane id (hotkeys only open panes)

[agent]                          # what to bring into agents
for = ["claude", "codex"]        # which agents; default: all
dir = "agent"                    # a plugin directory in Claude's format (skills, slash commands), relative to the plugin directory
# auto = "auto"                  # the name of an on/off setting: while it's on, the agent may also use the commands in dir on its own (see below)

[agent.skills]
for = ["pi", "omp", "agy"]
items.pi = ["review", "check"]
items.omp = ["check"]
items.agy = ["review"]

[agent.mcp]
command = ["./mcp-server"]
via = "auto"
scope = "project"
lazy = true
idle_minutes = 5
```

A top-level `role = "router"` offers the plugin's agent directories, MCP servers and tools only to sessions registered as a
group router or the desk; `role = "desk"` offers them to the desk alone. Those sessions get only role-matched plugins,
including through the gateway. Omit `role` for plugins meant for ordinary sessions.

Plugins that bring outside messages into aca can declare a `[channel]` table. Set `name` to the name the script passes to
`aca msg --via` (1–16 characters, no whitespace, `claude` is reserved). The optional `settings` list names required
`[settings.*]` entries. For example, Discord uses `settings = ["token", "channel", "user|mention"]`. Either
`user` or `mention` satisfies the last entry. The settings page lists any missing values by label.

`command` is an argument array. aca starts it without a shell. A program such as `./mcp-server`
is resolved relative to the plugin directory even when the gateway sets a different working directory.

Fields aca doesn't know don't stop a link, but they are named in a warning (when linking, in `aca plugin check` and on
the plugins page). Usually it's a typo, or a field that ended up under another table — in TOML, fields written after a
header such as `[[keys]]` belong to that entry.

**Two languages.** `name`, `description`, and every `title`, `desc` and `label` can also be written per language:
`description_en = "…"`, `title_zh = "…"`. When the interface is in that language the suffixed one is shown; otherwise
the plain one is (so always write the plain one). An older aca doesn't know the suffixes and keeps showing the plain
one. aca's own plugins have Chinese in the plain fields and English in `_en`.

`[agent] dir`: aca passes this directory when it starts an agent, for that launch only. It isn't installed into the
agent's config directory and doesn't touch your settings. Once the plugin is disabled or removed, the agent doesn't get
it at its next start (running ones need a restart). The directory is an ordinary Claude Code plugin
(`.claude-plugin/plugin.json` plus `commands/`, `skills/` …). A command file with `disable-model-invocation: true` in
its header only enters the context when you type that slash command. The old form `[agents.claude] plugin_dir = "claude"`
still works (Claude only).

`[agent] auto`: use it when people should decide whether the agent may use these commands on its own. It names a
setting in `[settings]` whose default is `true` or `false` (toggle it with ⏎ on the plugins page, or with
`aca plugin setting <id> <name> on|off`). On: Claude gets a copy made by aca with `disable-model-invocation` removed
from the commands and skills, so their descriptions are in Claude's list and it uses them when you ask in plain words.
When off or omitted, aca keeps the restrictions in the files. Skill exports also honor this setting.
Codex lists its skills automatically. Restart a running session to pick up a changed copy.

### How it reaches the agent (mounting)

These are optional additions to `api = 1`. Keep `[agent] for` for Claude and Codex. The old
`[agents.<agent>] plugin_dir` form for Claude still works. Use a separate `[agent.skills]` table to
export skills and converted commands to pi, omp or Antigravity (`agy`). Its `for` names the targets.
`items.<agent>` lists skill directory names or command names without `.md`. Omit the list for pi
or omp to export all. aca passes the managed copies with `--skill`. A manual-only command needs
a client that can honor that restriction or an explicit opt-in to automatic use.

For agy, omit `role` and give a nonempty `items.agy` list. These skills are visible across projects
when the user opts in. An account-specific filter alone cannot grant that access. For example,
`aca.delegate` exports only `delegate` to agy. opencode takes MCP servers but has no skill projection.

`~/.config/aca/plugins.json` records the derived fields `skill_exports` and `mcp_ext` at the entry
level (`SCHEMA = 2`). aca reads `SCHEMA = 1` entries and rebuilds missing fields from the manifest
on a registry refresh, including after an older writer saves the file. No manual conversion is needed.
Older aca versions reject a manifest with `scope = "project"`. Check the minimum version you support
before shipping it.

Plugin directories, skills and direct MCP servers are selected at launch. A gateway connection can
refresh its tools during the session. Ordinary mounts leave your repository and account settings alone.

| | Claude | Codex |
|---|---|---|
| Plugin directory (skills, commands) | `--plugin-dir <dir>`; while the `[agent] auto` setting is on, the directory is a copy under `~/.local/share/aca/claude-plugins/<name>/local/` | aca puts a copy Codex understands in `~/.local/share/aca/codex-plugins/<name>/local/` (slash commands become skills: Codex has no custom slash commands); each account's `CODEX_HOME/plugins/cache/aca` links there (created once; config.toml isn't changed); launched with `-c plugins.<name>@aca.enabled=true` |
| The plugin's MCP server | written into an `--mcp-config` file (in `~/.local/state/aca/hooks/mcp-*.json`) | a copy holding only a `.mcp.json`, `~/.local/share/aca/codex-plugins/mcp-aca-<name>/local/`, launched with `-c plugins.mcp-aca-<name>@aca.enabled=true`; the session id comes from Codex's own environment through `env_vars` (Codex only passes allowlisted variables to MCP processes) |
| Commands exposed to agents | the MCP server `aca` (`aca plugin tools`); tool names are `mcp__aca__<plugin>__<command>` | the same server and tool names, as the copy `mcp-aca` |

- `<name>` is the plugin id with dots changed to `-` (`aca.delegate` → `aca-delegate`).
- `aca plugin mcp <plugin id>` sets the plugin environment and runs `[agent.mcp] command`. Read assets
  relative to `ACA_PLUGIN_DIR`. A project server's working directory is the canonical `worktree_root`
  (the Git checkout root or the session directory outside Git). Two worktrees of one repo get separate
  processes. Shared servers and project servers read the caller from request metadata.
- The Codex route depends on Codex's internal plugin cache layout, which is not a public interface. If something else is
  already at `CODEX_HOME/plugins/cache/aca`, aca leaves it alone (only a link whose target no longer exists is
  replaced) and only attaches the MCP servers that time, as
  `-c mcp_servers.<name>={…}` with the session id in `env`; the reason goes to
  `~/.local/state/aca/plugin-logs/mount.log`. Codex has no "only enters the context when typed" for skills:
  a skill's name and description are always in its skill list.
- Why MCP servers go to Codex as plugin copies and not as `-c mcp_servers.<name>={…}`: to title a conversation, Codex
  (0.162, 0.163) starts a hidden thread with every MCP server turned off, and it does that by replacing the whole
  `mcp_servers` table in the same layer as `-c`. A server given with `-c` loses its command there, the thread fails
  (`invalid transport in mcp_servers.<name>`) and the conversation never gets a title. Servers from plugins aren't in
  `mcp_servers`, so that thread leaves them alone.
- Check each account's `CODEX_HOME/plugins/cache/aca` link in `aca setup`. A missing or dangling
  link is repaired at launch. Inspect a conflicting directory before moving anything aside.
- **Undo the agy bridge.** `aca setup --agy-skills on` adds the aca index to `inherits` in
  `~/.gemini/config/skills.json`. Run `aca setup --agy-skills off` to restore the original bytes
  (or remove a newly created file). With later edits, only aca's entry is removed. A pre-existing
  reference stays in place. After an interruption, retry with the same `HOME` and `ACA_HOME`.
  If the entry or link target changed, back up the file and `<state>/setup/agy-skills.json`.
  Compare `original_bytes_backup`, `inserted_entry_json` and the current file, preserve your changes
  and resolve the conflict before retrying. See [recovery](configuration.md#upgrading-and-recovering).

### Commands as agent tools

Commands with `agent` in `expose` (plus `agent?` ones you opted in to, see [You decide](#you-decide)) are wrapped as
tools by aca's own MCP server, `aca`. The argument schema comes from `args` (`string` / `path` → string, `int` →
integer, `bool` → boolean; without `?` it's required), and the description is `desc` (or `title`). When an agent calls
one, aca checks the argument types, passes the arguments to the program as `ACA_PLUGIN_ARGS_JSON` with `ACA_SESSION_ID`
set to the calling session, and returns stdout and stderr as they are; a non-zero exit code is marked as an error.
A call runs for at most 280 seconds (Codex stops waiting after 300 by default): for longer work, have the program answer
"still running" and let the agent ask again later. Only plugins that reach this session are listed (`agents` in
plugins.toml).

### `if` on event hooks

Keys are fields of the event (`kind`; nested ones as `data.x`), plus a few about the session: `parent` (the session
that dispatched it), `tool`, `account`, `group`. The hook runs only when the values are equal; an array means any one
of them; `true` / `false` means present (non-empty) or not. For example, only transient errors of dispatched workers:
`if = { kind = "transient", parent = true }`. When it doesn't match, no process is started at all.

### Hotkeys

`[[keys]]` are keys in the list's `?`; `[[hotkeys]]` are pressed while you're inside a session, facing the
agent. aca binds them in tmux, the same way Ctrl+Q takes you back:

- **Only in aca's sessions.** In other tmux sessions the key still goes to the program inside.
- **No prefix, and they work while scrolled back**: they're bound in the normal key table and in both copy-mode tables.
  Pressing one opens that pane for the session you pressed it in (`ACA_SESSION_ID`), on the terminal you pressed it on;
  a pane with `input` still gets the session's content.
- **There when installed, gone when removed**: bindings aren't written into tmux.conf. They're bound when the plugin is
  installed or enabled and unbound when it's disabled or removed; after tmux restarts, they come back the next time you
  create or enter a session.
- **They don't take your keys**: if you bound that key to something else in tmux yourself, aca leaves it, and
  `aca plugin hotkey` names it. tmux's own keys for scrolling back aren't overridden either.

Write tmux key names with Ctrl or Alt: `C-]`, `M-y`, `C-M-g`, or `F1`–`F12`. A bare character isn't allowed (it would
swallow what you type). Neither are `C-q` (aca's own) or `C-c` `C-d` `C-z` and others that mean something in a
terminal, nor those with Alt added (`C-M-c`): before the binding is in place, that key reaches the agent as Esc plus
Ctrl+C. One hotkey per pane.
When choosing a key: agents' input boxes use almost every Ctrl+letter (Claude Code even uses `C-]`), and window
managers often take Alt+letter. A key that already does something in the copy-mode tables (`M-y` with vi keys) keeps
doing that while you're scrolled back.

## You decide

A plugin says in its manifest what it would like; you decide in `plugins.toml` (the command line and the plugins page
change it too, and write to that file):

```toml
[plugins."aca.tailnet"]
tools = ["list", "add"]            # which commands agents get as tools. Default: those marked agent in the manifest; agent? ones must be named here
keys = { mounts = "M", run = "" }  # keys in the list's ?: command / pane / view → one character, "" = no key; the rest follow the manifest's [[keys]]
hotkeys = { mounts = "M-m" }       # hotkeys inside sessions: pane → a tmux key name, "" = none; the rest follow the manifest's [[hotkeys]]
```

- **Agent tools**: aca checks `tools` both when it lists tools and when one is actually called; anything not in it is
  invisible to agents and can't be called. Commands marked `agent?` in the manifest (opening ports, deleting things —
  anything that changes your machine) aren't given by default. After a change, check
  `aca show <id> --mounts` for the [gateway refresh status](#mcp-gateway). This list only controls exposed
  tools. An agent with a shell can still type `aca` commands.
- **Keys**: when two plugins want the same key, the one you wrote in plugins.toml wins; between two manifests, the
  plugin registered first wins. The loser no longer quietly disappears — `aca plugin ls`, `aca plugin key` and the
  plugins page name it and say where to change it. `/` belongs to `?` itself (to filter) and can't be given.
- **Hotkeys**: the same rules (yours first). You can also give a hotkey to a pane whose manifest doesn't — any pane of
  any plugin.

```sh
aca plugin allow aca.tailnet             # lists what agents can get: ✓ given ○ not given (ones that need you to opt in are marked)
aca plugin allow aca.tailnet add         # give it; deny takes it back; --reset goes back to the manifest
aca plugin key                           # every key in the list's ?; the ones that didn't get their key are named
aca plugin key aca.tailnet mounts M      # change it to M; --none for no key; --reset back to the manifest
aca plugin hotkey                        # every hotkey inside sessions; the ones that couldn't be bound are named
aca plugin hotkey aca.copy pick M-y      # change it to Alt+y (switched in tmux at once); --none for none; --reset back to the manifest
```

In the interface: the plugins page (`P`) shows the highlighted plugin's details on the right, and ⏎ goes in to change
them — settings (⏎ to edit, space to toggle on/off ones, `-` back to the default), agent tools (space to toggle), and
its keys in the list's `?` (⏎ and then the key you want, ⌫ for no key, `-` back to
the manifest). Esc goes back to the list.

## Your own plugin

No plugin to create, nothing to link: write `~/.config/aca/user/aca-plugin.toml`. It works as soon as the file is
there and is gone when you delete it (like a `map` line in kitty.conf). It's written like any other plugin; the id is
always `user`, and name and version are optional. Put scripts next to it (`./x.sh` is looked up in that directory).
Changes apply at once, no sync needed.

```toml
# ~/.config/aca/user/aca-plugin.toml
[[panes]]
id = "lazygit"
title = "lazygit"
cwd = "session"                  # open in the session's directory
width = "95%"
height = "95%"
command = ["lazygit"]

[[commands]]
id = "links"
title = "Links in the reply"
input = "reply"                  # the last reply comes in on stdin
command = ["sh", "-c", "grep -oE 'https?://[^ )]+' | sort -u"]

[[keys]]
key = "g"
run = "lazygit"
```

It doesn't need an entry in plugins.toml (sync neither installs nor removes it). To disable it or change its agent
tools or keys, write `[plugins.user]` as usual. `aca plugin remove user` can't remove it: delete the file.

## In the interface

- **In the list's `?`**: press `?` on the list. The commands, panes and views of enabled plugins that are exposed to
  `menu` come first, filtered by `contexts` for the highlighted row (`session` on a session, `group` on a group
  heading, `global` elsewhere; no `contexts` = anywhere). ↑↓ to pick, ⏎ to run, or press the key bound in `[[keys]]`
  directly; `/` filters. `j` `k` `g` `G` only move and `q` `?` only close there: a command bound to one of them runs with ⏎. It runs for the highlighted session: that's `ACA_SESSION_ID`.
- **Argument form**: a command with `args` first opens a form with one field per argument (`bool` toggles with space,
  ones with `?` can stay empty), and runs only once the types check out.
- **Output**: when a command finishes, a one-line output goes to the bottom bar and anything longer to the full-screen
  reader; views always open in the reader (`Ctrl+R` reruns, `c` copies, `Esc` goes back). They all run in the background
  (up to 120 seconds) and don't block anything else.
- **Panes**: open in a tmux popup, split or new window. When the interface isn't inside tmux (a phone that ssh'd
  straight in, say), it hands over the terminal and runs the pane in the foreground.
- **List views** (`rows = true`): open as a page, one row per item, with the highlighted row's details below and the
  keys that row takes at the bottom. If a row lacks a field that a key's template uses (or it's empty), that key isn't
  listed on that row, and pressing it says it can't be used there. Keys marked `confirm` ask first; only `y` goes ahead. After a key
  runs, its output is shown under the list (for example, how to add back what you just removed) and the list reloads;
  `Ctrl+R` reloads.
- **Text on a row**: text set with `aca meta set` follows the title in the list, in grey, as `[name value]`; a name starting with `_` shows only the value (for an icon or a number that speaks for itself).

### Output of a list view

```json
{
  "head": "mac.tail.ts.net\npublishing off",     // grey text above the list (can be several lines)
  "warn": "tailscale isn't logged in",           // something to notice (in the warning color)
  "empty": "no mounts",                          // shown when there are no rows
  "fields": { "publish_to": "on" },              // what keys with row = false read
  "rows": [
    { "id": "https:443/", "mark": "●", "tone": "ok", "text": ":443 / → localhost:3000", "right": "listening",
      "detail": ["https://mac.tail.ts.net/"], "fields": { "url": "https://mac.tail.ts.net/" } }
  ]
}
```

Everything is optional. `tone` is the mark's color: `ok` / `warn` / `bad` / `dim`. In templates, `{id}` and `{text}`
are the row's own; other names are looked up in the row's `fields`, then in the list's `fields`.
`aca plugin view <plugin.view>` prints the list one row per line (`--json` prints it as it is).

## The environment a program gets

| Variable | |
|---|---|
| `ACA_BIN` | the full path of the running aca. Always call aca through it |
| `ACA_ENV` | `1` |
| `ACA_PLUGIN_ID` / `ACA_PLUGIN_ROOT` | the plugin id, the plugin directory |
| `ACA_PLUGIN_DIR` | the plugin directory, independent of the server's working directory |
| `ACA_PLUGIN_CONFIG_DIR` | for configuration the user may edit (`~/.config/aca/plugins/<id>/`) |
| `ACA_PLUGIN_STATE_DIR` | for the plugin's own state (`~/.local/state/aca/plugins/<id>/`) |
| `ACA_PLUGIN_CONTEXT_JSON` | `{"session_id", "session_dir", "session_pane", "session_parent", "invocation_source"}` |
| `ACA_PLUGIN_SETTINGS_JSON` | all settings (the manifest's defaults, with what plugins.toml changes on top) |
| `ACA_SETTING_<NAME>` | one per setting (the name upper-cased, `-` and `:` changed to `_`). Strings as they are, anything else in TOML syntax: `true`, `5`, `["a", "b"]` |
| `ACA_SESSION_ID` / `ACA_SESSION_DIR` | the session it's for, and its directory (set to empty when there's no session, not unset) |
| `ACA_SESSION_PANE` | the agent's pane in that session (`%5`): set when the interface or the command line targets a running session, and when a hook runs inside that session's own hook; empty in tools called by agents |
| `ACA_SESSION_PARENT` | the session that dispatched it (anything `aca new` started from inside a session hangs under that session); empty for sessions you started yourself |
| `ACA_PLUGIN_ENTRYPOINT_ID` | what's running this time: the command, view or pane id (commands also get it under the old name `ACA_PLUGIN_ACTION_ID`) |
| `ACA_PLUGIN_ARGS_JSON` | commands: the arguments given (typed per `args`; `{}` when there are none) |
| `ACA_ARG_<NAME>` | each given argument again, one variable each (the name upper-cased, `-` and `:` changed to `_`; optional arguments that weren't given are unset), so shell plugins don't have to parse JSON. Strings as they are; integers and booleans as `3`, `true` |
| `ACA_PLUGIN_EVENT` / `ACA_PLUGIN_EVENT_JSON` | event hooks: the event name, the whole event line |
| `ACA_PLUGIN_TIMER` | commands run by a timer: which timer (`plugin.command`); empty otherwise |
| `ACA_PLUGIN_SERVICE` | a service's command: which service (`plugin.command`); unset otherwise |
| `ACA_INPUT_FILE` | panes with `input`: the session's content is in this file (commands and views with `input` read it from stdin). `reply` is the last reply the hook recorded; when none was recorded (a session adopted and not restarted yet) or it was cut for length, aca reads the full one from the transcript |
| `ACA_INVOKED_BY` | who called it: `menu` / `cli` / `agent` / `event` / `timer` / `service` |
| `ACA_LANG` | the interface language: `zh` / `en`. A plugin should talk in it |

aca only creates the two directories; the files in them, their format and cleaning them up belong to the plugin (to
clean up after a deleted session, subscribe to `session.removed`). Programs also inherit aca's own environment (`PATH`
and so on), with the variables above on top.

## Events

One JSON object per line. Common fields: `ts` (milliseconds), `event`, `session`.

| Event | Its own fields | When |
|---|---|---|
| `session.created` | `title` `tool` `account` `dir` `group` `parent` `by` | created. `by` is the session whose command made it (null = you did), whether or not it is the `parent`: one made with `aca new --parent -` from inside a session has no parent, and `by` still names that session (a fork adds `fork` and `fork_of`, the session it was forked from, and its `parent` is empty: nobody dispatched it; a session taken over with `aca adopt` adds `adopted` and its current session name `tmux`; neither has `by`) |
| `session.started` | `how`: fresh / resume / fork | the agent started |
| `session.stopped` | `idle` (seconds idle when aca stopped it for inactivity, including a Claude router whose shift expired at delivery) | `aca stop`, D in the interface; aca stopping an idle session |
| `session.renamed` | `title` `tmux` | you renamed it |
| `session.titled` | `title` `tmux` | the agent set or changed its own title |
| `session.moved` | `group` `from` (the group it was in) `by` (the session whose `aca move` did it; null when you did) | moved to another group |
| `session.rehomed` | `tool` `account` `from` (the previous `tool:account`) | switched accounts (`aca restart --as`, or `X` in the interface). An ordinary session resumes in place, copying its conversation to the new account as needed. A Claude router starts a new shift on the new account without copying the previous conversation |
| `session.archived` / `session.removed` | a removal carries `title`; a session let go with `aca release` adds `released` (its tmux session is still there) | |
| `session.historied` | `history_at` (Unix seconds) | The session entered History after its resources were released. |
| `session.restored` | | The session returned from History to the main list. |
| `turn.started` | `prompt` | you sent a message. Claude also starts a turn for another Claude session's message and for a background task's notice; this goes out then too, with that text, as who opened the turn is only in the conversation record once the turn ends (the session's `prompt` then goes back to what you last said) |
| `turn.done` | `last` (the last reply) `bg` (background tasks still running) `secs` `routers` (IDs of routers whose exchange shows the result, when present) `via` (channel of the user message that opened this turn, when present) | a turn finished |
| `turn.failed` | `error` `kind` (transient = rate limit, overload, dropped stream: continuing a bit later usually works; account = quota, login, billing; fatal = retrying won't help) `routers` (IDs of routers whose exchange shows the result, when present) `via` (channel of the user message that opened this turn, when present) | a turn failed (Codex doesn't report this hook: aca fills it in from Codex's transcript when it checks the state) |
| `turn.interrupted` | `by` (when `aca interrupt` stops Claude: who did it) | you pressed Esc (Codex reports this itself), or `aca interrupt` stopped it |
| `agent.waiting` | `ask` `kind` (choice / permission / empty = can't tell) `options` (the choices of a multiple-choice question) `routers` (IDs of routers whose exchange shows the result, when present) `via` (channel of the user message that opened this turn, when present) | waiting for you to confirm or answer |
| `agent.status` | `state` (idle / working / done / blocked / error / empty = it cleared its status) `kind` (with blocked: permission / question / auth / empty) `msg` (its own one line) | the agent reported its own state (OSC 7501; only agents that speak it, behind aca's relay); sent when it changes |
| `agent.exited` | `reason` | the agent process exited |
| `conversation.changed` | `conv` `from` | the conversation id changed (/clear) |
| `message.sent` | `id` (of this message) `from` `kind` (msg / notice / peer) `what` (worker event or ticket update, described below; otherwise null) `wake` `text` `at` (when a scheduled one is due, in seconds; null otherwise) `via` (`claude` = sent with Claude's own SendMessage; any other name = the channel outside aca the user's words came in through, as given to `aca msg --via`; null otherwise) | a message was put in this session's inbox (`aca msg`, a notice sent automatically by a worker it dispatched, or an automatic `aca.peer` doorbell with `kind = "peer"`). What another Claude session sent it with SendMessage is put in when its turn ends, read from its conversation record, and is delivered at once (`how` = native). A scheduled one (`aca msg --in`) sends this when it's put in; the delivered one waits until it's due |
| `message.delivered` | `id` `how` (bell / queue / type / wait / native / handoff). Native means Claude delivered it; handoff means a Claude router acknowledged it in the opening message | that message reached it |
| `message.throttled` | `from` `count` `secs` | one session sent messages too often; later ones are stored without waking it |
| `ask.answered` | `by` (who answered for it; `you` = from outside, `s` in the list included) `answer` `ask` `kind` (choice / permission; a confirmation shown at startup is `gate`) | `aca answer`, or `s` on its row in the list, answered a confirmation for it |
| `limits.changed` | `tool` (claude / codex) `name` (the registered account name, else the directory's name without its dot) `dir` (the account's directory) `wins` (every window of that account: `label` 5h / 7d / Fable …, `used` percent, `resets` and `at` (when the number is from) in seconds) | an account's subscription quota moved: never on a refresh that brings the same numbers. Claude's come through the status line, Codex's when one of its turns ends. `session` is the session that reported it, empty when it wasn't started by aca; `aca limits --json` gives all accounts at once |
| `task.added` | `n` (its number) `group` `title` `by` (who made it: a session id; empty = you) | a task ticket was made. `session` is the session doing it, empty while nobody is (the same below) |
| `task.given` | `n` `group` `title` `by` (who handed it over) `say` (what they said doing so) | the ticket was handed to `session`; an empty `session` = taken back, it waits for someone again |
| `task.done` | `n` `group` `title` `by` (who marked it) `result` (what was said of the result) `routers` (IDs of routers whose exchange shows the result, when present) | the ticket was marked done |
| `task.changed` | `n` `group` `title` `by` | its title, completion criteria, note or watch setting changed |
| `task.removed` | `n` `group` `title` `by` | the ticket was deleted |
| `task.ref.published` | `task_id` `revision` `ref` `sha256` `assignee` `reviewer` `result_sha256` `review` | The acting session committed this revision change. Content and result stay in SQLite. |
| `task.ref.accepted` | `task_id` `revision` `ref` `sha256` `assignee` `reviewer` `result_sha256` `review` | The acting session committed this revision change. Content and result stay in SQLite. |
| `task.ref.submitted` | `task_id` `revision` `ref` `sha256` `assignee` `reviewer` `result_sha256` `review` | The acting session committed this revision change. Content and result stay in SQLite. |
| `task.ref.reviewed` | `task_id` `revision` `ref` `sha256` `assignee` `reviewer` `result_sha256` `review` | The acting session committed this revision change. Content and result stay in SQLite. |
| `task.ref.revoked` | `task_id` `revision` `ref` `sha256` `assignee` `reviewer` `result_sha256` `review` | The acting session committed this revision change. Content and result stay in SQLite. |

For ticket results, `routers` lists the project router and any router that assigned the ticket at the time of the event,
regardless of its watch setting. A worker turn can cover several open tickets. On turn events, `via` can appear
for any session whose turn opened with a user's channel message.

In `message.sent`, `what` can be `task` for a ticket update sent to a router, or `task.done` for its completion
message. Worker notices use `turn.done`, `agent.waiting`, `turn.failed` or `agent.exited` for a parent, and prefix
the same event with `task.` for a watched ticket (for example, `task.agent.waiting`).

Every event is in `~/.local/state/aca/events.jsonl`; `aca events -f` keeps reading it.

## Timers

`[[timers]]` runs one of the plugin's commands every `every`. aca has no process that stays running, so timers rely on
macOS's launchd: each timer that's on is a LaunchAgent (`~/Library/LaunchAgents/com.aca.timer.<plugin>.<command>.plist`)
that runs `aca plugin timer tick <plugin.command>` when it's due. Runs missed while the lid was closed are made up with
a single run on wake.

- **On and off**: without `manual`, a timer is on whenever its plugin is (aca checks against the manifest when a plugin
  is linked, installed, updated, enabled, disabled or removed). With `manual = true` it's normally off and the plugin
  switches it itself: `"$ACA_BIN" plugin timer on "$ACA_PLUGIN_ID.collect"` when there's work, `off` when it's done —
  so on days with nothing to do, nothing runs. Nothing runs while the plugin is disabled; when it's enabled again, each
  timer goes back to how it was.
- **When it runs**: the same environment as running that command from the command line, plus `ACA_INVOKED_BY=timer` and
  `ACA_PLUGIN_TIMER=<plugin.command>`; there's no session (`ACA_SESSION_ID` is empty), and stdin is empty. Output goes
  to the plugin's log (`aca plugin log`). A run lasts at most 10 minutes (then its process group gets TERM, and KILL if
  it hasn't exited 3 seconds later); while the previous run is still going, the next one doesn't start.
- **Switching itself during a run** (say, `off` once the work is done): aca waits for that run to finish before
  changing launchd, so the run isn't cut off halfway by its own request.
- Turning on a timer copies PATH and any of LANG, LC_ALL and LC_CTYPE set in that shell. Opening the UI or running
  `aca plugin sync` or `aca plugin timer on` adds any of those locale keys present in the shell but missing from the
  plist, preserving existing values. The timer reloads when a key is added. A timer's own run skips this check.
- Tests and benchmarks (with `ACA_HOME` or `ACA_TMUX_SOCKET` set) don't touch launchd: the plist is written to
  `timers/` in aca's state directory and treated as installed.

```sh
aca plugin timer                       # each timer: ● on ○ off, how often, how the last run went; --json for one per line
aca plugin timer on | off <plugin.command>   # switch it (a timer without manual follows its plugin and can't be turned off)
aca plugin timer run <plugin.command>        # run it once now, as if it were due: the output is printed; runs even when off
```

`--json` prints one per line: `{"id", "every" (seconds), "manual", "on" (wanted on), "enabled" (the plugin is enabled),
"scheduled" (installed in launchd), "last" (when the last run started, 0 = never), "secs", "rc" (exit code; null when
it was stopped for running too long or couldn't start), "why"}`.

## Services

`[[services]]` keeps one of the plugin's commands running for as long as the plugin is on: a bot that stays connected,
a watcher that has to answer within seconds. Like timers it relies on macOS's launchd: each service is a LaunchAgent
(`~/Library/LaunchAgents/com.aca.service.<plugin>.<command>.plist`, with `RunAtLoad`, `KeepAlive` and
`ThrottleInterval` 10) that runs aca's own wrapper, `aca plugin service run <plugin.command>`, and the wrapper runs the
command.

- **On and off**: on whenever its plugin is. aca checks against the manifest at the same moments as for timers (a plugin
  linked, installed, updated, enabled, disabled or removed): switched off, removed, or dropped from the manifest, the
  service is stopped and its LaunchAgent removed. Registered again (linked again, updated, rewritten by an aca upgrade),
  a running one is started again, so it runs the new code.
- **Kept running**: when the command exits (it crashed, someone killed it, it simply ended), the wrapper starts it again
  about 10 seconds later. If the wrapper itself dies, launchd starts it again (at most once every 10 seconds).
- **When it runs**: the same environment as running that command from the command line, plus `ACA_INVOKED_BY=service`
  and `ACA_PLUGIN_SERVICE=<plugin.command>`; there's no session, stdin is empty, and it gets its own process group.
  Both stdout and stderr go to the plugin's log (`aca plugin log`), after a `--- <time> service <command>` line for each
  start and exit; past 1 MB the log is moved to `<id>.log.1` (one older copy is kept) and starts afresh. PATH and the
  locale come from the shell that first set it up, as for timers.
- **Stopping it**: TERM to its process group, then KILL 3 seconds later if it's still there. The wrapper also does this
  when it notices its plugin or its service is gone or off, and then removes its own LaunchAgent.
- Tests and benchmarks (with `ACA_HOME` or `ACA_TMUX_SOCKET` set) don't touch launchd: the plist is written to
  `services/` in aca's state directory and treated as installed; the test starts the wrapper itself, and the wrapper
  exits by itself once its plist is gone.
- Other systems (Linux): there's no launchd, so services don't run. `aca plugin service ls` says so, and linking or
  installing a plugin with services notes it; nothing fails because of it.

```sh
aca plugin service                     # each service: ● running ○ not, on or off, its pid, when it last started, its last exit code;
                                       # --json for one per line
aca plugin service restart <plugin.command>   # stop its command and start it again at once
```

`--json` prints one per line: `{"id", "enabled" (the plugin is on), "supported" (this system can run services),
"loaded" (installed in launchd), "running", "pid" (0 when not running), "started" (when it last started, 0 = never),
"exited" (when it last exited, 0 = never), "rc" (exit code; null when it was killed by a signal or couldn't start),
"why", "stopped" (that exit was aca stopping it)}`.

## When something fails

Hooks, timers and services run in the background with nobody watching. When the last run failed (a non-zero exit
code, it couldn't start, it ran too long; for a service: it exited by itself and isn't back, or keeps exiting within a
minute), or a server under the gateway failed 5 times in a row and was stopped, aca names the plugin:

- the tmux status bar segment (`aca tmux-status`) gets `⚠ bark` added (first-party plugins without the `aca.`; at most
  two names, then +N);
- the interface's top bar shows `⚠ 1 plugin errors (P)` at the right, the plugin's row on the plugins page is marked as
  failed, and the right side says where, what happened and when;
- `aca plugin ls` gives one line per failure: `⚠ me.hello: hook turn.done exit code 3 · 5m ago (aca plugin log me.hello)`.

Hooks aren't waited for: aca wraps each one in sh when it starts it and records the exit code in
`~/.local/state/aca/plugin-health/<plugin>/hook-<n>`. Only enabled plugins and the last day count. Once the same place
succeeds, it's no longer reported; disabled or removed plugins aren't reported; relinking or updating clears the
records (the manifest may have changed, so the numbering may not line up). So the exit code is how a plugin says
"this didn't work": when it failed, don't `exit 0`; when there was simply nothing to do, `exit 0`.

## Commands plugins use most

```sh
"$ACA_BIN" show "$ACA_SESSION_ID" --json     # title, state, directory, conversation id, last reply, whether anyone is attached
"$ACA_BIN" ls --json --no-screen             # all sessions
"$ACA_BIN" send <id> -m '…' --wait 600       # wait until it's idle, then type a message into its input box
"$ACA_BIN" meta set <id> <name> <value> [--ttl seconds]   # put a little text on the session's row
"$ACA_BIN" meta rm <id> <name>
"$ACA_BIN" msg <id> < message.txt            # put it in the session's inbox; delivered when it suits (a running one gets it after the turn)
"$ACA_BIN" plugin timer on | off "$ACA_PLUGIN_ID.<command>"   # switch your own timer (manual ones)
"$ACA_BIN" new / start / stop / fork / rename / move / rm
```

`meta set` is how a plugin puts things in the list: names are 1–32 letters, digits, `_` or `-`; values are cut to 80
characters; with `--ttl` it disappears on its own. `aca ls` shows it as `[name value]` (only the value for a name starting with `_`); in `--json` it's under `tokens`.

## The contract (api 1)

`api = 1` in the manifest says the plugin follows this version (unset also means 1; a version newer than this aca won't
load, and linking says to upgrade aca first). Within one version aca only adds things and doesn't change them:

- **May be added**: new optional fields, new environment variables, new events, new fields in events and JSON. When
  reading JSON, skip fields you don't know; don't fail because there's one more.
- **Won't change**: the names, meaning and types of the things below. Removing or renaming one means `api = 2`.

| Stable | Described in |
|---|---|
| Manifest fields | "The manifest" |
| Environment variables passed to programs | "The environment a program gets" |
| Timers, `aca plugin timer --json` | "Timers" |
| Services, `aca plugin service ls --json` | "Services" |
| Events and their fields | "Events" |
| The list view's JSON | "Output of a list view" |
| Agent tools: names, arguments, results | "Commands as agent tools" and below |
| The outer layer of `aca ls --json` / `aca show --json`, and `aca plugin actions --json` | below |
| Output, exit codes, time limits | below |

**Output, exit codes, time limits**

- Exit code 0 = it worked; anything else = it didn't, with no further meaning.
- stdout is the result. stderr: on the command line, in agent tools, and for commands and views in the interface, it's
  shown to the person after stdout. **A list view that succeeded only has its stdout read** (that's the JSON), and its
  stderr goes to the plugin's log (`aca plugin log`); when it fails, both are shown.
- Runs from the interface and `aca plugin view` get at most 120 seconds, agent tools 280 seconds, timers 10 minutes.
  When time is up, the process group gets TERM first, then KILL if it hasn't exited 3 seconds later. `aca plugin run`,
  event hooks and panes have no time limit.
- When the program exits but processes it left in the background still hold its output, aca takes what it has read and
  moves on without waiting for them. Anything meant to keep running in the background should send its output elsewhere.
- stdin: from the command line it's your terminal; from the interface, agent tools, hooks and timers it's empty; with
  `input`, the session's content is read from here.

**JSON that aca prints**

- Stable fields of `aca ls --json` (an array) and `aca show <id> --json` (one object): `id` `title` `state` (running /
  ask: waiting for you / unread: finished and not read yet / idle / error / exited: the agent exited / stopped: not
  running) `tool` `account` `group` `dir` `parent` (who dispatched it) `fork_of` (for a fork: the session it was forked
  from; a fork has no `parent`) `tmux` (the tmux session name) `pane` (the agent's pane) `attached` (how many terminals
  are attached) `conv` (the conversation id) `ask` (the question while it waits for you) `ran` (seconds this turn has
  run) `active` (the last time something happened) `bg` (background tasks) `locked` `created` `order` `tokens` (text set
  with `meta set`) `idle_stopped` (when aca stopped it for idling, drawn ☾ in the list; 0 otherwise) `context` (how full
  its context is, Claude and Codex only, null otherwise: `tokens` its last request sent, `window` (null when not known),
  `percent` of the window, `compacted` (compacted since, no request after: no number yet), `over` (at or over `[router]
  compact_at`: compact it before handing it new work)). `aca show --json`
  also has `work`: the directory it's really working in (where the agent cd'd to, or the repository of the file it last
  changed; `dir` when neither is known), `transcript` (its current conversation record, as the hook last reported it),
  `home` (its config directory) and `peer` (Claude, while it's running: the socket other Claude sessions deliver messages
  to; empty otherwise).
- `aca ls --json` also says where each session runs, whatever the backend: `backend` (`tmux` / `rex`), `session` (what
  holds its tab: the tmux session `$3`, the Rex session `session:…`), `window` (its tab: the window index in that tmux
  session, the Rex window `window:…`), next to `pane`; all three empty when it isn't running. And `attention` (`ask`
  `error` `unread` `running` `idle` `stopped`: `state` with the list's seen / unread marks on, exited counting as stopped)
  and `last` (the last line of its last reply, cut to 100 characters). `--attention` sorts by `attention` in that order,
  the most recently active first within each. `aca attach <id> --json` and `aca next --json` print the session they went
  to the same way (`next`: `null` when none waits).
- `run` in `aca show --json` is aca's own bookkeeping, **not part of the interface**; its fields can change at any time.
- `aca plugin actions --json`: one command per line, `{"id", "title", "contexts", "args", "expose"}`.
- Times: an event's `ts` is in milliseconds, everything else in seconds. JSON is printed compactly on one line; read it
  with `jq`, don't take it apart with sed (the layout isn't part of the interface).

**Names**

- Agent tool names are `<plugin id with dots changed to ->__<command id>`. So the ids of commands exposed to agents
  can't contain `:` or `__`, and two plugins whose ids map to the same name (`a.b` and `a-b`) can't be linked at the
  same time.
- Argument and setting names become environment variables upper-cased, with `-` and `:` changed to `_`: two that map
  to the same name can't be used together.
- Commands, panes and views share one set of ids (`[[keys]]` and the command line look them up by id alone).
- Old forms still work, but the docs only show the new ones: `[[actions]]` = `[[commands]]`, `ACA_PLUGIN_ACTION_ID` =
  a command's `ACA_PLUGIN_ENTRYPOINT_ID`, `[agents.claude] plugin_dir` = `[agent] dir`.

## First-party plugins

They live in the repository's [`plugins/`](../plugins), are compiled into aca and ship with it. The first router start registers `aca.router` automatically. `aca plugin install aca.<name>` needs no path, and a bare `[plugins."aca.core"]` (with no source) in
plugins.toml also installs on another machine with `sync`. Installing means aca writes the compiled-in files to
`~/.local/share/aca/first-party/<name>/` and registers them. That copy belongs to aca: when an aca upgrade changes it,
it's rewritten the next time an agent starts, on `sync`, or when the plugins page opens (the plugins page labels
these "built-in", `aca plugin ls` "ships with aca").

| Plugin | What it gives |
|---|---|
| `aca.delegate` | `/aca:delegate` (a slash command in Claude — typing `/dele` completes to it; a skill in Codex): the lead plans, dispatches workers through aca, checks their work and reports; a worker's transient failures are continued automatically. It also brings `/aca:spec`: one change from proposal to archive (`openspec/changes/<slug>/`), each task done through `/aca:delegate`, done only once verified live. Settings: `worker` (who to dispatch to, default `codex`), `language` (which language to answer you in; empty = yours), `say` (what to say for a worker), `max_continue`, `delay` |
| `aca.router` | Twelve dispatch tools for a project router, plus `groups` for the desk. Its `compact` starts a stopped session first, resuming its conversation; messages sent to a session compacting, or about to, wait until it's done. Also supplies the Claude role files. Disabling the plugin prevents router startup until you run `aca plugin enable aca.router`. |
| `aca.core` | aca's core abilities as agent tools (for both agents): `sessions` to look at sessions, `dispatch` to dispatch a worker (under the caller, optionally on a worktree branch), `message` to pass a message, `wait` to wait (up to 240 seconds per call), `answer` to answer for it, `interrupt` to stop it, `wakeup` to wake itself later (a scheduled message to itself, `aca msg --in`). Only workers the caller dispatched itself can be answered for or stopped. Codex also gets a `wakeup` skill: end the turn instead of waiting minutes inside it, and have aca wake it to check back |
| `aca.gateway` | the MCP gateway, see the next section |
| `aca.peer` | optional zero-control-plane peer collaboration for paired `claude`, `codex` and `agy` sessions, see [Peer collaboration](#peer-collaboration-acapeer) |
| `aca.remote` | remote tasks, entirely in the plugin's script (sh + jq + curl + ssh): runs a long task on another machine in the background; when it ends, the result arrives as a message in the inbox of the session that sent it. In the list's `?`: `r` sends one, `t` lists them (⏎ copies the command to read its log, `x` cancels, `r` collects now), and an entry to test the server; agents get two tools, `run` and `list`. Callbacks first land on a server that's always on ([jobhook](https://github.com/cheny-00/jobhook)); settings: `url`, `token`. A timer that collects every 5 minutes is on only while something is waiting |
| `aca.tailnet` | tailnet mounts, entirely in the plugin's script (sh + jq; needs `jq`): `m` in the list's `?` is a list with one `tailscale serve` per row (and whether its target is listening); ⏎ copies the URL, `x` removes it (and says how to add it back), `a` mounts a local port, `p` turns publishing on or off (with tpub installed). Agents can list; mounting a port is `agent?`, given only when you opt in (`aca plugin allow aca.tailnet add`) |
| `aca.bark` | pushes "finished", "waiting for you to confirm" and "error" to your phone with Bark (not while someone is attached to that session). Settings: `url` (the push URL), `workers` (push for dispatched workers too), `group`; `aca plugin run aca.bark.test` sends a test push |
| `aca.discord` | Talk to the desk in the main channel and to each session in its own thread. `Ctrl+S`, then `c`, switches the plugin and its timer together. See [Discord setup](#discord-setup). |
| `aca.notify` | the same three things as desktop notifications on this machine (not while you're attached to that session). Settings: `command` (a different notification command, with the title and body as its two arguments; when it's empty or fails, `osascript` on macOS and `notify-send` on Linux), `workers`, `attached` (notify even while attached); `aca plugin run aca.notify.test` shows a test notification |
| `aca.copy` | copies commands from a reply, entirely in the plugin's script (sh; needs `fzf`): press Ctrl+Alt+Y inside a session (a hotkey; `y` in the list's `?`) and it finds the code blocks and inline commands in the raw text of the last reply — a single one is copied right away, several pop up to pick by number; each command in a shell code block is listed on its own too. Copies to the tmux buffer, the outer terminal (OSC 52) and the local clipboard. Settings: `inline` (which inline `…` to include), `lines`, `copy` (a different copy command) |

## Discord setup

Set `token` and `channel` to send as the bot. Bot mode uses curl and Python 3.8 or later (`python3`). Invite the bot to the server and grant it **View Channel**, **Send Messages**, **Read Message History**, **Create Public Threads**, **Send Messages in Threads** and **Manage Threads** in that channel, and **Manage Channels** for project channels (below). Public threads inherit the parent channel’s visibility, including in a restricted channel.

- **Project channels.** Each group with a router, other than the desk’s own group, gets a text channel of its own: in the desk channel’s category, with its permission overwrites (so private if it is), named after the group (`fun/manga` becomes `fun-manga`). It’s made the first time something goes there, and each minute while the bot runs; renaming the group renames it, and one deleted in Discord is made again when next needed. A group that’s removed keeps its channel in Discord, forgotten by aca. This takes **Manage Channels**; without it nothing is made (the plugin log says so once an hour, `check` says so, it’s tried again in 10 minutes) and those sessions’ threads stay under the desk channel. Turn `projects` off to keep everything in the desk channel.
- **Where replies go.** Write in the main channel to reach the desk, in a project’s channel to reach its router (with no router there now, the bot says so and forwards nothing), and in a session’s thread to reach that session. The desk and project routers post every turn in their own channel; a session’s thread is made under its group’s project channel, or the desk channel when there is none. A thread made under the desk channel for a session whose group has a project channel now moves the next time something goes there (or on `/aca chat`): a new thread under the project channel, a small “Moved to <#new thread>” line in the old one, which is then archived (Discord can't move a thread). With `projects` off, the desk posts only Discord turns in the main channel and its other turns in its own thread. Discord turns return the full event text (up to 4000 characters), split into messages of up to 2000 characters, even while someone is attached. Other notifications skip attached sessions and skip dispatched workers unless `workers` is enabled. Thread messages start with ✓ for completion, ? for a question or ✕ for an error. Set `mention` to ping one user on the first part of a question.
- **How replies read.** A reply, question or error is turned into markdown Discord shows before it's sent: a table becomes a list (an item per row, its first cell in bold; with three columns or more each other cell after its column's name), headings of level 4 and deeper become bold lines, thematic breaks go, `- [ ]` / `- [x]` become `- ☐` / `- ☑`, `<br>` becomes a line break; nothing inside a code block is changed. When the text starts with a heading, a list, a quote or a code block, the ✓, ? or ✕ (and the @) go on a line of their own. Longer than 2000 characters, it's cut at a blank line, else at a line break, else inside a line; a code block that has to be cut is closed at the end of one message and opened again (with its language) at the start of the next. A question's buttons are on its last message. `/aca show` and cards quote the last reply the same way.
- **Thread lifetime.** The first notification creates a public thread named after the session. Discord’s thread starter is its directory entry. The name follows session title changes. Stopping, archiving or removing the session archives the thread (when it's stopped with `/aca stop` or a card's Stop, the line saying so goes in first); every 10 minutes the bot also archives, as `/aca tidy` does, the threads still open that are: a stopped session's (its program exited too), an archived or removed one's; an idle or unread session's when both its last activity and the thread's last message are over 2 hours old (not one running a turn, waiting for you or failed); the desk's and project routers' own threads from before they posted in their channels; and the bot's threads under the desk channel or a project channel that no session has any more (nobody else's). Only threads are archived: none is deleted, and no session is stopped, archived or removed; a stopped session's thread stays its own. An archived thread reopens on a new message, such as the session's next reply once it's started again or `/aca chat`. If a thread was deleted, the next notification creates a replacement. The desk has a tool of its own, `tidy`, that does the same at once, or only for the sessions it names; it uses it when you ask it to tidy the threads.
- **Taking messages in.** Enable Message Content Intent and set `user` to your Discord user ID (defaults to `mention`). Every minute the bot forwards only that person’s text, oldest first, with `aca msg … --via Discord`. A mention of the bot at the start (the bot itself or the role Discord manages for it) is removed first, and a message that was only that mention isn’t forwarded. Each channel or thread starts from the present and keeps its own read position. The bot checks the active-thread list once and reads only known threads with newer messages. Without a desk, main-channel messages count as seen. If a thread’s session is gone, the bot says so once and forgets the thread. In the main channel, a number in what you write with no ASCII letter or digit right next to it (6 in “6现在什么情况了”, with or without a space, but not 2 in “v2”) and not joined to more digits by `.`, `:`, `/` or `-` (10:30, 1.5, 2026-11-28) gets a line after your words for the desk, which can't see your list, when your last `ls` of the past hour has that line: `(if you mean /aca ls numbers: #6 = “title”, session 3ce27bbd, group kf-lm)`. It's worded as an if, since the number may mean something else (“3点开会”, meeting at 3). A project’s channel gets the same line for its router. In a thread, nothing is added. Run `aca plugin run aca.discord.check` to check channel access, message content and active threads.
- **The bot.** While the plugin is on, the bot runs as its service (`aca plugin service`, see [Services](#services)) and keeps a connection to Discord open. `aca plugin run aca.discord.bot` runs it in the foreground instead (stop the service first, or there are two). It uses the Python library discord.py, pinned to one version and installed into a venv in the plugin's state directory (`~/.local/state/aca/plugins/aca.discord/venv`); nothing is installed anywhere else. The venv is made with the Python the `python` setting names. When that's empty, `python3` from PATH is tried first, taking prebuilt packages only (no compiling, which a new Python may need); if that fails, the venv is removed and made again with `/usr/bin/python3` (the one macOS ships). Each failure goes to the plugin log, the same error at most once an hour, and once every Python has failed the install isn't tried again for 10 minutes. While the bot is connected, your messages are taken in as they arrive, from the same read positions as the minute timer, so nothing is forwarded twice; the timer does nothing while the bot's heartbeat is less than 90 seconds old. Each time it connects or reconnects, the bot catches up on the main channel and the known threads. While a session with a thread runs a turn, the thread shows the bot typing. Discord waits 3 seconds for the answer to a command or button: each interaction gets a thread of its own, never queued behind messages being taken in, typing or the clocks; nothing else is asked of Discord, and no lock another process may hold is waited for, before it's answered; what takes longer is deferred (“thinking…”) and edited in after. An interaction that couldn't be answered gets a line in the plugin log: which subcommand or button, how many seconds after it was made, and what Discord said (the same line at most once a minute). `check` also says whether discord.py is installed, which Python the venv was made with (and its version), and whether the bot is online.
- **`/aca`.** The bot registers one slash command, `/aca`, in the channel's server (invite the bot with the `bot` and `applications.commands` scopes). It's visible to administrators by default; server settings (Integrations) can show it to others. Its descriptions are in English, simplified Chinese and traditional Chinese, following your Discord language. Only `user` can use it, and only in the configured channel, the project channels and their threads; anyone else is told they can't use it and nothing happens. The bot answers from `aca` itself: no session is asked and no agent turn starts. Only what you write in the channel or a thread goes to the desk or a session. Lookups are answered so that only you see them; actions also leave one line in the session's thread. In a session's thread, `session` defaults to that session; in a project's channel, to its router; in the main channel it's required. In a project's channel, `ls` lists that group unless `group` says otherwise, and `new` starts there, in the folder and with the tool its router would start one with. It takes a number from your last `ls` (`/aca show 2`, `/aca stop 2`), a short id from it, a title or an id. A number past your list, or before your first `ls`, is refused rather than tried as the start of an id, unless it has at least two digits and starts exactly one listed id. Completing it offers your last `ls` in its order, numbered (before your first: the active sessions, then the rest of the last 24 hours); typing narrows by number, title, id or group.

  | Subcommand | What it does |
  |---|---|
  | `ls [show] [group]` | One numbered line per session: state, title, short id (the first characters that tell it apart, as `aca ls` in a terminal shows them), group, idle time and a link to the thread if there is one. `show` picks which: `active` (the default: running, needs you, unread, error), `idle`, `stopped` (including those aca stopped for sitting idle), `recent` (anything that did something in the last 24 hours, latest first) or `all`. The last line counts the other kinds. The numbers stay yours, per Discord user, until your next `ls`. Below the list, a button for each of the first 20 numbers and a menu of the first 25 (each says its number and group): either shows that session's card (see below) |
  | `chat session` | Opens the session's thread: creates it, or reopens an archived one. From then on its completions, questions and errors go there, even for a worker with `workers` off |
  | `new prompt [tool] [group]` | Starts a session with these words and opens its thread with them as the first message. `tool` defaults to the `new_tool` setting, else the desk's tool and account; `group` to the scratch group |
  | `show [session]` | State, folder, account, last reply |
  | `screen [session] [lines]` | The last lines of its screen (default 40), without spaces at the ends of lines, runs of more than 20 `─` `━` `═` cut to 20, and no blank lines twice in a row |
  | `answer answer [session]` | Answers what it asks; `answer` completes to its current options |
  | `interrupt`, `stop`, `start`, `restart [fresh]`, `rename title`, `archive` | The `aca` command of the same name |
  | `projects` | The desk first (its state and channel), then a line for each group with a router: the router's state, the project channel, and how many of the group's other sessions are running, need you, are idle (unread and failed included) or stopped (none at 0); the groups without a router in small text last. A button per router (the desk first) shows its card. Lists everything wherever it's used |
  | `threads` | The known threads and what their sessions are doing now, with an “Archive idle and ended” button (as `tidy`) |
  | `tidy` | Archives the threads due now, by the rules under thread lifetime above (threads only: none deleted, no session touched) |
  | `help` | This list |
- **Session cards.** A number under `ls`, or a pick in its menu, answers with the session's card, which only you see: its state, title, short id and group; its state, account and idle time; the start of its last reply. While it waits for you, its question comes last with the buttons that answer it. One row of buttons fits its state: Open thread (as `chat`), Screen (not for a stopped one), Interrupt while it runs a turn, Stop while it's up or Start once it's stopped; each does what its subcommand does, a line in the session's thread included. The buttons name the session by id, so they still work after another `ls`; if the session is gone by then, you're told so. Answering on a card keeps the card's own row.
- **Buttons on questions.** A permission prompt's message has Allow, Deny and Screen buttons. A single-choice question has a button per option, or a menu when there are more than five. Posting them doesn't need the bot online; pressing does. A press turns the message into “… Answering: 1 xxx” at once, without its buttons, then answers only while the session still asks that question: answered, it says “✓ Answered”; changed, it says so; when `aca answer` fails, the buttons come back and only you are told why. On a card it's the same, and the card's own row stays. Once the question is answered (there, in the aca interface or with `aca answer`), the message loses its buttons and says who answered what. They also go when the turn ends or another question comes.
- **Answering by typing.** While a session waits for your answer, typing where it posts answers it: its thread, the main channel for the desk, a project's channel for its router. A single-choice question (one at a time): an option's number at the start of what you write (`1`, `1可以`, `2, then…`, `3. ok`; not `12点开会` with four options, not `v2` or `1.5`) picks it, and when more follows, your whole message then goes to the session as usual, after the answer. Several questions at once, multiple choice, or words that don't start with an option's number: the question is closed first (Claude gets Esc, then stops and waits for you), then your message goes in. A permission prompt: the whole message (without punctuation) being `yes`, `y`, `ok`, `允许`, `可以`, `同意` or `好` allows, `no`, `n`, `拒绝`, `不行` or `不要` denies, and nothing more is sent; anything else denies, then goes in as what to do instead. The question's message then loses its buttons and says what you answered there. When it can't be answered (the question just changed, the session isn't running, another tool can't have a question closed yet), your message goes in anyway and a line there says why. While the desk asks you something, a number at the start of what you write in the main channel counts as the option's number, and no `/aca ls` line is added for it; otherwise the line is added as before.
- **Webhook only.** Set `url` alone to keep the original webhook notifications and previews (requires jq). `username` sets the webhook sender name. With both `token` and `channel` configured, the bot sends under its own Discord name. `aca plugin run aca.discord.test` posts a test message.

## MCP gateway

Install and enable [`aca.gateway`](../plugins/gateway) to share stdio servers. Each agent with gateway
tools gets an `aca` relay (`aca plugin gateway connect`). The first relay starts the gateway and connects
over a local Unix socket. Direct servers can run alongside it.

The gateway offers plugin MCPs, agent commands and selected `[mcps.<name>]` entries. A server's tools
are named `<server>__<tool>`. Agent commands keep `<plugin>__<command>`. Each client's list follows
its group, agent, account and per-session switches. Calls carry `dev.aca/session` in `_meta`.
A session server also gets `ACA_SESSION_ID`.

`[agent.mcp] via` defaults to `"auto"`. It uses the gateway when enabled and attaches directly otherwise.
`"direct"` and `"gateway"` force a route. Project scope and lazy discovery require the gateway and
conflict with direct mode. When the gateway is off, these and gateway-only servers stay unavailable.
For user entries in `[skills.<name>]` and `[mcps.<name>]`, select with `global = true` or bind to the
exact group. Apply the `agents` filter, validate the definition and then choose the route.
The old `servers` list still works for unbound user MCPs with `global` omitted. See
[how aca picks a mount](configuration.md#how-aca-picks-a-mount).

```toml
[plugins."aca.gateway"]
source = "~/src/aca/plugins/gateway"
settings = { servers = ["web", "playwright"], idle_minutes = 10 }
```

| `scope` | One process per | Default connected `idle_minutes` | After the last connection |
|---|---|---:|---|
| `shared` (default) | server | 10 | Up to 2 minutes |
| `project` | worktree root | 5 | Up to 2 minutes |
| `session` | session instance | 0 | Exit when calls finish |

Set `idle_minutes` on a server to change its connected timeout. Zero keeps it running while connected.
Initial discovery and real calls count as activity. Repeated listings and pings don't extend the timer.
Active calls are protected. With no clients or calls left, the gateway's own `settings.idle_minutes`
(default 10, minimum 1) takes precedence over any remaining grace period and the gateway exits.

With `lazy = true` (default false), the first discovery saves the tool schema under
`<state>/gateway/schemas/`. A valid hit lets `tools/list` return for up to 24 hours without starting
that server. The first call starts just the selected instance. If the schema or negotiated protocol
changed, aca rejects the old call and requests a fresh listing. Claude, pi, omp and opencode can refresh
in place. Each stays marked as waiting until its new list is delivered. For Codex use `aca restart <id>`.
Restart any agent to pick up changes to skills, direct mounts or the relay itself.

```sh
aca mcp status --json
aca mcp restart search --project .
aca mcp log search --project .
aca mcp stop --session <id>
aca mcp stop --all
aca mcp off <id> search
aca mcp on <id> search
aca show <id> --mounts
aca skill ls
aca skill bind review team
aca skill unbind review team
aca skill sync
```

Use a server name to select its instances, narrow it with `--project` or `--session`, or use a unique
instance ID prefix from `aca mcp status`. A log needs a single instance. Restart clears the instance
for the next request. `aca mcp stop --all` leaves the gateway available. `aca plugin gateway stop`
also stops the gateway. The older `aca plugin gateway status`, `restart`, `log`, `add`, `drop` and
`import [--apply]` commands remain available. In the interface use `M` for bindings and session
switches, or `P` then `m` on the gateway for instance controls.

- **Bringing in MCP servers from your accounts**: `import` reads the top-level `mcpServers` in `.claude.json` in Claude
  account directories and `[mcp_servers]` in `config.toml` in Codex account directories. Entries with the same name
  and the same definition are merged into one; HTTP ones (the gateway only takes stdio for now) and ones defined
  differently in different places are marked and not moved. `--apply` writes them to `[mcps.<name>]` in aca's
  config.toml (entries already there are left alone) and moves them into the gateway. The copies in your accounts stay
  as they are: while the gateway is on, agents see both, so once you've checked that everything works, delete them
  from the accounts yourself.

Use `aca mcp bind <name> <group>` or `unbind` for group changes. SQLite v8 stores these with skill
bindings in `groups.mounts`. The automatic migration also adds `v1_forbidden` and `group_restores`
for legacy connection checks and safe restore retries. See [upgrading](configuration.md#upgrading-and-recovering).

## Peer collaboration (`aca.peer`)

[`aca.peer`](../plugins/peer) is **off by default**. Ordinary sessions and unsupported agents (`pi`, `omp`,
`opencode`, and external clients) pay zero token overhead and receive no peer MCP server, no peer rules, no
`.cap` token, and no `state/peer` write root.

```sh
aca plugin install aca.peer
aca plugin peer bind <session-a> <session-b> [--max-rounds N]
aca plugin peer list [--rows | --json]
aca plugin peer reset <session>
```

- **Owner-only host commands.** `aca plugin peer bind|reset|list` and `aca plugin run/view aca.peer.*`
  enforce `store.is_owner()`, rejecting calls from sessions carrying `ACA_SESSION_ID`. In the interface, press
  `p` to open the `pairs` view and `x` to confirm unbinding (the owner menu wrapper works even while a
  session row is highlighted).
- **Bind without restart.** Sessions launched while `aca.peer` is enabled for a supported built-in agent
  (`claude`, `codex`, `agy`) mount the sibling `aca-peer` binary upfront. Calling `aca-peer` before binding
  fails with `NOT_PAIRED`; once bound, the four narrow verbs (`submit`, `read`, `ack`, `reply`) work
  immediately without restarting either session.
- **Scope and settings in `plugins.toml`.** Limit which agents receive peer access with `agents` and set the
  default round cap with `settings.max_rounds` (default `3`):

  ```toml
  [plugins."aca.peer"]
  agents = ["claude", "codex", "agy"]
  settings = { max_rounds = 3 }
  ```

  Disabling `aca.peer` or removing a running session's agent from `agents` makes peer calls fail closed
  immediately with `PLUGIN_DISABLED` and marks that session stale until restarted. `list` and `reset` remain
  usable while disabled.
- **Zero-control-plane binary and graceful degradation.** The standalone `aca-peer` executable exposes only
  `submit`, `read`, `ack`, `reply` and `mcp` (unknown/control-plane verbs exit `2` with `UNKNOWN_COMMAND`).
  If `aca-peer` is missing beside `aca`, ordinary startup is unaffected (`aca.peer:missing-bin`, not marked
  stale until the binary appears). A version mismatch between `aca` and `aca-peer` or `.cap` fails with
  `VERSION_MISMATCH`.
- **Zero global config pollution.** Peer mounts are injected strictly via per-launch CLI flags (`--mcp-config`
  coexisting with `aca.gateway` and `--settings` for Claude, `--add-dir <ACA_HOME>/cache/peer-agy` plus
  `--settings` for agy, and temporary `-c` `writable_roots` for Codex). `aca` never modifies `~/.claude*`,
  `~/.codex*`, `~/.gemini*`, or project config files. `aca plugin remove` and `unlink` sweep
  `<ACA_HOME>/cache/peer-agy/` safely.
- **Automatic post-commit doorbell and Codex turn-ending contract.** Every committed `submit` or `reply` (via
  CLI or MCP) automatically wakes the paired counterpart with one fixed, single-line pure-ASCII doorbell:

  ```text
  [aca.peer] origin_kind=peer_agent request_id=<32-lowercase-hex> round=<n> state=<SUBMITTED|REPLIED> action=peer_read
  ```

  Claude and agy receive this exact literal; Codex's queued wire format appends one ASCII space and the
  receipt suffix (`[aca queue <uuid> <msg-id>]`) on the same line with no embedded newlines. Doorbells are
  delivered one per batch (never merged with ordinary messages or router handoffs), bypass the 20-message
  sender throttle, deduplicate by `(request_id, state)`, and emit `message.sent` with `kind = "peer"`.
  Because a sandboxed Codex session defers delivery via a host kick file flushed at turn end, **Codex must
  end its turn immediately after `submit` or `reply` so the host `Stop` hook flushes the doorbell — never
  poll in the same turn waiting for the counterpart's reply.**
- **Named ACL exception across `private` groups and closed-cage boundary.** Active peer pairs may wake each
  other across `private` groups (`share <-> private` in both directions and between two different `private`
  groups) strictly for valid peer doorbells whose binding generation matches the live pair. Ordinary `aca msg`
  and notices remain bound by standard group ACL rules. Only `aca plugin peer reset` revokes the exception;
  running `aca plugin peer bind` again after `reset` mints a new binding generation so prior-generation
  tickets and queued doorbells remain rejected, whereas re-running `bind` on the active pair keeps its
  existing generation and does not revoke it. Closed sandboxes with `delegate = false` are never bypassed.
- **Sibling degradation, session diagnostics, and upgrade re-bind.** `aca-peer` locates the sibling `aca`
  binary beside itself (never reading `ACA_BIN`) and waits up to 5 seconds for enqueue. If the sibling `aca`
  is missing, exits non-zero, or times out, the committed `submit`/`reply` still exits `0` with its unchanged
  JSON response; `aca-peer` prints one diagnostic line to `stderr` and records a diagnostic entry
  (`channel = "peer"`, `phase = "wake"`) on the calling session (`aca inbox <caller> --diag --json`). Pairs
  bound before upgrading have an empty binding generation and will not auto-wake; re-run
  `aca plugin peer bind <session-a> <session-b>` once to backfill the generation (takes effect from the next
  ticket onward).

## plugins.toml: which plugins you want

`~/.config/aca/plugins.toml` lists the plugins you want, the way vim-plug lists them in your vimrc. Keep it with your
dotfiles, and on another machine a single `aca plugin sync` sets them all up.

```toml
[plugins."aca.delegate"]
source = "~/src/aca/plugins/delegate"   # a local directory = link; a git URL / owner/repo = clone
agents = ["claude:*", "codex:work"]    # which "tool[:account]" get what it brings; default: every agent the manifest names
settings = { max_continue = 3 }        # overrides the manifest's defaults
tools = ["dispatch"]                   # which tools agents get (see "You decide")
keys = { tasks = "T" }                 # keys in the list's ?

[plugins."owner/gh-glance"]
source = "owner/gh-glance"
ref = "v1.2"                           # pinned to a tag / branch / commit
enabled = false                        # disabled for now
```

- Installing, removing, enabling, disabling and changing settings from the command line or the interface (`P`) update
  this file as they go: only that plugin's lines change; everything else, comments included, stays as it is.
- When you edit it by hand, `aca plugin sync` makes this machine match it — installs what's missing, removes what isn't
  listed, and enables or disables as written. In the interface, `e` on the `P` page opens it (at the highlighted
  plugin's section) and syncs when you come back; for changes made elsewhere (pulled in with your dotfiles), the bottom
  of the plugins page says how it differs from this machine, and `S` syncs.
- `plugins.lock` records the commit of each plugin installed from git: `sync` installs exactly those (so another machine
  ends up the same), and `update` changes it after pulling.
- Changes to settings and `agents` need no sync: the next program run or agent start uses them.
- If the file doesn't exist yet, aca writes one from the plugins currently registered the first time it's needed.

## Installing and debugging

```sh
aca plugin install aca.delegate      # one that ships with aca, no path needed; when done, it lists what the plugin brings
aca plugin install owner/repo        # from GitHub; any git URL works too. Cloned to ~/.local/share/aca/plugins/<id>
aca plugin install <git URL> --ref v1.2   # pinned to a version (update leaves it alone)
aca plugin update [id]               # pull new commits for plugins installed from git (fast-forward only); no id = all. New commits go into plugins.lock
aca plugin sync                      # make this machine match plugins.toml
aca plugin remove <id>               # stop using it: one installed from git is deleted with its directory, a linked one is left alone;
                                     # its hotkeys are unbound. Its own config and state stay (empty directories don't)
aca plugin new ./my-plugin           # create a new plugin (manifest + script); --id sets the id, default me.<directory name>
aca plugin check [dir | id]          # check the manifest (unknown fields named too), the programs and scripts it runs, needs; exit code 1 if anything's wrong
aca plugin link ./my-plugin          # link a local directory (one you're writing; after changing the manifest, link again). install with a local directory links too
aca plugin ls                        # ● enabled  ○ disabled; where it came from; which agents it brings things to; which running sessions need a restart to get them
aca plugin actions                   # commands, panes, views
aca plugin run example.git-glance.refresh top=5 --session 3f2a   # arguments as name=value
aca plugin view aca.remote.tasks     # run a view and print its output
aca plugin setting aca.delegate [worker [codex:work]]   # list the settings / read one / change one (written to plugins.toml); --reset back to the default
aca plugin allow | deny <id> [command…]   # which tools agents get (see "You decide")
aca plugin key [<id> <target> <key>]      # keys in the list's ?
aca plugin pane example.git-glance diff --session 3f2a [--placement window]
aca plugin log example.git-glance    # event hook output; list views' stderr goes here too
aca plugin emit turn.failed kind=transient [--session id] [--plugin id]   # fake an event; hooks run in the foreground
aca plugin timer run aca.remote.collect   # run a timer once now, as if it were due, and print its output
aca plugin disable / enable / unlink <id>
```

Event hooks are started from the hook process and **not waited for**; their output goes to `plugin-logs/<id>.log`.
Commands run in the foreground, and their output goes straight to whoever called them. Panes: `popup` opens in a tmux
popup (or in the foreground of the current terminal when you're not in tmux), `split` opens to the right of the agent's
pane, `window` is a new window in that tmux session.

Examples are in [`plugins/examples/`](../plugins/examples): `git-glance` (an event, a command, a pane and text on the
row). The first-party plugins are ready-made examples too; `aca.tailnet` and `aca.remote` are the most complete (they
only use the plugin interface, with no code inside aca; remote also uses a timer).

**Run an existing Agent Deck script against ACA.** The optional [Agent Deck example](../plugins/examples/agent-deck)
requires Python 3. From the repository root, run these commands to list sessions in Agent Deck's JSON format.

```sh
aca plugin link ./plugins/examples/agent-deck
aca plugin run example.agent-deck.list
```

For a script that invokes `agent-deck` directly, set `PATH` only for that process, for example
`PATH="$PWD/plugins/examples/agent-deck:$PATH" ./my-script`. The adapter supports `version`, `list -json`,
`session current` and `session show <id-or-title>`. Both JSON flags (`-json` and `--json`) work.
Lookups use `aca ls --json --no-screen`, omit launch arguments and reject ambiguous names and partial IDs.
The adapter rejects other commands, including `send`. Use `aca import agent-deck` or `aca adopt` for migration.
Adapted from [rapirent's contribution](https://github.com/cheny-00/aca/pull/1/commits/f33c9cac50e2645992baf93488a08ea6eddefb61).

aca records what plugins gave an agent when it started, in the session's runtime state (`mounts`). When you later
install, remove, enable or disable plugins or change `agents`, `aca plugin ls` and the plugins page name the running
sessions that started with something different from what they'd get now: restart them to pick it up.

[`plugins/delegate/`](../plugins/delegate) (`aca.delegate`) is ready to use. It gives Claude a `/aca:delegate` command
(typing `/delegate` completes to it) and Codex a skill called delegate: the lead plans, hands the work to workers with
`aca new -w` (setting `worker`, default `codex`; each in its own worktree), waits for them with `aca wait` (Claude in
the background, Codex in the foreground with `--any`), checks the work itself and reports. When a dispatched worker's
turn fails on a rate limit or overload, its event hook says something for it a little later (setting `say`, at most
`max_continue` times, `delay` apart). The same plugin brings `/aca:spec` (a skill called spec in Codex): a change's
proposal, design and tasks live in `openspec/changes/<slug>/`, each task goes through `/aca:delegate`, and the change is
done once it is deployed, seen to have rolled and verified live, then archived; briefs, worker results and the verify log
go in `doc/spec/<slug>/`. The repo's own checks, deploy route and live checks are written in its
`.claude/spec-profile.md`. Install it with `aca plugin install aca.delegate`.

## Differences from herdr plugins

| herdr | aca |
|---|---|
| `herdr-plugin.toml` | `aca-plugin.toml`; actions, events and panes are written the same way; it adds command arguments, settings, `if` on events, and the part for agents |
| `HERDR_*` environment variables | `ACA_*`, one for one |
| a server that stays running, a socket API, `events.subscribe` | no process that stays running: events are an append-only file, read with `aca events -f` |
| `pane.report_metadata` tokens | `aca meta set` |
| pane placement: overlay / popup / split / tab / zoomed | popup / split / window (all tmux's own) |
| `[[startup]]` | none: there's no server to wait for. For something that runs every so often, write `[[timers]]`; for something that stays running, `[[services]]` (aca sets up launchd for both) |
| `[[keybindings]]` | `[[keys]]`: bound in the list's `?` (`?` then that key), so they don't fight aca's own keys; they're only defaults, which you change in plugins.toml |
| | `[[views]]`: a program's output in aca's full-screen reader, so a plugin doesn't need an interface of its own |
| `plugin install <GitHub>` | `aca plugin install owner/repo` (any git URL; `--ref` pins a version), `update`, `remove` |
| | `[agent]`: brings a plugin directory (skills, slash commands) and an MCP server to the agents aca starts |
| | `plugins.toml` + `plugins.lock` + `aca plugin sync`: managed declaratively; agent tools and keys are also yours to set here |
| | `input`: hands the session's last reply / screen to the plugin (like a kitty kitten reading a window's content) |
| | `~/.config/aca/user/`: small additions without making a plugin |
| `[[link_handlers]]`, `[[build]]` | not built yet |
