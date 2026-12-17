//! Seen / unread (`u`), as the interface marks it on sessions in its own file under ~/.local/state/aca/ui/ ([`Reads`]; the
//! interface's reads.rs uses this one). The core's "finished, not seen" (◐) is about whether anyone attached after it
//! finished, pressed keys in it, or marked it "seen"; plain tmux sessions don't have this, and the core has no "mark
//! unread" either, so the interface layers its own record on top:
//!   seen: entered from aca / marked with u, the time is recorded. With no new output after that it counts as seen (○);
//!        if it ran another round and finished, it's ◐ again.
//!        When u marks a registered session seen, it is also recorded on the core's copy (same as `aca seen`): with only
//!        the time here, "is there new output" looks at the window's last output time, and a screen redraw (the computer
//!        waking up) would make it unread again.
//!   unread: marked with u, ◐ until you go in.
//! Stored in ~/.local/state/aca/ui/read, one per line: `<key>\t<time>` is seen, `<key>\t-` is marked unread.
//! Keys as for notes: a registered session by its id, so renames and restarts follow it.
//! Like pins, reread on every refresh and before every change, so an aca open on the phone and one on the desktop don't
//! overwrite each other.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::backend::Pane;
use crate::backend::route::{Location, Ticket, Viewport};
use crate::paths::{self, Res};
use crate::runtime::{self, Run};

const LOCAL_HOST: &str = "local";

/// ~/.local/state/aca/ui/<name>: the interface's state directory
fn ui_file(name: &str) -> PathBuf {
    paths::state_dir().join("ui").join(name)
}

/// A missing UI file is normal. Unreadable pins or notes must block automatic cleanup.
pub(crate) fn pinned_or_noted(id: &str) -> bool {
    match std::fs::read_to_string(ui_file("pinned")) {
        Ok(text) if text.lines().any(|line| line.trim() == id) => return true,
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return true,
        _ => {}
    }
    match std::fs::read_to_string(ui_file("notes")) {
        Ok(text) => serde_json::from_str::<BTreeMap<String, String>>(&text).map_or(true, |notes| notes.contains_key(id)),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    /// Seen at this time
    Read(u64),
    Unread,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MigratedRead {
    event_seq: u64,
    seen_seq: u64,
    seen: u64,
    manual_unread: bool,
}

impl MigratedRead {
    fn from_run(r: &Run) -> Self {
        Self { event_seq: r.event_seq, seen_seq: r.seen_seq, seen: r.seen, manual_unread: r.manual_unread }
    }
}

#[derive(Default)]
pub struct Reads {
    /// None = in memory only (unit tests, --snapshot)
    path: Option<PathBuf>,
    /// Sibling `<state_dir>/run` directory for on-demand per-id lookups (`None` for in-memory or non-standard paths).
    run_dir: Option<PathBuf>,
    marks: BTreeMap<String, Mark>,
    /// On-demand per-id cache of migrated runtime cursors (`None` = unmigrated/missing), cleared on `reload()`.
    migrated: RefCell<BTreeMap<String, Option<MigratedRead>>>,
}

impl Reads {
    pub fn default_path() -> Option<PathBuf> {
        Some(ui_file("read"))
    }

    pub fn open(path: Option<PathBuf>) -> Self {
        let run_dir = path.as_deref().and_then(run_dir_for);
        let mut r = Reads { path, run_dir, marks: BTreeMap::new(), migrated: RefCell::new(BTreeMap::new()) };
        r.reload();
        r
    }

    /// Cut off from the file once read; later changes stay in memory (--snapshot feeding keys must not write the real file)
    pub fn detached(mut self) -> Self {
        self.path = None;
        self
    }

    /// Backed by the file (not the in-memory kind used by unit tests and --snapshot)
    pub fn live(&self) -> bool {
        self.path.is_some()
    }

    pub fn reload(&mut self) {
        let Some(p) = &self.path else { return };
        self.marks = std::fs::read_to_string(p)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (k, v) = l.split_once('\t')?;
                let m = if v == "-" { Mark::Unread } else { Mark::Read(v.parse().ok()?) };
                Some((k.to_string(), m))
            })
            .collect();
        self.migrated.borrow_mut().clear();
    }

    /// Reads `<state_dir>/run/<id>.json` on demand at most once per reload cycle for `id`, never scanning the directory.
    fn migrated_of(&self, id: &str) -> Option<MigratedRead> {
        if id.is_empty() {
            return None;
        }
        let cached = self.migrated.borrow().get(id).copied();
        if let Some(cached) = cached {
            return cached;
        }
        let run_dir = self.run_dir.as_ref()?;
        let found = runtime::safe_id(id)
            .then(|| run_dir.join(format!("{id}.json")))
            .and_then(|p| runtime::try_load_from(&p).ok())
            .filter(Run::is_migrated)
            .map(|r| MigratedRead::from_run(&r));
        self.migrated.borrow_mut().insert(id.to_owned(), found);
        found
    }

    /// Whether `id` has a migrated runtime state whose sequence/manual fields are authoritative over legacy `ui/read`.
    pub fn is_migrated(&self, id: &str) -> bool {
        self.migrated_of(id).is_some()
    }

    /// Updates the in-memory migrated cursor for `id` immediately after a locked runtime write.
    pub fn note_migrated(&mut self, id: &str, r: &Run) {
        if !id.is_empty() {
            self.migrated.borrow_mut().insert(id.to_owned(), r.is_migrated().then(|| MigratedRead::from_run(r)));
        }
    }

    /// Whether a waiting session still has an unseen event.
    ///
    /// Migrated sessions never let legacy `ui/read` timestamps (`slack`) mask a newer `event_seq` or `manual_unread`.
    pub fn is_fresh(&self, id: &str, key: &str, unread: bool, active: u64, slack: u64) -> bool {
        if let Some(m) = self.migrated_of(id) {
            if unread {
                return true;
            }
            return if m.event_seq > 0 { m.manual_unread || m.event_seq > m.seen_seq } else { m.seen == 0 && self.read_at(key).is_none() };
        }
        self.read_at(key).is_none_or(|t| active > t + slack)
    }

    /// Last visit timestamp for navigation tie-breaking only (never overrides migrated unread state).
    pub fn visited_at(&self, id: &str, key: &str) -> Option<u64> {
        if let Some(m) = self.migrated_of(id) {
            let at = m.seen.max(self.read_at(key).unwrap_or(0));
            return (at > 0).then_some(at);
        }
        self.read_at(key)
    }

    /// When it was seen (marked unread, or never seen = None)
    pub fn read_at(&self, key: &str) -> Option<u64> {
        match self.marks.get(key) {
            Some(&Mark::Read(t)) => Some(t),
            _ => None,
        }
    }

    pub fn unread(&self, key: &str) -> bool {
        self.marks.get(key) == Some(&Mark::Unread)
    }

    /// Record it as seen at `at`. keep: sessions still around; the others are cleared along the way (deleted sessions don't
    /// stay in the file)
    pub fn mark_read(&mut self, key: &str, at: u64, keep: &dyn Fn(&str) -> bool) -> std::io::Result<()> {
        self.set(key, Mark::Read(at), keep)
    }

    pub fn mark_unread(&mut self, key: &str, keep: &dyn Fn(&str) -> bool) -> std::io::Result<()> {
        self.set(key, Mark::Unread, keep)
    }

    /// What the file records (nothing = None); undoing u with `^Z` puts it back with `put`
    pub fn mark(&self, key: &str) -> Option<Mark> {
        self.marks.get(key).copied()
    }

    pub fn put(&mut self, key: &str, m: Option<Mark>, keep: &dyn Fn(&str) -> bool) -> std::io::Result<()> {
        self.set(key, m, keep)
    }

    fn set(&mut self, key: &str, m: impl Into<Option<Mark>>, keep: &dyn Fn(&str) -> bool) -> std::io::Result<()> {
        self.reload();
        self.marks.retain(|k, _| keep(k));
        match m.into() {
            Some(m) => self.marks.insert(key.to_string(), m),
            None => self.marks.remove(key),
        };
        let Some(p) = &self.path else { return Ok(()) };
        let text: String = self
            .marks
            .iter()
            .map(|(k, m)| match m {
                Mark::Read(t) => format!("{k}\t{t}\n"),
                Mark::Unread => format!("{k}\t-\n"),
            })
            .collect();
        paths::write_atomic(p, &text)
    }
}

/// Resolves the sibling `<state_dir>/run` directory when `read_path` lives under `<state_dir>/ui/`.
fn run_dir_for(read_path: &std::path::Path) -> Option<PathBuf> {
    let ui_dir = read_path.parent().filter(|d| d.file_name().is_some_and(|n| n == "ui"))?;
    ui_dir.parent().map(|s| s.join("run"))
}

/// Strictly reads `id`'s legacy mark from `ui/read` without modifying the file; missing file yields `Ok(None)`.
pub(crate) fn read_legacy_mark(id: &str) -> Res<Option<Mark>> {
    let path = ui_file("read");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(crate::tr!("无法读取旧已读记录 {}:{e}", "can't read legacy read marks {}: {e}", path.display()));
        }
    };
    let mut found = None;
    for (idx, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('\t') else {
            if line == id {
                return Err(crate::tr!(
                    "旧已读记录 {} 第 {} 行格式损坏",
                    "legacy read marks {} line {} is corrupted",
                    path.display(),
                    idx + 1
                ));
            }
            continue;
        };
        if k != id {
            continue;
        }
        let mark = if v == "-" {
            Mark::Unread
        } else {
            let ts = v.parse::<u64>().map_err(|_| {
                crate::tr!(
                    "旧已读记录 {} 第 {} 行时间戳无效",
                    "legacy read marks {} line {} has an invalid timestamp",
                    path.display(),
                    idx + 1
                )
            })?;
            Mark::Read(ts)
        };
        found = Some(mark);
    }
    Ok(found)
}

/// Applies the one-time legacy read-state migration to `r` in place while the caller holds `id`'s run lock.
pub(crate) fn migrate_run(id: &str, r: &mut Run, pane: Option<&Pane>) -> Res<()> {
    if r.is_migrated() {
        return Ok(());
    }
    let ui_mark = read_legacy_mark(id)?;
    // Only accept a pane that actually belongs to this session (and matches recorded backend handle if both are present).
    let matched_pane =
        pane.filter(|p| p.id == id && r.backend.as_ref().is_none_or(|b| b.pane.is_empty() || p.pane.is_empty() || b.pane == p.pane));
    // Never clear unread based on current attachment (`p.seen.attached`); only historical attach/touch timestamps count.
    let (last_attached, touched) = matched_pane.map_or((0, 0), |p| (p.seen.last_attached, p.seen.touched));
    let ui_read = match ui_mark {
        Some(Mark::Read(t)) => t,
        _ => 0,
    };
    if ui_read > 0 {
        r.seen = r.seen.max(ui_read);
    }
    let seen_at = r.seen.max(last_attached).max(ui_read);
    if r.done > 0 {
        if r.event_seq == 0 {
            r.event_seq = 1;
        }
        // Matches legacy unread semantics: `seen_at >= done` or strictly later key press (`touched > done`).
        if seen_at >= r.done || touched > r.done {
            r.seen_seq = r.seen_seq.max(r.event_seq);
        }
    }
    if ui_mark == Some(Mark::Unread) {
        r.manual_unread = true;
    }
    r.state_version = runtime::STATE_VERSION;
    Ok(())
}

/// Explicitly migrates `id`'s legacy `done`/`seen`, matching pane attention, and read-only `ui/read` mark once.
///
/// Repeated calls on an already-migrated session do not rewrite the state file. Unregistered entries in `ui/read`
/// are never modified. Read or lock failures reject the migration.
pub fn migrate(id: &str, pane: Option<&Pane>) -> Res<Run> {
    let (_, after, ()) = runtime::try_update_with(id, |r| migrate_run(id, r, pane))?;
    Ok(after)
}

/// Previous read/unread cursor captured inside the session run lock before a manual change, for `^Z` undo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManualUndo {
    pub seen_seq: u64,
    pub manual_unread: bool,
    pub seen: u64,
}

/// Records a manual read/unread override (or clears it on `None`), migrating inside the same lock if needed,
/// and returns both the pre-change cursor (after any migration) and the updated [`Run`].
///
/// Every call increments `mark_rev`, including clearing with `None`.
pub fn manual_undo(id: &str, mark: Option<Mark>) -> Res<(ManualUndo, Run)> {
    let (_, after, prev) = runtime::try_update_with(id, |r| {
        migrate_run(id, r, None)?;
        let prev = ManualUndo { seen_seq: r.seen_seq, manual_unread: r.manual_unread, seen: r.seen };
        match mark {
            Some(Mark::Read(t)) => {
                r.manual_unread = false;
                r.seen_seq = r.seen_seq.max(r.event_seq);
                r.seen = r.seen.max(t);
            }
            Some(Mark::Unread) => {
                r.manual_unread = true;
            }
            None => {
                r.manual_unread = false;
            }
        }
        r.mark_rev = r.mark_rev.saturating_add(1);
        Ok(prev)
    })?;
    Ok((prev, after))
}

/// Records a manual read/unread override (or clears it on `None`), migrating inside the same lock if needed.
///
/// Every call increments `mark_rev`, including clearing with `None`.
pub fn manual(id: &str, mark: Option<Mark>) -> Res<Run> {
    manual_undo(id, mark).map(|(_, after)| after)
}

/// Restores a previously captured [`ManualUndo`] under the session run lock without marking newer events read.
///
/// Increments `mark_rev` so any read receipt issued before the undo is invalidated.
pub fn restore_manual(id: &str, prev: ManualUndo) -> Res<Run> {
    let (_, after, ()) = runtime::try_update_with(id, |r| {
        migrate_run(id, r, None)?;
        r.seen_seq = prev.seen_seq.min(r.event_seq);
        r.manual_unread = prev.manual_unread;
        r.seen = prev.seen;
        r.mark_rev = r.mark_rev.saturating_add(1);
        Ok(())
    })?;
    Ok(after)
}

/// Snapshot captured when requesting a local viewport transition; only `ticket` is public for [`Viewport::cancel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub ticket: Ticket,
    id: String,
    run_gen: u64,
    mark_rev: u64,
    shown_seq: u64,
}

fn check_local(loc: Location<'_>) -> Res<()> {
    if loc.session.host != LOCAL_HOST {
        return Err(crate::tr!(
            "仅支持本机会话回执，拒绝主机 {}",
            "read receipts only accept local sessions, rejected host {}",
            loc.session.host
        ));
    }
    runtime::check_id(loc.session.id)
}

/// Captures a read-only receipt from an already-loaded [`Run`] snapshot without mutating disk state.
pub fn request_from(view: &mut Viewport, loc: Location<'_>, run: &Run) -> Res<Receipt> {
    check_local(loc)?;
    let ticket = view.request(loc);
    Ok(Receipt { ticket, id: loc.session.id.to_owned(), run_gen: run.run_gen, mark_rev: run.mark_rev, shown_seq: run.event_seq })
}

/// Captures a read-only receipt for a local viewport transition without mutating disk state.
pub fn request(view: &mut Viewport, loc: Location<'_>) -> Res<Receipt> {
    check_local(loc)?;
    let run = runtime::try_load(loc.session.id)?;
    request_from(view, loc, &run)
}

/// Confirms a previously requested local viewport transition and commits `seen_seq` under the session lock.
///
/// Also advances `seen` within the same locked write for recent-visit navigation.
/// Returns `Ok(false)` without writing to disk for cross-client, wrong-target, canceled, superseded, duplicate,
/// restarted (`run_gen` mismatch), or stale manual-mark (`mark_rev` mismatch) receipts. Rejects non-local or unsafe
/// session ids and surfaces lock, corrupt-state, or write failures as `Err`.
pub fn confirm(view: &mut Viewport, receipt: &Receipt, observed: Location<'_>) -> Res<bool> {
    check_local(observed)?;
    runtime::check_id(&receipt.id)?;
    if observed.session.id != receipt.id || !view.accepts(&receipt.ticket, observed) {
        return Ok(false);
    }
    let (_, _, committed) = runtime::try_update_with(&receipt.id, |r| {
        if r.run_gen != receipt.run_gen || r.mark_rev != receipt.mark_rev {
            return Ok(false);
        }
        let shown = receipt.shown_seq.min(r.event_seq);
        r.seen_seq = r.seen_seq.max(shown);
        r.manual_unread = false;
        r.seen = r.seen.max(paths::now());
        Ok(true)
    })?;
    if !committed {
        return Ok(false);
    }
    Ok(view.confirm(&receipt.ticket, observed))
}
