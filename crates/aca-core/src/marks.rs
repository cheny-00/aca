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

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::paths;

/// ~/.local/state/aca/ui/<name>: the interface's state directory
fn ui_file(name: &str) -> PathBuf {
    paths::state_dir().join("ui").join(name)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    /// Seen at this time
    Read(u64),
    Unread,
}

#[derive(Default)]
pub struct Reads {
    /// None = in memory only (unit tests, --snapshot)
    path: Option<PathBuf>,
    marks: BTreeMap<String, Mark>,
}

impl Reads {
    pub fn default_path() -> Option<PathBuf> {
        Some(ui_file("read"))
    }

    pub fn open(path: Option<PathBuf>) -> Self {
        let mut r = Reads { path, marks: BTreeMap::new() };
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
