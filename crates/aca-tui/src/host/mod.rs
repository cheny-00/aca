//! Host-environment and backend-specific TUI adaptation layer.
//!
//! Every tmux / Tern / Rex detail used by `aca-tui` is isolated behind two traits here so the rest of `aca-tui`
//! (`data.rs`, `ops.rs`, `create.rs`, `jump.rs`, `lib.rs`, `ui/*`) stays backend-agnostic:
//!
//! - [`HostSurface`]: the outer terminal environment hosting `aca-tui` itself (Tern resident tab, tmux popup/pane,
//!   plain terminal, or Rex overview). Owns resident-home lifecycle, return-origin handoff, session opening,
//!   and which backends are managed together.
//! - [`BackendAdapter`]: each managed session backend shown in the list (`tmux`, `tern`, `rex`). Owns pane
//!   collection/filtering, unregistered row metadata & mutations, filter shortcuts, and jump/origin semantics.
//!
//! Adding full TUI support for a new backend means adding one submodule under `src/host/` and registering it here.

pub mod control;
pub mod plain;
pub mod rex;
pub mod tern;
pub mod tmux;

use std::collections::HashSet;

use aca_core::backend::{self, Kind, Pane};
use aca_core::config::Config;
use aca_core::store::Store;
use aca_core::t;

use crate::data::Session;

/// Filter passed into [`BackendAdapter::collect_panes`] for non-owner scoped views so hidden registered sessions
/// never leak into the pane list as plain unregistered rows.
pub struct HiddenFilter<'a> {
    pub visible: HashSet<&'a str>,
    pub raw: HashSet<String>,
}

/// Drops panes belonging to hidden registered sessions before capture/build.
pub(crate) fn filter_hidden_panes(panes: &mut Vec<Pane>, hidden: Option<&HiddenFilter<'_>>) {
    let Some(h) = hidden else { return };
    let hidden_sids: HashSet<String> = panes
        .iter()
        .filter(|p| !p.id.is_empty() && h.raw.contains(&p.id) && !h.visible.contains(p.id.as_str()))
        .map(|p| p.sid.clone())
        .collect();
    panes.retain(|p| !hidden_sids.contains(&p.sid) && (p.id.is_empty() || !h.raw.contains(&p.id) || h.visible.contains(p.id.as_str())));
}

/// A return-origin handoff written by the outer host when jumping back to `aca-tui` (e.g. Tern `Ctrl+Q`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReturnOrigin {
    pub kind: Kind,
    pub target: String,
}

/// RAII guard for a host's resident TUI home registration. Dropping it cleans up the registration.
pub struct HomeGuard {
    server: Option<control::ControlServer>,
}

impl HomeGuard {
    pub fn non_resident() -> Self {
        Self { server: None }
    }

    pub fn resident(server: control::ControlServer) -> Self {
        server.activate();
        Self { server: Some(server) }
    }

    /// True when `aca-tui` is running in resident host mode (never exits on Enter; pauses refresh on FocusLost).
    pub fn is_resident(&self) -> bool {
        self.server.as_ref().is_some_and(control::ControlServer::is_resident)
    }

    pub fn drain_events(&self) -> Vec<control::ControlEvent> {
        self.server.as_ref().map_or_else(Vec::new, control::ControlServer::drain_events)
    }

    pub fn wake_fd(&self) -> Option<std::os::fd::RawFd> {
        self.server.as_ref().map(control::ControlServer::wake_fd)
    }

    pub fn view_key(&self) -> Option<String> {
        self.server.as_ref()?.view_key()
    }

    pub fn prepare_relaunch(&self) -> std::io::Result<()> {
        if let Some(server) = &self.server {
            server.prepare_relaunch()?;
        }
        Ok(())
    }
}

/// Everything a host needs to open/focus/attach to a session from the interactive TUI loop.
pub struct OpenRequest<'a> {
    /// List row key (`Session::name`).
    pub name: &'a str,
    /// Backend session handle (`Session::tmux`).
    pub target: &'a str,
    /// Registered aca session id, if this row is registered.
    pub reg_id: Option<&'a str>,
    /// Target backend where the session runs (if known).
    pub target_backend: Option<Kind>,
    /// Explicit pane handle to focus (child row, newly split pane, etc.).
    pub focus: Option<&'a str>,
    /// Pane handle recorded on the row itself, if any.
    pub row_pane: Option<&'a str>,
    /// Optional note `(note_key, text)` to paste into the target pane on entry.
    pub fill: Option<(&'a str, &'a str)>,
}

/// Side effects the host asks the TUI app to apply after opening a session.
#[derive(Default)]
pub struct OpenEffects {
    /// Registered session id whose display receipt was verified (`app.note_confirmed`).
    pub confirmed_id: Option<String>,
    /// Mark the row seen in legacy UI marks (`app.mark_seen`).
    pub mark_seen: bool,
    /// Note key pasted into the target pane (`app.note_filled`).
    pub filled_key: Option<String>,
    /// Optional status bar message (`app.flash`).
    pub flash: Option<String>,
}

/// Result of confirming a foreground viewport receipt after returning from `go_in`.
#[derive(Default)]
pub struct ReceiptOutcome {
    pub confirmed_id: Option<String>,
    pub err: Option<String>,
}

/// Optional read-only viewport receipt verified across a foreground attach (used by tmux).
pub trait DisplayReceipt {
    fn cancel(self: Box<Self>);
    fn finish_foreground(self: Box<Self>, target: &str, left: Option<&str>) -> ReceiptOutcome;
}

/// Outcome of opening a session from the interactive TUI loop.
pub enum OpenOutcome {
    /// Host handled it while keeping `aca-tui` running (e.g. Tern resident mode or validation error).
    Stayed { effects: OpenEffects, refresh: bool },
    /// Host switched the client in-place; `aca-tui` should suspend the terminal and exit.
    Exit { effects: OpenEffects },
    /// Host requires handing over this terminal synchronously (`suspend -> go_in -> resume`).
    Foreground {
        effects: OpenEffects,
        entry: crate::data::Entry,
        receipt: Option<Result<Box<dyn DisplayReceipt>, String>>,
    },
}

/// Outcome of opening a single matching session directly from CLI (`aca <keyword>`).
pub enum DirectOpen {
    /// Session opened/focused directly; CLI should exit cleanly.
    Handled,
    /// Returned from foreground attach; clear the keyword filter and show the full TUI list.
    Returned,
    /// Could not open directly; fall through to launching the interactive TUI.
    Fallback,
}

/// Outer terminal host running `aca-tui`.
pub trait HostSurface: Sync {
    /// Backends whose live panes should be collected and managed together in this host.
    fn managed_backends(&self) -> &'static [Kind];
    /// Suppress registered rows we cannot safely distinguish from stopped sessions.
    fn filter_sessions(&self, _sessions: &mut Vec<aca_core::store::Session>) {}
    /// Default backend used when creating a new session in the TUI.
    fn default_new_backend(&self) -> Kind;
    /// Locate this surface's control socket without registering a home.
    fn control_endpoint(&self) -> Option<control::EndpointKey> {
        None
    }
    /// Temporary and restricted views must never register a resident home.
    fn enter_home(&self, _temporary: bool) -> HomeGuard {
        HomeGuard::non_resident()
    }
    /// A resident opened by a local key should accept input on the first frame.
    fn opened_by_key(&self) -> bool {
        false
    }
    /// Consume a pending return-origin written by the host when jumping back to `aca-tui`.
    fn take_return_origin(&self) -> Option<ReturnOrigin> {
        None
    }
    /// Open or attach to a session from the interactive TUI loop.
    fn open_session(&self, req: &OpenRequest<'_>) -> OpenOutcome;
    /// Open a single direct-match session from CLI (`aca <keyword>`).
    fn direct_open(&self, session: &Session) -> DirectOpen;
}

/// Per-backend TUI adapter (one per [`aca_core::backend::Kind`]).
pub trait BackendAdapter: Sync {
    fn kind(&self) -> Kind;

    // --- UI metadata ---
    /// Filter key in the `F` only-menu (`'t'` / `'m'` / `'r'`).
    fn filter_key(&self) -> char;
    /// Whether this backend is always shown in the `F` filter menu once any session has backend metadata.
    fn filter_always_listed(&self) -> bool {
        false
    }
    /// Row label in the `F` only-menu.
    fn filter_only_label(&self) -> &'static str;
    /// Whether this backend's badge uses accent color instead of dim.
    fn accent_badge(&self) -> bool {
        false
    }
    /// Section title for unregistered panes/sessions (`group == "-"`).
    fn unregistered_group_label(&self) -> &'static str;
    /// Target backend when pressing `B` (hop) on a session currently on this backend.
    fn hop_target(&self) -> Option<Kind> {
        None
    }
    /// Message shown when `B` (hop) is not supported for this backend.
    fn hop_unsupported_msg(&self) -> &'static str {
        t!("该后端不支持切换", "this backend can't switch")
    }
    /// Next backend when pressing `^B` in the new-session draft modal.
    fn next_create_backend(&self) -> Kind;

    // --- Key / Pane Ownership ---
    /// If `key` is an unregistered row key belonging to this backend, returns its underlying pane/block handle.
    fn parse_unregistered_key<'a>(&self, _key: &'a str) -> Option<&'a str> {
        None
    }
    /// True if `key` syntactically identifies a session on this backend (e.g. `$3`, `tern:42`).
    fn owns_key(&self, _key: &str) -> bool {
        false
    }
    /// True if raw pane handle `pane` syntactically belongs to this backend (e.g. numeric block id, `%12`).
    fn owns_pane(&self, _pane: &str) -> bool {
        false
    }
    /// Builds `(Session::name, Session::title)` for an unregistered pane on this backend.
    fn unregistered_row_identity(&self, pane: &Pane, own_title: &str) -> (String, String);
    /// Whether tmux-style `attached_sessions` applies to panes of this backend.
    fn tracks_attached(&self) -> bool {
        true
    }
    /// Extra pane-identity env vars stripped when spawning embedded shells inside `aca-tui`.
    fn pane_env_vars(&self) -> &'static [&'static str] {
        &[]
    }

    // --- Collection ---
    /// Collect live panes (after applying hidden and backend-internal filters) and attached session ids.
    fn collect_panes(&self, hidden: Option<&HiddenFilter<'_>>) -> Result<(Vec<Pane>, HashSet<String>), String>;
    /// Whether capturing every pane on every background refresh is expensive (e.g. one subprocess per pane)
    /// and should be limited to panes that need screen inspection or are currently previewed.
    fn lazy_screen_capture(&self) -> bool {
        false
    }

    // --- Unregistered Pane Operations ---
    /// Whether `r` can rename an unregistered row directly on this backend.
    fn can_rename_unregistered(&self) -> bool {
        false
    }
    /// Rename an unregistered row (identified by `Session::name`).
    fn rename_unregistered(&self, _key: &str, _to: &str) -> Result<(), String> {
        Err(t!("该后端不支持重命名未登记项", "this backend can't rename unregistered items").into())
    }
    /// Optional reason why `D` (park pane) is unavailable for an unregistered row on this backend.
    fn park_unregistered_blocked(&self) -> Option<&'static str> {
        None
    }
    /// Stop and delete close only the selected terminal block, preserving its siblings.
    fn closes_single_block(&self) -> bool {
        false
    }
    /// Whether `D` (stop) is allowed on a `Dead` row that still has an open pane/block (e.g. closing an exited Tern tab).
    fn stop_closes_dead_pane(&self) -> bool {
        false
    }
    /// Warning note in the delete confirmation dialog for an unregistered row on this backend.
    fn remove_unregistered_note(&self) -> &'static str;
    /// Close a specific pane on this backend.
    fn close_pane(&self, pane: &str) -> Result<(), String>;
    /// Close an unregistered row (identified by `Session::name`) on this backend.
    fn close_unregistered(&self, key: &str) -> Result<(), String>;
    /// Target string passed to `adopt_plan` when pressing `A` on an unregistered row.
    fn adopt_target(&self, s: &Session) -> String;
    /// If `target` is owned by this adapter, runs `aca_core::adopt::plan_on` for it.
    fn adopt_plan(&self, _store: &Store, _cfg: &Config, _target: &str) -> Option<Result<aca_core::adopt::Plan, String>> {
        None
    }
    /// Line in the adopt confirmation summary saying the tab/session will be renamed.
    fn adopt_rename_note(&self, title: &str) -> String;
    /// Destination pane/session target when pasting a note into a session on this backend.
    fn fill_target(&self, target_sid: &str, focus_pane: Option<&str>, row_pane: Option<&str>, reg_id: Option<&str>) -> Option<String>;

    // --- Return Origin, Jump, & Background Housekeeping ---
    /// Match a return-origin target string to an index in `sessions`.
    fn resolve_origin(&self, sessions: &[Session], target: &str) -> Option<usize>;
    /// Return inside the current filtered view without navigating to another group.
    fn preserve_origin_view(&self) -> bool {
        false
    }
    /// Whether `aca attach --json` / `aca next --json` immediately counts focus as seen.
    fn focus_marks_seen(&self) -> bool {
        false
    }
    /// Annotates `aca ls --json` rows with backend jump letters when supported (Rex).
    fn annotate_jump_keys(&self, _rows: &mut [serde_json::Value], _panes: &[Pane]) {}
    /// Resolves `aca attach --key <letter> --json` when jump keys are supported (Rex).
    fn jump_by_key(&self, _store: &Store, _cfg: &Config, _letter: char) -> serde_json::Value {
        serde_json::Value::Null
    }
    /// Optional background config maintenance run on TUI startup (e.g. refreshing aca's tmux.conf).
    fn refresh_config(&self) {}
    /// Optional host-specific clipboard path (e.g. `tmux load-buffer -w` when running inside tmux).
    fn copy_clipboard(&self, _text: &str, _remote: bool) -> Option<Result<&'static str, String>> {
        None
    }
    /// Optional prefix marker stripped from `[keys]` config strings (e.g. `prefix b` -> `Some("b")`).
    fn strip_prefix_key<'a>(&self, _key: &'a str) -> Option<&'a str> {
        None
    }
    /// Optional multiplexer prefix key string (`C-b`, `C-a`, etc.).
    fn key_prefix(&self) -> Option<String> {
        None
    }
    /// Optional backend-specific CLI subcommand routed through `aca_tui::command`.
    fn command(&self, _name: &str, _args: &[String]) -> Option<i32> {
        None
    }
}

/// All registered backend adapters in UI display order.
pub const ALL_ADAPTERS: [&'static dyn BackendAdapter; 3] = [&tern::TernAdapter, &tmux::TmuxAdapter, &rex::RexAdapter];

/// Default backend kind assumed for panes when `Inputs::pane_kinds` is omitted.
pub const DEFAULT_PANE_KIND: Kind = Kind::Tmux;

/// Returns the [`BackendAdapter`] for `kind`.
pub fn adapter(kind: Kind) -> &'static dyn BackendAdapter {
    match kind {
        Kind::Tern => &tern::TernAdapter,
        Kind::Tmux => &tmux::TmuxAdapter,
        Kind::Rex => &rex::RexAdapter,
    }
}

/// Returns the currently active [`HostSurface`] for this process.
pub fn current() -> &'static dyn HostSurface {
    if tern::is_active() {
        &tern::TernHost
    } else if tmux::is_active() {
        &tmux::TmuxHost
    } else if rex::is_active() {
        &rex::RexHost
    } else {
        &plain::PlainHost
    }
}

/// Backends cycled by `^B` when creating a session.
/// Rex is included only when active/selected because TernHost does not collect or open Rex panes.
pub(crate) fn create_backends_with(include_rex: bool) -> &'static [Kind] {
    static TWO: [Kind; 2] = [Kind::Tern, Kind::Tmux];
    static THREE: [Kind; 3] = [Kind::Tern, Kind::Tmux, Kind::Rex];
    if include_rex { &THREE } else { &TWO }
}

/// Next backend in the `^B` creation cycle after `current`.
pub(crate) fn next_create_backend_with(current: Kind, include_rex: bool) -> Kind {
    let list = create_backends_with(include_rex || current == Kind::Rex);
    let idx = list.iter().position(|&k| k == current).unwrap_or(0);
    list[(idx + 1) % list.len()]
}

/// Next backend in the `^B` creation cycle for the current process/host.
pub fn next_create_backend(current: Kind) -> Kind {
    next_create_backend_with(current, rex::is_active())
}

/// True when `aca-tui` is currently running in resident mode inside a host tab/panel.
pub fn is_resident() -> bool {
    control::is_resident()
}

/// Emergency resident-home cleanup called when releasing the terminal on error/panic.
pub fn release_home() {
    control::release_home();
}

/// Backends shown in the `F` only-menu for the given session list and current backend filter.
pub fn filter_adapters(sessions: &[Session], active_filter: Option<Kind>) -> Vec<&'static dyn BackendAdapter> {
    let current = backend::current_kind();
    ALL_ADAPTERS
        .iter()
        .copied()
        .filter(|a| {
            let k = a.kind();
            a.filter_always_listed()
                || active_filter == Some(k)
                || current == k
                || sessions.iter().any(|s| s.backend == Some(k))
        })
        .collect()
}

/// Resolves the `B` (hop) destination backend for a session whose current/last backend is `cur`.
pub fn hop_target(cur: Option<Kind>) -> Result<Kind, &'static str> {
    let a = adapter(cur.unwrap_or(Kind::Tmux));
    a.hop_target().ok_or_else(|| a.hop_unsupported_msg())
}

/// Infers backend kind from a session/row key prefix (`$3`, `tern:42`), if any adapter claims it.
pub fn kind_from_key(key: &str) -> Option<Kind> {
    ALL_ADAPTERS.iter().find(|a| a.owns_key(key)).map(|a| a.kind())
}

/// Extracts the underlying pane handle if `key` is an unregistered row key for any adapter.
pub fn unregistered_pane_from_key(key: &str) -> Option<&str> {
    ALL_ADAPTERS.iter().find_map(|a| a.parse_unregistered_key(key))
}

/// Returns the adapter owning an unregistered key (defaulting to tmux for plain session names).
pub fn adapter_for_key(key: &str) -> &'static dyn BackendAdapter {
    ALL_ADAPTERS
        .iter()
        .copied()
        .find(|a| a.parse_unregistered_key(key).is_some() || a.owns_key(key))
        .unwrap_or(&tmux::TmuxAdapter)
}

/// Returns the adapter owning a raw pane handle (defaulting to tmux).
pub fn adapter_for_pane(pane: &str) -> &'static dyn BackendAdapter {
    ALL_ADAPTERS.iter().copied().find(|a| a.owns_pane(pane)).unwrap_or(&tmux::TmuxAdapter)
}

/// Infers backend kind for an unregistered target `(key, pane)`.
pub fn kind_for_target(key: &str, pane: &str) -> Kind {
    if let Some(a) = ALL_ADAPTERS.iter().find(|a| a.parse_unregistered_key(key).is_some() || a.owns_key(key)) {
        return a.kind();
    }
    adapter_for_pane(pane).kind()
}

/// Resolves a [`ReturnOrigin`] to an index in `sessions`.
pub fn resolve_origin(sessions: &[Session], origin: &ReturnOrigin) -> Option<usize> {
    adapter(origin.kind).resolve_origin(sessions, &origin.target)
}

/// Plans adopting an unregistered target string across adapters, falling back to the default backend.
pub fn adopt_plan(store: &Store, cfg: &Config, target: &str) -> Result<aca_core::adopt::Plan, String> {
    for a in ALL_ADAPTERS {
        if let Some(res) = a.adopt_plan(store, cfg, target) {
            return res;
        }
    }
    aca_core::adopt::plan(store, cfg, target, &aca_core::adopt::Opts::default())
}

/// True if `var` is a backend pane identity env var that should be stripped from embedded shells.
pub fn is_pane_env_var(var: &str) -> bool {
    ALL_ADAPTERS.iter().any(|a| a.pane_env_vars().contains(&var))
}

/// Prefix token used in hotkey config strings (`prefix b` -> `Some("b")`).
pub fn strip_prefix_key(key: &str) -> Option<&str> {
    ALL_ADAPTERS.iter().find_map(|a| a.strip_prefix_key(key))
}

/// Active multiplexer prefix key string for parsing `[keys]` hotkeys in the TUI.
pub fn key_prefix() -> String {
    ALL_ADAPTERS.iter().find_map(|a| a.key_prefix()).unwrap_or_default()
}

/// Host-specific clipboard copy hook (e.g. `tmux load-buffer -w` when running inside tmux).
pub fn copy_via_host(text: &str, remote: bool) -> Option<Result<&'static str, String>> {
    ALL_ADAPTERS.iter().find_map(|a| a.copy_clipboard(text, remote))
}

/// Background config maintenance across adapters on TUI startup.
pub fn refresh_configs() {
    for a in ALL_ADAPTERS {
        a.refresh_config();
    }
}

/// Host/backend-specific CLI subcommands routed through `aca_tui::command`.
pub fn command(name: &str, args: &[String]) -> Option<i32> {
    ALL_ADAPTERS.iter().find_map(|a| a.command(name, args))
}

/// Exercise real registry, file locks and CLI probes without touching the user's backends.
#[cfg(test)]
pub(crate) fn isolated_history() -> bool {
    history_fixture("tern")
}

#[cfg(test)]
pub(crate) fn isolated_history_start() -> bool {
    history_fixture("tmux")
}

#[cfg(test)]
fn history_fixture(backend: &str) -> bool {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};
    if std::env::var_os("ACA_TUI_HISTORY_FIXTURE").is_some() {
        aca_core::paths::keep_in(aca_core::paths::home());
        return false;
    }
    let dir = std::env::temp_dir().join(format!("aca-h4-{}", aca_core::paths::short_id()));
    fs::create_dir(&dir).unwrap();
    for (bin, script) in [
        (
            "tmux",
            r#"#!/bin/sh
if test -f "$ACA_HOME/offline"; then echo offline >&2; exit 1; fi
if test "$3" = new-session; then touch "$ACA_HOME/spawned" && echo %1; fi
if test -f "$ACA_HOME/live" && test "$3" = list-panes; then cat "$ACA_HOME/live"; fi
if test "$3" = if-shell || test "$3" = kill-pane; then touch "$ACA_HOME/killed"; fi
exit 0
"#,
        ),
        (
            "tern",
            r#"#!/bin/sh
test "$1" = inspect || exit 1
echo '{"sessions":[]}'
"#,
        ),
    ] {
        let path = dir.join(bin);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap(), "--test-threads=1", "--nocapture"])
        .env("ACA_TUI_HISTORY_FIXTURE", "1")
        .env("HOME", &dir)
        .env("ACA_HOME", &dir)
        .env("ACA_BACKEND", backend)
        .env("ACA_TMUX_SOCKET", dir.file_name().unwrap())
        .env("TERN_EXE", dir.join("tern"))
        .env_remove("TERN_DAEMON_SOCKET")
        .env_remove("ACA_SESSION_ID")
        .env_remove("ACA_RUN_GEN")
        .env_remove("ACA_ROUTER_SHIFT")
        .env_remove("ACA_INVOKED_BY")
        .env_remove("TERN_PANE")
        .env_remove("TMUX")
        .env_remove("REX_BLOCK")
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .output()
        .unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    true
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use super::*;

    #[test]
    fn every_backend_kind_has_a_distinct_adapter_and_filter_key() {
        let mut keys = HashSet::new();
        for a in ALL_ADAPTERS {
            assert_eq!(adapter(a.kind()).kind(), a.kind());
            assert!(keys.insert(a.filter_key()), "duplicate filter key {:?}", a.filter_key());
            assert!(!a.filter_only_label().is_empty());
            assert!(!a.unregistered_group_label().is_empty());
            assert!(!a.remove_unregistered_note().is_empty());
        }
        assert_eq!(ALL_ADAPTERS.len(), 3);
    }

    #[test]
    fn create_backend_cycle_includes_rex_only_when_active_or_selected() {
        assert_eq!(create_backends_with(false), &[Kind::Tern, Kind::Tmux]);
        assert_eq!(next_create_backend_with(Kind::Tern, false), Kind::Tmux);
        assert_eq!(next_create_backend_with(Kind::Tmux, false), Kind::Tern);
        assert_eq!(next_create_backend_with(Kind::Rex, false), Kind::Tern);

        assert_eq!(create_backends_with(true), &[Kind::Tern, Kind::Tmux, Kind::Rex]);
        assert_eq!(next_create_backend_with(Kind::Tern, true), Kind::Tmux);
        assert_eq!(next_create_backend_with(Kind::Tmux, true), Kind::Rex);
        assert_eq!(next_create_backend_with(Kind::Rex, true), Kind::Tern);
    }

    #[test]
    fn backend_specific_code_stays_inside_host_module() {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|n| n == "host") {
                        continue;
                    }
                    walk(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }

        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![];
        walk(&src, &mut files);
        let forbidden = [
            "backend::tmux",
            "backend::tern",
            "backend::rex",
            "Kind::Tmux",
            "Kind::Tern",
            "Kind::Rex",
            "TERN_PANE",
            "TERN_RESIDENT",
            "REX_BLOCK",
            "\"tern:\"",
            "ternui::",
            "rexkeys::",
            "tmuxconf::",
        ];

        let mut violations = vec![];
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            for (idx, line) in lines.iter().enumerate() {
                let trimmed = line.trim_start();
                // Stop scanning at the start of an inline unit test module.
                if let Some(after) = trimmed.strip_prefix("#[cfg(test)]") {
                    let rest = after.trim();
                    let next = if !rest.is_empty() {
                        rest
                    } else {
                        lines[idx + 1..].iter().map(|l| l.trim()).find(|l| !l.is_empty()).unwrap_or("")
                    };
                    if next.starts_with("mod ") || next.starts_with("pub mod ") || next.starts_with("pub(crate) mod ") {
                        break;
                    }
                }
                if trimmed.starts_with("//") {
                    continue;
                }
                for pat in forbidden {
                    if line.contains(pat) {
                        let rel = file.strip_prefix(&src).unwrap_or(&file).display();
                        violations.push(format!("{rel}:{}: contains `{pat}`", idx + 1));
                    }
                }
            }
        }
        assert!(
            violations.is_empty(),
            "backend-specific coupling leaked outside crates/aca-tui/src/host/:\n{}",
            violations.join("\n")
        );
    }
}
