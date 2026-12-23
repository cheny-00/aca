# Development

English | [简体中文](development.zh-CN.md)

How to build, test and release aca from a checkout of this repository.

```sh
cargo test                               # unit tests and end-to-end tests (needs tmux; they start an isolated server)
cargo clippy --all-targets               # lints; don't run cargo fmt over the whole tree, it isn't formatted yet
./install.sh                             # build this checkout and install it
```

Four crates, each depending only on the ones before it: `crates/aca-core` (the session backend, a
library), `crates/aca-records` (reads what each agent writes down itself: conversation records, usage and
cost, quotas, the directory a session really works in; draws nothing), `crates/aca-tui` (the interface)
and `crates/aca` (the command line, and the entry point of the interface). The modules inside `aca-core`
are layered; the layers are listed at the top of `crates/aca-core/src/lib.rs`, and a module never uses one
above its own. Bundled plugins are in `plugins/` and are compiled into the binary. Each command's usage and help text lives in one table
in `crates/aca/src/help.rs`; the interface keys are described in `crates/aca-tui/src/keys.en.txt` and
`keys.txt`.

### History search across harnesses

Both clients use the search rules in `aca-records`. For a new harness, check the account, project
and conversation ID in `transcript.rs`, parse turns in `dialog.rs` and enable card reads in
`history/card.rs`. Test duplicate names, foreign accounts, file replacement and damaged logs with
synthetic records. Use a fixed path when available. Extend `transcript/locator.rs` for directory discovery.

- One query or refresh shares a `RecordLocator`. It caches candidate paths by harness and account root
  and checks for directory changes. Each read still needs attribution checks. Tasks and notes belong
  only to the current viewer's in-memory snapshot.
- `history/score.rs` owns terms, fields and weights. `history/index.rs` builds reusable text on the
  first query. Reuse the previous matches only if the new terms imply every previous term. Keep
  matches hidden by deduplication, filters or pagination in this set.
- `history/search.rs` serves CLI queries. A body match earns one point per term, below every card
  field. This determines the exact score of a candidate if it matches. `--full -n K` issues reads
  in rank order, stops issuing work after K hits and waits for outstanding reads before truncation.
  When changing weights, check order, snippets and turn numbers against the first K exhaustive hits.
- `aca-tui/src/history/loader.rs` sends a preview and then batches updates from one refresh.
  `history/finder.rs` merges sources by session ID, preferring live rows while running and history
  cards after a stop. A change of viewer or visibility invalidates the index and pending requests.

### Manual testing and releases

**Keep manual tests isolated.** Set `ACA_HOME=<a temporary directory>` to keep configuration, the session
database and state out of your real ones, and `ACA_TMUX_SOCKET=<a name>` to use a separate tmux server.
`aca ui --snapshot 100x30 [keys]` renders one frame of the interface as text without doing anything. If
you start test agents by hand from inside an agent session, clear the outer session's variables first
(everything starting with `CLAUDE`): a tmux server passes the environment it was started with to every
session, and `CLAUDE_SECURESTORAGE_CONFIG_DIR` in particular makes an inner Claude use the outer
account's login. aca strips these itself when it starts an agent; hand-written test scripts do not.

To publish a release, push a tag such as `v0.1.0`. The workflow in `.github/workflows/release.yml` builds
the binaries that the install script downloads.
