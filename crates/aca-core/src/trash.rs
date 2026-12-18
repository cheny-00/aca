//! Legacy UI deletion records. Standalone session entries migrate to History without expiring anything.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths::{self, Res};
use crate::store::{GroupMounts, Note, Store};
use crate::tr;

/// How long deleted ones are kept (seconds)
pub const KEEP: u64 = 24 * 3600;

/// The profile registered sessions go by in the trash (and in the interface's list)
pub const REGISTERED: &str = "default";

/// One deletion
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Item {
    /// This entry's key
    pub id: String,
    /// When it was deleted (seconds)
    pub at: u64,
    pub profile: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
    /// Which group was deleted; empty = a session was deleted
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// Groups deleted with it (itself and its subgroups), recreated as they were
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<GroupRec>,
    /// Sessions deleted with it
    #[serde(default)]
    pub sessions: Vec<Gone>,
    /// The entry is a note deleted on its own. Read from the registry each time, never written to the file
    #[serde(skip)]
    pub note: Option<GoneNote>,
}

/// A note deleted on its own
#[derive(Clone, Debug, PartialEq)]
pub struct GoneNote {
    pub id: String,
    /// Its first line
    pub name: String,
    /// Whose notebook it was in
    pub group: String,
}

/// A deleted group as it was in the registry
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupRec {
    pub path: String,
    /// Order in the registry
    pub order: i64,
    #[serde(default)]
    pub mounts: GroupMounts,
    /// Default directory
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dir: String,
    /// Which workspace it's in (the interface's, see its spaces.rs)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<char>,
    /// The one note it had, in entries made before groups had notebooks (brought back, it becomes a note in the notebook). Since
    /// then a group's notes stay in the registry, deleted along with the entry (see `Store::notes_bin_group`)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// One deleted session
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Gone {
    pub id: String,
    pub title: String,
    /// Which group it was in (empty = none)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// Already archived before the delete: stays archived when restored
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
}

/// The key a note in a group's notebook goes by (the interface's notes.rs keys its notes the same way)
pub fn note_key(id: &str) -> String {
    format!("note:{id}")
}

/// A title cut for messages: 16 characters, … when longer
fn short(s: &str) -> String {
    let mut out: String = s.chars().take(16).collect();
    if s.chars().count() > 16 {
        out.push('…');
    }
    out
}

/// What to call several sessions together: one is "<title>", several are "<first>" and n-1 more. In Chinese no space goes
/// before it (「已删除{}」 (deleted {}))
pub fn named(first: &str, n: usize) -> String {
    let more = n.saturating_sub(1);
    match n {
        0 | 1 => tr!("「{}」", "“{}”", short(first)),
        _ => tr!("「{}」等 {n} 个", "“{}” and {more} more", short(first)),
    }
}

impl Item {
    /// The entry for deleting one session
    pub fn session(profile: &str, s: Gone) -> Item {
        Item::sessions(profile, vec![s])
    }

    /// Several sessions deleted together: one entry, restored together
    pub fn sessions(profile: &str, v: Vec<Gone>) -> Item {
        Item { id: new_id(), at: paths::now(), profile: profile.into(), sessions: v, ..Item::default() }
    }

    /// The entry for a note deleted on its own, as the registry has it: its key is the note's ([`note_key`]), so it's the
    /// same entry every time it's read
    pub fn note(n: &Note) -> Item {
        Item {
            id: note_key(&n.id),
            at: n.gone,
            profile: REGISTERED.into(),
            note: Some(GoneNote { id: n.id.clone(), name: n.name().to_string(), group: n.group.clone() }),
            ..Item::default()
        }
    }

    /// What the trash page and messages call it: a group by its name, a session by its title, a note by its first line
    pub fn label(&self) -> &str {
        match (&self.note, self.sessions.first()) {
            (Some(n), _) => &n.name,
            (None, Some(s)) if self.group.is_empty() => &s.title,
            _ => &self.group,
        }
    }

    /// What messages call it: a session is "<title>" (long ones cut), several deleted together are "<first>" and n-1 more, a
    /// group is "group <name>", a note is "note <its first line>". No leading space (as in 「已恢复{}」 (restored …))
    pub fn name(&self) -> String {
        if let Some(n) = &self.note {
            tr!("笔记{}", "note {}", named(&n.name, 1))
        } else if self.group.is_empty() {
            named(self.label(), self.sessions.len())
        } else {
            let short: String = self.group.chars().take(16).collect();
            let more = if self.group.chars().count() > 16 { "…" } else { "" };
            tr!("分组 {short}{more}", "group {short}{more}")
        }
    }

    /// How many get unarchived on restore (ones already archived before the delete don't count)
    pub fn taken(&self) -> usize {
        self.sessions.iter().filter(|s| !s.archived).count()
    }

    /// Kept long enough: due to be deleted for good
    pub fn expired(&self, now: u64) -> bool {
        !self.pending && self.at.saturating_add(KEEP) <= now
    }
    /// True when this trash entry's group, subgroups, note, and sessions are all visible under `policy`.
    fn visible_with(&self, actor: &crate::acl::Actor, policy: &crate::acl::GroupPolicy) -> bool {
        if actor.is_owner() {
            return true;
        }
        if !self.group.is_empty() && !policy.can_see_group(actor, &self.group) {
            return false;
        }
        if let Some(n) = &self.note
            && !policy.can_see_group(actor, &n.group)
        {
            return false;
        }
        if self.groups.iter().any(|g| !policy.can_see_group(actor, &g.path)) {
            return false;
        }
        self.sessions.iter().all(|s| policy.can_see_session(actor, &s.group))
    }

    /// True when this trash entry's group, subgroups, note, and sessions are all visible to `store`'s viewer.
    pub fn visible_to(&self, store: &Store) -> crate::paths::Res<bool> {
        let policy = store.visibility_policy()?;
        Ok(self.visible_with(store.actor(), &policy))
    }
}

/// An entry's key: the time + a few random characters
pub fn new_id() -> String {
    format!("{}-{}", paths::now_ms(), paths::short_id())
}

#[derive(Clone, Default)]
pub struct Trash {
    /// None = in memory only (unit tests, --snapshot)
    path: Option<PathBuf>,
    /// Every entry as last read, expired ones too: read it through the methods below; changes go through [`Trash::add`] /
    /// [`Trash::forget`], which reread the file first
    pub items: Vec<Item>,
}

impl Trash {
    pub fn default_path() -> Option<PathBuf> {
        Some(paths::state_dir().join("ui").join("deleted"))
    }

    pub fn open(path: Option<PathBuf>) -> Self {
        let mut t = Trash { path, items: vec![] };
        t.reload();
        t
    }

    /// Cut loose from the file once read; later changes stay in memory only
    pub fn detached(mut self) -> Self {
        self.path = None;
        self
    }

    pub fn reload(&mut self) {
        if self.path.is_none() || self.read(false).is_err() || !self.items.iter().any(|i| i.pending) {
            return;
        }
        // A live deletion holds the lock through the archive. Never offer its unfinished snapshot for restore.
        if self.path == Self::default_path() && Store::open().and_then(|st| self.reconcile(&st)).is_err() {
            self.items.retain(|i| !i.pending);
        }
    }

    fn read(&mut self, strict: bool) -> io::Result<()> {
        let Some(p) = &self.path else { return Ok(()) };
        let text = match std::fs::read_to_string(p) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut items = vec![];
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str(line) {
                Ok(item) => items.push(item),
                Err(e) if strict => return Err(io::Error::new(io::ErrorKind::InvalidData, e)),
                Err(_) => {}
            }
        }
        self.items = items;
        Ok(())
    }

    fn lock_and_read(&mut self, wait: bool) -> io::Result<Option<File>> {
        let Some(p) = &self.path else { return Ok(None) };
        std::fs::create_dir_all(p.parent().unwrap())?;
        let file = OpenOptions::new().create(true).append(true).mode(0o600).open(p.with_extension("lock"))?;
        if wait {
            file.lock()?;
        } else {
            file.try_lock().map_err(io::Error::other)?;
        }
        self.read(true)?;
        Ok(Some(file))
    }

    fn save(&self) -> io::Result<()> {
        let Some(p) = &self.path else { return Ok(()) };
        let tmp = p.with_extension(format!("{}.tmp", paths::uuid4()));
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        let mut write = || -> io::Result<()> {
            for item in &self.items {
                serde_json::to_writer(&mut file, item)?;
                file.write_all(b"\n")?;
            }
            file.sync_all()?;
            std::fs::rename(&tmp, p)?;
            File::open(p.parent().unwrap())?.sync_all()
        };
        let result = write();
        if result.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        result
    }

    /// Take the snapshot under the same lock as both writes. A second interface must not archive a stale subtree.
    pub fn delete_group(
        &mut self,
        store: &Store,
        profile: &str,
        group: &str,
        space: impl Fn(&str) -> Option<char>,
        archive: impl FnOnce(&[Gone]) -> Res<()>,
    ) -> Res<Option<Item>> {
        let io = |e: io::Error| tr!("无法保存回收站：{e}", "can't save trash: {e}");
        let _lock = self.lock_and_read(true).map_err(io)?;
        let snapshot = store.group_snapshot(group)?;
        if snapshot.first().is_none_or(|(g, _)| g.path != group) {
            return Ok(None);
        }
        let mut expected = Vec::with_capacity(snapshot.len());
        let groups = snapshot
            .into_iter()
            .map(|(g, raw)| {
                expected.push((g.path.clone(), raw));
                GroupRec { space: space(&g.path), path: g.path, order: g.order, dir: g.dir, mounts: g.mounts, note: String::new() }
            })
            .collect();
        let sessions = store
            .sessions(true)?
            .into_iter()
            .filter(|s| s.group == group || s.group.strip_prefix(group).is_some_and(|rest| rest.starts_with('/')))
            .map(|s| Gone {
                title: crate::status::title(&s, &crate::runtime::load(&s.id)),
                id: s.id,
                group: s.group,
                archived: s.archived != 0,
            })
            .collect();
        let item = Item { group: group.into(), groups, pending: true, op_id: Some(paths::uuid4()), ..Item::sessions(profile, sessions) };
        self.items.push(item);
        self.save().map_err(io)?;
        let item = self.items.last().unwrap();
        archive(&item.sessions)?;
        store
            .group_drop_checked_with_notes(group, &expected, &item.id)
            .map_err(|e| tr!("{e}，快照在回收站待恢复", "{e}, snapshot pending in trash"))?;
        self.commit_pending().map(Some)
    }

    /// Called only under the deletion lock, immediately after the checked drop.
    fn commit_pending(&mut self) -> Res<Item> {
        let item = self.items.last_mut().unwrap();
        item.pending = false;
        let saved = item.clone();
        self.save().map_err(|e| tr!("分组已删除，回收站快照待对账：{e}", "group deleted, trash snapshot needs reconciliation: {e}"))?;
        Ok(saved)
    }

    /// Only a vanished group confirms the drop. Otherwise keep the snapshot for manual recovery, but never
    /// treat live sessions or previously archived sessions in the surviving group as victims of this attempt.
    pub fn reconcile(&mut self, store: &Store) -> Res<()> {
        let io = |e: io::Error| tr!("无法核对回收站：{e}", "can't reconcile trash: {e}");
        let _lock = self.lock_and_read(false).map_err(io)?;
        let groups = store.groups()?;
        let sessions = store.sessions(true)?;
        let mut changed = false;
        for item in self.items.iter_mut().filter(|i| i.pending && !i.group.is_empty()) {
            if !groups.iter().any(|g| g.path == item.group) {
                item.pending = false;
                item.at = paths::now();
                changed = true;
            } else {
                let before = item.sessions.len();
                item.sessions.retain(|s| !s.archived && sessions.iter().any(|r| r.id == s.id && r.archived != 0));
                changed |= before != item.sessions.len();
            }
        }
        if changed {
            self.save().map_err(io)?;
        }
        Ok(())
    }

    /// This session is in the trash
    pub fn has(&self, profile: &str, id: &str) -> bool {
        self.items.iter().any(|i| i.profile == profile && i.sessions.iter().any(|s| s.id == id))
    }

    /// Ids of all sessions in the trash
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.items.iter().flat_map(|i| i.sessions.iter().map(|s| s.id.as_str()))
    }

    pub fn get(&self, id: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    /// Ones not expired yet, most recently deleted first
    pub fn items(&self, now: u64) -> Vec<Item> {
        let mut v: Vec<Item> = self.items.iter().filter(|i| !i.expired(now)).cloned().collect();
        v.sort_by_key(|i| std::cmp::Reverse(i.at));
        v
    }

    /// Some have expired and are due to be deleted for good
    pub fn due(&self, now: u64) -> bool {
        self.items.iter().any(|i| i.expired(now))
    }

    pub fn add(&mut self, item: Item) -> std::io::Result<()> {
        let _lock = self.lock_and_read(true)?;
        // Older UI callers acknowledge group deletions with add() after the worker has already committed them.
        if item.op_id.is_some() && !item.pending {
            return Ok(());
        }
        self.items.retain(|i| i.id != item.id);
        self.items.push(item);
        self.save()
    }

    /// Restored / deleted for good
    pub fn forget(&mut self, id: &str) -> std::io::Result<()> {
        let _lock = self.lock_and_read(true)?;
        self.items.retain(|i| i.id != id);
        self.save()
    }

    /// Keeps only trash entries whose groups, notes, and sessions are visible to `store`'s viewer.
    pub fn retain_visible(&mut self, store: &Store) -> crate::paths::Res<()> {
        let policy = store.visibility_policy()?;
        if store.is_owner() {
            return Ok(());
        }
        let actor = store.actor();
        self.items.retain(|item| item.visible_with(actor, &policy));
        Ok(())
    }

    /// Take the expired ones out of the file
    pub fn take_due(&mut self, now: u64) -> std::io::Result<Vec<Item>> {
        let _lock = self.lock_and_read(true)?;
        let (due, keep): (Vec<Item>, Vec<Item>) = std::mem::take(&mut self.items).into_iter().partition(|i| i.expired(now));
        self.items = keep;
        if !due.is_empty() {
            self.save()?;
        }
        Ok(due)
    }
}

/// Delete for good, right now, the sessions in this entry that are still archived, and the notes deleted along with it. An
/// entry that is a note: that note, if it's still deleted (one brought back meanwhile is wanted again, so it stays).
/// Returns how many sessions were deleted
pub fn drop_now(store: &Store, item: &Item) -> usize {
    if let Some(n) = &item.note {
        if store.notes_gone().is_ok_and(|v| v.iter().any(|x| x.id == n.id)) {
            let _ = store.note_remove(&n.id);
        }
        return 0;
    }
    let _ = store.notes_drop_with(&item.id);
    let still = |id: &str| store.get(id).is_ok_and(|s| s.id == id && s.archived > 0);
    let removed = item.sessions.iter().filter(|s| still(&s.id) && crate::session::remove(store, &s.id).is_ok()).count();
    let paths: Vec<String> = item.groups.iter().map(|g| g.path.clone()).collect();
    let _ = store.prune_orphan_visibility(&paths);
    removed
}

/// Kept for older UI callers. Sessions and notes never expire automatically.
pub fn purge() {}

pub fn migrate_legacy_deleted(store: &Store) -> paths::Res<usize> {
    let ui = paths::state_dir().join("ui");
    migrate_legacy_deleted_in(store, &ui.join("deleted"), &ui.join("trash"))
}

pub fn migrate_legacy_deleted_in(store: &Store, deleted: &Path, legacy_trash: &Path) -> paths::Res<usize> {
    if !store.is_owner() {
        return Ok(0);
    }
    let mut moved = 0;
    for path in [deleted, legacy_trash] {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.to_string()),
        };
        let backup = path.with_extension("migrated");
        if backup.try_exists().map_err(|e| e.to_string())? {
            return Err(tr!("迁移备份已存在:{}", "migration backup already exists: {}", backup.display()));
        }
        let mut migrate = |id: &str| -> paths::Res<()> {
            store.edit(|| {
                if let Some(s) = store.raw_get_exact(id)?
                    && s.archived > 0
                    && store.migrate_archived_to_history(id, s.archived)?
                {
                    moved += 1;
                }
                Ok(())
            })
        };
        for line in text.lines() {
            if path == deleted {
                if let Ok(item) = serde_json::from_str::<Item>(line)
                    && item.profile == REGISTERED
                    && item.group.is_empty()
                    && item.groups.is_empty()
                {
                    for s in item.sessions {
                        migrate(&s.id)?;
                    }
                }
            } else {
                let mut fields = line.split('\t');
                if let (Some(_), Some(REGISTERED), Some(id), None) =
                    (fields.next().and_then(|s| s.parse::<u32>().ok()), fields.next(), fields.next(), fields.next())
                {
                    migrate(id)?;
                }
            }
        }
        std::fs::rename(path, backup).map_err(|e| e.to_string())?;
    }
    Ok(moved)
}

/// The old version's trash: entries whose interface has exited (pid 0 / process gone) and that are still archived move into
/// the trash, kept for 1 day from now
pub fn legacy(old: &Path, bin: &mut Trash, store: &Store, alive: impl Fn(u32) -> bool) -> std::io::Result<()> {
    let Ok(text) = std::fs::read_to_string(old) else { return Ok(()) };
    let mut keep = String::new();
    let mut moved = vec![];
    for l in text.lines() {
        let mut f = l.split('\t');
        let (Some(pid), Some(profile), Some(id)) = (f.next().and_then(|p| p.parse::<u32>().ok()), f.next(), f.next()) else { continue };
        if pid != 0 && alive(pid) {
            keep.push_str(l);
            keep.push('\n');
        } else if let Ok(s) = store.get(id)
            && s.id == id
            && s.archived > 0
        {
            let title = crate::status::title(&s, &crate::runtime::load(&s.id));
            moved.push(Item::session(profile, Gone { id: s.id, title, group: s.group, archived: false }));
        }
    }
    for i in moved {
        bin.add(i)?;
    }
    if keep != text {
        paths::write_atomic(old, &keep)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acl::{Actor, Visibility};
    use crate::store::Session;

    #[test]
    fn only_owner_migrates_still_archived_standalone_sessions_once() {
        let dir = std::env::temp_dir().join(format!("aca-deleted-{}", paths::short_id()));
        std::fs::create_dir(&dir).unwrap();
        let deleted = dir.join("deleted");
        let trash = dir.join("trash");
        let store = Store::memory();
        for (id, archived) in [("one", 12), ("two", 20), ("restored", 0), ("group", 8), ("other", 9)] {
            store.insert(&Session { id: id.into(), archived, conv: "keep".into(), ..Default::default() }).unwrap();
        }
        let json = r#"{"id":"a","at":9,"profile":"default","sessions":[{"id":"one","title":"title"}]}
{"id":"b","at":9,"profile":"default","group":"g","sessions":[{"id":"group","title":"group"}]}
malformed"#;
        let old = "0\tdefault\ttwo\n0\tdefault\tone\n0\tdefault\trestored\n0\tdefault\toth\n";
        std::fs::write(&deleted, json).unwrap();
        std::fs::write(&trash, old).unwrap();
        let migrate = |st: &Store| migrate_legacy_deleted_in(st, &deleted, &trash).unwrap();
        let store = store.with_actor(Actor::session("restored", ""));
        assert_eq!(migrate(&store), 0);
        assert!(deleted.exists() && trash.exists());
        let store = store.with_actor(Actor::Owner);
        assert_eq!(migrate(&store), 2);
        assert_eq!(migrate(&store), 0);
        assert_eq!(std::fs::read_to_string(dir.join("deleted.migrated")).unwrap(), json);
        assert_eq!(std::fs::read_to_string(dir.join("trash.migrated")).unwrap(), old);
        assert_eq!(store.get("one").unwrap().history, 12);
        assert_eq!(store.get("two").unwrap().history, 20);
        assert_eq!(store.get("two").unwrap().archived, 0);
        assert_eq!(store.get("one").unwrap().conv, "keep");
        assert_eq!(store.get("group").unwrap().archived, 8);
        assert_eq!(store.get("other").unwrap().archived, 9);
        assert_eq!(store.get("restored").unwrap().history, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    use std::os::unix::fs::PermissionsExt;

    fn fixture() -> Item {
        let old = r#"{"id":"entry","at":1,"profile":"default","group":"p","groups":[{"path":"p","order":1}]}"#;
        let mut item: Item = serde_json::from_str(old).unwrap();
        assert!(!item.pending && item.op_id.is_none());
        assert_eq!(item.groups[0].mounts, GroupMounts::default());
        item.groups[0].mounts.skills.insert("s".into());
        item
    }

    #[test]
    fn a_pending_snapshot_survives_expiry_and_reconciles_after_a_committed_drop() {
        let dir = std::env::temp_dir().join(format!("aca-trash-{}", paths::uuid4()));
        let path = dir.join("deleted");
        let mut bin = Trash::open(Some(path.clone()));
        let store = Store::memory();
        store.group_create("p", "").unwrap();
        store.group_bind_skill("p", "s").unwrap();
        let result = bin.delete_group(
            &store,
            "default",
            "p",
            |_| Some('a'),
            |_| {
                let saved: Item = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                assert!(saved.pending && saved.op_id.is_some() && !saved.expired(u64::MAX));
                assert!(saved.groups[0].mounts.skills.contains("s"));
                assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
                store.group_drop("p")?;
                Err("simulated interruption before commit".into())
            },
        );
        assert!(result.is_err());
        let item = &bin.items[0];
        let mut again = Trash::open(Some(path.clone()));
        assert!(again.take_due(u64::MAX).unwrap().is_empty());
        again.reconcile(&store).unwrap();
        let restored = again.get(&item.id).unwrap();
        assert!(!restored.pending && !restored.expired(paths::now()));
        assert_eq!(restored.op_id, item.op_id);
        assert_eq!(restored.groups, item.groups);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn v03_a1_retain_visible_hides_private_trash_entries() {
        let store = Store::memory();
        store.group_create("A", "").unwrap();
        store.group_create("B", "").unwrap();
        store.group_set_visibility("B", Visibility::Private).unwrap();
        store.insert(&Session { id: "a1".into(), group: "A".into(), tool: "shell".into(), ..Session::default() }).unwrap();
        store.insert(&Session { id: "b1".into(), group: "B".into(), tool: "shell".into(), ..Session::default() }).unwrap();

        let items = vec![
            Item::session(REGISTERED, Gone { id: "a1".into(), title: "pub".into(), group: "A".into(), archived: false }),
            Item::session(REGISTERED, Gone { id: "b1".into(), title: "priv".into(), group: "B".into(), archived: false }),
            Item { id: "g-priv".into(), at: 1, profile: REGISTERED.into(), group: "B".into(), ..Item::default() },
            Item::note(&Note { id: "n-priv".into(), group: "B".into(), text: "secret".into(), ..Note::default() }),
        ];

        let st_a = store.with_actor(Actor::session("a1", "A"));
        let mut t_a = Trash { path: None, items: items.clone() };
        t_a.retain_visible(&st_a).unwrap();
        assert_eq!(t_a.items.len(), 1);
        assert_eq!(t_a.items[0].sessions[0].id, "a1");

        let st_b = st_a.with_actor(Actor::session("b1", "B"));
        let mut t_b = Trash { path: None, items };
        t_b.retain_visible(&st_b).unwrap();
        assert_eq!(t_b.items.len(), 4);
    }

    #[test]
    fn a_successful_drop_commits_once_and_preserves_notes_while_pending() {
        let mut bin = Trash::default();
        let store = Store::memory();
        store.group_create("p/c", "").unwrap();
        store.group_bind_mcp("p/c", "x").unwrap();
        store.note_add("p/c", "remember", "").unwrap();
        let item = bin.delete_group(&store, "default", "p", |_| Some('a'), |_| Ok(())).unwrap().unwrap();
        assert!(!item.pending && item.op_id.is_some());
        assert_eq!(item.groups[1].space, Some('a'));
        assert!(item.groups[1].mounts.mcps.contains("x"));
        assert!(store.groups().unwrap().is_empty());
        assert!(bin.delete_group(&store, "default", "p", |_| None, |_| panic!()).unwrap().is_none());
        assert_eq!(bin.items.len(), 1);
        assert_eq!(store.notes_purge_except(paths::now(), &[&item.id]).unwrap(), 0);
        assert_eq!(store.notes_unbin_with(&item.id).unwrap(), 1);
    }

    #[test]
    fn partial_archives_keep_the_snapshot_and_only_offer_newly_archived_sessions() {
        let mut bin = Trash::default();
        let store = Store::memory();
        let mut item = fixture();
        for (id, archived, was) in [("live", 0, false), ("old", 10, true), ("taken", 11, false)] {
            store.insert(&crate::store::Session { id: id.into(), group: "p".into(), archived, ..Default::default() }).unwrap();
            item.sessions.push(Gone { id: id.into(), title: id.into(), group: "p".into(), archived: was });
        }
        item.pending = true;
        bin.add(item.clone()).unwrap();
        bin.reconcile(&store).unwrap();
        assert!(bin.take_due(u64::MAX).unwrap().is_empty());
        assert_eq!(bin.ids().collect::<Vec<_>>(), ["taken"]);
        assert_eq!(bin.items[0].groups, item.groups);
    }

    #[test]
    fn two_writers_keep_both_records_and_a_bad_line_blocks_overwrite() {
        let root = std::env::temp_dir().join(format!("aca-trash-{}", paths::uuid4()));
        let file = root.join("deleted");
        let barrier = std::sync::Barrier::new(2);
        let add = |id: &str| {
            let mut bin = Trash::open(Some(file.clone()));
            barrier.wait();
            bin.add(Item { id: id.into(), ..Default::default() }).unwrap();
        };
        std::thread::scope(|scope| {
            scope.spawn(|| add("first"));
            add("second");
        });
        let mut bin = Trash::open(Some(file.clone()));
        assert!(bin.get("first").is_some() && bin.get("second").is_some());
        std::fs::write(&file, "broken").unwrap();
        assert!(bin.forget("first").is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "broken");
        std::fs::remove_dir_all(root).unwrap();
    }
}
