//! Where aca keeps its things, and a few small tools used everywhere (time, random ids, atomic writes).
//!
//! - Configuration: `~/.config/aca/` (config.toml, plugins.json)
//! - Registry: `~/.local/share/aca/aca.db`
//! - Runtime state: `~/.local/state/aca/` (run/<id>.json, events.jsonl, inbox/, hooks/, plugin-logs/)
//!
//! With `ACA_HOME` set, everything goes into that one directory (config / data / state subdirectories): for tests and benchmarks,
//! so the real ones can't be touched.

use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub type Res<T> = Result<T, String>;

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// Where [`keep_in`] said to keep everything
static KEPT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// From here on this process keeps everything under `dir`, as with `ACA_HOME` (and ahead of it). For the unit tests of code
/// that reads and writes aca's own files: a test run must not touch the real registry, events or settings. The first call
/// decides
pub fn keep_in(dir: PathBuf) {
    let _ = KEPT.set(dir);
}

fn root(sub: &str, xdg: &str) -> PathBuf {
    if let Some(dir) = KEPT.get() {
        return dir.join(sub);
    }
    match std::env::var_os("ACA_HOME").filter(|v| !v.is_empty()) {
        Some(h) => PathBuf::from(h).join(sub),
        None => home().join(xdg).join("aca"),
    }
}

pub fn config_dir() -> PathBuf {
    root("config", ".config")
}

pub fn data_dir() -> PathBuf {
    root("data", ".local/share")
}

pub fn state_dir() -> PathBuf {
    root("state", ".local/state")
}

pub fn cache_dir() -> PathBuf {
    root("cache", ".cache")
}

pub fn db() -> PathBuf {
    data_dir().join("aca.db")
}

/// A session's runtime state (hooks write it, the list reads it)
pub fn run_file(id: &str) -> PathBuf {
    state_dir().join("run").join(format!("{id}.json"))
}

pub fn events_log() -> PathBuf {
    state_dir().join("events.jsonl")
}

/// Inbox: `inbox/<id>.jsonl` (messages), `.state` (which ones were delivered), `.bell` (the doorbell)
pub fn inbox_dir() -> PathBuf {
    state_dir().join("inbox")
}

pub fn peer_dir() -> PathBuf {
    state_dir().join("peer")
}

pub fn peer_db() -> PathBuf {
    peer_dir().join("peer.db")
}

pub fn peer_caps_dir() -> PathBuf {
    state_dir().join("peer-caps")
}

pub fn peer_cap_file(id: &str) -> PathBuf {
    peer_caps_dir().join(format!("{id}.cap"))
}

pub fn peer_agy_cache_dir() -> PathBuf {
    cache_dir().join("peer-agy")
}

#[cfg(test)]
std::thread_local! {
    static TEST_PEER_BIN: std::cell::RefCell<Option<Option<PathBuf>>> = const { std::cell::RefCell::new(None) };
    static TEST_ACA_BIN: std::cell::RefCell<Option<Option<PathBuf>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_peer_bin_for_test<T>(override_path: Option<PathBuf>, f: impl FnOnce() -> T) -> T {
    TEST_PEER_BIN.with(|slot| {
        let prev = slot.replace(Some(override_path));
        let out = f();
        slot.replace(prev);
        out
    })
}

#[cfg(test)]
pub(crate) fn with_aca_bin_for_test<T>(override_path: Option<PathBuf>, f: impl FnOnce() -> T) -> T {
    TEST_ACA_BIN.with(|slot| {
        let prev = slot.replace(Some(override_path));
        let out = f();
        slot.replace(prev);
        out
    })
}

/// Locates the sibling `aca-peer` executable next to `aca`.
pub(crate) fn peer_bin_path() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(ov) = TEST_PEER_BIN.with(|slot| slot.borrow().clone()) {
        return ov;
    }
    self_path().and_then(|p| p.parent().map(|d| d.join("aca-peer")))
}

/// Locates the sibling `aca` executable next to `aca-peer` (never reads `ACA_BIN`).
pub(crate) fn aca_bin_path() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(ov) = TEST_ACA_BIN.with(|slot| slot.borrow().clone()) {
        return ov;
    }
    self_path().and_then(|p| p.parent().map(|d| d.join("aca")))
}

/// True iff the sibling `aca-peer` binary exists as an executable regular file.
pub(crate) fn peer_bin_available() -> bool {
    let Some(path) = peer_bin_path() else { return false };
    let Ok(meta) = std::fs::metadata(&path) else { return false };
    #[cfg(unix)]
    {
        meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

pub fn notice_dir(parent_sid: &str) -> PathBuf {
    inbox_dir().join("notices").join(parent_sid)
}

pub fn notice_pending_file(sid: &str) -> PathBuf {
    inbox_dir().join("notices").join(format!(".pending-{sid}.json"))
}

pub fn retry_lock_file(sid: &str) -> PathBuf {
    inbox_dir().join("retry").join(format!("{sid}.lock"))
}

/// Paths in the configuration may contain ~
pub fn expand(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest).to_string_lossy().into_owned(),
        None if p == "~" => home().to_string_lossy().into_owned(),
        None => p.to_string(),
    }
}

/// For comparing whether two directories are the same: expand ~, resolve to the real path when possible (/tmp → /private/tmp),
/// drop a trailing /
pub fn real(p: &str) -> String {
    let p = expand(p);
    let p = Path::new(&p).canonicalize().map(|x| x.to_string_lossy().into_owned()).unwrap_or(p);
    if p.len() > 1 { p.trim_end_matches('/').to_string() } else { p }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// How far ahead of now a recorded time may be before it's taken for a clock glitch rather than a real moment. Generous, so
/// ordinary clock corrections never trip it
pub const CLOCK_SLACK: u64 = 86_400;

/// Longer than this without anything happening anywhere means the clock jumped, not that time passed: acting on it would
/// stop every session at once or sweep every stopped one into the trash (2026-11-24 the system clock flickered to 2099 for
/// about a minute; `aca stop --idle` ran then and stopped six sessions as 73 years idle)
pub const CLOCK_JUMP: u64 = 365 * 86_400;

/// A recorded time that lies in the future (beyond [`CLOCK_SLACK`]) was written while the clock was wrong: 0 = unknown, like
/// a time never recorded. Otherwise it would read as "just now" until that future date
pub fn not_future(t: u64, now: u64) -> u64 {
    if t > now.saturating_add(CLOCK_SLACK) { 0 } else { t }
}

/// The clock looks right compared with the newest time aca knows of (any session's last activity): if even that is over
/// [`CLOCK_JUMP`] ago, don't take anything by age this round
pub fn clock_sane(now: u64, newest: u64) -> bool {
    newest == 0 || now.saturating_sub(newest) < CLOCK_JUMP
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// `2026-10-15T08:00:36.843Z` → seconds. Only UTC is recognized (it's what Claude writes)
pub(crate) fn iso(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[10] != b'T' || !s.ends_with('Z') {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let days = days_from_civil(n(0..4)?, n(5..7)?, n(8..10)?);
    u64::try_from(days * 86400 + n(11..13)? * 3600 + n(14..16)? * 60 + n(17..19)?).ok()
}

/// Gregorian date → days since 1970-01-01 (Howard Hinnant's algorithm; a day past the end of the month just counts on)
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn random(buf: &mut [u8]) {
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_err() {
        // If it can't be read, make do with the time and pid: only used to make ids, not passwords
        let seed = now_ms() as u128 * 6364136223846793005 + std::process::id() as u128;
        buf.iter_mut().enumerate().for_each(|(i, b)| *b = (seed >> (i % 16 * 8)) as u8);
    }
}

/// Session id: 8 hex digits
pub fn short_id() -> String {
    let mut b = [0u8; 4];
    random(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Claude's `--session-id` wants a v4 UUID
pub fn uuid4() -> String {
    let mut b = [0u8; 16];
    random(&mut b);
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// Write a temporary file first, then rename: several processes (hooks, the interface, the CLI) read and write at once, and none
/// reads half a file. The original file's permissions are kept: if you made it readable only by you, a rewrite doesn't reset it
/// to the default
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    write_as(path, text, std::fs::metadata(path).ok().map(|m| m.permissions()))
}

/// Same as above, but always readable and writable only by you (0600): for files with secrets (plugin settings in plugins.toml)
pub fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    write_as(path, text, Some(std::fs::Permissions::from_mode(0o600)))
}

fn write_as(path: &Path, text: &str, perm: Option<std::fs::Permissions>) -> std::io::Result<()> {
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.{}.{seq}.tmp", path.file_name().unwrap().to_string_lossy(), std::process::id()));
    let mode = if perm.is_some() { 0o600 } else { 0o666 };
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
    (|| {
        f.write_all(text.as_bytes())?;
        if let Some(perm) = perm {
            f.set_permissions(perm)?;
        }
        std::fs::rename(&tmp, path)
    })()
    .inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The path of this program, or `"aca"` if unavailable.
pub fn self_exe() -> String {
    self_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "aca".into())
}

/// The path of this program. Written into hooks, the status bar and tmux settings, and ^L restarts by exec'ing it: after an
/// upgrade it must point at the newly installed one
pub fn self_path() -> Option<PathBuf> {
    std::env::current_exe().ok().map(|p| stable_exe(&p))
}

/// - Linux reads /proc/self/exe: once the program file is replaced (upgraded), " (deleted)" is appended. Strip it, and it's
///   the new version installed in place
/// - Installed with Homebrew: on Linux it reads the versioned `<prefix>/Cellar/aca/<version>/bin/aca` (macOS reads the
///   bin/aca link), and upgrading removes the old version. Use the unversioned `<prefix>/opt/aca/bin/aca` that brew keeps
///   pointing at the current one
fn stable_exe(p: &Path) -> PathBuf {
    let p = match p.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) if !p.exists() => PathBuf::from(s),
        _ => p.to_path_buf(),
    };
    let parts: Vec<_> = p.components().collect();
    let Some(i) = parts.iter().rposition(|c| c.as_os_str() == "Cellar").filter(|i| parts.len() > i + 3) else { return p };
    let opt = parts[..i].iter().collect::<PathBuf>().join("opt").join(parts[i + 1]).join(parts[i + 3..].iter().collect::<PathBuf>());
    if opt.exists() { opt } else { p }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_atomic_and_private_writes_leave_only_complete_files() {
        let dir = std::env::temp_dir().join(uuid4());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("shared");
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for (value, write) in [("a", write_atomic as fn(&Path, &str) -> _), ("b", write_private)] {
                let path = &path;
                let barrier = &barrier;
                scope.spawn(move || {
                    let body = value.repeat(65536);
                    barrier.wait();
                    for _ in 0..50 {
                        write(path, &body).unwrap();
                        let bytes = std::fs::read(path).unwrap();
                        assert_eq!(bytes.len(), body.len());
                        assert!(bytes.iter().all(|&b| b == bytes[0]));
                    }
                });
            }
        });
        std::fs::create_dir(dir.join("bad")).unwrap();
        assert!(write_private(&dir.join("bad"), "x").is_err());
        std::fs::remove_dir(dir.join("bad")).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn times_from_a_clock_glitch_are_unknown_and_a_jumped_clock_takes_nothing_by_age() {
        let now = 1_796_287_535;
        // 2099-11-24, written while the clock flickered 73 years ahead
        assert_eq!(not_future(4_099_134_902, now), 0);
        assert_eq!(not_future(now + 3600, now), now + 3600);
        assert_eq!(not_future(now - 9, now), now - 9);
        assert_eq!(not_future(0, now), 0);
        assert!(clock_sane(now, now - 30 * 86_400));
        assert!(clock_sane(now, 0));
        assert!(!clock_sane(4_099_134_902, now));
    }

    #[test]
    fn ids_have_the_shape_tools_expect() {
        let u = uuid4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
        assert_eq!(short_id().len(), 8);
        assert_ne!(short_id(), short_id());
    }

    #[test]
    fn tilde_expands_only_at_the_start() {
        let h = home().to_string_lossy().into_owned();
        assert_eq!(expand("~/a/b"), format!("{h}/a/b"));
        assert_eq!(expand("~"), h);
        assert_eq!(expand("/x/~/y"), "/x/~/y");
    }

    #[test]
    fn rewriting_keeps_a_files_mode_and_private_files_are_only_yours() {
        let dir = std::env::temp_dir().join(format!("aca-paths-{}", short_id()));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        // One you tightened: a rewrite doesn't loosen it
        let kept = dir.join("kept.toml");
        write_atomic(&kept, "a = 1\n").unwrap();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_atomic(&kept, "a = 2\n").unwrap();
        assert_eq!((std::fs::read_to_string(&kept).unwrap().as_str(), mode(&kept)), ("a = 2\n", 0o600));
        // With secrets: new ones, and ones anyone could read before, are readable only by you after writing
        let secret = dir.join("secret.toml");
        write_private(&secret, "t = 1\n").unwrap();
        assert_eq!(mode(&secret), 0o600);
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&secret, "t = 2\n").unwrap();
        assert_eq!((std::fs::read_to_string(&secret).unwrap().as_str(), mode(&secret)), ("t = 2\n", 0o600));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_recorded_path_outlives_an_upgrade() {
        let dir = std::env::temp_dir().join(format!("aca-exe-{}", std::process::id()));
        let keg = dir.join("Cellar/aca/0.1.0");
        std::fs::create_dir_all(keg.join("bin")).unwrap();
        std::fs::write(keg.join("bin/aca"), "").unwrap();
        let cellar = keg.join("bin/aca");
        // brew's opt/aca doesn't point here yet (mid-install): keep using the one in Cellar
        assert_eq!(stable_exe(&cellar), cellar);
        std::fs::create_dir_all(dir.join("opt")).unwrap();
        std::os::unix::fs::symlink("../Cellar/aca/0.1.0", dir.join("opt/aca")).unwrap();
        assert_eq!(stable_exe(&cellar), dir.join("opt/aca/bin/aca"));
        // Replaced by an upgrade on Linux: the same path now holds the new version
        let local = dir.join("bin/aca");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(&local, "").unwrap();
        assert_eq!(stable_exe(&dir.join("bin/aca (deleted)")), local);
        // Everything else unchanged: not under Cellar, or not deep enough under Cellar
        assert_eq!(stable_exe(&local), local);
        assert_eq!(stable_exe(Path::new("/x/Cellar/aca")), Path::new("/x/Cellar/aca"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn peer_and_notice_helpers_stay_under_expected_roots() {
        assert_eq!(peer_dir(), state_dir().join("peer"));
        assert_eq!(peer_db(), state_dir().join("peer/peer.db"));
        assert_eq!(peer_cap_file("s1"), state_dir().join("peer-caps/s1.cap"));
        assert_eq!(peer_agy_cache_dir(), cache_dir().join("peer-agy"));
        assert_eq!(notice_dir("p1"), state_dir().join("inbox/notices/p1"));
        assert_eq!(notice_pending_file("s1"), state_dir().join("inbox/notices/.pending-s1.json"));
        assert_eq!(retry_lock_file("s1"), state_dir().join("inbox/retry/s1.lock"));
    }
}
