//! Trash: deleted sessions, and deleted groups (with their subgroups and the sessions in them), stay here for 1 day; within
//! that they can be brought back (the interface's `b` page and `^Z`), and only after 1 day are they deleted for good. One
//! deletion is one entry: a group deleted with its sessions is also one entry, and they come back together. The interface's
//! trash.rs draws the page; what's kept, and deleting for good, are here.
//!
//! Delete = archive (the program and tmux session are stopped, the registration and conversation kept); a group's registration
//! is deleted and recorded here as it was; restore = recreate the groups as recorded and unarchive (the interface's
//! `Job::Restore`). Only the interface deletes into it (`d`, and `[idle] remove_after` while it's open).
//! Deleting for good is done in passing ([`purge`]) by the interface as it opens, while it's open (a look on every refresh)
//! and as it exits (aca has no resident process): it can only be late, never early. Only what's still archived is deleted
//! for good: a session unarchived with `aca unarchive` in the meantime is wanted again, so it stays.
//!
//! Stored in ~/.local/state/aca/ui/deleted, one entry per line (JSON). Like pins, it's reread on every refresh and before every
//! change, so an interface open on the phone and one on the desktop agree.
//! A note deleted on its own isn't in that file: it stays in the registry, marked deleted (`Store::note_bin`), and the
//! interface lists it from there, an entry like the others (see [`Item::note`]).
//! Older versions kept it in trash in the same directory (`<pid of the interface that deleted it>\t<profile>\t<session id>`,
//! deleted for good when the interface exited): entries whose interface has exited are moved over and kept for 1 day from the
//! move; those of an old interface still open are left to it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::paths;
use crate::store::{Note, Store};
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
        self.at + KEEP <= now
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
        let Some(p) = &self.path else { return };
        self.items = std::fs::read_to_string(p).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    }

    fn save(&self) -> std::io::Result<()> {
        let Some(p) = &self.path else { return Ok(()) };
        let text: String = self.items.iter().filter_map(|i| serde_json::to_string(i).ok()).map(|l| l + "\n").collect();
        paths::write_atomic(p, &text)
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
        self.reload();
        self.items.retain(|i| i.id != item.id);
        self.items.push(item);
        self.save()
    }

    /// Restored / deleted for good
    pub fn forget(&mut self, id: &str) -> std::io::Result<()> {
        self.reload();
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
        self.reload();
        let (due, keep): (Vec<Item>, Vec<Item>) = std::mem::take(&mut self.items).into_iter().partition(|i| i.expired(now));
        self.items = keep;
        if !due.is_empty() {
            self.save()?;
        }
        Ok(due)
    }
}

/// The process with that pid is still around (tries sending signal 0)
fn alive(pid: u32) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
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

/// Delete expired ones for good (first moving over what the old version recorded)
pub fn purge() {
    let Ok(store) = Store::open() else { return };
    let mut bin = Trash::open(Trash::default_path());
    let _ = legacy(&paths::state_dir().join("ui").join("trash"), &mut bin, &store, alive);
    let now = paths::now();
    // Deleted notes are kept as long (in the registry): the ones deleted on their own, and any whose entry is no longer here
    let _ = store.notes_purge(now.saturating_sub(KEEP));
    let Ok(due) = bin.take_due(now) else { return };
    for i in due {
        drop_now(&store, &i);
    }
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
}
