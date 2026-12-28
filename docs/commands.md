# Everyday commands

English | [简体中文](commands.zh-CN.md)

The commands you will use most, one example each.

Everything the interface does has a command. A session id can be shortened to its first few characters,
or you can use the session's title instead.

```sh
aca new claude ~/code/app                 # start a Claude session in a directory
aca new codex . -t "fix login" -g work    # give it a title and put it in a group
aca new claude:work . --say 'read the README first'    # use the account named "work", with an opening message
aca ls                                    # the list
aca ls -g work                            # sessions in this exact group, with their open ticket numbers
aca attach 3f2a                           # go in (Ctrl+Q comes back)
aca send 3f2a -m 'go on with step two'    # type a message into a session and press Enter
aca wait 3f2a                             # block until it finishes a turn, asks something, or fails
aca answer 3f2a 2                         # answer its question with option 2
aca interrupt 3f2a                        # it went the wrong way: stop the current turn
aca stop 3f2a && aca start 3f2a           # stop, then start in place
aca chdir 3f2a ~/code/app-v2              # move a session to another directory, keeping its conversation
aca restart 3f2a --dir ~/code/app-v2      # change directory and always start in the new directory
aca fork 3f2a -t "try another approach"   # branch a new session off its conversation
aca rename 3f2a "login page rework"       # the tmux session is renamed too
aca cost                                  # usage and cost
aca help                                  # every command on one screen; aca help <command> for details
```

A Claude router starts a new conversation with a handoff on both `aca start <id>` and `aca restart <id>`.
`aca msg <id> '…'` wakes a stopped Claude router. `aca stop --idle 3h` uses the router's own
`[router] idle` setting for it. A Codex router stays up when idle, holds messages while stopped and resumes on start.

Watch a ticket when you want its dispatcher notified. New tickets start unwatched. On an existing ticket,
omitting both switches keeps its setting. For example, for ticket 9 and a session named `worker`:

```sh
aca task add -g work -t "fix login" --watch
aca task give 9 worker --no-watch
aca task set 9 --watch
aca new claude --task 9 --no-watch       # hand it to a new session with watching off
```

In a terminal the output is laid out and colored; piped into another program it is plain text. Add
`--json` to `ls`, `show`, `new`, `adopt` and `chdir` for machine-readable output.

## Change a session's directory

Move a registered session to another directory without losing its registration or conversation — including a stopped session whose old directory was deleted:

```sh
# After cleaning up a git worktree, move the session back to the main checkout and resume
git worktree remove ~/code/app-wt
aca restart 3f2a --dir ~/code/app

# After renaming a project directory, point the session at the new path
mv ~/code/old-name ~/code/new-name
aca chdir 3f2a ~/code/new-name            # running sessions restart; stopped sessions stay stopped
```

Use `aca chdir <id> <dir> --no-restart` to update a stopped session without starting it, or `--fresh` to start a new conversation in the new directory. In `aca ui`, press `C` on a registered session (`^T` toggles keep conversation / `--fresh`).

- **Group unchanged**: `chdir` only changes the working directory; use `aca move` to change the group.
- **Tool support**: Claude copies its conversation record to the new project folder, Codex resumes in the new directory, and Antigravity and shell keep working. `pi`, `omp`, `opencode`, and custom declared tools only support `--fresh` once they have an existing conversation (sessions that have never spoken work without `--fresh`).
- **Relative arguments & paths**: session-level relative `--settings` paths are rewritten to absolute paths when the old file still exists, or validated against the new directory; tool/account `--settings` are validated without rewriting; Codex `-C`/`--cd` pointing to the old directory is refused; other relative path arguments print a warning. Relative peer `artifact_ref` paths resolve against the new directory after migration.
- **Restricted directories**: non-owners cannot move sessions into or out of restricted directories. If an owner moves a session out of a restricted directory, anyone who can see that session can also read its earlier conversation history.

## Create Rex sessions and blocks

Start Rex locally. Use `--backend rex` for one launch without changing your default backend. ACA puts agents in the same group into one Rex session, each in its own tab and terminal block.

```sh
aca new codex . --backend rex -g app
```

Run `aca ls --json` in tmux, Tern or Rex to see the owning `backend` and `pane` for each running session. Use the session ID with `show`, `screen`, `send`, `answer`, `restart`, `stop` and `history add` from any of these backends. For example, running `aca restart <id>` from tmux restarts a live Rex session in its original block.

If Rex is unreachable or ownership is ambiguous, the list shows `state: "unknown"` and ACA declines operations on that session. Check the Rex server and `REX_SERVER` before retrying. Running `aca start <id>` on a session already running in another backend reports its current location.

In `aca ui`, registered sessions in the same workspace share a list. Ordinary terminals keep the current host's visibility rules. Press `F` then `r`, `t` or `m` to filter by Rex, Tern or tmux. Press `Esc` to clear the filter.

- **Open** with `Enter` to visit a session on its current backend. The resident Rex overview creates or reuses a dedicated Rex block for tmux. Press `Ctrl+Q` to return. To jump into Rex from another terminal, connect a single Rex.app client and enable Remote Control.
- **Create** with `n` or `N`. The current host supplies the default backend. To change it for this session, press `←` in the tool menu or directory field, choose with `↑↓` and press Enter. Esc keeps the previous choice.
- **Move** a registered session with `B`. Select the destination with `↑↓` or `Tab` and confirm with `y`. A running session must be idle and have a resumable conversation. ACA resumes it on the destination with the same session ID. To move into Rex from the command line, run `ACA_BACKEND=rex aca start --take <id>`.
- **Adopt** a supported agent started manually in a Rex block. Select its block in the Rex overview, press `A`, review the detected agent and press `y`. Use `aca release <id>` to leave it running independently. Stopping an adopted agent keeps its original shell open.

Rex starts the ACA runner directly, without waiting for a shell prompt or pasting a command. In the overview select a row, press `d`, then confirm with `y`.

| Selected row | Delete with `d` | Stop with `D` |
| --- | --- | --- |
| Managed conversation | Stop the agent, close its block and move the conversation to History. Undo with `Ctrl+Z`. | Close its block and keep the entry on the main list. Resume with `Enter`. |
| Plain terminal or extra split | Close this block permanently. | Confirm and close this block. |

Other splits in the same tab stay open. If another program is running in a login shell left by an older build, exit it before closing the session.

For plain terminals, create a session with its first terminal, add a tab to it, then split the new tab on the right. Plain terminals have no ACA agent registration.

```sh
sid=$(aca rex session new playground)
block=$(aca rex block new --session "$sid")
aca rex block new --beside "$block" --cwd . --json
```

Add `--below` for a vertical split. Omit the command to open a shell, or pass a program and arguments after `--`. Each creation command accepts `--json` to return `session_id`, `window_id` and `block_id`. Use full IDs to target existing sessions and blocks.
