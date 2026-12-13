//! Seen / unread (`u`): kept in aca-core (`aca_core::marks`). Stored in ~/.local/state/aca/ui/read.

pub use aca_core::marks::{Mark, Reads};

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
