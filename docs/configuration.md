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
remove_after = "30d"                      # delete sessions stopped this long (into the trash, ^Z / b brings
                                          # them back within a day); "never" or unset keeps them. Pinned ones
                                          # and ones with a draft are never deleted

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
| `[router]` | Model and effort at the start of each Claude router shift. The interface and incoming messages check its own idle limit. How full a session's context has to be before routers compact it ahead of new work | [Router shifts](many-sessions.md#let-one-session-dispatch-for-you) |
| `[inbox]` | What a session that was handed work tells the session that handed it over: done, failed, and so on | `aca help msg` |
| `[keys]` | The key aca binds in tmux to go to the next session waiting for you | [Keys](keys.md) |
| `[login]` | Which browsers a login link can open in; logging in on another device when you are on SSH | `aca help config` |
| `[ui]` | Language; order of the `n` menu, and entries hidden from it | `aca help config` |
| `[sandbox.<name>]` | A cage reached over ssh, with directories of this Mac mounted at the same path; an account bound to it starts only inside | [Accounts](accounts.md#an-account-kept-in-a-sandbox) |
| `[mcps.<name>]` | Your catalog of MCP servers: attach one to a project with `M`, or serve it to every agent through the gateway plugin | [docs/plugins.md](plugins.md) |
| `[theme]` `[ime]` `[new_group]` | Theme, input method switching (macOS only), default directory for new groups | Set on the settings page (`Ctrl+S`) |

- `aca help config` shows every setting with an example, and `aca names` the account and tool names you can
  use right now.
- Plugin settings are kept apart, in `~/.config/aca/plugins.toml`, and changed on the plugins page (`P`). See
  [docs/plugins.md](plugins.md).
- Environment variables win over the file for one terminal: `ACA_LANG` (`en` / `zh`), `ACA_THEME`, `ACA_IME`.
  `ACA_HOME` moves all of aca's files to another directory, which is handy for trying things out.
