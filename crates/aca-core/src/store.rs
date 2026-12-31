//! The registry: which sessions there are, which group each is in, which tool and account it uses, which conversation it resumes.
//! One SQLite file.
//!
//! Only **what people and the CLI change** goes here (create, rename, move groups, order, archive). State the agent changes every
//! turn (running / needs you / finished, the current conversation id, the auto title) stays out of the database; hooks write it
//! to each session's own file (runtime.rs): hooks run on every event, and a dozen sessions writing one database would wait on
//! each other's locks.

pub mod references;

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::acl::{self, Actor, CallerEnv, GroupPolicy, Visibility};
use crate::paths::{self, Res};
use crate::{t, tr};

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    /// Renamed by a person: no longer follows the title the agent sets
    pub title_locked: bool,
    pub group: String,
    pub order: i64,
    /// claude / codex / shell, or one defined by `[tools.<name>]` in config.toml
    pub tool: String,
    pub account: String,
    pub dir: String,
    /// Extra arguments added at every start
    pub args: Vec<String>,
    /// The conversation id at registration; if it changes later (/clear, compaction), what the hook reports in runtime wins
    pub conv: String,
    /// Who delegated it (`aca new` run inside some session, or named with `--parent`): notices, answering for it, and what it hangs
    /// under in the list all go by this
    pub parent: String,
    /// Forked: which session it was forked from. Not `parent` — a fork is another path you continue yourself, a peer of the original
    /// session
    pub fork_of: String,
    pub created: u64,
    pub archived: u64,
    pub history: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairBinding {
    pub session_a: String,
    pub session_b: String,
    pub max_rounds: u32,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(skip)]
    pub binding_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GroupMounts {
    pub skills: BTreeSet<String>,
    pub mcps: BTreeSet<String>,
}

impl GroupMounts {
    fn parse(path: &str, raw: &str) -> Res<Self> {
        let invalid = || tr!("分组 {path} 的 mounts 数据损坏", "invalid mounts data in group {path}");
        if !raw.trim_start().starts_with('{') {
            return Err(invalid());
        }
        serde_json::from_str(raw).map_err(|_| invalid())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupRestoreSpec {
    pub path: String,
    pub order: i64,
    pub dir: String,
    pub mounts: GroupMounts,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GroupRestoreReport {
    pub conflicts: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, serde::Deserialize)]
pub struct Group {
    pub path: String,
    pub order: i64,
    pub default_path: String,
    /// The session named to route this group's work, as recorded (empty = nobody). Whether it still counts is
    /// [`Store::routers`]'s to say
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub router: String,
}

/// One note in a group's notebook. A group has any number of them; they follow the group when it's renamed
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Note {
    pub id: String,
    pub group: String,
    /// The first line is its name
    pub text: String,
    /// Who wrote it: a session's id; empty = you
    pub by: String,
    pub created: u64,
    pub updated: u64,
    pub pinned: bool,
    /// Deleted at (kept a while so it can be brought back); 0 = not deleted
    #[serde(skip_serializing_if = "is_zero")]
    pub gone: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Note {
    /// What it's called: its first line with anything on it
    pub fn name(&self) -> &str {
        self.text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default()
    }
}

/// One task ticket: a thing to do in a group, handed to one session at a time. Its state isn't recorded, it follows from
/// the rest (see [`Task::state`]). Tickets follow their group when it's renamed
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Task {
    /// Its number, written #n: one sequence for the whole registry, never used twice
    pub n: i64,
    pub group: String,
    pub title: String,
    /// What counts as done
    pub criteria: String,
    /// One line for whoever handles it to write: what it waits for, what matters most now. Only kept and shown
    pub note: String,
    /// The session doing it; empty = nobody
    pub session: String,
    /// Who made it: a session's id; empty = you
    pub by: String,
    /// Who handed it to `session` (a session's id; empty = you), when, and what was said handing it over
    pub given_by: String,
    pub given: u64,
    pub say: String,
    /// What was said marking it done
    pub result: String,
    pub created: u64,
    /// When it was marked done; 0 = it isn't
    pub done: u64,
    pub watch: bool,
}

/// Where a ticket stands
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TaskState {
    /// Nobody has it
    Todo,
    /// A session has it
    Doing,
    Done,
}

impl Task {
    pub fn watch_label(&self) -> &'static str {
        if self.watch && self.done == 0 { crate::t!("  盯着", "  watching") } else { "" }
    }

    /// Done once marked so; otherwise being done when a session has it, waiting when none does
    pub fn state(&self) -> TaskState {
        match (self.done > 0, self.session.is_empty()) {
            (true, _) => TaskState::Done,
            (false, false) => TaskState::Doing,
            (false, true) => TaskState::Todo,
        }
    }
}

struct TempSnapshotDir(std::path::PathBuf);

impl Drop for TempSnapshotDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Store {
    conn: Connection,
    viewer: Actor,
    disk: bool,
    readonly: bool,
    // Keep declared AFTER `conn` so SQLite closes its `.db`/`-wal`/`-shm` handles
    // before `TempSnapshotDir::drop` deletes the private snapshot directory.
    _snapshot_dir: Option<TempSnapshotDir>,
}

const SCHEMA_V6: &str = "
create table if not exists sessions(
  id text primary key,
  title text not null,
  title_locked integer not null default 0,
  group_path text not null default '',
  sort_order integer not null default 0,
  tool text not null,
  account text not null default '',
  dir text not null,
  args text not null default '[]',
  conv text not null default '',
  parent text not null default '',
  created_at integer not null,
  archived_at integer not null default 0,
  fork_of text not null default ''
);
create table if not exists groups(
  path text primary key,
  sort_order integer not null default 0,
  default_path text not null default '',
  router text not null default '',
  rex_session text not null default ''
);
";

const ADD_MOUNTS: &str = "alter table groups add column mounts text not null default '{}'";

// A restore receipt belongs to this incarnation of a group, even if another client deletes or moves it.
const MOUNT_TABLES: &str = "
create table if not exists v1_forbidden(session_id text primary key);
create table if not exists group_restores(group_path text primary key, op_id text not null);
create trigger if not exists forget_deleted_restore after delete on groups begin
  delete from group_restores where group_path = old.path;
end;
create trigger if not exists forget_moved_restore after update of path on groups when old.path != new.path begin
  delete from group_restores where group_path = old.path;
end;
";

/// The notes table (version 3). `gone_with`: the key of the trash entry it was deleted along with (a deleted group's); empty
/// = deleted on its own
const NOTES: &str = "
create table if not exists notes(
  id text primary key,
  group_path text not null,
  body text not null,
  author text not null default '',
  created_at integer not null,
  updated_at integer not null,
  pinned integer not null default 0,
  gone_at integer not null default 0,
  gone_with text not null default ''
);
";

/// The tasks table (version 5). `autoincrement`: a deleted ticket's number isn't given to another
const TASKS: &str = "
create table if not exists tasks(
  n integer primary key autoincrement,
  group_path text not null,
  title text not null,
  criteria text not null default '',
  note text not null default '',
  session text not null default '',
  author text not null default '',
  given_by text not null default '',
  given_at integer not null default 0,
  say text not null default '',
  result text not null default '',
  created_at integer not null,
  done_at integer not null default 0
);
";

const COLS: &str =
    "id, title, title_locked, group_path, sort_order, tool, account, dir, args, conv, parent, created_at, archived_at, fork_of, history_at";

const NOTE_COLS: &str = "id, group_path, body, author, created_at, updated_at, pinned, gone_at";

const TASK_COLS: &str =
    "n, group_path, title, criteria, note, session, author, given_by, given_at, say, result, created_at, done_at, watch";

/// Registry version (`pragma user_version`). 2: adds `fork_of`. 3: adds the notes table. 4: adds a group's `router`.
/// 5: adds the tasks table. 6: opt-in notifications for individual tickets. 7: session history. 8: mounts, restore receipts and v1 exclusions.
const VERSION: i64 = 8;
const PAIR_BINDINGS_SQL: &str = "
create table if not exists pair_bindings(
  session_a text not null unique,
  session_b text not null unique,
  max_rounds integer not null check(max_rounds >= 1),
  created_at integer not null,
  updated_at integer not null,
  binding_id text not null default '',
  check(session_a <> session_b)
);
";
const ADD_HISTORY: &str = "alter table sessions add column history_at integer not null default 0
    check (history_at >= 0 and (history_at = 0 or archived_at = 0))";
const ADD_WATCH: &str = "alter table tasks add column watch integer not null default 0";
const GROUP_VISIBILITY: &str = "
create table if not exists group_visibility(
  path text primary key,
  visibility text not null check(visibility in ('share', 'private'))
);
";

fn is_duplicate_col_err(err: &rusqlite::Error) -> bool {
    err.to_string().to_ascii_lowercase().contains("duplicate column name")
}

fn is_readonly_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("readonly")
        || lower.contains("read-only")
        || lower.contains("unable to open database file")
        || lower.contains("permission denied")
}

fn is_readonly_io_err(err: &std::io::Error) -> bool {
    let kind_match = matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    );
    #[cfg(unix)]
    let raw_match = matches!(err.raw_os_error(), Some(libc::EROFS | libc::EACCES | libc::EPERM));
    #[cfg(not(unix))]
    let raw_match = false;
    kind_match || raw_match
}

fn is_readonly_sqlite_err(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(f, msg) => {
            matches!(
                f.code,
                rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen | rusqlite::ErrorCode::PermissionDenied
            ) || msg.as_deref().is_some_and(is_readonly_msg)
        }
        _ => is_readonly_msg(&err.to_string()),
    }
}

fn is_regular_nofollow(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    dev_ino_ctime: (u64, u64, i64, i64),
}

impl FileStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev_ino_ctime: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        }
    }
}

fn ensure_regular_or_absent(path: &std::path::Path, is_wal: bool) -> Res<Option<FileStamp>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(Some(FileStamp::from_meta(&meta))),
        Ok(_) if is_wal => Err(tr!("登记表 WAL 不是常规文件:{}", "registry WAL is not a regular file: {}", path.display())),
        Ok(_) => Err(tr!("登记表不是常规文件:{}", "registry is not a regular file: {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) if is_wal => Err(tr!("无法检查登记表 WAL {}:{err}", "can't inspect registry WAL {}: {err}", path.display())),
        Err(err) => Err(tr!("无法检查登记表 {}:{err}", "can't inspect registry {}: {err}", path.display())),
    }
}

#[cfg(unix)]
fn copy_regular_nofollow(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(src)?;
    if !reader.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "source is not a regular file"));
    }
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dst)?;
    std::io::copy(&mut reader, &mut writer)?;
    Ok(())
}

#[cfg(not(unix))]
fn copy_regular_nofollow(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    if !is_regular_nofollow(src) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "source is not a regular file"));
    }
    let mut reader = std::fs::OpenOptions::new().read(true).open(src)?;
    if !reader.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "source is not a regular file"));
    }
    let mut writer = std::fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
    std::io::copy(&mut reader, &mut writer)?;
    Ok(())
}

fn create_private_snapshot_dir() -> std::io::Result<TempSnapshotDir> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..8 {
        let dir = base.join(format!("aca-ro-{pid}-{}", paths::short_id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(TempSnapshotDir(dir)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "couldn't allocate unique snapshot dir"))
}

fn wal_sidecar_path(db: &std::path::Path) -> std::path::PathBuf {
    let mut s = db.as_os_str().to_os_string();
    s.push("-wal");
    std::path::PathBuf::from(s)
}

fn e(err: rusqlite::Error) -> String {
    tr!("登记表:{err}", "registry: {err}")
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Session> {
    Ok(Session {
        id: r.get(0)?,
        title: r.get(1)?,
        title_locked: r.get::<_, i64>(2)? != 0,
        group: r.get(3)?,
        order: r.get(4)?,
        tool: r.get(5)?,
        account: r.get(6)?,
        dir: r.get(7)?,
        args: serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or_default(),
        conv: r.get(9)?,
        parent: r.get(10)?,
        created: r.get::<_, i64>(11)? as u64,
        archived: r.get::<_, i64>(12)? as u64,
        fork_of: r.get(13)?,
        history: r.get::<_, i64>(14)? as u64,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouterRole {
    Project,
    Desk,
}

impl Store {
    pub fn claim_router(&self, s: &Session) -> Res<()> {
        if !s.group.is_empty() {
            self.can_create_in_group(&s.group)?;
        }
        let n = self
            .conn
            .execute(
                "update groups set router = ?2 where path = ?1
                 and exists (select 1 from sessions where id = ?2 and group_path = groups.path and archived_at = 0 and history_at = 0)
                 and not exists (select 1 from sessions where id = groups.router and group_path = groups.path and archived_at = 0 and history_at = 0)",
                [&s.group, &s.id],
            )
            .map_err(e)?;
        if n == 0 {
            return Err(tr!("项目 {} 已有 router", "project {} already has a router", s.group));
        }
        Ok(())
    }

    pub fn router_role(&self, id: &str) -> Res<Option<RouterRole>> {
        let Some((group, _)) = self.routers()?.into_iter().find(|(_, router)| router == id) else { return Ok(None) };
        self.role_for_group(&group).map(Some)
    }

    pub(crate) fn start_role(&self, s: &Session) -> Res<Option<RouterRole>> {
        if s.history > 0 && self.groups()?.iter().any(|g| g.path == s.group && g.router == s.id) {
            return self.role_for_group(&s.group).map(Some);
        }
        self.router_role(&s.id)
    }

    fn role_for_group(&self, group: &str) -> Res<RouterRole> {
        let scratch = crate::config::scratch_dir();
        let desk = !scratch.is_empty()
            && self.groups()?.iter().any(|g| {
                g.path == group && !g.default_path.is_empty() && crate::paths::real(&g.default_path) == crate::paths::real(&scratch)
            });
        Ok(if desk { RouterRole::Desk } else { RouterRole::Project })
    }

    pub fn open() -> Res<Store> {
        Self::open_at(&paths::db())
    }

    fn open_at(path: &std::path::Path) -> Res<Store> {
        let _ = ensure_regular_or_absent(path, false)?;
        let _ = ensure_regular_or_absent(&wal_sidecar_path(path), true)?;
        if let Some(parent) = path.parent()
            && !parent.is_dir()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            if is_readonly_io_err(&err) && is_regular_nofollow(path) {
                return Self::open_readonly_snapshot(path);
            }
            return Err(tr!("无法创建 {}:{err}", "can't create {}: {err}", path.display()));
        }
        match Connection::open(path) {
            Ok(conn) => {
                // SQLite silently downgrades `SQLITE_OPEN_READ_WRITE` to `O_RDONLY` on EROFS/EACCES.
                // Route directly to the private WAL-replaying snapshot so callers always observe
                // uncheckpointed WAL pages and `store.is_readonly() == true`.
                if conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(false) {
                    drop(conn);
                    return Self::open_readonly_snapshot(path);
                }
                match Store::at(conn) {
                    Ok(mut store) => {
                        store.disk = true;
                        Ok(store)
                    }
                    Err(err) if is_readonly_msg(&err) && is_regular_nofollow(path) => Self::open_readonly_snapshot(path),
                    Err(err) => Err(err),
                }
            }
            Err(err) if is_readonly_sqlite_err(&err) && is_regular_nofollow(path) => Self::open_readonly_snapshot(path),
            Err(err) => Err(e(err)),
        }
    }

    fn open_readonly_snapshot(src_db: &std::path::Path) -> Res<Store> {
        Self::open_readonly_snapshot_with_hook(src_db, |_| {})
    }

    /// Copies a read-only on-disk SQLite database (plus its `-wal` sidecar if present) into a private
    /// `0700` temp directory without following symlinks, verifying pre/post `symlink_metadata` stamps on
    /// both `.db` and `-wal` so a concurrent host checkpoint or WAL removal triggers a clean recopy
    /// (failing closed if retries still observe changes), opens it via [`Store::at`], locks it with
    /// `PRAGMA query_only = ON`, and marks [`Store::is_readonly`].
    fn open_readonly_snapshot_with_hook(src_db: &std::path::Path, mut after_db_copy: impl FnMut(usize)) -> Res<Store> {
        const MAX_SNAPSHOT_ATTEMPTS: usize = 3;
        if ensure_regular_or_absent(src_db, false)?.is_none() {
            return Err(tr!("只读登记表不存在:{}", "read-only registry does not exist: {}", src_db.display()));
        }
        let snap_dir = create_private_snapshot_dir()
            .map_err(|err| tr!("无法创建只读快照目录:{err}", "can't create read-only snapshot dir: {err}"))?;
        let snap_db = snap_dir.0.join("aca.db");
        let snap_wal = snap_dir.0.join("aca.db-wal");
        let src_wal = wal_sidecar_path(src_db);
        let mut consistent = false;
        for attempt in 0..MAX_SNAPSHOT_ATTEMPTS {
            let _ = std::fs::remove_file(&snap_db);
            let _ = std::fs::remove_file(&snap_wal);
            let Some(pre_db) = ensure_regular_or_absent(src_db, false)? else {
                return Err(tr!("只读登记表不存在:{}", "read-only registry does not exist: {}", src_db.display()));
            };
            let pre_wal = ensure_regular_or_absent(&src_wal, true)?;
            copy_regular_nofollow(src_db, &snap_db)
                .map_err(|err| tr!("无法复制只读数据库快照:{err}", "can't copy read-only database snapshot: {err}"))?;
            after_db_copy(attempt);
            let mid_wal = ensure_regular_or_absent(&src_wal, true)?;
            if pre_wal.is_some() != mid_wal.is_some() {
                continue;
            }
            if mid_wal.is_some() {
                match copy_regular_nofollow(&src_wal, &snap_wal) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(tr!("无法复制只读 WAL 快照:{err}", "can't copy read-only WAL snapshot: {err}"));
                    }
                }
            }
            let Some(post_db) = ensure_regular_or_absent(src_db, false)? else {
                return Err(tr!("只读登记表不存在:{}", "read-only registry does not exist: {}", src_db.display()));
            };
            let post_wal = ensure_regular_or_absent(&src_wal, true)?;
            if post_db == pre_db && post_wal == pre_wal {
                consistent = true;
                break;
            }
        }
        if !consistent {
            return Err(tr!(
                "只读数据库快照在复制期间发生变动,无法取得一致视图:{}",
                "read-only database snapshot changed during copy; couldn't capture a consistent view: {}",
                src_db.display()
            ));
        }
        let conn = Connection::open(&snap_db).map_err(e)?;
        let mut store = Store::at(conn)?;
        store.conn.execute_batch("PRAGMA query_only = ON;").map_err(e)?;
        store.disk = true;
        store.readonly = true;
        store._snapshot_dir = Some(snap_dir);
        Ok(store)
    }

    /// Opens the registry scoped to the verified caller from the process environment.
    ///
    /// Fails closed if caller identity is invalid/unknown or if the visibility policy cannot be read.
    pub fn open_scoped() -> Res<Store> {
        let mut store = Store::open()?;
        let actor = store.resolve_env_actor()?;
        let _ = store.visibility_policy()?;
        store.viewer = actor;
        Ok(store)
    }

    /// Returns this store scoped to an explicit verified [`Actor`].
    pub fn with_actor(mut self, actor: Actor) -> Self {
        self.viewer = actor;
        self
    }

    /// Scopes this store to the exact registered session `id` (fails closed if not found).
    pub fn scoped_to_session(mut self, id: &str) -> Res<Self> {
        let Some(s) = self.raw_get_exact(id)? else {
            return Err(tr!("无法确认调用者身份", "can't verify the caller"));
        };
        let _ = self.visibility_policy()?;
        self.viewer = Actor::session(s.id, s.group);
        Ok(self)
    }

    pub fn actor(&self) -> &Actor {
        &self.viewer
    }

    pub fn is_owner(&self) -> bool {
        self.viewer.is_owner()
    }

    pub fn caller_id(&self) -> Option<&str> {
        self.viewer.session_id()
    }

    pub fn caller_session(&self) -> Option<Session> {
        self.viewer.session_id().and_then(|id| self.raw_get_exact(id).ok().flatten())
    }

    pub fn is_disk(&self) -> bool {
        self.disk
    }

    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    /// Re-resolves the caller's live group membership by its exact session id.
    /// Owners stay `Actor::Owner`; a vanished session fails closed and never falls back to owner.
    pub fn live_actor(&self) -> Res<Actor> {
        match &self.viewer {
            Actor::Owner => Ok(Actor::Owner),
            Actor::Session { id, .. } => {
                let Some(s) = self.raw_get_exact(id)? else {
                    return Err(t!("无法确认调用者身份", "can't verify the caller").into());
                };
                Ok(Actor::session(s.id, s.group))
            }
        }
    }

    /// Refreshes this store's caller group membership from the registry by its exact session id.
    /// Fails closed when the session disappears or the policy is unreadable; never falls back to owner.
    pub fn refresh_viewer(&mut self) -> Res<()> {
        let actor = self.live_actor()?;
        let _ = self.visibility_policy()?;
        self.viewer = actor;
        Ok(())
    }

    /// Opens a fresh on-disk handle scoped to this store's exact caller session id.
    /// Owners keep full visibility; vanished sessions fail closed and never fall back to owner.
    pub fn reopen_live(&self) -> Res<Store> {
        match &self.viewer {
            Actor::Owner => Store::open(),
            Actor::Session { id, .. } => Store::open()?.scoped_to_session(id),
        }
    }

    /// Checks whether `id` is still visible to this store's live caller by re-reading both the
    /// caller's current group membership and the visibility policy.
    pub fn can_see_session_live(&self, id: &str) -> Res<bool> {
        let actor = self.live_actor()?;
        if actor.is_owner() {
            return Ok(true);
        }
        let policy = self.visibility_policy()?;
        let Some(target) = self.raw_get_exact(id)? else {
            return Ok(false);
        };
        Ok(policy.can_see_session(&actor, &target.group))
    }

    /// Resolves caller identity strictly from environment variables against exact session ids.
    fn resolve_env_actor(&self) -> Res<Actor> {
        let unknown = || t!("无法确认调用者身份", "can't verify the caller").to_string();
        let read_var = |name: &str| -> Option<Result<String, ()>> {
            match std::env::var(name) {
                Ok(v) if !v.is_empty() => Some(Ok(v)),
                Ok(_) | Err(std::env::VarError::NotPresent) => None,
                Err(std::env::VarError::NotUnicode(_)) => Some(Err(())),
            }
        };
        let session_id = read_var("ACA_SESSION_ID");
        let invoked_by = read_var("ACA_INVOKED_BY");
        let has_marker = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        let has_session_markers = has_marker("ACA_RUN_GEN") || has_marker("ACA_ROUTER_SHIFT");
        let matched = match &session_id {
            Some(Ok(id)) => self.raw_get_exact(id)?,
            _ => None,
        };
        let env = CallerEnv {
            session_id: session_id.as_ref().map(|r| r.as_deref().map_err(|&()| ())),
            invoked_by: invoked_by.as_ref().map(|r| r.as_deref().map_err(|&()| ())),
            has_session_markers,
            matched_session: matched.as_ref().map(|s| (s.id.as_str(), s.group.as_str())),
        };
        acl::resolve_actor(env).map_err(|_| unknown())
    }

    /// Exact canonical session lookup without prefix/title matching or visibility filtering.
    pub(crate) fn raw_get_exact(&self, id: &str) -> Res<Option<Session>> {
        if id.is_empty() {
            return Ok(None);
        }
        let sql = format!("select {COLS} from sessions where id = ?1");
        let mut st = self.conn.prepare_cached(&sql).map_err(e)?;
        st.query_row([id], row).optional().map_err(e)
    }

    pub(crate) fn raw_session_exists(&self, id: &str) -> Res<bool> {
        if id.is_empty() {
            return Ok(false);
        }
        self.conn.query_row("select exists(select 1 from sessions where id = ?1)", [id], |r| r.get(0)).map_err(e)
    }

    pub(crate) fn raw_sessions(&self, archived: bool) -> Res<Vec<Session>> {
        self.query_sessions(if archived { "" } else { "where archived_at = 0 and history_at = 0" }, "sort_order, created_at")
    }

    fn query_sessions(&self, filter: &str, order: &str) -> Res<Vec<Session>> {
        let sql = format!("select {COLS} from sessions {filter} order by {order}");
        let mut st = self.conn.prepare_cached(&sql).map_err(e)?;
        st.query_map([], row).map_err(e)?.collect::<rusqlite::Result<Vec<_>>>().map_err(e)
    }

    /// Raw registered session ids without visibility filtering (used to keep hidden registered sessions out of foreign-pane lists).
    pub fn raw_session_ids(&self, archived: bool) -> Res<HashSet<String>> {
        let sql = if archived { "select id from sessions" } else { "select id from sessions where archived_at = 0 and history_at = 0" };
        let mut st = self.conn.prepare_cached(sql).map_err(e)?;
        st.query_map([], |r| r.get(0)).map_err(e)?.collect::<rusqlite::Result<HashSet<_>>>().map_err(e)
    }

    pub(crate) fn raw_groups(&self) -> Res<Vec<Group>> {
        let mut st =
            self.conn.prepare_cached("select path, sort_order, default_path, router from groups order by sort_order, path").map_err(e)?;
        st.query_map([], |r| Ok(Group { path: r.get(0)?, order: r.get(1)?, default_path: r.get(2)?, router: r.get(3)? }))
            .map_err(e)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(e)
    }

    fn raw_session_groups(&self) -> Res<HashMap<String, String>> {
        let mut st = self.conn.prepare_cached("select id, group_path from sessions").map_err(e)?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(e)?
            .collect::<rusqlite::Result<HashMap<_, _>>>()
            .map_err(e)
    }

    fn visible_session_id(&self, policy: &GroupPolicy, sgroups: &HashMap<String, String>, id: &str) -> bool {
        if id.is_empty() || self.viewer.is_owner() {
            return true;
        }
        sgroups.get(id).is_some_and(|group| policy.can_see_session(&self.viewer, group))
    }

    fn redact_session(&self, s: &mut Session, policy: &GroupPolicy, sgroups: &HashMap<String, String>) {
        if !self.visible_session_id(policy, sgroups, &s.parent) {
            s.parent.clear();
        }
        if !self.visible_session_id(policy, sgroups, &s.fork_of) {
            s.fork_of.clear();
        }
    }

    fn redact_group(&self, g: &mut Group, policy: &GroupPolicy, sgroups: &HashMap<String, String>) {
        if !self.visible_session_id(policy, sgroups, &g.router) {
            g.router.clear();
        }
    }

    fn redact_note(&self, n: &mut Note, policy: &GroupPolicy, sgroups: &HashMap<String, String>) {
        if !self.visible_session_id(policy, sgroups, &n.by) {
            n.by.clear();
        }
    }

    fn redact_task(&self, t: &mut Task, policy: &GroupPolicy, sgroups: &HashMap<String, String>) {
        if !self.visible_session_id(policy, sgroups, &t.session) {
            t.session.clear();
        }
        if !self.visible_session_id(policy, sgroups, &t.by) {
            t.by.clear();
        }
        if !self.visible_session_id(policy, sgroups, &t.given_by) {
            t.given_by.clear();
        }
    }

    fn ensure_visible_session(&self, id: &str) -> Res<Session> {
        let policy = self.visibility_policy()?;
        let Some(s) = self.raw_get_exact(id)? else {
            return Err(tr!("没有会话 {id}", "no session {id}"));
        };
        if !policy.can_see_session(&self.viewer, &s.group) {
            return Err(tr!("没有会话 {id}", "no session {id}"));
        }
        Ok(s)
    }

    fn ensure_visible_note(&self, id: &str, include_gone: bool) -> Res<()> {
        let policy = self.visibility_policy()?;
        if self.viewer.is_owner() {
            return Ok(());
        }
        let row: Option<(String, i64)> = self
            .conn
            .query_row("select group_path, gone_at from notes where id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(e)?;
        match row {
            Some((group, gone)) if (include_gone || gone == 0) && policy.can_see_group(&self.viewer, &group) => Ok(()),
            _ => Err(tr!("没有笔记 {id}", "no note {id}")),
        }
    }

    /// True when the store's viewer may see `path`.
    pub fn can_see_group(&self, path: &str) -> Res<bool> {
        let policy = self.visibility_policy()?;
        Ok(policy.can_see_group(&self.viewer, path))
    }

    /// Returns true when `canon_path` intersects a private group's configured default directory
    /// that `actor` is not allowed to see under the current visibility policy.
    /// When `include_ancestors` is true (e.g. workspace diffs), an ancestor directory containing
    /// a hidden private group's default directory is also treated as restricted.
    pub fn is_restricted_group_dir(&self, actor: &Actor, canon_path: &std::path::Path, include_ancestors: bool) -> Res<bool> {
        if actor.is_owner() {
            return Ok(false);
        }
        let policy = self.visibility_policy()?;
        if !policy.has_private() {
            return Ok(false);
        }
        for g in self.raw_groups()? {
            if g.default_path.is_empty() || policy.can_see_group(actor, &g.path) {
                continue;
            }
            let dir = paths::expand(g.default_path.trim());
            if let Ok(canon_dir) = std::fs::canonicalize(&dir)
                && (canon_path.starts_with(&canon_dir) || (include_ancestors && canon_dir.starts_with(canon_path)))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Refuses creating a resource or group inside a hidden private group or colliding case-insensitively with one.
    pub fn can_create_in_group(&self, path: &str) -> Res<()> {
        let norm = acl::normalize_group(path);
        let policy = self.visibility_policy()?;
        if norm.is_empty() || self.viewer.is_owner() {
            return Ok(());
        }
        if !policy.can_create_in_group(&self.viewer, &norm) {
            return Err(tr!("无法使用分组 {norm}", "cannot use group {norm}"));
        }
        for g in self.raw_groups()? {
            if !policy.can_see_group(&self.viewer, &g.path) && acl::within_ci(&norm, &g.path) {
                return Err(tr!("无法使用分组 {norm}", "cannot use group {norm}"));
            }
        }
        Ok(())
    }

    /// Refuses moving a session across a private group boundary unless called by the owner.
    pub fn can_move_session(&self, from: &str, to: &str) -> Res<()> {
        let policy = self.visibility_policy()?;
        if self.viewer.is_owner() {
            return Ok(());
        }
        let to_norm = acl::normalize_group(to);
        if !policy.can_see_group(&self.viewer, &to_norm) {
            return Err(tr!("无法使用分组 {to_norm}", "cannot use group {to_norm}"));
        }
        if !policy.can_move_session(&self.viewer, from, &to_norm) {
            return Err(t!("只有所有者可以跨私有分组边界移动会话", "only the owner can move sessions across a private group boundary").into());
        }
        if !to_norm.is_empty() {
            self.can_create_in_group(&to_norm)?;
        }
        Ok(())
    }

    /// Read-only preflight matching [`Store::group_remove`] visibility and non-re-exposure rules.
    pub fn check_group_remove(&self, path: &str) -> Res<()> {
        let path = acl::normalize_group(path);
        let policy = self.visibility_policy()?;
        let exists: bool =
            self.conn.query_row("select exists(select 1 from groups where path=?1)", [&path], |r| r.get(0)).map_err(e)?;
        if !exists || !policy.can_see_group(&self.viewer, &path) {
            return Err(tr!("没有分组 {path}", "no group {path}"));
        }
        if self.has_hidden_under(&policy, &path)? {
            return Err(tr!("无法删除分组 {path}", "cannot remove group {path}"));
        }
        Ok(())
    }

    /// Read-only preflight matching [`Store::group_rename`] visibility and boundary rules.
    pub fn check_group_rename(&self, from: &str, to: &str) -> Res<()> {
        let (from, to) = (from.trim_matches('/'), to.trim_matches('/'));
        let policy = self.visibility_policy()?;
        let groups = self.raw_groups()?;
        if !groups.iter().any(|g| g.path == from) || !policy.can_see_group(&self.viewer, from) {
            return Err(tr!("没有分组 {from}", "no group {from}"));
        }
        if to.is_empty() || to == from {
            return Ok(());
        }
        if !self.viewer.is_owner() {
            self.can_create_in_group(to)?;
            if self.has_hidden_under(&policy, from)? {
                return Err(tr!("无法移动分组 {from}", "cannot move group {from}"));
            }
            if !policy.preserves_privacy(from, to) || !policy.preserves_privacy(to, from) {
                return Err(t!("只有所有者可以跨私有分组边界移动分组", "only the owner can move groups across a private group boundary").into());
            }
        }
        if let Some(g) = groups.iter().find(|g| g.path.eq_ignore_ascii_case(to) && g.path != from) {
            if policy.can_see_group(&self.viewer, &g.path) {
                return Err(tr!("分组 {} 已存在", "group {} already exists", g.path));
            }
            return Err(tr!("无法使用分组 {to}", "cannot use group {to}"));
        }
        Ok(())
    }

    /// Read-only preflight checking that `dir` is not already another group's default directory.
    pub fn check_dir_free(&self, path: &str, dir: &str) -> Res<()> {
        self.dir_free(path, dir)
    }

    fn has_hidden_under(&self, policy: &GroupPolicy, path: &str) -> Res<bool> {
        if self.viewer.is_owner() {
            return Ok(false);
        }
        let prefix = format!("{path}/");
        let check = |sql: &str| -> Res<bool> {
            let mut st = self.conn.prepare_cached(sql).map_err(e)?;
            let groups: Vec<String> = st
                .query_map(params![path, &prefix], |r| r.get(0))
                .map_err(e)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(e)?;
            Ok(groups.iter().any(|g| !policy.can_see_group(&self.viewer, g)))
        };
        Ok(check("select path from groups where path = ?1 or substr(path, 1, length(?2)) = ?2")?
            || check("select distinct group_path from sessions where group_path = ?1 or substr(group_path, 1, length(?2)) = ?2")?
            || check("select distinct group_path from notes where group_path = ?1 or substr(group_path, 1, length(?2)) = ?2")?
            || check("select distinct group_path from tasks where group_path = ?1 or substr(group_path, 1, length(?2)) = ?2")?)
    }

    /// Loads the current group visibility policy snapshot.
    ///
    /// Fails closed on database errors or unrecognized stored visibility values.
    /// Databases created before `group_visibility` existed default every group to `share`.
    pub fn visibility_policy(&self) -> Res<GroupPolicy> {
        if !self.conn.table_exists(None, "group_visibility").map_err(e)? {
            return Ok(GroupPolicy::default());
        }
        let mut st = self.conn.prepare_cached("select path, visibility from group_visibility").map_err(e)?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(e)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(e)?;
        GroupPolicy::from_entries(rows).map_err(|err| tr!("分组可见性策略无效:{err}", "invalid group visibility policy: {err}"))
    }

    /// Effective visibility of `path` (`share` or `private`). Hidden groups fail as nonexistent.
    pub fn group_visibility(&self, path: &str) -> Res<Visibility> {
        let path = acl::normalize_group(path);
        let policy = self.visibility_policy()?;
        let exists: bool = self
            .conn
            .query_row("select exists(select 1 from groups where path = ?1)", [&path], |r| r.get(0))
            .map_err(e)?;
        if !exists || !policy.can_see_group(&self.viewer, &path) {
            return Err(tr!("没有分组 {path}", "no group {path}"));
        }
        Ok(policy.effective_visibility(&path))
    }

    /// Sets `path`'s visibility (`share` or `private`). Owner only; hidden groups fail as nonexistent.
    pub fn group_set_visibility(&self, path: &str, vis: Visibility) -> Res<()> {
        let path = acl::normalize_group(path);
        let policy = self.visibility_policy()?;
        let exists: bool = self
            .conn
            .query_row("select exists(select 1 from groups where path = ?1)", [&path], |r| r.get(0))
            .map_err(e)?;
        if !exists || !policy.can_see_group(&self.viewer, &path) {
            return Err(tr!("没有分组 {path}", "no group {path}"));
        }
        if !policy.can_manage_visibility(&self.viewer) {
            return Err(t!("只有所有者可以修改分组可见性", "only the owner can change group visibility").into());
        }
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate).map_err(e)?;
        let still_exists: bool =
            tx.query_row("select exists(select 1 from groups where path = ?1)", [&path], |r| r.get(0)).map_err(e)?;
        if !still_exists {
            return Err(tr!("没有分组 {path}", "no group {path}"));
        }
        let fresh = self.visibility_policy()?;
        if vis == Visibility::Share
            && let Some(anc) = fresh.private_ancestor(&path)
        {
            return Err(tr!(
                "上级分组 {anc} 为 private,无法将 {path} 设为 share",
                "ancestor group {anc} is private; cannot set {path} to share"
            ));
        }
        tx.execute_batch(GROUP_VISIBILITY).map_err(e)?;
        tx.execute(
            "insert into group_visibility(path, visibility) values(?1, ?2) on conflict(path) do update set visibility = excluded.visibility",
            [path.as_str(), vis.as_str()],
        )
        .map_err(e)?;
        tx.commit().map_err(e)
    }

    /// Removes stored visibility rows for deleted groups that have no remaining sessions, notes, or tasks.
    pub fn prune_orphan_visibility(&self, paths: &[String]) -> Res<()> {
        if paths.is_empty() || !self.conn.table_exists(None, "group_visibility").map_err(e)? {
            return Ok(());
        }
        for raw in paths {
            let path = acl::normalize_group(raw);
            if path.is_empty() {
                continue;
            }
            let in_use: bool = self
                .conn
                .query_row(
                    "select exists(select 1 from groups where path = ?1)
                     or exists(select 1 from sessions where group_path = ?1)
                     or exists(select 1 from notes where group_path = ?1)
                     or exists(select 1 from tasks where group_path = ?1)",
                    [&path],
                    |r| r.get(0),
                )
                .map_err(e)?;
            if !in_use {
                self.conn.execute("delete from group_visibility where path = ?1", [&path]).map_err(e)?;
            }
        }
        Ok(())
    }

    // The SQLite commit is the only delivery boundary. Mailbox files cannot advance it.
    pub(crate) fn receipt_head(&self, id: &str) -> Res<Option<String>> {
        if !self.conn.table_exists(None, "inbox_heads").map_err(e)? {
            return Ok(None);
        }
        self.conn.query_row("select ledger from inbox_heads where session=?1", [id], |row| row.get(0)).optional().map_err(e)
    }

    pub(crate) fn save_receipt_head(&self, id: &str, expected: Option<&str>, body: &str) -> Res<()> {
        self.save_receipt_head_checked(id, expected, body, |_| Ok(()))
    }

    pub(crate) fn save_receipt_head_checked<F>(&self, id: &str, expected: Option<&str>, body: &str, check: F) -> Res<()>
    where
        F: FnOnce(&Store) -> Res<()>,
    {
        let commit_head = || {
            check(self)?;
            let changed = if let Some(previous) = expected {
                self.conn.execute("update inbox_heads set ledger=?2 where session=?1 and ledger=?3", [id, body, previous])
            } else {
                self.conn
                    .execute_batch("create table if not exists inbox_heads(session text primary key, ledger text not null)")
                    .map_err(e)?;
                self.conn.execute("insert into inbox_heads(session,ledger) values(?1,?2)", [id, body])
            }
            .map_err(e)?;
            if changed != 1 || self.receipt_head(id)?.as_deref() != Some(body) {
                return Err("receipt commit conflict".into());
            }
            Ok(())
        };
        if self.conn.is_autocommit() { self.edit(commit_head) } else { commit_head() }
    }

    pub(crate) fn forget_receipts(&self, id: &str) -> Res<()> {
        if self.conn.table_exists(None, "inbox_heads").map_err(e)? {
            self.conn.execute("delete from inbox_heads where session=?1", [id]).map_err(e)?;
        }
        Ok(())
    }

    pub fn memory() -> Store {
        Store::at(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn at(conn: Connection) -> Res<Store> {
        conn.busy_timeout(std::time::Duration::from_secs(3)).map_err(e)?;
        // A database already at this version doesn't run the table creation again: an ordinary open is just one pragma
        let version = |conn: &Connection| conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0));
        let mut v = version(&conn).map_err(e)?;
        // A new file. Commands started together the very first time all find it new, and turning on WAL takes the file for
        // itself without waiting for it: the ones that can't have it look again in a moment, when the first has made the tables
        let mut tries = 0;
        while v < 1 {
            let init = || -> rusqlite::Result<()> {
                conn.execute_batch("pragma journal_mode = wal")?;
                let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
                if version(&tx)? == 0 {
                    tx.execute_batch(&format!(
                        "{SCHEMA_V6} {NOTES} {TASKS} {ADD_WATCH}; {ADD_HISTORY}; {ADD_MOUNTS}; {MOUNT_TABLES} pragma user_version = {VERSION}"
                    ))?;
                }
                tx.commit()
            };
            match init() {
                Ok(()) => v = version(&conn).map_err(e)?,
                Err(rusqlite::Error::SqliteFailure(f, _)) if tries < 60 && f.code == rusqlite::ErrorCode::DatabaseBusy => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    v = version(&conn).map_err(e)?;
                }
                Err(err) => return Err(e(err)),
            }
        }
        let store = Store { conn, viewer: Actor::Owner, disk: false, readonly: false, _snapshot_dir: None };
        let mut moved = vec![];
        if v < 2 {
            // Forks used to be recorded in parent, indistinguishable from delegated workers; the recognizable ones are those whose runtime
            // records which conversation they forked from (`Run::fork_from`, written at fork time and kept)
            moved = add_fork_of(&store.conn, |id| !crate::runtime::load(id).fork_from.is_empty())?;
        }
        if v < 3 {
            add_notes(&store.conn)?;
        }
        if v < 4 {
            add_router(&store.conn)?;
        }
        if v < 5 {
            add_tasks(&store.conn)?;
        }
        if v < 6 {
            let tx = rusqlite::Transaction::new_unchecked(&store.conn, rusqlite::TransactionBehavior::Immediate).map_err(e)?;
            if version(&tx).map_err(e)? < 6 {
                tx.execute_batch(&format!("{ADD_WATCH}; pragma user_version = 6")).map_err(e)?;
            }
            tx.commit().map_err(e)?;
        }
        if v < 7 {
            let tx = rusqlite::Transaction::new_unchecked(&store.conn, rusqlite::TransactionBehavior::Immediate).map_err(e)?;
            if version(&tx).map_err(e)? < 7 {
                tx.execute_batch(ADD_HISTORY).map_err(e)?;
                store.upgrade_history_references()?;
                tx.execute_batch("pragma user_version = 7").map_err(e)?;
            }
            tx.commit().map_err(e)?;
        }
        if v < 8 {
            let tx = store.write_tx()?;
            if version(&tx).map_err(e)? < 8 {
                let has_mounts: bool = tx
                    .query_row("select exists(select 1 from pragma_table_info('groups') where name = 'mounts')", [], |r| r.get(0))
                    .map_err(e)?;
                if !has_mounts {
                    tx.execute_batch(ADD_MOUNTS).map_err(e)?;
                }
                tx.execute_batch(&format!("{MOUNT_TABLES} pragma user_version = 8")).map_err(e)?;
            }
            tx.commit().map_err(e)?;
        }
        for (id, from) in moved {
            let _ = store.place_after(&id, &from);
        }
        store.upgrade_references()?;
        Ok(store)
    }


    fn write_tx(&self) -> Res<rusqlite::Transaction<'_>> {
        rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate).map_err(e)
    }

    pub fn forbid_v1(&self, session_id: &str) -> Res<()> {
        self.conn.execute("insert or ignore into v1_forbidden(session_id) values(?1)", [session_id]).map_err(e)?;
        Ok(())
    }

    pub fn is_v1_forbidden(&self, session_id: &str) -> Res<bool> {
        self.conn.query_row("select exists(select 1 from v1_forbidden where session_id = ?1)", [session_id], |r| r.get(0)).map_err(e)
    }

    /// Main, or all registered sessions when requested, in group order.
    pub fn sessions(&self, archived: bool) -> Res<Vec<Session>> {
        self.visible_sessions(self.raw_sessions(archived)?)
    }

    pub fn history_sessions(&self) -> Res<Vec<Session>> {
        self.visible_sessions(self.query_sessions("where archived_at = 0 and history_at > 0", "history_at desc, created_at desc")?)
    }

    pub fn main_and_history_sessions(&self) -> Res<Vec<Session>> {
        self.visible_sessions(self.query_sessions("where archived_at = 0", "sort_order, created_at")?)
    }

    fn visible_sessions(&self, mut v: Vec<Session>) -> Res<Vec<Session>> {
        let policy = self.visibility_policy()?;
        if !self.viewer.is_owner() {
            v.retain(|s| policy.can_see_session(&self.viewer, &s.group));
            let sgroups = self.raw_session_groups()?;
            for s in &mut v {
                self.redact_session(s, &policy, &sgroups);
            }
        }
        Ok(v)
    }

    /// Find by id: the full id, its first few characters (matching only one), or an identical title
    pub fn get(&self, key: &str) -> Res<Session> {
        self.find(key)?.ok_or_else(|| tr!("没有会话 {key}", "no session {key}"))
    }

    /// Like [`Self::get`], but distinguish a missing session from an ambiguous key or a lookup failure.
    pub fn find(&self, key: &str) -> Res<Option<Session>> {
        let one = |sql: &str, k: &str| -> Res<Vec<Session>> {
            let mut st = self.conn.prepare_cached(sql).map_err(e)?;
            let v = st.query_map([k], row).map_err(e)?.collect::<rusqlite::Result<Vec<_>>>().map_err(e)?;
            Ok(v)
        };
        if key.is_empty() {
            return Err(t!("需要会话 id", "missing a session id").into());
        }
        let policy = self.visibility_policy()?;
        let filter = |mut rows: Vec<Session>| -> Vec<Session> {
            if !self.viewer.is_owner() {
                rows.retain(|s| policy.can_see_session(&self.viewer, &s.group));
            }
            rows
        };
        let mut hit = filter(one(&format!("select {COLS} from sessions where id = ?1"), key)?);
        if hit.is_empty() {
            hit = filter(one(&format!("select {COLS} from sessions where substr(id, 1, length(?1)) = ?1"), key)?);
        }
        if hit.is_empty() {
            hit = filter(one(&format!("select {COLS} from sessions where title = ?1 and archived_at = 0 and history_at = 0"), key)?);
        }
        match hit.len() {
            0 => Ok(None),
            1 => {
                let mut s = hit.remove(0);
                if !self.viewer.is_owner() {
                    let sgroups = self.raw_session_groups()?;
                    self.redact_session(&mut s, &policy, &sgroups);
                }
                Ok(Some(s))
            }
            n => Err(tr!("{key} 匹配到 {n} 个会话,请写得更完整", "{key} matches {n} sessions; type more of it")),
        }
    }

    /// All names, including ambiguous and missing ones, are resolved against one SQLite snapshot.
    pub(crate) fn resolve_batch(&self, keys: &[String]) -> Res<Vec<Res<Session>>> {
        let tx = self.conn.unchecked_transaction().map_err(e)?;
        let targets = keys.iter().map(|key| self.get(key)).collect();
        tx.commit().map_err(e)?;
        Ok(targets)
    }

    pub fn insert(&self, s: &Session) -> Res<()> {
        if !s.group.is_empty() {
            self.can_create_in_group(&s.group)?;
        }
        self.conn
            .execute(
                &format!("insert into sessions({COLS}) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)"),
                params![
                    s.id,
                    s.title,
                    s.title_locked as i64,
                    s.group,
                    s.order,
                    s.tool,
                    s.account,
                    s.dir,
                    serde_json::to_string(&s.args).unwrap(),
                    s.conv,
                    s.parent,
                    s.created as i64,
                    s.archived as i64,
                    s.fork_of,
                    s.history as i64
                ],
            )
            .map_err(e)?;
        if !s.group.is_empty() {
            self.group_create(&s.group, "")?;
        }
        Ok(())
    }

    fn set(&self, id: &str, col: &str, v: &dyn rusqlite::ToSql) -> Res<()> {
        if !self.viewer.is_owner() {
            self.ensure_visible_session(id)?;
        }
        let n = self.conn.execute(&format!("update sessions set {col} = ?2 where id = ?1"), params![id, v]).map_err(e)?;
        if n == 1 { Ok(()) } else { Err(tr!("没有会话 {id}", "no session {id}")) }
    }

    pub fn set_title(&self, id: &str, title: &str, locked: bool) -> Res<()> {
        self.set(id, "title", &title)?;
        self.set(id, "title_locked", &(locked as i64))
    }

    pub(crate) fn attach_import(&self, previous: &Session, s: &Session) -> Res<()> {
        let tx = self.conn.unchecked_transaction().map_err(e)?;
        if &self.get(&s.id)? != previous {
            return Err(t!("接管目标已改变", "adoption target changed").into());
        }
        self.set_account(&s.id, &s.tool, &s.account)?;
        self.set_conv(&s.id, &s.conv)?;
        self.set_args(&s.id, &s.args)?;
        self.set_archived(&s.id, 0)?;
        self.set_history(&s.id, 0)?;
        tx.commit().map_err(e)
    }

    pub fn set_conv(&self, id: &str, conv: &str) -> Res<()> {
        self.set(id, "conv", &conv)
    }

    /// Change the account (with the tool: another tool of the same kind works too)
    pub fn set_account(&self, id: &str, tool: &str, account: &str) -> Res<()> {
        self.set(id, "tool", &tool)?;
        self.set(id, "account", &account)
    }

    pub fn set_args(&self, id: &str, args: &[String]) -> Res<()> {
        self.set(id, "args", &serde_json::to_string(args).unwrap())
    }

    pub fn set_order(&self, id: &str, order: i64) -> Res<()> {
        self.set(id, "sort_order", &order)
    }

    pub fn set_archived(&self, id: &str, at: u64) -> Res<()> {
        self.set(id, "archived_at", &(at as i64))
    }

    pub fn set_history(&self, id: &str, at: u64) -> Res<()> {
        self.set(id, "history_at", &(at as i64))
    }

    pub fn migrate_archived_to_history(&self, id: &str, at: u64) -> Res<bool> {
        if !self.is_owner() || at == 0 {
            return Ok(false);
        }
        let sql = "update sessions set archived_at = 0, history_at = ?2 where id = ?1 and archived_at > 0 and history_at = 0";
        self.conn.execute(sql, params![id, at as i64]).map(|n| n == 1).map_err(e)
    }

    /// Move to another group (created if missing), placed last in that group
    pub fn set_group(&self, id: &str, group: &str) -> Res<()> {
        let current = self.ensure_visible_session(id)?;
        self.can_move_session(&current.group, group)?;
        if !group.is_empty() {
            self.group_create(group, "")?;
        }
        let last: i64 = self
            .conn
            .query_row("select coalesce(max(sort_order), 0) + 1 from sessions where group_path = ?1", [group], |r| r.get(0))
            .map_err(e)?;
        self.set(id, "group_path", &group)?;
        self.set(id, "sort_order", &last)
    }

    /// Place right after `by`: the whole group is renumbered (archived ones included, keeping relative positions). Nothing moves if
    /// they aren't in the same group
    pub fn place_after(&self, id: &str, by: &str) -> Res<()> {
        let (me, it) = (self.get(id)?, self.get(by)?);
        if me.group != it.group || me.id == it.id {
            return Ok(());
        }
        let mut ids: Vec<String> =
            self.raw_sessions(true)?.into_iter().filter(|s| s.group == me.group && s.id != me.id).map(|s| s.id).collect();
        let at = ids.iter().position(|x| *x == it.id).map_or(ids.len(), |p| p + 1);
        ids.insert(at, me.id);
        let tx = self.conn.unchecked_transaction().map_err(e)?;
        for (n, id) in ids.iter().enumerate() {
            tx.execute("update sessions set sort_order = ?2 where id = ?1", params![id, n as i64 + 1]).map_err(e)?;
        }
        tx.commit().map_err(e)
    }

    fn pair_bindings_has_binding_id(&self) -> Res<bool> {
        let has: i64 = self
            .conn
            .query_row(
                "select exists(select 1 from pragma_table_info('pair_bindings') where name = 'binding_id')",
                [],
                |r| r.get(0),
            )
            .map_err(e)?;
        Ok(has != 0)
    }

    fn ensure_pair_binding_id_col(&self) -> Res<()> {
        if self.pair_bindings_has_binding_id()? {
            return Ok(());
        }
        match self.conn.execute("alter table pair_bindings add column binding_id text not null default ''", []) {
            Ok(_) => Ok(()),
            Err(err) if is_duplicate_col_err(&err) => Ok(()),
            Err(err) => Err(e(err)),
        }
    }

    pub fn bind_pair(&self, a: &str, b: &str, max_rounds: u32) -> Res<PairBinding> {
        if a.is_empty() || b.is_empty() || a == b {
            return Err(t!("配对需要两个不同的会话", "pairing requires two distinct sessions").into());
        }
        if max_rounds == 0 {
            return Err(t!("max_rounds 必须大于 0", "max_rounds must be greater than 0").into());
        }
        if self.raw_get_exact(a)?.is_none() {
            return Err(tr!("没有会话 {a}", "no session {a}"));
        }
        if self.raw_get_exact(b)?.is_none() {
            return Err(tr!("没有会话 {b}", "no session {b}"));
        }
        let (lo, hi) = if a < b { (a.to_string(), b.to_string()) } else { (b.to_string(), a.to_string()) };
        let now = crate::paths::now();
        self.edit(|| {
            self.conn.execute_batch(PAIR_BINDINGS_SQL).map_err(e)?;
            self.ensure_pair_binding_id_col()?;
            let existing_lo = self.pair_for(&lo)?;
            let existing_hi = self.pair_for(&hi)?;
            if let Some(ref cur) = existing_lo
                && !(cur.session_a == lo && cur.session_b == hi)
            {
                return Err(tr!("会话 {lo} 已与其他会话配对", "session {lo} is already paired with another session"));
            }
            if let Some(ref cur) = existing_hi
                && !(cur.session_a == lo && cur.session_b == hi)
            {
                return Err(tr!("会话 {hi} 已与其他会话配对", "session {hi} is already paired with another session"));
            }
            if let Some(mut cur) = existing_lo {
                if cur.binding_id.is_empty() {
                    let binding_id: String = self
                        .conn
                        .query_row(
                            "update pair_bindings
                                set max_rounds = ?3, updated_at = ?4, binding_id = lower(hex(randomblob(16)))
                              where session_a = ?1 and session_b = ?2
                             returning binding_id",
                            params![lo, hi, i64::from(max_rounds), now as i64],
                            |r| r.get(0),
                        )
                        .map_err(e)?;
                    cur.binding_id = binding_id;
                } else {
                    self.conn
                        .execute(
                            "update pair_bindings set max_rounds = ?3, updated_at = ?4 where session_a = ?1 and session_b = ?2",
                            params![lo, hi, i64::from(max_rounds), now as i64],
                        )
                        .map_err(e)?;
                }
                cur.max_rounds = max_rounds;
                cur.updated_at = now;
                Ok(cur)
            } else {
                let binding_id: String = self
                    .conn
                    .query_row(
                        "insert into pair_bindings(session_a, session_b, max_rounds, created_at, updated_at, binding_id)
                         values(?1, ?2, ?3, ?4, ?4, lower(hex(randomblob(16))))
                         returning binding_id",
                        params![lo, hi, i64::from(max_rounds), now as i64],
                        |r| r.get(0),
                    )
                    .map_err(e)?;
                Ok(PairBinding {
                    session_a: lo,
                    session_b: hi,
                    max_rounds,
                    created_at: now,
                    updated_at: now,
                    binding_id,
                })
            }
        })
    }

    pub fn unbind_pair(&self, session: &str) -> Res<Option<PairBinding>> {
        if !self.conn.table_exists(None, "pair_bindings").map_err(e)? {
            return Ok(None);
        }
        self.edit(|| {
            let Some(b) = self.pair_for(session)? else { return Ok(None) };
            self.conn
                .execute("delete from pair_bindings where session_a = ?1 or session_b = ?1", [session])
                .map_err(e)?;
            Ok(Some(b))
        })
    }

    pub fn pair_for(&self, session: &str) -> Res<Option<PairBinding>> {
        if !self.conn.table_exists(None, "pair_bindings").map_err(e)? {
            return Ok(None);
        }
        let sql = if self.pair_bindings_has_binding_id()? {
            "select session_a, session_b, max_rounds, created_at, updated_at, coalesce(binding_id, '') from pair_bindings where session_a = ?1 or session_b = ?1"
        } else {
            "select session_a, session_b, max_rounds, created_at, updated_at, '' from pair_bindings where session_a = ?1 or session_b = ?1"
        };
        self.conn
            .query_row(sql, [session], |r| {
                Ok(PairBinding {
                    session_a: r.get(0)?,
                    session_b: r.get(1)?,
                    max_rounds: r.get::<_, i64>(2)?.max(1) as u32,
                    created_at: r.get::<_, i64>(3)?.max(0) as u64,
                    updated_at: r.get::<_, i64>(4)?.max(0) as u64,
                    binding_id: r.get(5)?,
                })
            })
            .optional()
            .map_err(e)
    }

    pub fn list_pairs(&self) -> Res<Vec<PairBinding>> {
        if !self.conn.table_exists(None, "pair_bindings").map_err(e)? {
            return Ok(vec![]);
        }
        let sql = if self.pair_bindings_has_binding_id()? {
            "select session_a, session_b, max_rounds, created_at, updated_at, coalesce(binding_id, '') from pair_bindings order by created_at, session_a"
        } else {
            "select session_a, session_b, max_rounds, created_at, updated_at, '' from pair_bindings order by created_at, session_a"
        };
        let mut stmt = self.conn.prepare(sql).map_err(e)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(PairBinding {
                    session_a: r.get(0)?,
                    session_b: r.get(1)?,
                    max_rounds: r.get::<_, i64>(2)?.max(1) as u32,
                    created_at: r.get::<_, i64>(3)?.max(0) as u64,
                    updated_at: r.get::<_, i64>(4)?.max(0) as u64,
                    binding_id: r.get(5)?,
                })
            })
            .map_err(e)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(e)
    }

    pub fn remove(&self, id: &str) -> Res<()> {
        if !self.viewer.is_owner() {
            let policy = self.visibility_policy()?;
            if let Some(s) = self.raw_get_exact(id)?
                && !policy.can_see_session(&self.viewer, &s.group)
            {
                return Ok(());
            }
        }
        if self.conn.table_exists(None, "pair_bindings").map_err(e)? {
            self.conn
                .execute("delete from pair_bindings where session_a = ?1 or session_b = ?1", [id])
                .map_err(e)?;
        }
        self.conn.execute("delete from sessions where id = ?1", [id]).map(|_| ()).map_err(e)
    }

    /// A new session goes last in its group
    pub fn next_order(&self, group: &str) -> i64 {
        self.conn
            .query_row("select coalesce(max(sort_order), 0) + 1 from sessions where group_path = ?1", [group], |r| r.get(0))
            .unwrap_or(1)
    }

    pub fn groups(&self) -> Res<Vec<Group>> {
        let policy = self.visibility_policy()?;
        let mut v = self.raw_groups()?;
        if !self.viewer.is_owner() {
            v.retain(|g| policy.can_see_group(&self.viewer, &g.path));
            let sgroups = self.raw_session_groups()?;
            for g in &mut v {
                self.redact_group(g, &policy, &sgroups);
            }
        }
        Ok(v)
    }

    /// Name the session that routes this group's work; an empty `id` = nobody any more. It has to be one of the group's own
    /// sessions (a group not registered yet gets registered). Sessions in no group have no router
    pub fn group_set_router(&self, path: &str, id: &str) -> Res<()> {
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Err(t!("需要一个分组", "needs a group").into());
        }
        let policy = self.visibility_policy()?;
        if id.is_empty() {
            if !policy.can_see_group(&self.viewer, path) {
                return Err(tr!("没有分组 {path}", "no group {path}"));
            }
            let n = self.conn.execute("update groups set router = '' where path = ?1", [path]).map_err(e)?;
            return if n == 1 { Ok(()) } else { Err(tr!("没有分组 {path}", "no group {path}")) };
        }
        let s = self.get(id)?;
        if s.group != path || s.archived > 0 || s.history > 0 {
            return Err(tr!("{} 不在分组 {path} 中", "{} isn't in group {path}", s.id));
        }
        self.group_create(path, "")?;
        self.conn.execute("update groups set router = ?2 where path = ?1", [path, s.id.as_str()]).map(|_| ()).map_err(e)
    }

    /// The routers that count, as (group, session): the session a group names is still registered, not deleted, and still in
    /// that group. One deleted or moved away leaves its group without a router, and is it again once put back
    pub fn routers(&self) -> Res<Vec<(String, String)>> {
        let policy = self.visibility_policy()?;
        let mut st = self
            .conn
            .prepare_cached(
                "select g.path, s.id from groups g join sessions s on s.id = g.router
                 where g.router != '' and s.group_path = g.path and s.archived_at = 0 and s.history_at = 0 order by g.sort_order, g.path",
            )
            .map_err(e)?;
        let mut v: Vec<(String, String)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<rusqlite::Result<Vec<_>>>().map_err(e)?;
        if !self.viewer.is_owner() {
            v.retain(|(group, _)| policy.can_see_group(&self.viewer, group));
        }
        Ok(v)
    }

    /// Left alone if it exists (a missing default directory gets filled in); `a/b` creates the parent `a` too
    pub fn group_create(&self, path: &str, default_path: &str) -> Res<()> {
        let norm = acl::normalize_group(path);
        if !norm.is_empty() {
            self.can_create_in_group(&norm)?;
        }
        let mut upto = String::new();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if !upto.is_empty() {
                upto.push('/');
            }
            upto.push_str(part);
            self.conn
                .execute(
                    "insert into groups(path, sort_order) values(?1, (select coalesce(max(sort_order), 0) + 1 from groups)) on conflict do nothing",
                    [&upto],
                )
                .map_err(e)?;
        }
        if !default_path.is_empty() {
            self.conn.execute("update groups set default_path = ?2 where path = ?1", [path, default_path]).map_err(e)?;
        }
        Ok(())
    }

    pub fn group_order(&self, path: &str, order: i64) -> Res<()> {
        let policy = self.visibility_policy()?;
        if !policy.can_see_group(&self.viewer, path) {
            return Err(tr!("没有分组 {path}", "no group {path}"));
        }
        let n = self.conn.execute("update groups set sort_order = ?2 where path = ?1", params![path, order]).map_err(e)?;
        if n == 1 { Ok(()) } else { Err(tr!("没有分组 {path}", "no group {path}")) }
    }

    /// Check the whole subtree, including History and archived registrations, before stopping anything.
    pub fn can_remove_group_to(&self, path: &str) -> Res<()> {
        let path = acl::normalize_group(path);
        self.check_group_remove(&path)?;
        self.may_remove_group(&path)?;
        let prefix = format!("{path}/");
        let up = path.rsplit_once('/').map_or("", |x| x.0);
        let session_groups: Vec<String> = {
            let mut st = self
                .conn
                .prepare("select distinct group_path from sessions where group_path=?1 or substr(group_path,1,length(?2))=?2")
                .map_err(e)?;
            st.query_map(params![&path, &prefix], |r| r.get(0))
                .map_err(e)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(e)?
        };
        let refs: Vec<&str> = session_groups.iter().map(String::as_str).collect();
        if !self.visibility_policy()?.can_remove_group_to(&refs, up) {
            return Err(tr!(
                "分组 {path} 包含 private 会话,删除会将其回迁到更公开的上级分组;请先手动移动或删除会话,或显式修改可见性",
                "group {path} has private sessions; removing it would expose them in a less-private parent; move/remove them or change visibility explicitly first"
            ));
        }
        Ok(())
    }

    pub fn group_mounts(&self, path: &str) -> Res<GroupMounts> {
        if !self.can_see_group(path)? {
            return Err(tr!("没有分组 {path}", "no group {path}"));
        }
        let raw: String = self
            .conn
            .query_row("select mounts from groups where path = ?1", [path], |r| r.get(0))
            .optional()
            .map_err(e)?
            .ok_or_else(|| tr!("没有分组 {path}", "no group {path}"))?;
        GroupMounts::parse(path, &raw)
    }

    fn edit_mounts(&self, path: &str, edit: impl FnOnce(&mut GroupMounts) -> Res<()>) -> Res<()> {
        let tx = self.write_tx()?;
        let mut mounts = self.group_mounts(path)?;
        edit(&mut mounts)?;
        tx.execute("update groups set mounts = ?2 where path = ?1", params![path, serde_json::to_string(&mounts).unwrap()]).map_err(e)?;
        tx.commit().map_err(e)
    }

    /// Whole-set edits (including undo) must be based on the current value.
    pub fn group_set_mounts(&self, path: &str, expected: &GroupMounts, next: &GroupMounts) -> Res<()> {
        self.edit_mounts(path, |current| {
            if current != expected {
                return Err(tr!("分组 {path} 的挂载已变更，请刷新", "mounts changed in group {path}, refresh first"));
            }
            current.clone_from(next);
            Ok(())
        })
    }

    pub fn group_bind_skill(&self, path: &str, name: &str) -> Res<()> {
        self.edit_mounts(path, |m| {
            m.skills.insert(name.into());
            Ok(())
        })
    }

    pub fn group_unbind_skill(&self, path: &str, name: &str) -> Res<()> {
        self.edit_mounts(path, |m| {
            m.skills.remove(name);
            Ok(())
        })
    }

    pub fn group_bind_mcp(&self, path: &str, name: &str) -> Res<()> {
        self.edit_mounts(path, |m| {
            m.mcps.insert(name.into());
            Ok(())
        })
    }

    pub fn group_unbind_mcp(&self, path: &str, name: &str) -> Res<()> {
        self.edit_mounts(path, |m| {
            m.mcps.remove(name);
            Ok(())
        })
    }

    /// Return the restore data and the exact JSON revision from the same SQLite snapshot.
    pub fn group_snapshot(&self, path: &str) -> Res<Vec<(GroupRestoreSpec, String)>> {
        if !self.is_owner() {
            self.check_group_remove(path)?;
        }
        let mut st = self
            .conn
            .prepare_cached(
                "select path, sort_order, default_path, mounts from groups
             where path = ?1 or substr(path, 1, length(?2)) = ?2 order by path",
            )
            .map_err(e)?;
        let rows = st
            .query_map(params![path, format!("{path}/")], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?)))
            .map_err(e)?;
        rows.map(|row| {
            let (path, order, dir, raw) = row.map_err(e)?;
            let mounts = GroupMounts::parse(&path, &raw)?;
            Ok((GroupRestoreSpec { path, order, dir, mounts }, raw))
        })
        .collect()
    }

    pub fn group_drop_checked(&self, path: &str, expected_snapshot: &[(String, String)]) -> Res<()> {
        self.group_drop_checked_with_notes(path, expected_snapshot, "")
    }

    pub fn group_drop_checked_with_notes(&self, path: &str, expected: &[(String, String)], trash_id: &str) -> Res<()> {
        let tx = self.write_tx()?;
        let current = self.group_snapshot(path)?;
        if current.first().is_none_or(|(g, _)| g.path != path)
            || !current.iter().map(|(g, raw)| (&g.path, raw)).eq(expected.iter().map(|(name, raw)| (name, raw)))
        {
            return Err(tr!("分组 {path} 或子组的挂载已变更，未删除", "group {path} or its subtree changed, deletion cancelled"));
        }
        if !trash_id.is_empty() {
            let live: bool = tx
                .query_row(
                    "select exists(select 1 from sessions where archived_at = 0 and
                 (group_path = ?1 or substr(group_path, 1, length(?2)) = ?2))",
                    params![path, format!("{path}/")],
                    |r| r.get(0),
                )
                .map_err(e)?;
            if live {
                return Err(tr!("分组 {path} 仍有未归档会话，未删除", "group {path} still has active sessions, deletion cancelled"));
            }
            self.notes_bin_group(path, trash_id)?;
        }
        self.group_drop(path)?;
        tx.commit().map_err(e)
    }

    pub fn group_restore_atomic(&self, op_id: &str, groups: &[GroupRestoreSpec]) -> Res<GroupRestoreReport> {
        // History undo also restores registrations and notes in the same immediate transaction.
        if self.conn.is_autocommit() {
            return self.edit(|| self.group_restore_atomic(op_id, groups));
        }
        let tx = &self.conn;
        let mut report = GroupRestoreReport::default();
        let mut ordered: Vec<_> = groups.iter().collect();
        ordered.sort_by_key(|g| &g.path);
        for g in ordered {
            let path = &g.path;
            self.can_create_in_group(path)?;
            let previous: Option<String> = tx
                .query_row(
                    "select coalesce(r.op_id, '') from groups g left join group_restores r on r.group_path = g.path where g.path = ?1",
                    [path],
                    |r| r.get(0),
                )
                .optional()
                .map_err(e)?;
            if let Some(previous) = previous {
                if op_id.is_empty() || previous != op_id {
                    report.conflicts.push(path.clone());
                }
                continue;
            }
            self.group_create(path, "")?;
            self.group_order(path, g.order)?;
            // A directory claimed by another group while this one was in the trash stays with its new owner.
            let dir = if self.dir_owner(path, &g.dir)?.is_none() { g.dir.as_str() } else { "" };
            tx.execute(
                "update groups set default_path = ?2, mounts = ?3 where path = ?1",
                params![path, dir, serde_json::to_string(&g.mounts).unwrap()],
            )
            .map_err(e)?;
            tx.execute("insert into group_restores(group_path, op_id) values(?1, ?2)", params![path, op_id]).map_err(e)?;
        }
        Ok(report)
    }

    /// Remove a group: its sessions (including those in subgroups) move up one level
    pub fn group_remove(&self, path: &str) -> Res<usize> {
        let path = acl::normalize_group(path);
        let tx = self.write_tx()?;
        self.can_remove_group_to(&path)?;
        self.group_snapshot(&path)?;
        let prefix = format!("{path}/");
        let up = path.rsplit_once('/').map_or("", |x| x.0);
        let dropped: Vec<String> = {
            let mut st = tx
                .prepare("select path from groups where path=?1 or substr(path,1,length(?2))=?2")
                .map_err(e)?;
            st.query_map(params![&path, &prefix], |r| r.get(0))
                .map_err(e)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(e)?
        };
        let moved = tx
            .execute(
                "update sessions set group_path=?3 where group_path=?1 or substr(group_path,1,length(?2))=?2",
                params![&path, &prefix, up],
            )
            .map_err(e)?;
        self.group_drop(&path)?;
        self.notes_bin_group(&path, "")?;
        self.prune_orphan_visibility(&dropped)?;
        tx.commit().map_err(e)?;
        Ok(moved)
    }

    /// Only drop the group's registration (with subgroups); its sessions and notes are untouched (when the interface removes a
    /// group, its sessions are already archived along with it and its notes deleted with [`Store::notes_bin_group`], see aca-tui's
    /// trash.rs). Returns how many groups were dropped
    pub fn group_drop(&self, path: &str) -> Res<usize> {
        let policy = self.visibility_policy()?;
        if !self.viewer.is_owner() {
            if !policy.can_see_group(&self.viewer, path) {
                return Ok(0);
            }
            if self.has_hidden_under(&policy, &acl::normalize_group(path))? {
                return Err(tr!("无法删除分组 {path}", "cannot remove group {path}"));
            }
        }
        // No like: _ and % in a group name would be taken as wildcards
        self.conn
            .execute("delete from groups where path = ?1 or substr(path, 1, length(?2)) = ?2", params![path, format!("{path}/")])
            .map_err(e)
    }

    /// Decide the group by directory (`-g .`), only looking, not creating. Rules in [`group_by_dir`]
    pub fn dir_group(&self, dir: &str) -> Res<(String, bool)> {
        let real = paths::real(dir);
        let groups: Vec<(String, String)> = self.groups()?.into_iter().map(|g| (g.path, paths::real(&g.default_path))).collect();
        let (g, new) = group_by_dir(&groups, &real)?;
        if !self.viewer.is_owner() {
            self.can_create_in_group(&g)?;
            self.dir_free(&g, &real)?;
        }
        Ok((g, new))
    }

    /// Decide the group by directory (see [`Store::dir_group`]), creating it if missing; a group with no default directory yet gets
    /// this directory
    pub fn group_claim(&self, dir: &str) -> Res<(String, bool)> {
        let tx = self.write_tx()?;
        let (g, new) = self.dir_group(dir)?;
        self.group_create(&g, "")?;
        self.conn
            .execute("update groups set default_path = ?2 where path = ?1 and default_path = ''", [&g, &paths::real(dir)])
            .map_err(e)?;
        tx.commit().map_err(e)?;
        Ok((g, new))
    }

    /// Change a group's path (rename it, or move it under another parent): subgroups and its sessions (archived ones too) follow,
    /// default directory and order unchanged; a missing parent of the new path is created. Returns how many sessions moved
    pub fn group_rename(&self, from: &str, to: &str) -> Res<usize> {
        let (from, to) = (from.trim_matches('/'), to.trim_matches('/'));
        let tx = self.write_tx()?;
        let policy = self.visibility_policy()?;
        let groups = self.raw_groups()?;
        if !groups.iter().any(|g| g.path == from) || !policy.can_see_group(&self.viewer, from) {
            return Err(tr!("没有分组 {from}", "no group {from}"));
        }
        if to.is_empty() {
            return Err(t!("新分组名为空", "the new group name is empty").into());
        }
        if to == from {
            return Ok(0);
        }
        if to.strip_prefix(from).is_some_and(|r| r.starts_with('/')) {
            return Err(tr!("{from} 不能移到它自己下面", "{from} can't move under itself"));
        }
        if !self.viewer.is_owner() {
            self.can_create_in_group(to)?;
            if self.has_hidden_under(&policy, from)? {
                return Err(tr!("无法移动分组 {from}", "cannot move group {from}"));
            }
            if !policy.preserves_privacy(from, to) || !policy.preserves_privacy(to, from) {
                return Err(t!("只有所有者可以跨私有分组边界移动分组", "only the owner can move groups across a private group boundary").into());
            }
        }
        // A case difference still counts as existing; changing only the case (Work → work) isn't a clash
        if let Some(g) = groups.iter().find(|g| g.path.eq_ignore_ascii_case(to) && g.path != from) {
            if policy.can_see_group(&self.viewer, &g.path) {
                return Err(tr!("分组 {} 已存在", "group {} already exists", g.path));
            }
            return Err(tr!("无法使用分组 {to}", "cannot use group {to}"));
        }
        let was_private = policy.effective_visibility(from) == Visibility::Private;
        let has_vis = self.conn.table_exists(None, "group_visibility").map_err(e)?;
        // Itself and "it/…"; no like: _ and % in a group name would be taken as wildcards
        tx.execute(
            "update groups set path = ?2 || substr(path, length(?1) + 1)
             where path = ?1 or substr(path, 1, length(?1) + 1) = ?1 || '/'",
            [from, to],
        )
        .map_err(e)?;
        if has_vis {
            tx.execute(
                "update group_visibility set path = ?2 || substr(path, length(?1) + 1)
                 where path = ?1 or substr(path, 1, length(?1) + 1) = ?1 || '/'",
                [from, to],
            )
            .map_err(e)?;
        }
        // Moving a subgroup out of a private parent must not implicitly re-expose it as share.
        if was_private && policy.private_ancestor(to).is_none() {
            tx.execute_batch(GROUP_VISIBILITY).map_err(e)?;
            tx.execute(
                "insert into group_visibility(path, visibility) values(?1, 'private') on conflict(path) do update set visibility = 'private'",
                [to],
            )
            .map_err(e)?;
        }
        let moved = tx
            .execute(
                "update sessions set group_path = ?2 || substr(group_path, length(?1) + 1)
                 where group_path = ?1 or substr(group_path, 1, length(?1) + 1) = ?1 || '/'",
                [from, to],
            )
            .map_err(e)?;
        // Deleted ones too: brought back, they belong to the group under its new name
        tx.execute(
            "update notes set group_path = ?2 || substr(group_path, length(?1) + 1)
             where group_path = ?1 or substr(group_path, 1, length(?1) + 1) = ?1 || '/'",
            [from, to],
        )
        .map_err(e)?;
        tx.execute(
            "update tasks set group_path = ?2 || substr(group_path, length(?1) + 1)
             where group_path = ?1 or substr(group_path, 1, length(?1) + 1) = ?1 || '/'",
            [from, to],
        )
        .map_err(e)?;
        // Moved under a parent that doesn't exist yet: create the parent
        self.group_create(to, "")?;
        tx.commit().map_err(e)?;
        Ok(moved)
    }

    /// Change a group's default directory (empty = no longer recorded). A directory is the default of only one group: `-g .` finds
    /// the group by it
    pub fn group_set_dir(&self, path: &str, dir: &str) -> Res<()> {
        if self.conn.is_autocommit() {
            return self.edit(|| self.group_set_dir(path, dir));
        }
        let policy = self.visibility_policy()?;
        if !policy.can_see_group(&self.viewer, path) {
            return Err(tr!("没有分组 {path}", "no group {path}"));
        }
        self.dir_free(path, dir)?;
        let n = self.conn.execute("update groups set default_path = ?2 where path = ?1", [path, dir]).map_err(e)?;
        if n == 1 { Ok(()) } else { Err(tr!("没有分组 {path}", "no group {path}")) }
    }

    /// Create a group that works in `dir`. Nothing is created when that directory is already another group's default; a group
    /// that's already there keeps the default directory it has
    pub fn group_create_in(&self, path: &str, dir: &str) -> Res<()> {
        let tx = self.write_tx()?;
        self.can_create_in_group(path)?;
        self.dir_free(path, dir)?;
        self.group_create(path, "")?;
        tx.execute("update groups set default_path = ?2 where path = ?1 and default_path = ''", [path, dir]).map_err(e)?;
        tx.commit().map_err(e)
    }

    /// `dir` may become the default directory of group `path`: no other group has it (empty = none, always free)
    fn dir_free(&self, path: &str, dir: &str) -> Res<()> {
        match self.dir_owner(path, dir)? {
            Some(owner) if !self.can_see_group(&owner)? => Err(tr!("无法将 {dir} 设为默认目录", "cannot use {dir} as a default directory")),
            Some(owner) => Err(tr!("{dir} 已是分组 {owner} 的默认目录", "{dir} is already the default directory of group {owner}")),
            None => Ok(()),
        }
    }

    fn dir_owner(&self, path: &str, dir: &str) -> Res<Option<String>> {
        if dir.is_empty() {
            return Ok(None);
        }
        let real = paths::real(dir);
        Ok(self
            .raw_groups()?
            .into_iter()
            .find(|g| g.path != path && !g.default_path.is_empty() && paths::real(&g.default_path) == real)
            .map(|g| g.path))
    }

    fn note_rows(&self, rest: &str, args: impl rusqlite::Params) -> Res<Vec<Note>> {
        let policy = self.visibility_policy()?;
        let mut st = self.conn.prepare_cached(&format!("select {NOTE_COLS} from notes {rest}")).map_err(e)?;
        let mut v = st.query_map(args, note_row).map_err(e)?.collect::<rusqlite::Result<Vec<_>>>().map_err(e)?;
        if !self.viewer.is_owner() {
            v.retain(|n| policy.can_see_group(&self.viewer, &n.group));
            let sgroups = self.raw_session_groups()?;
            for n in &mut v {
                self.redact_note(n, &policy, &sgroups);
            }
        }
        Ok(v)
    }

    /// Every group's notes, as a notebook lists them: pinned first, then the most recently changed (changed within the same
    /// second: the one written later). Deleted ones aren't in it
    pub fn notes(&self) -> Res<Vec<Note>> {
        self.note_rows("where gone_at = 0 order by pinned desc, updated_at desc, rowid desc", [])
    }

    /// One group's notes (not its subgroups'), in the same order
    pub fn notes_in(&self, group: &str) -> Res<Vec<Note>> {
        let policy = self.visibility_policy()?;
        if !policy.can_see_group(&self.viewer, group) {
            return Ok(vec![]);
        }
        self.note_rows("where gone_at = 0 and group_path = ?1 order by pinned desc, updated_at desc, rowid desc", [group])
    }

    /// Notes deleted on their own (not along with their group), most recently deleted first
    pub fn notes_gone(&self) -> Res<Vec<Note>> {
        self.note_rows("where gone_at > 0 and gone_with = '' order by gone_at desc, rowid desc", [])
    }

    /// Find a note by its id or the first few characters of it (matching only one). Deleted ones aren't found
    pub fn note(&self, key: &str) -> Res<Note> {
        if key.is_empty() {
            return Err(t!("需要笔记 id", "missing a note id").into());
        }
        let mut hit = self.note_rows("where gone_at = 0 and id = ?1", [key])?;
        if hit.is_empty() {
            hit = self.note_rows("where gone_at = 0 and substr(id, 1, length(?1)) = ?1", [key])?;
        }
        match hit.len() {
            0 => Err(tr!("没有笔记 {key}", "no note {key}")),
            1 => Ok(hit.remove(0)),
            n => Err(tr!("{key} 匹配到 {n} 条笔记,请写得更完整", "{key} matches {n} notes; type more of it")),
        }
    }

    /// Write a new note into a group's notebook. `by`: the session that wrote it, empty = you
    pub fn note_add(&self, group: &str, text: &str, by: &str) -> Res<Note> {
        self.can_create_in_group(group)?;
        let now = paths::now();
        let mut n = Note {
            id: String::new(),
            group: group.into(),
            text: text.into(),
            by: by.into(),
            created: now,
            updated: now,
            ..Note::default()
        };
        // An id that's taken (8 hex digits): draw again
        for _ in 0..8 {
            n.id = paths::short_id();
            if self.note_put(&n)? {
                return Ok(n);
            }
        }
        Err(t!("登记表:笔记 id 冲突", "registry: note ids keep clashing").into())
    }

    /// Record a note exactly as given (its id, times and all). False = a note with this id is already there, nothing changed
    pub fn note_put(&self, n: &Note) -> Res<bool> {
        self.can_create_in_group(&n.group)?;
        let done = self
            .conn
            .execute(
                &format!("insert into notes({NOTE_COLS}) values(?1,?2,?3,?4,?5,?6,?7,?8) on conflict do nothing"),
                params![n.id, n.group, n.text, n.by, n.created as i64, n.updated as i64, n.pinned as i64, n.gone as i64],
            )
            .map_err(e)?;
        Ok(done == 1)
    }

    fn note_change(&self, id: &str, sql: &str, args: impl rusqlite::Params) -> Res<()> {
        let n = self.conn.execute(sql, args).map_err(e)?;
        if n == 1 { Ok(()) } else { Err(tr!("没有笔记 {id}", "no note {id}")) }
    }

    /// Rewrite a note. A deleted one is brought back by it
    pub fn note_set(&self, id: &str, text: &str) -> Res<()> {
        self.ensure_visible_note(id, true)?;
        let sql = "update notes set body = ?2, updated_at = ?3, gone_at = 0, gone_with = '' where id = ?1";
        self.note_change(id, sql, params![id, text, paths::now() as i64])
    }

    pub fn note_pin(&self, id: &str, on: bool) -> Res<()> {
        self.ensure_visible_note(id, false)?;
        self.note_change(id, "update notes set pinned = ?2 where id = ?1", params![id, on as i64])
    }

    /// Delete a note: it's kept, out of every list, until [`Store::notes_purge`] (or [`Store::note_unbin`] brings it back)
    pub fn note_bin(&self, id: &str) -> Res<()> {
        self.ensure_visible_note(id, false)?;
        self.note_change(id, "update notes set gone_at = ?2, gone_with = '' where id = ?1", params![id, paths::now() as i64])
    }

    pub fn note_unbin(&self, id: &str) -> Res<()> {
        self.ensure_visible_note(id, true)?;
        self.note_change(id, "update notes set gone_at = 0, gone_with = '' where id = ?1", params![id])
    }

    /// Delete a note for good, right now
    pub fn note_remove(&self, id: &str) -> Res<()> {
        if !self.viewer.is_owner() && self.ensure_visible_note(id, true).is_err() {
            return Ok(());
        }
        self.conn.execute("delete from notes where id = ?1", [id]).map(|_| ()).map_err(e)
    }

    /// A group is being deleted: its notes and its subgroups' are deleted with it. `with`: the key of the trash entry they go
    /// along with (they come back with it, see [`Store::notes_unbin_with`]); empty = each deleted on its own. Returns how many
    pub fn notes_bin_group(&self, group: &str, with: &str) -> Res<usize> {
        let policy = self.visibility_policy()?;
        if !self.viewer.is_owner() && (!policy.can_see_group(&self.viewer, group) || self.has_hidden_under(&policy, &acl::normalize_group(group))?) {
            return Ok(0);
        }
        // No like: _ and % in a group name would be taken as wildcards
        self.conn
            .execute(
                "update notes set gone_at = ?3, gone_with = ?4
                 where gone_at = 0 and (group_path = ?1 or substr(group_path, 1, length(?2)) = ?2)",
                params![group, format!("{group}/"), paths::now() as i64, with],
            )
            .map_err(e)
    }

    /// A trash entry is brought back: the notes deleted along with it are back too
    pub fn notes_unbin_with(&self, with: &str) -> Res<usize> {
        if with.is_empty() {
            return Ok(0);
        }
        self.conn.execute("update notes set gone_at = 0, gone_with = '' where gone_at > 0 and gone_with = ?1", [with]).map_err(e)
    }

    /// A trash entry is deleted for good: so are the notes deleted along with it
    pub fn notes_drop_with(&self, with: &str) -> Res<usize> {
        if with.is_empty() {
            return Ok(0);
        }
        self.conn.execute("delete from notes where gone_at > 0 and gone_with = ?1", [with]).map_err(e)
    }

    /// Delete for good the notes deleted at `before` or earlier
    pub fn notes_purge(&self, before: u64) -> Res<usize> {
        self.notes_purge_except(before, &[])
    }

    pub(crate) fn notes_purge_except(&self, before: u64, protected: &[&str]) -> Res<usize> {
        let protected = serde_json::to_string(protected).unwrap();
        let policy = self.visibility_policy()?;
        if !self.viewer.is_owner() {
            let mut st = self.conn.prepare_cached("select id, group_path from notes where gone_at > 0 and gone_at <= ?1 and gone_with not in (select value from json_each(?2))").map_err(e)?;
            let doomed: Vec<String> = st
                .query_map(params![before as i64, protected], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(e)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(e)?
                .into_iter()
                .filter(|(_, g)| policy.can_see_group(&self.viewer, g))
                .map(|(id, _)| id)
                .collect();
            let mut n = 0;
            for id in doomed {
                n += self.conn.execute("delete from notes where id = ?1", [&id]).map_err(e)?;
            }
            return Ok(n);
        }
        self.conn
            .execute(
                "delete from notes where gone_at > 0 and gone_at <= ?1 and gone_with not in (select value from json_each(?2))",
                params![before as i64, protected],
            )
            .map_err(e)
    }

    /// Every ticket, by number
    pub fn tasks(&self) -> Res<Vec<Task>> {
        let policy = self.visibility_policy()?;
        let mut st = self.conn.prepare_cached(&format!("select {TASK_COLS} from tasks order by n")).map_err(e)?;
        let mut v = st.query_map([], task_row).map_err(e)?.collect::<rusqlite::Result<Vec<_>>>().map_err(e)?;
        if !self.viewer.is_owner() {
            v.retain(|t| policy.can_see_group(&self.viewer, &t.group));
            let sgroups = self.raw_session_groups()?;
            for t in &mut v {
                self.redact_task(t, &policy, &sgroups);
            }
        }
        Ok(v)
    }

    pub(crate) fn watched_by_worker(&self, worker: &str) -> Res<Vec<Task>> {
        let sql = format!("select {TASK_COLS} from tasks where session = ?1 and done_at = 0 and watch != 0 order by n");
        let mut st = self.conn.prepare_cached(&sql).map_err(e)?;
        st.query_map([worker], task_row).map_err(e)?.collect::<rusqlite::Result<_>>().map_err(e)
    }

    /// Threads that follow this worker's open tickets, or one specific ticket at completion.
    pub fn task_routers(&self, worker: &str, ticket: Option<i64>) -> Res<Vec<String>> {
        let policy = self.visibility_policy()?;
        let worker_group = self.raw_get_exact(worker)?.map(|s| s.group);
        let mut st = self.conn.prepare_cached(
            "select distinct g.router, g.path, t.group_path from tasks t join groups g on g.path = t.group_path or g.router = t.given_by
             join sessions s on s.id = g.router and s.group_path = g.path and s.archived_at = 0 and s.history_at = 0
             where t.n = ?2 or (?2 is null and t.session = ?1 and t.done_at = 0) order by g.router"
        ).map_err(e)?;
        let rows: Vec<(String, String, String)> = st
            .query_map(params![worker, ticket], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(e)?
            .collect::<rusqlite::Result<_>>()
            .map_err(e)?;
        let mut out = Vec::new();
        for (router, router_group, task_group) in rows {
            if !policy.can_deliver_notice(&router_group, &task_group) {
                continue;
            }
            if let Some(wg) = worker_group.as_deref()
                && !policy.can_deliver_notice(&router_group, wg)
            {
                continue;
            }
            if !self.viewer.is_owner()
                && (!policy.can_see_group(&self.viewer, &router_group) || !policy.can_see_group(&self.viewer, &task_group))
            {
                continue;
            }
            if !out.contains(&router) {
                out.push(router);
            }
        }
        Ok(out)
    }

    pub fn task(&self, n: i64) -> Res<Task> {
        let policy = self.visibility_policy()?;
        let sql = format!("select {TASK_COLS} from tasks where n = ?1");
        let mut t = self
            .conn
            .query_row(&sql, [n], task_row)
            .optional()
            .map_err(e)?
            .ok_or_else(|| tr!("没有任务 #{n}", "no task #{n}"))?;
        if !self.viewer.is_owner() {
            if !policy.can_see_group(&self.viewer, &t.group) {
                return Err(tr!("没有任务 #{n}", "no task #{n}"));
            }
            let sgroups = self.raw_session_groups()?;
            self.redact_task(&mut t, &policy, &sgroups);
        }
        Ok(t)
    }

    /// Record a new ticket as given, but for its number (the next one) and when it was made (now). Returns it as recorded
    pub fn task_add(&self, t: &Task) -> Res<Task> {
        self.can_create_in_group(&t.group)?;
        if !self.viewer.is_owner() && !t.session.is_empty() {
            self.get(&t.session)?;
        }
        let now = paths::now();
        self.conn
            .execute(
                "insert into tasks(group_path, title, criteria, note, session, author, given_by, given_at, say, created_at, watch)
                 values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![
                    t.group,
                    t.title,
                    t.criteria,
                    t.note,
                    t.session,
                    t.by,
                    t.given_by,
                    if t.session.is_empty() { 0 } else { now as i64 },
                    t.say,
                    now as i64,
                    t.watch
                ],
            )
            .map_err(e)?;
        self.task(self.conn.last_insert_rowid())
    }

    /// Record a ticket exactly as given, its number and times too (a copy of a registry is made this way). False = its
    /// number is taken, nothing changed
    pub fn task_put(&self, t: &Task) -> Res<bool> {
        let done = self
            .conn
            .execute(
                &format!("insert into tasks({TASK_COLS}) values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14) on conflict do nothing"),
                params![
                    t.n,
                    t.group,
                    t.title,
                    t.criteria,
                    t.note,
                    t.session,
                    t.by,
                    t.given_by,
                    t.given as i64,
                    t.say,
                    t.result,
                    t.created as i64,
                    t.done as i64,
                    t.watch
                ],
            )
            .map_err(e)?;
        Ok(done == 1)
    }

    fn task_change(&self, n: i64, sql: &str, args: impl rusqlite::Params) -> Res<()> {
        let done = self.conn.execute(sql, args).map_err(e)?;
        if done == 1 { Ok(()) } else { Err(tr!("没有任务 #{n}", "no task #{n}")) }
    }

    /// A watch change belongs to the assignment or edit that requested it. A rejected edit rolls both back.
    pub(crate) fn with_watch<T>(&self, n: i64, watch: Option<bool>, edit: impl FnOnce() -> Res<T>) -> Res<T> {
        self.edit(|| {
            self.set_watch(n, watch)?;
            edit()
        })
    }

    fn set_watch(&self, n: i64, watch: Option<bool>) -> Res<()> {
        if let Some(watch) = watch {
            self.task(n)?;
            self.task_change(n, "update tasks set watch = ?2 where n = ?1", params![n, watch])?;
        }
        Ok(())
    }

    /// Commit a registry-only edit atomically. Never acquire session locks inside this transaction.
    pub fn edit<T>(&self, edit: impl FnOnce() -> Res<T>) -> Res<T> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate).map_err(e)?;
        let result = edit()?;
        tx.commit().map_err(e)?;
        Ok(result)
    }

    /// Hand a ticket to a session (empty = to nobody: it waits again). `by`: who hands it over (a session's id, empty =
    /// you), `say`: what they said doing so. One that was done is open again
    pub fn task_give(&self, n: i64, session: &str, by: &str, say: &str) -> Res<()> {
        if self.conn.is_autocommit() {
            return self.edit(|| self.task_give(n, session, by, say));
        }
        self.task(n)?;
        if !self.viewer.is_owner() && !session.is_empty() {
            self.get(session)?;
        }
        self.ordinary_task(n)?;
        self.assign_ticket(n, session, by, say)
    }

    fn assign_ticket(&self, n: i64, session: &str, by: &str, say: &str) -> Res<()> {
        let sql = "update tasks set session = ?2, given_by = ?3, given_at = ?4, say = ?5, done_at = 0, result = '' where n = ?1";
        self.task_change(n, sql, params![n, session, by, paths::now() as i64, say])
    }

    pub(crate) fn assign_start(&self, n: i64, id: &str, by: &str, say: &str, watch: Option<bool>) -> Res<(Task, Task)> {
        self.edit(|| {
            let old = self.task(n)?;
            self.task_give(n, id, by, say)?;
            self.set_watch(n, watch)?;
            Ok((old, self.task(n)?))
        })
    }

    /// A worker that never launched releases the ticket unless it has since changed hands or finished.
    pub(crate) fn undo_task_start(&self, old: &Task, worker: &str, watch: Option<bool>) -> Res<bool> {
        self.conn
            .execute(
                "update tasks set session=?3, given_by=?4, given_at=?5, say=?6, result=?7, done_at=?8,
             watch=case when watch=?9 then ?10 else watch end where n=?1 and session=?2 and done_at=0",
                params![old.n, worker, old.session, old.given_by, old.given as i64, old.say, old.result, old.done as i64, watch, old.watch],
            )
            .map(|changed| changed == 1)
            .map_err(e)
    }

    pub fn task_done(&self, n: i64, result: &str) -> Res<()> {
        if self.conn.is_autocommit() {
            return self.edit(|| self.task_done(n, result));
        }
        self.task(n)?;
        self.ordinary_task(n)?;
        self.finish_ticket(n, result)
    }

    fn finish_ticket(&self, n: i64, result: &str) -> Res<()> {
        let sql = "update tasks set done_at = ?2, result = ?3 where n = ?1 and done_at = 0";
        if self.conn.execute(sql, params![n, paths::now() as i64, result]).map_err(e)? == 1 {
            return Ok(());
        }
        self.task(n)?;
        Err(tr!("任务 #{n} 已经完成", "task #{n} is done already"))
    }

    /// Rewrite what's given of a ticket's title, what counts as done, and its line
    pub fn task_set(&self, n: i64, title: Option<&str>, criteria: Option<&str>, note: Option<&str>) -> Res<()> {
        if self.conn.is_autocommit() {
            return self.edit(|| self.task_set(n, title, criteria, note));
        }
        self.task(n)?;
        self.ordinary_task(n)?;
        let sql = "update tasks set title = coalesce(?2, title), criteria = coalesce(?3, criteria), note = coalesce(?4, note) where n = ?1";
        self.task_change(n, sql, params![n, title, criteria, note])
    }

    /// Delete a ticket for good
    pub fn task_remove(&self, n: i64) -> Res<()> {
        if self.conn.is_autocommit() {
            return self.edit(|| self.task_remove(n));
        }
        self.task(n)?;
        self.ordinary_task(n)?;
        self.task_change(n, "delete from tasks where n = ?1", [n])
    }
}

fn task_row(r: &rusqlite::Row) -> rusqlite::Result<Task> {
    Ok(Task {
        n: r.get(0)?,
        group: r.get(1)?,
        title: r.get(2)?,
        criteria: r.get(3)?,
        note: r.get(4)?,
        session: r.get(5)?,
        by: r.get(6)?,
        given_by: r.get(7)?,
        given: r.get::<_, i64>(8)? as u64,
        say: r.get(9)?,
        result: r.get(10)?,
        created: r.get::<_, i64>(11)? as u64,
        done: r.get::<_, i64>(12)? as u64,
        watch: r.get(13)?,
    })
}

fn note_row(r: &rusqlite::Row) -> rusqlite::Result<Note> {
    Ok(Note {
        id: r.get(0)?,
        group: r.get(1)?,
        text: r.get(2)?,
        by: r.get(3)?,
        created: r.get::<_, i64>(4)? as u64,
        updated: r.get::<_, i64>(5)? as u64,
        pinned: r.get::<_, i64>(6)? != 0,
        gone: r.get::<_, i64>(7)? as u64,
    })
}

/// The column of `groups` that says which Rex session holds a group's tabs (the Rex backend, see `backend::rex::group`). Not a
/// registry version of its own: a database made before it gets it the first time the Rex backend asks ([`Store::rex_column`]),
/// so the tmux backend never touches it, and older aca's read a database that has it as before
const REX_COLUMN: &str = "alter table groups add column rex_session text not null default ''";

/// A group ↔ the Rex session holding its tabs: `groups.rex_session`, empty = none yet (made when first needed). It's in the
/// group's row, so renaming a group takes it along and removing one takes it away
impl Store {
    /// Adds `rex_session` to a database made before it; nothing when it's there. Two processes adding it at once: the later
    /// finds it there
    fn rex_column(&self) -> Res<()> {
        let has = |conn: &Connection| -> rusqlite::Result<bool> {
            let mut st = conn.prepare_cached("select 1 from pragma_table_info('groups') where name = 'rex_session'")?;
            st.exists([])
        };
        if has(&self.conn).map_err(e)? {
            return Ok(());
        }
        match self.conn.execute_batch(REX_COLUMN) {
            Ok(()) => Ok(()),
            Err(_) if has(&self.conn).map_err(e)? => Ok(()),
            Err(err) => Err(e(err)),
        }
    }

    /// The Rex session holding this group's tabs; empty = none recorded (or no such group)
    pub fn group_rex(&self, path: &str) -> Res<String> {
        let policy = self.visibility_policy()?;
        if !policy.can_see_group(&self.viewer, path) {
            return Ok(String::new());
        }
        self.rex_column()?;
        let got: Option<String> =
            self.conn.query_row("select rex_session from groups where path = ?1", [path], |r| r.get(0)).optional().map_err(e)?;
        Ok(got.unwrap_or_default())
    }

    /// Records the Rex session holding this group's tabs (a group not registered yet gets registered); empty = forget it. A
    /// Rex session holds one group: any other group recorded with it lets it go
    pub fn group_set_rex(&self, path: &str, session: &str) -> Res<()> {
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Err(t!("需要一个分组", "needs a group").into());
        }
        self.can_create_in_group(path)?;
        self.rex_column()?;
        self.group_create(path, "")?;
        let tx = self.conn.unchecked_transaction().map_err(e)?;
        if !session.is_empty() {
            tx.execute("update groups set rex_session = '' where rex_session = ?1 and path != ?2", [session, path]).map_err(e)?;
        }
        tx.execute("update groups set rex_session = ?2 where path = ?1", [path, session]).map_err(e)?;
        tx.commit().map_err(e)
    }

    /// The group whose tabs this Rex session holds
    pub fn group_of_rex(&self, session: &str) -> Res<Option<String>> {
        if session.is_empty() {
            return Ok(None);
        }
        let policy = self.visibility_policy()?;
        self.rex_column()?;
        let got: Option<String> =
            self.conn.query_row("select path from groups where rex_session = ?1", [session], |r| r.get(0)).optional().map_err(e)?;
        Ok(got.filter(|g| policy.can_see_group(&self.viewer, g)))
    }

    /// Every group with a Rex session recorded: (group, Rex session)
    pub fn groups_rex(&self) -> Res<Vec<(String, String)>> {
        let policy = self.visibility_policy()?;
        self.rex_column()?;
        let mut st = self
            .conn
            .prepare_cached("select path, rex_session from groups where rex_session != '' order by sort_order, path")
            .map_err(e)?;
        let mut v: Vec<(String, String)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<rusqlite::Result<Vec<_>>>().map_err(e)?;
        if !self.viewer.is_owner() {
            v.retain(|(g, _)| policy.can_see_group(&self.viewer, g));
        }
        Ok(v)
    }
}

/// Upgrade a version 1 database to version 2: add `fork_of`, and move `parent` there for the sessions `is_fork` recognizes (nobody
/// delegated them). Returns the ones moved: (session, forked from). When two processes upgrade at once, the later waits for the
/// first to finish writing, sees it's already upgraded and does nothing
fn add_fork_of(conn: &Connection, is_fork: impl Fn(&str) -> bool) -> Res<Vec<(String, String)>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate).map_err(e)?;
    let v: i64 = tx.query_row("pragma user_version", [], |r| r.get(0)).map_err(e)?;
    if v >= 2 {
        return Ok(vec![]);
    }
    tx.execute_batch("alter table sessions add column fork_of text not null default '';").map_err(e)?;
    let kids: Vec<(String, String)> = {
        let mut st = tx.prepare("select id, parent from sessions where parent != ''").map_err(e)?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<rusqlite::Result<_>>().map_err(e)?
    };
    let moved: Vec<(String, String)> = kids.into_iter().filter(|(id, _)| is_fork(id)).collect();
    for (id, _) in &moved {
        tx.execute("update sessions set fork_of = parent, parent = '' where id = ?1", [id]).map_err(e)?;
    }
    tx.execute_batch("pragma user_version = 2;").map_err(e)?;
    tx.commit().map_err(e)?;
    Ok(moved)
}

/// Upgrade a version 2 database to version 3: add the notes table. Two processes upgrading at once: as in [`add_fork_of`]
fn add_notes(conn: &Connection) -> Res<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate).map_err(e)?;
    let v: i64 = tx.query_row("pragma user_version", [], |r| r.get(0)).map_err(e)?;
    if v >= 3 {
        return Ok(());
    }
    tx.execute_batch(&format!("{NOTES} pragma user_version = 3;")).map_err(e)?;
    tx.commit().map_err(e)
}

/// Upgrade a version 3 database to version 4: a group can name its router. Two processes upgrading at once: as in
/// [`add_fork_of`]
fn add_router(conn: &Connection) -> Res<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate).map_err(e)?;
    let v: i64 = tx.query_row("pragma user_version", [], |r| r.get(0)).map_err(e)?;
    if v >= 4 {
        return Ok(());
    }
    tx.execute_batch("alter table groups add column router text not null default ''; pragma user_version = 4;").map_err(e)?;
    tx.commit().map_err(e)
}

/// Upgrade a version 4 database to version 5: add the tasks table. Two processes upgrading at once: as in [`add_fork_of`]
fn add_tasks(conn: &Connection) -> Res<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate).map_err(e)?;
    let v: i64 = tx.query_row("pragma user_version", [], |r| r.get(0)).map_err(e)?;
    if v >= 5 {
        return Ok(());
    }
    tx.execute_batch(&format!("{TASKS} pragma user_version = 5;")).map_err(e)?;
    tx.commit().map_err(e)
}

/// Decide the group by directory: `aca new -g .`, `aca move <id> .`, `aca group add`, adopting and the interface's `N` all use this
/// one, only looking, not creating. `groups` is (group path, default directory); `dir` and the default directories both go
/// through [`paths::real`] first. Returns (group, the group doesn't exist yet):
/// 1. A group whose default directory is this one → that group
/// 2. The directory name is already a group: a top-level one with that name, or the only nested group ending in it (…/dirname)
///    → that group
/// 3. The parent directory's name is a group (top-level with that name, or the only nested group ending in it) → nested as
///    "that group/dirname"
/// 4. None of these → a top-level "dirname"
/// 5. The group decided by 2–4 records another directory: number onward, "…-2", "…-3" (under the same parent); create it if
///    missing, and use one that exists without a directory
///
/// A case difference still counts as the same group (as when moving groups); whitespace in the directory name becomes -
pub fn group_by_dir(groups: &[(String, String)], dir: &str) -> Res<(String, bool)> {
    if let Some((g, _)) = groups.iter().find(|(_, d)| !d.is_empty() && d == dir) {
        return Ok((g.clone(), false));
    }
    let name =
        |p: Option<&std::ffi::OsStr>| p.map(|f| f.to_string_lossy().split_whitespace().collect::<Vec<_>>().join("-")).unwrap_or_default();
    let path = std::path::Path::new(dir);
    let leaf = name(path.file_name());
    if leaf.is_empty() {
        return Err(tr!("{dir} 没有目录名,无法确定分组名", "{dir} has no directory name to name a group after"));
    }
    let parent = name(path.parent().and_then(|p| p.file_name()));
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    // A top-level one with that name, or the only nested group "…/name"
    let named = |n: &str| -> Option<String> {
        if n.is_empty() {
            return None;
        }
        if let Some((g, _)) = groups.iter().find(|(g, _)| same(g, n)) {
            return Some(g.clone());
        }
        let tail = format!("/{}", n.to_ascii_lowercase());
        let mut m: Vec<&String> = groups.iter().map(|(g, _)| g).filter(|g| g.to_ascii_lowercase().ends_with(&tail)).collect();
        m.dedup();
        (m.len() == 1).then(|| m[0].clone())
    };
    let base = named(&leaf).or_else(|| named(&parent).map(|p| format!("{p}/{leaf}"))).unwrap_or(leaf);
    for n in 1.. {
        let want = if n == 1 { base.clone() } else { format!("{base}-{n}") };
        match groups.iter().find(|(g, _)| same(g, &want)) {
            None => return Ok((want, true)),
            Some((g, d)) if d.is_empty() => return Ok((g.clone(), false)),
            Some(_) => {}
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(id: &str, title: &str, group: &str) -> Session {
        Session {
            id: id.into(),
            title: title.into(),
            group: group.into(),
            tool: "claude".into(),
            dir: "/p".into(),
            created: 1,
            ..Default::default()
        }
    }

    #[test]
    fn a_session_is_found_by_id_prefix_or_title() {
        let st = Store::memory();
        st.insert(&Session { args: vec!["--model".into(), "haiku".into()], ..s("ab12cd34", "修登录", "work/app") }).unwrap();
        st.insert(&s("ab99ffff", "别的", "")).unwrap();
        assert_eq!(st.get("ab12cd34").unwrap().args, ["--model", "haiku"]);
        assert_eq!(st.get("ab12").unwrap().title, "修登录");
        assert_eq!(st.get("修登录").unwrap().id, "ab12cd34");
        assert!(st.get("ab").unwrap_err().contains("2 个"));
        assert!(st.get("zz").unwrap_err().contains("没有"));
        assert_eq!(st.find("ab12").unwrap().unwrap().id, "ab12cd34");
        assert!(st.find("ab").is_err());
        assert!(st.find("zz").unwrap().is_none());
        // Creating a session also created the group along with its parents
        let g: Vec<String> = st.groups().unwrap().into_iter().map(|g| g.path).collect();
        assert_eq!(g, ["work", "work/app"]);
    }

    #[test]
    fn moving_puts_a_session_last_and_archived_ones_are_hidden() {
        let st = Store::memory();
        for (i, id) in ["a1", "b2", "c3"].iter().enumerate() {
            st.insert(&Session { order: i as i64 + 1, ..s(id, id, "g") }).unwrap();
        }
        st.set_group("a1", "h").unwrap();
        st.set_group("b2", "h").unwrap();
        let order: Vec<(String, i64)> =
            st.sessions(false).unwrap().into_iter().filter(|x| x.group == "h").map(|x| (x.id, x.order)).collect();
        assert_eq!(order, [("a1".to_string(), 1), ("b2".to_string(), 2)]);
        st.set_archived("c3", 9).unwrap();
        assert_eq!(st.sessions(false).unwrap().len(), 2);
        assert_eq!(st.sessions(true).unwrap().len(), 3);
        st.set_title("a1", "新名字", true).unwrap();
        assert!(st.get("a1").unwrap().title_locked);
        st.set_args("a1", &["--model".to_string(), "opus".to_string()]).unwrap();
        assert_eq!(st.get("a1").unwrap().args, ["--model", "opus"]);
        assert!(st.set_conv("nope", "x").is_err());
    }

    #[test]
    fn placing_after_another_renumbers_the_group_and_keeps_the_rest_in_order() {
        let st = Store::memory();
        // a and b have the same sort_order (adopted ones can): ordered by creation time
        for (id, order, created) in [("a1", 1, 1), ("b2", 1, 2), ("c3", 2, 3), ("d4", 3, 4)] {
            st.insert(&Session { order, created, ..s(id, id, "g") }).unwrap();
        }
        st.insert(&Session { order: 1, ..s("x9", "x", "h") }).unwrap();
        st.set_archived("c3", 9).unwrap();
        let order =
            |st: &Store| -> Vec<String> { st.sessions(true).unwrap().into_iter().filter(|x| x.group == "g").map(|x| x.id).collect() };
        st.place_after("d4", "a1").unwrap();
        assert_eq!(order(&st), ["a1", "d4", "b2", "c3"]);
        st.place_after("a1", "c3").unwrap();
        assert_eq!(order(&st), ["d4", "b2", "c3", "a1"]);
        // Not in the same group, or after itself: nothing moves
        st.place_after("d4", "x9").unwrap();
        st.place_after("d4", "d4").unwrap();
        assert_eq!(order(&st), ["d4", "b2", "c3", "a1"]);
        assert_eq!(st.get("x9").unwrap().order, 1);
        assert!(st.place_after("d4", "nope").is_err());
    }

    /// A version 1 database (no fork_of): forks were recorded in parent. Upgrading: the ones recognized as forks move to fork_of,
    /// delegated workers stay
    #[test]
    fn an_older_registry_gains_fork_of_and_forks_stop_being_children() {
        let v1 = V3_BASE.replace(",\n  fork_of text not null default ''", "");
        assert_ne!(v1, V3_BASE);
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!("{v1} pragma user_version = 1;")).unwrap();
        let add = |id: &str, parent: &str, order: i64| {
            conn.execute(
                "insert into sessions(id, title, group_path, sort_order, tool, dir, parent, created_at) values(?1, ?1, 'g', ?2, 'claude', '/p', ?3, ?2)",
                params![id, order, parent],
            )
            .unwrap();
        };
        add("lead", "", 1);
        add("other", "", 2);
        add("worker", "lead", 3);
        add("fork", "lead", 4);
        assert_eq!(add_fork_of(&conn, |id| id == "fork").unwrap(), [("fork".to_string(), "lead".to_string())]);
        // Already upgraded: running it again does nothing
        assert!(add_fork_of(&conn, |_| true).unwrap().is_empty());
        let st = Store::at(conn).unwrap();
        let of = |id: &str| st.get(id).map(|x| (x.parent, x.fork_of)).unwrap();
        assert_eq!(of("fork"), (String::new(), "lead".into()));
        assert_eq!(of("worker"), ("lead".into(), String::new()));
        assert_eq!(of("lead"), (String::new(), String::new()));
        // Newly written rows carry this column
        st.insert(&Session { fork_of: "other".into(), ..s("f2", "f2", "g") }).unwrap();
        assert_eq!(st.get("f2").unwrap().fork_of, "other");
    }

    /// An old database with no forks and no children: upgraded on open (nobody's runtime needs reading)
    #[test]
    fn opening_an_older_registry_upgrades_it_in_place() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!("{} pragma user_version = 1;", V3_BASE.replace(",\n  fork_of text not null default ''", ""))).unwrap();
        conn.execute("insert into sessions(id, title, tool, dir, created_at) values('a1', 'a', 'claude', '/p', 1)", []).unwrap();
        let st = Store::at(conn).unwrap();
        assert_eq!(st.get("a1").unwrap().fork_of, "");
        assert_eq!(st.conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap(), VERSION);
        // Every step ran: it has the notes table too, and its groups can name a router
        assert!(st.notes().unwrap().is_empty());
        assert!(st.routers().unwrap().is_empty());
    }

    // Frozen schemas: migration tests must not pick up columns from the current registry.
    const V3_BASE: &str = "
create table if not exists sessions(
  id text primary key,
  title text not null,
  title_locked integer not null default 0,
  group_path text not null default '',
  sort_order integer not null default 0,
  tool text not null,
  account text not null default '',
  dir text not null,
  args text not null default '[]',
  conv text not null default '',
  parent text not null default '',
  created_at integer not null,
  archived_at integer not null default 0,
  fork_of text not null default ''
);
create table if not exists groups(
  path text primary key,
  sort_order integer not null default 0,
  default_path text not null default ''
);
";
    const V3_NOTES: &str = "
create table if not exists notes(
  id text primary key,
  group_path text not null,
  body text not null,
  author text not null default '',
  created_at integer not null,
  updated_at integer not null,
  pinned integer not null default 0,
  gone_at integer not null default 0,
  gone_with text not null default ''
);
";
    const V4_ROUTER: &str = "alter table groups add column router text not null default '';";
    const V5_TASKS: &str = "
create table if not exists tasks(
  n integer primary key autoincrement,
  group_path text not null,
  title text not null,
  criteria text not null default '',
  note text not null default '',
  session text not null default '',
  author text not null default '',
  given_by text not null default '',
  given_at integer not null default 0,
  say text not null default '',
  result text not null default '',
  created_at integer not null,
  done_at integer not null default 0
);
";
    const V6_WATCH: &str = "alter table tasks add column watch integer not null default 0;";

    fn historical(version: i64) -> String {
        assert!((3..=6).contains(&version));
        let steps = [V3_BASE, V3_NOTES, V4_ROUTER, V5_TASKS, V6_WATCH];
        format!("{} pragma user_version = {version};", steps[..version as usize - 1].concat())
    }

    #[test]
    fn concurrent_v6_open_claims_and_incremental_edits_use_the_latest_registry() {
        let (root, dirs) = dirs(&["a/repo", "b/repo"]);
        let db = root.join("v6.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(&historical(6)).unwrap();
        conn.execute_batch(
            "alter table groups add column rex_session text not null default '';
            insert into groups(path, rex_session) values('team', 'keep')",
        )
        .unwrap();
        drop(conn);
        let ready = std::sync::Barrier::new(2);
        let run = |i: usize| {
            let conn = Connection::open(&db).unwrap();
            ready.wait();
            let st = Store::at(conn).unwrap();
            assert_eq!(st.conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 8);
            let (name, new) = st.group_claim(&dirs[i]).unwrap();
            assert!(new);
            assert_eq!(default_dir(&st, &name), dirs[i]);
            st.group_bind_mcp("team", &name).unwrap();
            st.forbid_v1(&name).unwrap();
            name
        };
        std::thread::scope(|scope| {
            let a = scope.spawn(|| run(0));
            let b = run(1);
            assert_ne!(a.join().unwrap(), b);
        });
        let st = Store::at(Connection::open(&db).unwrap()).unwrap();
        assert_eq!(st.group_rex("team").unwrap(), "keep");
        assert_eq!(st.group_mounts("team").unwrap().mcps, BTreeSet::from(["repo".into(), "repo-2".into()]));
        assert!(!st.is_v1_forbidden("other").unwrap());
        for id in ["repo", "repo-2"] {
            assert!(st.is_v1_forbidden(id).unwrap());
            st.forbid_v1(id).unwrap();
        }
        drop(st);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_v8_rolls_back_only_mounts_and_can_retry_from_v7() {
        let (root, _) = dirs(&["registry"]);
        let db = root.join("registry/aca.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(&historical(6)).unwrap();
        // Force a name conflict after ALTER TABLE and creation of v1_forbidden.
        conn.execute_batch("create index group_restores on groups(path)").unwrap();
        drop(conn);
        assert!(Store::open_at(&db).is_err());
        let conn = Connection::open(&db).unwrap();
        assert_eq!(conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 7);
        assert!(conn.column_exists(None, "sessions", "history_at").unwrap());
        assert!(!conn.column_exists(None, "groups", "mounts").unwrap());
        assert!(!conn.table_exists(None, "v1_forbidden").unwrap());
        conn.execute_batch("drop index group_restores").unwrap();
        drop(conn);
        Store::open_at(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        assert_eq!(conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 8);
        assert!(conn.column_exists(None, "groups", "mounts").unwrap());
        drop(conn);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn v7_session_history_upgrades_to_v8_with_all_rows_and_mounts() {
        let (root, _) = dirs(&["registry"]);
        let db = root.join("registry/aca.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(&format!(
            "{SCHEMA_V6} {NOTES} {TASKS} {ADD_WATCH}; {ADD_HISTORY};
             create table inbox_heads(session text primary key, ledger text not null);
             insert into groups(path, sort_order, default_path, rex_session) values('team', 3, '/work', 'tab');
             insert into sessions(id, title, tool, dir, group_path, created_at, history_at)
               values('one', 'kept', 'shell', '/work', 'team', 1, 42);
             insert into inbox_heads values('one', 'receipt');
             insert into notes(id, group_path, body, created_at, updated_at) values('n', 'team', 'memo', 2, 3);
             insert into tasks(group_path, title, created_at, watch) values('team', 'ticket', 4, 1);
             pragma user_version = 7;"
        )).unwrap();
        assert!(!conn.column_exists(None, "groups", "mounts").unwrap());
        for table in ["v1_forbidden", "group_restores"] {
            assert!(!conn.table_exists(None, table).unwrap());
        }
        drop(conn);
        let open = || {
            let st = Store::open_at(&db).unwrap();
            assert_eq!(st.conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 8);
            assert_eq!(st.groups().unwrap(), [Group { path: "team".into(), order: 3, default_path: "/work".into(), router: String::new() }]);
            assert_eq!(st.group_rex("team").unwrap(), "tab");
            let row = st.get("one").unwrap();
            assert_eq!((row.title.as_str(), row.group.as_str(), row.history), ("kept", "team", 42));
            assert_eq!(st.receipt_head("one").unwrap().as_deref(), Some("receipt"));
            assert_eq!(st.note("n").unwrap().text, "memo");
            let ticket = st.task(1).unwrap();
            assert!(ticket.watch && ticket.title == "ticket");
            for table in ["v1_forbidden", "group_restores"] {
                assert!(st.conn.table_exists(None, table).unwrap());
            }
            st
        };
        let st = open();
        assert_eq!(st.group_snapshot("team").unwrap()[0].1, "{}");
        st.group_bind_skill("team", "review").unwrap();
        st.group_bind_mcp("team", "docs").unwrap();
        assert!(!st.is_v1_forbidden("one").unwrap());
        st.forbid_v1("one").unwrap();
        drop(st);
        let st = open();
        let mounts = st.group_mounts("team").unwrap();
        assert!(mounts.skills.contains("review") && mounts.mcps.contains("docs"));
        assert!(st.is_v1_forbidden("one").unwrap());
        st.group_unbind_mcp("team", "docs").unwrap();
        st.group_unbind_skill("team", "review").unwrap();
        assert_eq!(st.group_mounts("team").unwrap(), GroupMounts::default());
        drop(st);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn v8_keeps_existing_mounts_and_refuses_to_replace_corrupt_json() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&historical(6)).unwrap();
        conn.execute_batch(
            "alter table groups add column mounts text not null default '{}';
            insert into groups(path, mounts) values('old', '{\"skills\":[\"x\"]}'), ('bad', '{')",
        )
        .unwrap();
        let st = Store::at(conn).unwrap();
        assert!(st.group_mounts("old").unwrap().skills.contains("x"));
        assert!(st.group_mounts("bad").is_err());
        assert!(st.group_bind_skill("bad", "x").is_err());
        assert!(st.group_set_mounts("bad", &GroupMounts::default(), &GroupMounts::default()).is_err());
        assert!(st.group_snapshot("bad").is_err());
        assert_eq!(st.conn.query_row("select mounts from groups where path = 'bad'", [], |r| r.get::<_, String>(0)).unwrap(), "{");
    }

    #[test]
    fn renamed_subtree_keeps_bindings_and_stale_edits_cannot_erase_them() {
        let st = Store::memory();
        st.group_create("team/sub", "").unwrap();
        st.group_bind_mcp("team", "a").unwrap();
        st.group_bind_skill("team/sub", "s").unwrap();
        let old = st.group_mounts("team").unwrap();
        st.group_bind_mcp("team", "b").unwrap();
        assert!(st.group_set_mounts("team", &old, &GroupMounts::default()).is_err());
        st.group_rename("team", "new/project").unwrap();
        st.group_create("new/project/sub", "").unwrap();
        assert_eq!(st.group_mounts("new").unwrap(), GroupMounts::default());
        st.group_unbind_mcp("new/project", "b").unwrap();
        assert_eq!(st.group_mounts("new/project").unwrap(), old);
        assert!(st.group_mounts("new/project/sub").unwrap().skills.contains("s"));
        st.group_unbind_skill("new/project/sub", "s").unwrap();
        assert_eq!(st.group_mounts("new/project/sub").unwrap(), GroupMounts::default());
    }

    #[test]
    fn checked_drop_detects_subtree_changes_and_restore_is_atomic_across_retries() {
        let st = Store::memory();
        st.group_create("p/c", "").unwrap();
        let snapshot = || st.group_snapshot("p").unwrap().into_iter().map(|(g, raw)| (g.path, raw)).collect::<Vec<_>>();
        let before = snapshot();
        st.group_bind_mcp("p/c", "db").unwrap();
        assert!(st.group_drop_checked("p", &before).is_err());
        let bound = snapshot();
        st.group_create("p/extra", "").unwrap();
        assert!(st.group_drop_checked("p", &bound).is_err());
        let specs: Vec<_> = st.group_snapshot("p").unwrap().into_iter().rev().map(|(g, _)| g).collect();
        st.group_drop_checked("p", &snapshot()).unwrap();
        st.conn
            .execute_batch(
                "create trigger fail_write before update of mounts on groups when new.path = 'p/c'
            begin select raise(abort, 'simulated failure'); end;",
            )
            .unwrap();
        assert!(st.group_restore_atomic("op", &specs).is_err());
        assert!(st.groups().unwrap().is_empty());
        st.conn.execute_batch("drop trigger fail_write").unwrap();
        assert!(st.group_restore_atomic("op", &specs).unwrap().conflicts.is_empty());
        assert!(st.group_mounts("p/c").unwrap().mcps.contains("db"));
        st.group_bind_skill("p", "new").unwrap();
        assert!(st.group_restore_atomic("op", &specs).unwrap().conflicts.is_empty());
        assert!(st.group_mounts("p").unwrap().skills.contains("new"));
        st.group_drop("p/c").unwrap();
        st.group_create("p/c", "").unwrap();
        st.group_bind_mcp("p/c", "other").unwrap();
        assert_eq!(st.group_restore_atomic("op", &specs).unwrap().conflicts, ["p/c"]);
        assert_eq!(st.group_mounts("p/c").unwrap().mcps, BTreeSet::from(["other".into()]));
    }

    #[test]
    fn removing_a_group_treats_sql_wildcards_literally() {
        let st = Store::memory();
        for (id, group) in [("a", "top/a_%/sub"), ("b", "top/abc"), ("c", "top/a_1"), ("d", "top/a_%x")] {
            st.insert(&s(id, id, group)).unwrap();
            st.group_bind_skill(group, "keep").unwrap();
        }
        assert_eq!(st.group_remove("top/a_%").unwrap(), 1);
        assert_eq!(st.get("a").unwrap().group, "top");
        for id in ["b", "c", "d"] {
            let group = st.get(id).unwrap().group;
            assert!(st.group_mounts(&group).unwrap().skills.contains("keep"));
        }
    }

    /// A version 3 database: opening it lets its groups name a router, and what it held is as it was
    #[test]
    fn a_registry_whose_groups_had_no_router_gains_the_column_and_keeps_its_groups() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&historical(3)).unwrap();
        conn.execute("insert into groups(path, sort_order, default_path) values('work', 2, '/p')", []).unwrap();
        conn.execute("insert into sessions(id, title, group_path, tool, dir, created_at) values('a1', 'a', 'work', 'claude', '/p', 1)", [])
            .unwrap();
        let st = Store::at(conn).unwrap();
        assert_eq!(st.conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap(), VERSION);
        assert_eq!(st.groups().unwrap(), [Group { path: "work".into(), order: 2, default_path: "/p".into(), router: String::new() }]);
        st.group_set_router("work", "a1").unwrap();
        // Already upgraded: running the step again does nothing, the router is still named
        add_router(&st.conn).unwrap();
        assert_eq!(st.routers().unwrap(), [("work".to_string(), "a1".to_string())]);
    }

    #[test]
    fn v6_without_references_upgrades_once_and_keeps_installation_lazy() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "{SCHEMA_V6} {NOTES} {TASKS} {ADD_WATCH}; pragma user_version=6;
             insert into sessions(id,title,tool,dir,created_at) values('one','a','shell','/',1)"
        ))
        .unwrap();
        assert!(!conn.column_exists(None, "sessions", "history_at").unwrap());
        let db = Store::at(conn).unwrap();
        assert_eq!(db.get("one").unwrap().history, 0);
        db.set_history("one", 4).unwrap();
        let db = Store::at(db.conn).unwrap();
        assert_eq!(db.get("one").unwrap().history, 4);
        assert!(!db.conn.table_exists(None, "task_refs").unwrap());
        assert_eq!(db.conn.query_row("select count(*) from sqlite_master where name like 'ref_%'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn history_is_exclusive_and_scoped_and_only_main_routes_work() {
        let db = Store::memory();
        db.insert(&s("worker", "same", "team")).unwrap();
        db.insert(&s("hidden", "secret", "private")).unwrap();
        db.group_set_visibility("private", Visibility::Private).unwrap();
        let router = Session { parent: "hidden".into(), fork_of: "hidden".into(), ..s("router", "same", "team") };
        db.insert(&router).unwrap();
        db.claim_router(&router).unwrap();
        db.task_add(&Task { group: "team".into(), session: "worker".into(), ..Default::default() }).unwrap();
        assert_eq!(db.task_routers("worker", None).unwrap(), ["router"]);
        db.set_history("router", 8).unwrap();
        db.set_history("hidden", 12).unwrap();
        assert!(db.set_archived("router", 3).is_err());
        assert!(db.insert(&Session { history: 1, archived: 2, ..s("both", "both", "") }).is_err());
        db.insert(&Session { archived: 9, ..s("old", "same", "team") }).unwrap();
        assert!(db.set_history("old", 2).is_err());
        assert_eq!(db.get("same").unwrap().id, "worker");
        assert!(db.group_set_router("team", "router").is_err());
        assert!(db.routers().unwrap().is_empty() && db.task_routers("worker", None).unwrap().is_empty());
        assert!(db.claim_router(&router).is_err());
        db.claim_router(&db.get("worker").unwrap()).unwrap();
        assert_eq!(db.routers().unwrap(), [("team".to_owned(), "worker".to_owned())]);
        db.insert(&Session { history: 8, created: 2, ..s("newer", "new", "team") }).unwrap();
        db.insert(&Session { history: 5, created: 6, ..s("older", "old", "team") }).unwrap();
        let db = db.with_actor(Actor::session("worker", "team"));
        let ids = |v: Vec<Session>| v.into_iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(db.sessions(false).unwrap()), ["worker"]);
        assert_eq!(db.raw_session_ids(false).unwrap(), HashSet::from(["worker".to_string()]));
        assert_eq!(db.raw_session_ids(true).unwrap().len(), 6);
        assert_eq!(db.sessions(true).unwrap().len(), 5);
        assert_eq!(ids(db.history_sessions().unwrap()), ["newer", "router", "older"]);
        assert!(db.set_history("hidden", 0).is_err());
        let all = db.main_and_history_sessions().unwrap();
        assert_eq!(all.len(), 4);
        assert!(!all.iter().any(|s| s.id == "old" || s.id == "hidden"));
        for row in all.into_iter().chain(db.history_sessions().unwrap()) {
            assert!(row.parent.is_empty() && row.fork_of.is_empty());
        }
    }

    #[test]
    fn v5_tickets_gain_watch_once_with_false_as_the_default() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "{}
            insert into tasks(group_path,title,created_at) values('p','keep me',1)",
            historical(5)
        ))
        .unwrap();
        let store = Store::at(conn).unwrap();
        assert_eq!(store.conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 8);
        let t = store.task(1).unwrap();
        assert_eq!(t.title, "keep me");
        assert!(!t.watch);
        store.with_watch(1, Some(true), || Ok(())).unwrap();
        let reopened = Store::at(store.conn).unwrap();
        assert!(reopened.task(1).unwrap().watch);
    }

    /// A version 4 database: opening it adds the tasks table, and what it held is as it was
    #[test]
    fn a_registry_from_before_tickets_gains_their_table_and_keeps_what_it_held() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&historical(4)).unwrap();
        conn.execute("insert into groups(path, sort_order, router) values('work', 2, 'a1')", []).unwrap();
        conn.execute("insert into sessions(id, title, group_path, tool, dir, created_at) values('a1', 'a', 'work', 'claude', '/p', 1)", [])
            .unwrap();
        let st = Store::at(conn).unwrap();
        assert_eq!(st.conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap(), VERSION);
        assert_eq!(st.routers().unwrap(), [("work".to_string(), "a1".to_string())]);
        assert!(st.tasks().unwrap().is_empty());
        let t = st.task_add(&Task { group: "work".into(), title: "修告警".into(), ..Task::default() }).unwrap();
        // Already upgraded: running the step again does nothing, the ticket is still there
        add_tasks(&st.conn).unwrap();
        assert_eq!(st.tasks().unwrap(), [t]);
    }

    /// A ticket waits until a session has it, is being done while one does, and is done once marked so; handing a done one
    /// over opens it again. Its number is the next of one sequence, and a deleted ticket's is not used again
    #[test]
    fn a_ticket_is_numbered_once_and_its_state_follows_from_who_has_it_and_whether_it_is_done() {
        let st = Store::memory();
        let new = |group: &str, title: &str| Task { group: group.into(), title: title.into(), ..Task::default() };
        let a = st.task_add(&Task { criteria: "告警响".into(), note: "等 #2".into(), by: "r1".into(), ..new("work", "修告警") }).unwrap();
        let b = st.task_add(&Task { session: "w1".into(), given_by: "r1".into(), say: "你昨天改过".into(), ..new("work/sub", "加面板") }).unwrap();
        assert_eq!((a.n, b.n), (1, 2));
        assert_eq!((a.state(), a.given, a.created > 0), (TaskState::Todo, 0, true));
        assert_eq!((b.state(), b.given > 0, b.say.as_str()), (TaskState::Doing, true, "你昨天改过"));
        assert_eq!((a.criteria.as_str(), a.note.as_str(), a.by.as_str()), ("告警响", "等 #2", "r1"));
        // Handed over, marked done, handed over again
        st.task_give(1, "w2", "", "接着做").unwrap();
        let t = st.task(1).unwrap();
        assert_eq!((t.state(), t.session.as_str(), t.given_by.as_str(), t.say.as_str()), (TaskState::Doing, "w2", "", "接着做"));
        st.task_done(1, "响了").unwrap();
        let t = st.task(1).unwrap();
        assert_eq!((t.state(), t.result.as_str(), t.session.as_str(), t.done > 0), (TaskState::Done, "响了", "w2", true));
        st.task_give(1, "", "r1", "").unwrap();
        let t = st.task(1).unwrap();
        assert_eq!((t.state(), t.result.as_str(), t.done), (TaskState::Todo, "", 0));
        // Only what's given is rewritten
        st.task_set(1, Some("修告警规则"), None, Some("")).unwrap();
        let t = st.task(1).unwrap();
        assert_eq!((t.title.as_str(), t.criteria.as_str(), t.note.as_str()), ("修告警规则", "告警响", ""));
        // They follow their group's new name, the ones of its subgroups too
        st.group_create("work/sub", "").unwrap();
        st.group_rename("work", "probe").unwrap();
        let groups: Vec<String> = st.tasks().unwrap().into_iter().map(|t| t.group).collect();
        assert_eq!(groups, ["probe", "probe/sub"]);
        // Deleted for good: its number stays taken
        st.task_remove(2).unwrap();
        assert!(st.task(2).unwrap_err().contains("#2") && st.task_remove(2).is_err() && st.task_done(9, "").is_err());
        assert_eq!(st.task_add(&new("probe", "下一张")).unwrap().n, 3);
    }

    /// A group's router is one of its own sessions, and only for as long as it is there: deleted or moved away it no longer
    /// counts, put back it does again; the group's new name keeps it, and naming another replaces it
    #[test]
    fn a_groups_router_is_a_session_of_its_own_for_as_long_as_it_is_there() {
        let st = Store::memory();
        for (id, g) in [("r1", "work"), ("w1", "work"), ("o1", "other")] {
            st.insert(&s(id, id, g)).unwrap();
        }
        let routers = || st.routers().unwrap();
        assert!(routers().is_empty());
        // Not one of the group's own, no such session, no group to name it for
        assert!(st.group_set_router("work", "o1").unwrap_err().contains("work"));
        assert!(st.group_set_router("work", "zz").is_err());
        assert!(st.group_set_router("", "r1").is_err());
        st.group_set_router("/work/", "r1").unwrap();
        assert_eq!(routers(), [("work".to_string(), "r1".to_string())]);
        assert_eq!(st.groups().unwrap().iter().find(|g| g.path == "work").unwrap().router, "r1");
        // Deleted (in the trash): the group has none; brought back, it is the router again
        st.set_archived("r1", 5).unwrap();
        assert!(routers().is_empty());
        st.set_archived("r1", 0).unwrap();
        assert_eq!(routers().len(), 1);
        // Moved to another group: neither group's router; moved back, this group's again
        st.set_group("r1", "other").unwrap();
        assert!(routers().is_empty());
        st.set_group("r1", "work").unwrap();
        assert_eq!(routers().len(), 1);
        // The group renamed: still its router
        st.group_rename("work", "jobs/work").unwrap();
        assert_eq!(routers(), [("jobs/work".to_string(), "r1".to_string())]);
        // Another one named: it replaces the first; nobody named: none
        st.group_set_router("jobs/work", "w1").unwrap();
        assert_eq!(routers(), [("jobs/work".to_string(), "w1".to_string())]);
        st.group_set_router("jobs/work", "").unwrap();
        assert!(routers().is_empty());
        assert!(st.group_set_router("nowhere", "").is_err());
    }

    /// A version 2 database (sessions with fork_of, no notes table): opening it adds the table and leaves the sessions as they are
    #[test]
    fn a_registry_without_notes_gains_the_table_and_keeps_its_sessions() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!("{V3_BASE} pragma user_version = 2;")).unwrap();
        conn.execute(
            "insert into sessions(id, title, tool, dir, parent, created_at, fork_of) values('a1', 'a', 'claude', '/p', 'p0', 1, 'b2')",
            [],
        )
        .unwrap();
        let st = Store::at(conn).unwrap();
        let a = st.get("a1").unwrap();
        assert_eq!((a.parent.as_str(), a.fork_of.as_str()), ("p0", "b2"));
        assert_eq!(st.conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap(), VERSION);
        let n = st.note_add("g", "写下来", "").unwrap();
        // Already upgraded: running the step again does nothing, the note is still there
        add_notes(&st.conn).unwrap();
        assert_eq!(st.notes().unwrap(), [n]);
    }

    fn note(id: &str, group: &str, text: &str, at: u64) -> Note {
        Note { id: id.into(), group: group.into(), text: text.into(), created: at, updated: at, ..Note::default() }
    }

    #[test]
    fn a_groups_notes_list_pinned_first_then_the_latest_change() {
        let st = Store::memory();
        assert!(st.note_put(&note("aa11", "work", "\n发布前 \n先跑测试", 10)).unwrap());
        assert!(st.note_put(&note("ab22", "work", "口径", 20)).unwrap());
        assert!(st.note_put(&note("cc33", "work/app", "子组的", 30)).unwrap());
        // An id that's taken: nothing changes
        assert!(!st.note_put(&note("aa11", "work", "同一个 id", 40)).unwrap());
        let ids = |g: &str| st.notes_in(g).unwrap().into_iter().map(|n| n.id).collect::<Vec<_>>();
        assert_eq!(ids("work"), ["ab22", "aa11"]);
        st.note_pin("aa11", true).unwrap();
        assert_eq!(ids("work"), ["aa11", "ab22"]);
        assert_eq!(st.notes().unwrap().into_iter().map(|n| n.id).collect::<Vec<_>>(), ["aa11", "cc33", "ab22"]);
        // Found by its id or the start of it; its name is the first line with anything on it
        assert_eq!(st.note("aa").unwrap().name(), "发布前");
        assert!(st.note("a").unwrap_err().contains("2 条"));
        assert!(st.note("zz").unwrap_err().contains("没有"));
        // A new one gets an id of its own, and says who wrote it
        let n = st.note_add("work", "新的", "s1").unwrap();
        assert_eq!((n.by.as_str(), n.id.len()), ("s1", 8));
        st.note_set(&n.id, "改过").unwrap();
        assert_eq!(st.note(&n.id).unwrap().text, "改过");
        assert!(st.note_set("nope", "x").is_err() && st.note_pin("nope", true).is_err());
    }

    #[test]
    fn a_deleted_note_is_out_of_every_list_until_brought_back_or_purged() {
        let st = Store::memory();
        let (a, b) = (st.note_add("work", "a", "").unwrap(), st.note_add("work", "b", "").unwrap());
        let listed = |st: &Store| st.notes().unwrap().into_iter().map(|n| n.id).collect::<Vec<_>>();
        st.note_bin(&a.id).unwrap();
        assert_eq!(listed(&st), [b.id.as_str()]);
        assert!(st.note(&a.id).is_err());
        assert_eq!(st.notes_gone().unwrap().into_iter().map(|n| n.id).collect::<Vec<_>>(), [a.id.as_str()]);
        st.note_unbin(&a.id).unwrap();
        assert_eq!(listed(&st).len(), 2);
        // Purged: only the ones deleted that long ago
        st.note_bin(&a.id).unwrap();
        assert_eq!(st.notes_purge(paths::now() - 10).unwrap(), 0);
        assert_eq!(st.notes_purge(paths::now()).unwrap(), 1);
        assert!(st.notes_gone().unwrap().is_empty() && st.note_unbin(&a.id).is_err());
        // Rewriting a deleted one brings it back
        st.note_bin(&b.id).unwrap();
        st.note_set(&b.id, "b2").unwrap();
        assert_eq!(st.note(&b.id).unwrap().text, "b2");
        st.note_remove(&b.id).unwrap();
        assert!(listed(&st).is_empty());
    }

    #[test]
    fn notes_follow_their_group_when_renamed_and_go_with_it_when_deleted() {
        let st = Store::memory();
        for g in ["my_app/deep", "myXapp"] {
            st.group_create(g, "").unwrap();
        }
        let (top, deep) = (st.note_add("my_app", "顶层", "").unwrap(), st.note_add("my_app/deep", "子组", "").unwrap());
        let x = st.note_add("myXapp", "别的组", "").unwrap();
        st.group_rename("my_app", "play/app").unwrap();
        let at = |id: &str| st.note(id).unwrap().group;
        assert_eq!((at(&top.id), at(&deep.id), at(&x.id)), ("play/app".into(), "play/app/deep".into(), "myXapp".into()));
        // The interface deletes a group: its notes and its subgroups' go with that trash entry (_ in a name isn't a wildcard)
        st.group_rename("play/app", "my_app").unwrap();
        assert_eq!(st.notes_bin_group("my_app", "entry-1").unwrap(), 2);
        st.group_drop("my_app").unwrap();
        assert_eq!(st.notes().unwrap(), std::slice::from_ref(&x));
        // ... not as notes deleted on their own, and they come back with the entry
        assert!(st.notes_gone().unwrap().is_empty());
        assert_eq!(st.notes_unbin_with("entry-1").unwrap(), 2);
        assert_eq!(st.notes().unwrap().len(), 3);
        // The entry deleted for good takes them along
        st.notes_bin_group("my_app", "entry-2").unwrap();
        assert_eq!(st.notes_drop_with("entry-2").unwrap(), 2);
        assert_eq!(st.notes_unbin_with("entry-2").unwrap(), 0);
        // `aca group rm`: the sessions move up a level, the notes are deleted each on its own
        st.group_remove("myXapp").unwrap();
        assert_eq!(st.notes_gone().unwrap().into_iter().map(|n| n.id).collect::<Vec<_>>(), [x.id]);
        assert!(st.notes().unwrap().is_empty());
    }

    #[test]
    fn removing_a_group_moves_its_sessions_up() {
        let st = Store::memory();
        st.insert(&s("a1", "a", "work/app")).unwrap();
        st.insert(&s("b2", "b", "work/app/deep")).unwrap();
        st.insert(&s("c3", "c", "work")).unwrap();
        assert_eq!(st.group_remove("work/app").unwrap(), 2);
        assert!(st.sessions(false).unwrap().iter().all(|x| x.group == "work"));
        assert_eq!(st.groups().unwrap().len(), 1);
        assert!(st.group_remove("work/app").is_err());
    }

    #[test]
    fn dropping_a_group_leaves_its_sessions_where_they_were() {
        let st = Store::memory();
        for g in ["my_app/deep", "myXapp", "my_apple"] {
            st.group_create(g, "").unwrap();
        }
        st.insert(&s("a1", "a", "my_app/deep")).unwrap();
        // Subgroups are dropped too; _ in a name isn't a wildcard
        assert_eq!(st.group_drop("my_app").unwrap(), 2);
        assert_eq!(st.groups().unwrap().into_iter().map(|g| g.path).collect::<Vec<_>>(), ["myXapp", "my_apple"]);
        assert_eq!(st.get("a1").unwrap().group, "my_app/deep");
        assert_eq!(st.group_drop("my_app").unwrap(), 0);
    }

    /// Directories for the test: really created (grouping by directory resolves to real paths)
    fn dirs(names: &[&str]) -> (std::path::PathBuf, Vec<String>) {
        let root = std::env::temp_dir().join(format!("aca-store-dirs-{}-{}", std::process::id(), paths::short_id()));
        let v = names
            .iter()
            .map(|n| {
                let d = root.join(n);
                std::fs::create_dir_all(&d).unwrap();
                paths::real(&d.to_string_lossy())
            })
            .collect();
        (root, v)
    }

    fn default_dir(st: &Store, g: &str) -> String {
        st.groups().unwrap().into_iter().find(|x| x.path == g).map(|x| x.default_path).unwrap()
    }

    #[test]
    fn a_dir_gets_the_group_named_after_it_numbered_when_taken() {
        let st = Store::memory();
        let (root, d) = dirs(&["a/aca", "b/aca", "c/aca", "My Proj"]);
        // Missing → created, with the directory as its default; again gives the same one
        assert_eq!(st.group_claim(&d[0]).unwrap(), ("aca".into(), true));
        assert_eq!(default_dir(&st, "aca"), d[0]);
        assert_eq!(st.group_claim(&format!("{}/", d[0])).unwrap(), ("aca".into(), false));
        // One with the same name records another directory → numbered onward
        assert_eq!(st.dir_group(&d[1]).unwrap(), ("aca-2".into(), true));
        assert_eq!(st.group_claim(&d[1]).unwrap(), ("aca-2".into(), true));
        assert_eq!(st.group_claim(&d[2]).unwrap(), ("aca-3".into(), true));
        assert_eq!(st.group_claim(&d[1]).unwrap(), ("aca-2".into(), false));
        // One with the same name and no directory (a case difference counts too): use it and record it
        st.group_create("My-proj", "").unwrap();
        assert_eq!(st.group_claim(&d[3]).unwrap(), ("My-proj".into(), false));
        assert_eq!(default_dir(&st, "My-proj"), d[3]);
        // Only looks, doesn't create
        let n = st.groups().unwrap().len();
        let (_, more) = dirs(&["z/fresh"]);
        assert_eq!(st.dir_group(&more[0]).unwrap(), ("fresh".into(), true));
        assert_eq!(st.groups().unwrap().len(), n);
        assert!(st.dir_group("/").is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_group_created_in_a_directory_another_group_has_is_not_created_at_all() {
        let st = Store::memory();
        let (root, d) = dirs(&["home", "home/rss"]);
        st.group_create_in("home", &d[0]).unwrap();
        // Its parent is made along with it; only the group itself gets the directory
        st.group_create_in("home/rss", &d[1]).unwrap();
        assert_eq!((default_dir(&st, "home"), default_dir(&st, "home/rss")), (d[0].clone(), d[1].clone()));
        // Taken (written another way, too): refused, and no group is left behind
        let err = st.group_create_in("feeds", &format!("{}/", d[1])).unwrap_err();
        assert!(err.contains("home/rss"), "{err}");
        assert!(!st.groups().unwrap().iter().any(|g| g.path == "feeds"));
        // One that's already there keeps the directory it has; one with none gets it
        let (root2, more) = dirs(&["other"]);
        st.group_create_in("home", &more[0]).unwrap();
        assert_eq!(default_dir(&st, "home"), d[0]);
        st.group_create("bare", "").unwrap();
        st.group_create_in("bare", &more[0]).unwrap();
        assert_eq!(default_dir(&st, "bare"), more[0]);
        // No directory: just the group
        st.group_create_in("plain", "").unwrap();
        assert_eq!(default_dir(&st, "plain"), "");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(root2);
    }

    /// The interface's N and -g . are the same logic: if the directory name or the parent directory's name is an existing group (top
    /// level, or the only nested one), join it / nest under it; if the group decided on records another directory, number onward
    #[test]
    fn a_dir_joins_or_nests_under_an_existing_group_and_is_numbered_when_taken() {
        let g = |v: &[(&str, &str)], dir: &str| {
            let groups: Vec<(String, String)> = v.iter().map(|(g, d)| (g.to_string(), d.to_string())).collect();
            group_by_dir(&groups, dir).unwrap()
        };
        let h = [
            ("fun", ""),
            ("work", ""),
            ("work/api", ""),
            ("a/dup", ""),
            ("b/dup", ""),
            ("notes", "/w/my-notes"),
            ("lab/x", ""),
            ("aca", "/w/a/aca"),
            ("aca-2", "/w/b/aca"),
            ("Tools", "/w/t/tools"),
        ];
        // 1 default directory: wins over a group with the same name
        assert_eq!(g(&h, "/w/my-notes"), ("notes".into(), false));
        assert_eq!(g(&h, "/w/b/aca"), ("aca-2".into(), false));
        // 2 the directory name is already a group: top level with that name / the only "…/name"
        assert_eq!(g(&h, "/w/anywhere/fun"), ("fun".into(), false));
        assert_eq!(g(&h, "/w/code/api"), ("work/api".into(), false));
        assert_eq!(g(&h, "/w/code/FUN"), ("fun".into(), false));
        // 3 the parent directory's name is a group → nested
        assert_eq!(g(&h, "/w/work/newthing"), ("work/newthing".into(), true));
        assert_eq!(g(&h, "/w/x/deeper"), ("lab/x/deeper".into(), true));
        // More than one nested group with that name: doesn't count, move on
        assert_eq!(g(&h, "/w/code/dup"), ("dup".into(), true));
        // 4 none of these: the top-level directory name (whitespace becomes -)
        assert_eq!(g(&h, "/w/code/my brand"), ("my-brand".into(), true));
        // 5 a group with that name records another directory: numbered onward, nested ones too
        assert_eq!(g(&h, "/w/c/aca"), ("aca-3".into(), true));
        assert_eq!(g(&h, "/w/u/tools"), ("Tools-2".into(), true));
        assert_eq!(g(&[("work", ""), ("work/api", "/w/work/api")], "/w/code/api"), ("work/api-2".into(), true));
    }

    #[test]
    fn renaming_a_group_takes_subgroups_and_sessions_along() {
        let st = Store::memory();
        st.insert(&s("a1", "a", "fun/app")).unwrap();
        st.insert(&s("b2", "b", "fun/app/old")).unwrap();
        st.insert(&s("c3", "c", "fun/apple")).unwrap();
        st.insert(&s("d4", "d", "f_n")).unwrap();
        st.group_create("fun/app", "/w/app").unwrap();
        let order = |g: &str| st.groups().unwrap().into_iter().find(|x| x.path == g).map(|x| x.order);
        let was = order("fun/app");
        assert_eq!(st.group_rename("fun/app", "tools/deck").unwrap(), 2);
        let groups: Vec<String> = st.groups().unwrap().into_iter().map(|g| g.path).collect();
        for g in ["fun", "fun/apple", "tools", "tools/deck", "tools/deck/old"] {
            assert!(groups.contains(&g.to_string()), "缺 {g}:{groups:?}");
        }
        assert!(!groups.iter().any(|g| g.starts_with("fun/app/") || g == "fun/app"), "{groups:?}");
        assert_eq!(order("tools/deck"), was);
        assert_eq!(default_dir(&st, "tools/deck"), "/w/app");
        let group = |id: &str| st.get(id).unwrap().group;
        assert_eq!((group("a1"), group("b2"), group("c3")), ("tools/deck".into(), "tools/deck/old".into(), "fun/apple".into()));
        // _ isn't a wildcard
        st.insert(&s("e5", "e", "fan")).unwrap();
        assert_eq!(st.group_rename("f_n", "fx").unwrap(), 1);
        assert_eq!(group("e5"), "fan");
        // Changing only the case is fine; a clash with an existing one, moving under itself, a missing group: not changed
        assert_eq!(st.group_rename("fx", "FX").unwrap(), 1);
        assert!(st.group_rename("fun", "Tools").unwrap_err().contains("分组 tools 已存在"));
        assert!(st.group_rename("tools", "tools/x").unwrap_err().contains("自己下面"));
        assert!(st.group_rename("nope", "x").is_err());
        assert!(st.group_rename("fun", "").is_err());
    }

    #[test]
    fn a_dir_is_the_default_of_one_group_only() {
        let st = Store::memory();
        st.group_create("a", "/w/x").unwrap();
        st.group_create("b", "").unwrap();
        assert!(st.group_set_dir("b", "/w/x/").unwrap_err().contains("分组 a"));
        st.group_set_dir("b", "/w/y").unwrap();
        st.group_set_dir("a", "/w/x").unwrap();
        st.group_set_dir("a", "").unwrap();
        st.group_set_dir("b", "/w/x").unwrap();
        assert_eq!((default_dir(&st, "a"), default_dir(&st, "b")), (String::new(), "/w/x".into()));
        assert!(st.group_set_dir("nope", "/w").is_err());
    }

    /// A registry made before `rex_session` (version 6 with the old groups table): it opens as it is, what it held stays, and the
    /// column comes the first time a Rex session is asked about; the version doesn't change
    #[test]
    fn an_older_registry_gets_rex_session_on_first_use_and_keeps_what_it_held() {
        let old = historical(6);
        assert!(!old.contains("rex_session"));
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "{old}
            insert into groups(path, sort_order, default_path, router) values('work', 3, '/w', 'a1');
            insert into sessions(id, title, group_path, tool, dir, created_at) values('a1', 'keep me', 'work', 'claude', '/w', 1)"
        ))
        .unwrap();
        let st = Store::at(conn).unwrap();
        let version = |st: &Store| st.conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(version(&st), 8);
        let was = st.groups().unwrap();
        assert_eq!(was, [Group { path: "work".into(), order: 3, default_path: "/w".into(), router: "a1".into() }]);
        // Opening adds mounts but still defers rex_session.
        let cols = |st: &Store| st.conn.prepare("select name from pragma_table_info('groups')").unwrap().query_map([], |r| r.get::<_, String>(0)).unwrap().count();
        assert_eq!(cols(&st), 5);
        assert_eq!(st.group_rex("work").unwrap(), "");
        assert_eq!(cols(&st), 6);
        st.group_set_rex("work", "session:s1").unwrap();
        assert_eq!(st.group_rex("work").unwrap(), "session:s1");
        // Everything else as it was, the version too
        assert_eq!(st.groups().unwrap(), was);
        assert_eq!(st.get("a1").unwrap().title, "keep me");
        assert_eq!(version(&st), 8);
        // Opened again (and by a second process): nothing added twice
        let again = Store::at(st.conn).unwrap();
        again.rex_column().unwrap();
        assert_eq!(again.group_of_rex("session:s1").unwrap(), Some("work".into()));
        // A new registry has the column from the start
        let fresh = Store::memory();
        assert_eq!(cols(&fresh), 6);
        assert_eq!(version(&fresh), VERSION);
    }

    #[test]
    fn a_groups_rex_session_goes_with_a_rename_and_away_with_the_group() {
        let st = Store::memory();
        st.group_create("fun", "/f").unwrap();
        st.group_set_rex("fun", "session:s1").unwrap();
        st.group_set_rex("fun/aca", "session:s2").unwrap();
        // A group not registered yet gets registered; the reverse lookup finds each
        assert!(st.groups().unwrap().iter().any(|g| g.path == "fun/aca"));
        assert_eq!(st.group_of_rex("session:s2").unwrap(), Some("fun/aca".into()));
        assert_eq!(st.group_of_rex("session:nope").unwrap(), None);
        assert_eq!(st.group_of_rex("").unwrap(), None);
        // Renamed, subgroups too: the mapping follows the row
        st.group_rename("fun", "play").unwrap();
        assert_eq!(st.groups_rex().unwrap(), [("play".to_string(), "session:s1".to_string()), ("play/aca".into(), "session:s2".into())]);
        assert_eq!(st.group_of_rex("session:s1").unwrap(), Some("play".into()));
        // One Rex session holds one group: recording it for another takes it from the first
        st.group_set_rex("other", "session:s1").unwrap();
        assert_eq!(st.group_of_rex("session:s1").unwrap(), Some("other".into()));
        assert_eq!(st.group_rex("play").unwrap(), "");
        // Forgetting it
        st.group_set_rex("other", "").unwrap();
        assert_eq!(st.group_of_rex("session:s1").unwrap(), None);
        // Removed (subgroups with it): the mapping goes; a group made again with the same name starts without one
        st.group_remove("play").unwrap();
        assert_eq!(st.group_of_rex("session:s2").unwrap(), None);
        assert!(st.groups_rex().unwrap().is_empty());
        st.group_create("play/aca", "").unwrap();
        assert_eq!(st.group_rex("play/aca").unwrap(), "");
        // Dropped (the interface's delete) too
        st.group_set_rex("x", "session:s3").unwrap();
        st.group_drop("x").unwrap();
        assert_eq!(st.group_of_rex("session:s3").unwrap(), None);
        assert!(st.group_set_rex("", "session:s4").is_err());
    }

    #[test]
    fn v03_a1_legacy_and_new_groups_default_to_share_without_schema_bump() {
        let st = Store::memory();
        st.group_create("legacy", "").unwrap();
        st.group_create("work/app", "").unwrap();
        let version: i64 = st.conn.query_row("pragma user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, VERSION);
        assert!(!st.conn.table_exists(None, "group_visibility").unwrap());
        assert_eq!(st.group_visibility("legacy").unwrap(), Visibility::Share);
        assert_eq!(st.group_visibility("work/app").unwrap(), Visibility::Share);
        assert!(st.group_visibility("missing").is_err());
    }

    #[test]
    fn v03_a1_visibility_persistence_and_owner_only_management() {
        let st = Store::memory();
        st.group_create("A", "").unwrap();
        st.group_create("B", "").unwrap();
        st.group_create("B/sub", "").unwrap();
        st.insert(&s("a1", "a", "A")).unwrap();
        st.insert(&s("b1", "b", "B")).unwrap();

        st.group_set_visibility("B", Visibility::Private).unwrap();
        assert_eq!(st.group_visibility("B").unwrap(), Visibility::Private);
        assert_eq!(st.group_visibility("B/sub").unwrap(), Visibility::Private);
        assert_eq!(st.group_visibility("A").unwrap(), Visibility::Share);
        // Cannot mark a subgroup share while its ancestor is private.
        assert!(st.group_set_visibility("B/sub", Visibility::Share).is_err());

        // Member of B can view B and A, but cannot change visibility.
        let st_b = st.with_actor(Actor::session("b1", "B"));
        assert_eq!(st_b.group_visibility("B").unwrap(), Visibility::Private);
        assert_eq!(st_b.group_visibility("A").unwrap(), Visibility::Share);
        assert!(st_b.group_set_visibility("B", Visibility::Share).is_err());
        assert!(st_b.group_set_visibility("A", Visibility::Private).is_err());

        // Outsider in A gets identical missing-group error for hidden private B.
        let st_a = st_b.with_actor(Actor::session("a1", "A"));
        assert_eq!(st_a.group_visibility("B").unwrap_err(), st_a.group_visibility("nope").unwrap_err().replace("nope", "B"));
        assert_eq!(
            st_a.group_set_visibility("B", Visibility::Share).unwrap_err(),
            st_a.group_set_visibility("nope", Visibility::Share).unwrap_err().replace("nope", "B")
        );

        // Owner retains management rights.
        let owner = st_a.with_actor(Actor::Owner);
        owner.group_set_visibility("B", Visibility::Share).unwrap();
        assert_eq!(owner.group_visibility("B").unwrap(), Visibility::Share);
    }

    #[test]
    fn v03_a1_corrupt_visibility_policy_fails_closed() {
        let st = Store::memory();
        st.group_create("B", "").unwrap();
        st.conn.execute_batch("create table group_visibility(path text primary key, visibility text not null)").unwrap();
        st.conn.execute("insert into group_visibility(path, visibility) values('B', 'corrupt')", []).unwrap();
        assert!(st.visibility_policy().is_err());
        assert!(st.group_visibility("B").is_err());
    }

    #[test]
    fn v03_a1_rename_and_remove_preserve_privacy() {
        let st = Store::memory();
        st.group_create("priv/sub", "").unwrap();
        st.insert(&s("p1", "p", "priv/sub")).unwrap();
        st.group_set_visibility("priv", Visibility::Private).unwrap();

        // Removing priv/sub moves p1 up into priv (still private) -> allowed.
        assert_eq!(st.group_remove("priv/sub").unwrap(), 1);
        assert_eq!(st.get("p1").unwrap().group, "priv");
        // Removing priv would move p1 up to ungrouped "" (share) -> refused!
        assert!(st.group_remove("priv").is_err());
        assert_eq!(st.get("p1").unwrap().group, "priv");

        // Moving a subgroup out of a private parent materializes private so it is not implicitly re-exposed.
        st.group_create("priv/child", "").unwrap();
        st.group_rename("priv/child", "moved").unwrap();
        assert_eq!(st.group_visibility("moved").unwrap(), Visibility::Private);

        // Empty private group with no sessions/notes/tasks can be removed and cleans up visibility.
        assert_eq!(st.group_remove("moved").unwrap(), 0);
        st.group_create("moved", "").unwrap();
        assert_eq!(st.group_visibility("moved").unwrap(), Visibility::Share);
    }

    #[test]
    fn v03_a1_filter_before_match_redaction_and_direct_write_guards() {
        let st = Store::memory();
        st.group_create("A", "").unwrap();
        st.group_create("B", "").unwrap();
        st.group_set_visibility("B", Visibility::Private).unwrap();

        let mut a1 = s("abcd2222", "shared-name", "A");
        a1.parent = "abcd1111".into();
        a1.fork_of = "abcd1111".into();
        let b1 = s("abcd1111", "shared-name", "B");
        let b2 = s("bb222222", "peer", "B");
        st.insert(&b1).unwrap();
        st.insert(&b2).unwrap();
        st.insert(&a1).unwrap();
        st.group_set_router("B", "abcd1111").unwrap();
        st.group_set_router("A", "abcd2222").unwrap();

        let n_priv = Note { id: "cafe1111".into(), group: "B".into(), text: "secret".into(), by: "abcd1111".into(), ..Note::default() };
        let n_pub = Note { id: "cafe2222".into(), group: "A".into(), text: "public".into(), by: "abcd1111".into(), ..Note::default() };
        st.note_put(&n_priv).unwrap();
        st.note_put(&n_pub).unwrap();

        let t_priv = st.task_add(&Task { group: "B".into(), title: "priv task".into(), session: "abcd1111".into(), ..Task::default() }).unwrap();
        let t_pub = st
            .task_add(&Task {
                group: "A".into(),
                title: "pub task".into(),
                session: "abcd1111".into(),
                by: "abcd1111".into(),
                given_by: "abcd1111".into(),
                ..Task::default()
            })
            .unwrap();
        // Cross-group task in A assigned to private worker b1: router of A must NOT receive notifications for private worker b1.
        assert_eq!(st.task_routers("abcd1111", Some(t_pub.n)).unwrap(), vec!["abcd1111".to_string()]);
        assert_eq!(st.task_routers("abcd1111", Some(t_priv.n)).unwrap(), vec!["abcd1111".to_string()]);

        let st_a = st.with_actor(Actor::session("abcd2222", "A"));
        // Prefix and identical-title matching filter out hidden private sessions BEFORE checking ambiguity.
        assert_eq!(st_a.get("abcd").unwrap().id, "abcd2222");
        assert_eq!(st_a.get("shared-name").unwrap().id, "abcd2222");
        // Known exact full id matches nonexistent error identically.
        assert_eq!(st_a.get("abcd1111").unwrap_err(), st_a.get("deadbeef").unwrap_err().replace("deadbeef", "abcd1111"));
        let batch = st_a.resolve_batch(&["abcd".into(), "abcd1111".into()]).unwrap();
        assert_eq!(batch[0].as_ref().unwrap().id, "abcd2222");
        assert!(batch[1].is_err());

        // Associated fields referencing hidden sessions are redacted.
        let seen_a1 = st_a.get("abcd2222").unwrap();
        assert_eq!(seen_a1.parent, "");
        assert_eq!(seen_a1.fork_of, "");
        assert_eq!(st_a.groups().unwrap().iter().map(|g| g.path.as_str()).collect::<Vec<_>>(), vec!["A"]);
        assert_eq!(st_a.routers().unwrap(), vec![("A".into(), "abcd2222".into())]);

        // Notes filter before prefix match and redact hidden authors.
        assert_eq!(st_a.note("cafe").unwrap().id, "cafe2222");
        assert_eq!(st_a.note("cafe2222").unwrap().by, "");
        assert_eq!(st_a.note("cafe1111").unwrap_err(), st_a.note("deadbeef").unwrap_err().replace("deadbeef", "cafe1111"));
        assert!(st_a.notes_in("B").unwrap().is_empty());

        // Tasks filter private group tasks and redact hidden session/by/given_by on shared tasks.
        assert_eq!(st_a.tasks().unwrap().len(), 1);
        assert_eq!(st_a.task(t_priv.n).unwrap_err(), st_a.task(9999).unwrap_err().replace("9999", &t_priv.n.to_string()));
        let seen_t = st_a.task(t_pub.n).unwrap();
        assert_eq!((seen_t.session.as_str(), seen_t.by.as_str(), seen_t.given_by.as_str()), ("", "", ""));

        // Direct writes on hidden targets fail with zero side effects.
        assert!(st_a.set_title("abcd1111", "hacked", true).is_err());
        st_a.remove("abcd1111").unwrap();
        assert!(st_a.note_bin("cafe1111").is_err());
        st_a.note_remove("cafe1111").unwrap();
        assert!(st_a.task_done(t_priv.n, "hacked").is_err());
        assert!(st_a.task_remove(t_priv.n).is_err());

        // Verify zero mutations as Owner.
        let owner = st_a.with_actor(Actor::Owner);
        assert_eq!(owner.get("abcd1111").unwrap().title, "shared-name");
        assert_eq!(owner.note("cafe1111").unwrap().text, "secret");
        assert_eq!(owner.task(t_priv.n).unwrap().done, 0);
    }

    #[test]
    fn v03_a1_anti_escalation_and_nested_private_guards() {
        let st = Store::memory();
        st.group_create("A", "").unwrap();
        st.group_create_in("Secret", "/v03-a1-secret-dir").unwrap();
        st.group_create("parent/priv", "").unwrap();
        st.group_set_visibility("Secret", Visibility::Private).unwrap();
        st.group_set_visibility("parent/priv", Visibility::Private).unwrap();
        st.insert(&s("a1", "a1", "A")).unwrap();
        st.insert(&s("b1", "b1", "Secret")).unwrap();
        st.insert(&s("p1", "p1", "parent/priv")).unwrap();

        let st_a = st.with_actor(Actor::session("a1", "A"));
        // Cannot create same-name, case-clashing, or nested groups under a hidden private group.
        assert!(st_a.group_create("Secret", "").is_err());
        assert!(st_a.group_create("secret", "").is_err());
        assert!(st_a.group_create("Secret/sub", "").is_err());
        // Cannot hijack a hidden private group's default directory or basename via -g . / dir_group / group_create_in.
        let dir_err = st_a.group_create_in("other", "/v03-a1-secret-dir").unwrap_err();
        assert!(!dir_err.contains("Secret"), "must not leak hidden group name: {dir_err}");
        assert!(st_a.dir_group("/v03-a1-secret-dir").is_err());
        assert!(st_a.dir_group("/tmp/Secret").is_err());
        // Cannot move own session into hidden private group.
        assert!(st_a.set_group("a1", "Secret").is_err());
        // Cannot remove or rename a visible parent containing a hidden private subgroup.
        assert!(st_a.group_remove("parent").is_err());
        assert!(st_a.group_rename("parent", "moved").is_err());

        // Member of Secret cannot escalate a1 in or re-expose b1 out, nor rename Secret itself,
        // but can move b1 into a subgroup inside Secret.
        let st_b = st_a.with_actor(Actor::session("b1", "Secret"));
        assert!(st_b.set_group("b1", "A").is_err());
        assert!(st_b.set_group("a1", "Secret").is_err());
        assert!(st_b.group_rename("Secret", "Secret2").is_err());
        st_b.set_group("b1", "Secret/sub").unwrap();
        assert_eq!(st_b.get("b1").unwrap().group, "Secret/sub");

        // Verify untouched hidden resources as Owner.
        let owner = st_b.with_actor(Actor::Owner);
        assert_eq!(owner.get("a1").unwrap().group, "A");
        assert_eq!(owner.get("p1").unwrap().group, "parent/priv");
        assert!(owner.groups().unwrap().iter().any(|g| g.path == "parent/priv"));
    }

    #[test]
    fn v03_a1_deleted_refs_match_with_or_without_private_groups() {
        let make = |with_private: bool| -> Store {
            let st = Store::memory();
            st.group_create("A", "").unwrap();
            let mut a1 = s("a1", "a1", "A");
            a1.parent = "gone9999".into();
            st.insert(&a1).unwrap();
            st.note_add("A", "public note", "gone9999").unwrap();
            if with_private {
                st.group_create("B", "").unwrap();
                st.group_set_visibility("B", Visibility::Private).unwrap();
                st.insert(&s("b1", "b1", "B")).unwrap();
            }
            st
        };

        let plain = make(false);
        let with_priv = make(true);

        // Owner still sees historical deleted session ids in both fixtures.
        assert_eq!(plain.get("a1").unwrap().parent, "gone9999");
        assert_eq!(with_priv.get("a1").unwrap().parent, "gone9999");
        assert_eq!(plain.notes_in("A").unwrap()[0].by, "gone9999");
        assert_eq!(with_priv.notes_in("A").unwrap()[0].by, "gone9999");

        // A non-owner in A must get identical results regardless of whether an unrelated private group exists.
        let a_plain = plain.with_actor(Actor::session("a1", "A"));
        let a_priv = with_priv.with_actor(Actor::session("a1", "A"));
        assert_eq!(a_plain.get("a1").unwrap().parent, "");
        assert_eq!(a_priv.get("a1").unwrap().parent, "");
        assert_eq!(a_plain.sessions(false).unwrap(), a_priv.sessions(false).unwrap());
        assert_eq!(a_plain.notes_in("A").unwrap()[0].by, "");
        assert_eq!(a_priv.notes_in("A").unwrap()[0].by, "");
    }

    #[test]
    fn v03_a1_refresh_viewer_tracks_moves_and_fails_closed_when_removed() {
        let st = Store::memory();
        st.group_create("A", "").unwrap();
        st.group_create("B", "").unwrap();
        st.group_set_visibility("B", Visibility::Private).unwrap();
        st.insert(&s("a1", "a1", "A")).unwrap();
        st.insert(&s("b1", "b1", "B")).unwrap();
        st.insert(&s("h1", "h1", "B")).unwrap();

        let mut st_b = st.with_actor(Actor::session("b1", "B"));
        assert!(st_b.can_see_session_live("h1").unwrap());
        assert!(st_b.get("h1").is_ok());

        // Owner moves b1 from private B into shared A.
        st_b.conn.execute("update sessions set group_path = 'A' where id = 'b1'", []).unwrap();
        assert!(!st_b.can_see_session_live("h1").unwrap());
        assert!(st_b.can_see_session_live("a1").unwrap());
        st_b.refresh_viewer().unwrap();
        assert_eq!(st_b.actor(), &Actor::session("b1", "A"));
        assert!(st_b.get("h1").is_err());
        assert!(st_b.get("a1").is_ok());

        // Deleting b1 closes restricted reads and never falls back to Owner.
        st_b.conn.execute("delete from sessions where id = 'b1'", []).unwrap();
        assert!(st_b.live_actor().is_err());
        assert!(st_b.refresh_viewer().is_err());
        assert!(st_b.can_see_session_live("a1").is_err());
        assert!(!st_b.is_owner());
    }

    #[cfg(unix)]
    #[test]
    fn readonly_wal_snapshot_replays_uncheckpointed_writes_blocks_mutations_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("aca-ro-wal-test-{}", paths::short_id()));
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db_path = data.join("aca.db");

        // Keep host WAL connection open WITHOUT checkpointing so new rows live only in `aca.db-wal`.
        let host = Store::open_at(&db_path).unwrap();
        assert!(!host.is_readonly());
        host.group_create("ro-grp", "").unwrap();
        host.insert(&s("s1111111", "before-wal", "ro-grp")).unwrap();
        // Force a checkpoint first, then insert fresh rows + visibility that stay exclusively in `-wal`.
        let _: (i64, i64, i64) =
            host.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        host.conn.execute_batch("PRAGMA wal_autocheckpoint = 0;").unwrap();
        host.insert(&s("s2222222", "only-in-wal", "ro-grp")).unwrap();
        host.group_set_visibility("ro-grp", Visibility::Private).unwrap();
        let wal_path = wal_sidecar_path(&db_path);
        assert!(wal_path.is_file() && std::fs::metadata(&wal_path).unwrap().len() > 0, "expected non-empty WAL sidecar");

        // Simulate read-only data/ mount: chmod 0444 on db + wal + shm, 0555 on data/.
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let shm_path = std::path::PathBuf::from(format!("{}-shm", db_path.display()));
        if shm_path.exists() {
            std::fs::set_permissions(&shm_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        }
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o555)).unwrap();

        let snap_path;
        {
            let ro = Store::open_at(&db_path).expect("read-only WAL snapshot open should succeed");
            assert!(ro.is_readonly(), "snapshot store must report is_readonly() == true");
            snap_path = ro._snapshot_dir.as_ref().expect("snapshot dir guard present").0.clone();
            assert!(snap_path.is_dir());
            assert_eq!(std::fs::metadata(&snap_path).unwrap().permissions().mode() & 0o777, 0o700);
            // Must observe uncheckpointed WAL writes (both session & private visibility).
            assert_eq!(ro.get("s2222222").unwrap().title, "only-in-wal");
            assert_eq!(ro.group_visibility("ro-grp").unwrap(), Visibility::Private);
            // Must refuse any mutation via `PRAGMA query_only = ON`.
            assert!(ro.insert(&s("s3333333", "must-fail", "ro-grp")).is_err());
        }
        // Snapshot temp directory must be removed automatically on Drop.
        assert!(!snap_path.exists(), "snapshot temp dir leaked after Drop: {}", snap_path.display());

        // Restore perms and verify symlink, FIFO, and directory at db or `-wal` are rejected via `Store::open_at`
        // (both for writable and read-only databases) without following or blocking.
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        if shm_path.exists() {
            std::fs::set_permissions(&shm_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let pre_ckpt_db_bytes = std::fs::read(&db_path).unwrap();
        let pre_ckpt_wal_bytes = std::fs::read(&wal_path).unwrap();
        drop(host);
        let post_ckpt_db_bytes = std::fs::read(&db_path).unwrap();

        let make_fifo = |p: &std::path::Path| {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let cpath = CString::new(p.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        };

        let sym_dir = root.join("sym");
        std::fs::create_dir_all(&sym_dir).unwrap();
        let sym_db = sym_dir.join("aca.db");
        std::os::unix::fs::symlink(&db_path, &sym_db).unwrap();
        assert!(Store::open_at(&sym_db).is_err(), "writable symlink db must be rejected by open_at");
        let dangling_db = sym_dir.join("dangling.db");
        std::os::unix::fs::symlink(sym_dir.join("nonexistent-target.db"), &dangling_db).unwrap();
        assert!(Store::open_at(&dangling_db).is_err(), "dangling symlink db must be rejected by open_at");

        let fifo_db = sym_dir.join("fifo.db");
        make_fifo(&fifo_db);
        let t_fifo = std::time::Instant::now();
        assert!(Store::open_at(&fifo_db).is_err(), "FIFO db must be rejected by open_at");
        assert!(t_fifo.elapsed() < std::time::Duration::from_millis(200), "FIFO db check must not block");

        let dir_db = sym_dir.join("dir.db");
        std::fs::create_dir_all(&dir_db).unwrap();
        assert!(Store::open_at(&dir_db).is_err(), "directory db must be rejected by open_at");

        let bad_wal_dir = root.join("bad-wal");
        std::fs::create_dir_all(&bad_wal_dir).unwrap();
        let copy_db = bad_wal_dir.join("aca.db");
        std::fs::copy(&db_path, &copy_db).unwrap();
        let copy_wal = wal_sidecar_path(&copy_db);
        let dummy = root.join("dummy-wal");
        std::fs::write(&dummy, b"not-a-wal").unwrap();

        std::os::unix::fs::symlink(&dummy, &copy_wal).unwrap();
        assert!(Store::open_at(&copy_db).is_err(), "writable db with symlink -wal must be rejected by open_at");
        std::fs::set_permissions(&copy_db, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(Store::open_at(&copy_db).is_err(), "read-only db with symlink -wal must be rejected by open_at");
        std::fs::set_permissions(&copy_db, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&copy_wal).unwrap();

        make_fifo(&copy_wal);
        let t_wal_fifo = std::time::Instant::now();
        assert!(Store::open_at(&copy_db).is_err(), "writable db with FIFO -wal must be rejected by open_at");
        std::fs::set_permissions(&copy_db, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(Store::open_at(&copy_db).is_err(), "read-only db with FIFO -wal must be rejected by open_at");
        assert!(t_wal_fifo.elapsed() < std::time::Duration::from_millis(200), "FIFO -wal check must not block");
        std::fs::set_permissions(&copy_db, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&copy_wal).unwrap();

        std::fs::create_dir_all(&copy_wal).unwrap();
        assert!(Store::open_at(&copy_db).is_err(), "writable db with directory -wal must be rejected by open_at");
        std::fs::set_permissions(&copy_db, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(Store::open_at(&copy_db).is_err(), "read-only db with directory -wal must be rejected by open_at");
        std::fs::set_permissions(&copy_db, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_dir(&copy_wal).unwrap();

        // Verify concurrent checkpoint / WAL removal mid-copy triggers recopy of the main db
        // rather than accepting the stale pre-checkpoint copy, and fails closed if churn persists.
        let race_dir = root.join("ckpt-race");
        std::fs::create_dir_all(&race_dir).unwrap();
        let race_db = race_dir.join("aca.db");
        let race_wal = wal_sidecar_path(&race_db);

        std::fs::write(&race_db, &pre_ckpt_db_bytes).unwrap();
        std::fs::write(&race_wal, &pre_ckpt_wal_bytes).unwrap();
        let mut attempts_seen = 0usize;
        let recovered = Store::open_readonly_snapshot_with_hook(&race_db, |attempt| {
            attempts_seen += 1;
            if attempt == 0 {
                // Simulate host finishing checkpoint + removing `-wal` right after `snap_db` copied the stale pre-checkpoint file.
                std::fs::write(&race_db, &post_ckpt_db_bytes).unwrap();
                std::fs::remove_file(&race_wal).unwrap();
            }
        })
        .expect("mid-copy WAL checkpoint/removal must retry and succeed on clean recopy");
        assert_eq!(attempts_seen, 2, "must discard stale first copy and retry once");
        assert!(recovered.is_readonly());
        assert_eq!(recovered.get("s2222222").unwrap().title, "only-in-wal");
        assert_eq!(recovered.group_visibility("ro-grp").unwrap(), Visibility::Private);
        drop(recovered);

        // Also verify mid-copy main-db metadata mutation (even while `-wal` remains absent) triggers retry,
        // and continuous churn across all retry attempts fails closed.
        let mut meta_attempts = 0usize;
        std::fs::write(&race_db, &pre_ckpt_db_bytes).unwrap();
        let recovered_meta = Store::open_readonly_snapshot_with_hook(&race_db, |attempt| {
            meta_attempts += 1;
            if attempt == 0 {
                // Advance past the kernel's coarse timestamp tick so in-place same-size page writes update mtime/ctime.
                std::thread::sleep(std::time::Duration::from_millis(15));
                std::fs::write(&race_db, &post_ckpt_db_bytes).unwrap();
            }
        })
        .expect("mid-copy main-db metadata change must retry and succeed");
        assert_eq!(meta_attempts, 2);
        assert_eq!(recovered_meta.get("s2222222").unwrap().title, "only-in-wal");
        drop(recovered_meta);

        let mut churn_attempts = 0usize;
        let churn_res = Store::open_readonly_snapshot_with_hook(&race_db, |attempt| {
            churn_attempts += 1;
            if attempt % 2 == 0 {
                std::fs::write(&race_wal, &pre_ckpt_wal_bytes).unwrap();
            } else {
                let _ = std::fs::remove_file(&race_wal);
            }
        });
        assert!(churn_res.is_err(), "exhausted snapshot retries under continuous churn must fail closed");
        assert_eq!(churn_attempts, 3);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn readonly_snapshot_of_an_older_registry_migrates_only_the_private_copy() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("aca-ro-migrate-test-{}", paths::short_id()));
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db_path = data.join("aca.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&historical(6)).unwrap();
        conn.execute_batch(
            "alter table groups add column rex_session text not null default '';
             insert into groups(path, rex_session) values('team', 'keep');
             insert into sessions(id, title, group_path, tool, dir, created_at)
               values('old11111', 'legacy-row', 'team', 'claude', '/work', 1);",
        )
        .unwrap();
        drop(conn);

        let before_bytes = std::fs::read(&db_path).unwrap();
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o555)).unwrap();

        let snap_path;
        {
            let ro = Store::open_at(&db_path).expect("older read-only registry should migrate in private snapshot");
            assert!(ro.is_readonly());
            snap_path = ro._snapshot_dir.as_ref().expect("snapshot dir guard present").0.clone();
            assert_eq!(ro.conn.query_row("pragma user_version", [], |row| row.get::<_, i64>(0)).unwrap(), VERSION);
            let loaded = ro.get("old11111").unwrap();
            assert_eq!((loaded.title.as_str(), loaded.group.as_str(), loaded.history), ("legacy-row", "team", 0));
            assert_eq!(ro.group_mounts("team").unwrap(), GroupMounts::default());
            assert!(!ro.is_v1_forbidden("old11111").unwrap());
            assert!(ro.conn.table_exists(None, "group_restores").unwrap());
            assert!(ro.forbid_v1("old11111").is_err());
            assert!(ro.set_history("old11111", 9).is_err());
        }
        assert!(!snap_path.exists());

        // Original on-disk file and directory must remain byte-for-byte untouched at version 6.
        let entries: Vec<_> = std::fs::read_dir(&data).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(entries, [std::ffi::OsString::from("aca.db")]);
        assert_eq!(std::fs::read(&db_path).unwrap(), before_bytes);

        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let orig = Connection::open(&db_path).unwrap();
        assert_eq!(orig.query_row("pragma user_version", [], |row| row.get::<_, i64>(0)).unwrap(), 6);
        assert!(!orig.column_exists(None, "sessions", "history_at").unwrap());
        assert!(!orig.column_exists(None, "groups", "mounts").unwrap());
        drop(orig);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn peer_acl_legacy_pair_bindings_reads_empty_on_readonly_and_backfills_on_rebind() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("aca-peer-acl-leg-{}", paths::short_id()));
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db_path = data.join("aca.db");

        {
            let st = Store::open_at(&db_path).unwrap();
            st.insert(&s("leg_a", "a", "g_leg")).unwrap();
            st.insert(&s("leg_b", "b", "g_leg")).unwrap();
            // Create a legacy v8 `pair_bindings` table WITHOUT `binding_id`.
            st.conn
                .execute_batch(
                    "create table pair_bindings(
                       session_a text not null unique,
                       session_b text not null unique,
                       max_rounds integer not null check(max_rounds >= 1),
                       created_at integer not null,
                       updated_at integer not null,
                       check(session_a <> session_b)
                     );
                     insert into pair_bindings(session_a, session_b, max_rounds, created_at, updated_at)
                     values('leg_a', 'leg_b', 3, 1700000000, 1700000000);",
                )
                .unwrap();
            let _: (i64, i64, i64) =
                st.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        }

        // Open as read-only snapshot (`PRAGMA query_only = ON`) without mutating schema.
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o555)).unwrap();
        {
            let ro = Store::open_at(&db_path).unwrap();
            assert!(ro.is_readonly());
            let pair = ro.pair_for("leg_a").unwrap().expect("legacy pair readable");
            assert_eq!((pair.session_a.as_str(), pair.session_b.as_str(), pair.max_rounds), ("leg_a", "leg_b", 3));
            assert_eq!(pair.binding_id, "", "missing binding_id column must read as empty string on read-only db");
            let listed = ro.list_pairs().unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].binding_id, "");
        }

        // Restore write perms, re-bind same pair -> adds `binding_id` TEXT column and backfills 32-hex value.
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let rw = Store::open_at(&db_path).unwrap();
        let backfilled = rw.bind_pair("leg_a", "leg_b", 5).unwrap();
        assert_eq!(backfilled.binding_id.len(), 32, "expected 32-hex binding_id: {:?}", backfilled.binding_id);
        assert!(backfilled.binding_id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        // SQLite column type must be `text`, never raw `blob`.
        let col_type: String = rw
            .conn
            .query_row("select typeof(binding_id) from pair_bindings where session_a = 'leg_a'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(col_type, "text");
        // Re-binding the same pair with non-empty binding_id preserves the existing generation.
        let kept = rw.bind_pair("leg_a", "leg_b", 7).unwrap();
        assert_eq!(kept.binding_id, backfilled.binding_id);
        assert_eq!(kept.max_rounds, 7);
        // JSON serialization omits `binding_id` so bind/list JSON stays byte-for-byte compatible.
        let json = serde_json::to_value(&kept).unwrap();
        assert!(json.get("binding_id").is_none(), "PairBinding JSON must omit binding_id: {json}");
        assert_eq!(rw.conn.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap(), VERSION);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn peer_acl_concurrent_add_column_on_pair_bindings_succeeds() {
        use std::sync::{Arc, Barrier};

        let root = std::env::temp_dir().join(format!("aca-peer-acl-conc-{}", paths::short_id()));
        std::fs::create_dir_all(&root).unwrap();
        let db_path = root.join("aca.db");
        {
            let st = Store::open_at(&db_path).unwrap();
            for id in ["cc_a1", "cc_b1", "cc_a2", "cc_b2", "cc_a3", "cc_b3", "cc_a4", "cc_b4"] {
                st.insert(&s(id, id, "g_cc")).unwrap();
            }
            st.conn
                .execute_batch(
                    "create table pair_bindings(
                       session_a text not null unique,
                       session_b text not null unique,
                       max_rounds integer not null check(max_rounds >= 1),
                       created_at integer not null,
                       updated_at integer not null,
                       check(session_a <> session_b)
                     );",
                )
                .unwrap();
        }

        let pairs = [("cc_a1", "cc_b1"), ("cc_a2", "cc_b2"), ("cc_a3", "cc_b3"), ("cc_a4", "cc_b4")];
        let barrier = Arc::new(Barrier::new(pairs.len()));
        let mut handles = Vec::new();
        for (a, b) in pairs {
            let p = db_path.clone();
            let bar = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let st = Store::open_at(&p).unwrap();
                bar.wait();
                st.bind_pair(a, b, 3)
            }));
        }
        let mut ids = std::collections::HashSet::new();
        for h in handles {
            let binding = h.join().unwrap().expect("concurrent bind_pair must not fail on add column");
            assert_eq!(binding.binding_id.len(), 32);
            assert!(ids.insert(binding.binding_id));
        }
        assert_eq!(ids.len(), pairs.len());

        let _ = std::fs::remove_dir_all(&root);
    }
}
