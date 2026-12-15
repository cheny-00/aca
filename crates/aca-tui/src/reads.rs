//! Seen / unread (`u`): kept in aca-core (`aca_core::marks`). Stored in ~/.local/state/aca/ui/read.

pub use aca_core::marks::{ManualUndo, Mark, Reads};

use aca_core::status::State as CoreState;

use crate::data::State as UiState;
use crate::view::SEEN_SLACK;

/// Layers legacy `ui/read` marks onto a core row state, skipping migrated sessions whose `Run` state is authoritative.
pub(crate) fn core_state(state: CoreState, id: &str, reads: &Reads, active: u64) -> CoreState {
    if reads.is_migrated(id) {
        return state;
    }
    match state {
        CoreState::Unread if reads.read_at(id).is_some_and(|t| active <= t + SEEN_SLACK) => CoreState::Idle,
        CoreState::Idle if reads.unread(id) => CoreState::Unread,
        st => st,
    }
}

/// Layers legacy `ui/read` marks onto a TUI session state, skipping migrated registered sessions.
pub(crate) fn ui_state(state: UiState, deck_id: &str, key: &str, reads: &Reads, active: u64) -> UiState {
    if reads.is_migrated(deck_id) {
        return state;
    }
    match state {
        UiState::Unread if reads.read_at(key).is_some_and(|t| active <= t + SEEN_SLACK) => UiState::Idle,
        UiState::Idle if reads.unread(key) => UiState::Unread,
        st => st,
    }
}

/// Whether a waiting session still has an unseen event (used by `aca next`, `jump::next`, and TUI `i`).
pub(crate) fn is_fresh(id: &str, key: &str, unread: bool, reads: &Reads, active: u64) -> bool {
    reads.is_fresh(id, key, unread, active, SEEN_SLACK)
}

/// Last visit timestamp for navigation tie-breaking only (never overrides authoritative migrated unread state).
pub(crate) fn visited_at(id: &str, key: &str, reads: &Reads) -> Option<u64> {
    reads.visited_at(id, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_instances_share_the_file_and_drop_gone_sessions() {
        let dir = std::env::temp_dir().join(format!("aca-reads-test-{}", std::process::id()));
        let path = dir.join("read");
        let all = |_: &str| true;
        let mut phone = Reads::open(Some(path.clone()));
        let mut desk = Reads::open(Some(path.clone()));
        phone.mark_read("a", 100, &all).unwrap();
        desk.mark_unread("b", &all).unwrap(); // desk has no a in memory yet; it rereads before writing, so a isn't lost
        let r = Reads::open(Some(path.clone()));
        assert_eq!((r.read_at("a"), r.unread("a")), (Some(100), false));
        assert_eq!((r.read_at("b"), r.unread("b")), (None, true));
        phone.mark_unread("a", &|k| k != "b").unwrap(); // b was deleted
        let r = Reads::open(Some(path.clone()));
        assert!(r.unread("a") && !r.unread("b") && r.read_at("a").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_brings_back_what_was_there() {
        let mut r = Reads::default();
        let all = |_: &str| true;
        r.mark_read("a", 7, &all).unwrap();
        let (a, b) = (r.mark("a"), r.mark("b"));
        r.mark_unread("a", &all).unwrap();
        r.mark_unread("b", &all).unwrap();
        r.put("a", a, &all).unwrap();
        r.put("b", b, &all).unwrap();
        assert_eq!((r.read_at("a"), r.unread("b"), r.mark("b")), (Some(7), false, None));
    }

    #[test]
    fn detached_never_writes() {
        let dir = std::env::temp_dir().join(format!("aca-reads-detached-{}", std::process::id()));
        let path = dir.join("read");
        let mut r = Reads::open(Some(path.clone())).detached();
        r.mark_read("a", 5, &|_| true).unwrap();
        assert_eq!(r.read_at("a"), Some(5));
        assert!(!path.exists());
    }
}
