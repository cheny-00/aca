//! Creating a group: `^N`, type a name, ⏎ creates it (`Act::Create`); its title is in the list right away, then you pick a
//! directory to open a session; Esc midway still keeps the group.
//! Deleting a group: on a group (its title in the list / its rail row / an empty group) press `d`; the confirm box says what goes with it;
//! `y` deletes (`Act::Delete`).
//! Editing a group: on a group press `r`: rename first (a parent may be included: `fun/aca`), then change the default directory
//! (`Act::Edit`, see `rename_all`).
//!
//! Deleting a group moves only its Main sessions to History. The registry edit moves every registration up
//! together and tags the group's notes with a unique undo key. Visibility boundaries stay in place.

use std::collections::HashMap;

use aca_core::paths::Res;
use aca_core::session::{self, HistoryMode};
use aca_core::store::Store;
use aca_core::{t, tr};

use crate::ops::{self, Outcome};

/// A group in the registry
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub profile: String,
    /// The group path (`parent/name`)
    pub path: String,
    /// Sessions directly in this group, separated by lifecycle state.
    pub main: usize,
    pub history: usize,
    pub archived: Vec<String>,
}

/// g is top itself or under it
pub fn within(g: &str, top: &str) -> bool {
    g == top || g.strip_prefix(top).is_some_and(|r| r.starts_with('/'))
}

/// What group g is called after a rename (from → to): changed only if it's from itself or under it; otherwise None
pub fn renamed(g: &str, from: &str, to: &str) -> Option<String> {
    within(g, from).then(|| format!("{to}{}", &g[from.len()..]))
}

/// Change a group's path (`aca group rename`, `r` on a group): the groups and sessions in the registry, along with the places
/// the interface remembers group names (groups recorded in workspaces, the group being viewed and the folded ones in the view,
/// notes). Returns how many sessions moved
pub fn rename_all(store: &Store, from: &str, to: &str) -> Res<usize> {
    let n = store.group_rename(from, to)?;
    // Where the backend holds groups (Rex / Tern sessions), they take the new names; not doing so isn't a failure of the rename
    let _ = aca_core::session::groups_renamed(store, from, to);
    // The interface's records not updating isn't a failure: at worst this group goes back to the default workspace, folded ones
    // unfold, notes stay under the old name
    let _ = crate::spaces::Spaces::open(crate::spaces::Spaces::default_path()).rename_group(crate::data::REGISTERED, from, to);
    let _ = crate::notes::Notes::open(crate::notes::Notes::default_path()).rename_group(from, to);
    if let Some(p) = aca_records::paths::state_file("view") {
        let mut v = crate::state::View::load(&p);
        if v.rename_group(from, to) {
            let _ = v.save(&p);
        }
    }
    Ok(n)
}

/// The scratch group: where sessions that belong to no project go. It's whichever group works in `dir` (`[scratch] dir`), under
/// whatever name it has. `groups`: every group with its default directory. None = the setting is empty, or no group works there
pub fn scratch_in(groups: &[(String, String)], dir: &str) -> Option<String> {
    if dir.is_empty() {
        return None;
    }
    let real = aca_core::paths::real(dir);
    groups.iter().find(|(_, d)| !d.is_empty() && aca_core::paths::real(d) == real).map(|(g, _)| g.clone())
}

/// The scratch group as the registry and config.toml have it now (the command line asks before removing a group)
pub fn scratch(store: &Store) -> Option<String> {
    let groups: Vec<(String, String)> = store.groups().ok()?.into_iter().map(|g| (g.path, g.default_path)).collect();
    scratch_in(&groups, &crate::config::scratch_dir())
}

/// Make sure the scratch directory has its group: the directory is made if it's missing, and when no group works in it one is
/// created that does. It's named 随手问 (scratch), unless a group of that name already works somewhere else: then after the
/// directory, as `aca group add` names one. Returns the group
pub fn ensure_scratch(store: &Store, dir: &str) -> Res<String> {
    let groups: Vec<(String, String)> = store.groups()?.into_iter().map(|g| (g.path, g.default_path)).collect();
    if let Some(g) = scratch_in(&groups, dir) {
        return Ok(g);
    }
    std::fs::create_dir_all(dir).map_err(|e| tr!("无法创建目录 {}:{e}", "can't make directory {}: {e}", aca_records::words::tilde(dir)))?;
    let real = aca_core::paths::real(dir);
    let name = t!("随手问", "scratch");
    match groups.iter().find(|(g, _)| g.eq_ignore_ascii_case(name)) {
        Some((_, d)) if !d.is_empty() => Ok(store.group_claim(&real)?.0),
        there => {
            let name = there.map_or(name, |(g, _)| g.as_str());
            store.group_create_in(name, &real)?;
            Ok(name.to_string())
        }
    }
}

/// What to do
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    /// The name typed at `^N`: create this group (left alone if it exists)
    Create { group: String },
    /// Delete this subtree and move its registrations to the parent.
    Delete { profile: String, group: String },
    /// `r` on a group: group becomes to (the same = no rename); dir: the default directory (old, new), empty = none; None = unchanged
    Edit { profile: String, group: String, to: String, dir: Option<(String, String)> },
    /// `I` on a group: toggle visibility between `share` and `private` (owner-only, see `aca-core::acl`)
    Visibility { group: String, visibility: aca_core::acl::Visibility },
}

impl Act {
    /// Shown in the bottom bar while running
    pub fn doing(&self) -> String {
        match self {
            Act::Create { group } => tr!("正在创建分组 {group}…", "creating group {group}…"),
            Act::Delete { group, .. } => tr!("正在删除分组 {group}…", "deleting group {group}…"),
            Act::Edit { group, .. } => tr!("正在修改分组 {group}…", "changing group {group}…"),
            Act::Visibility { group, .. } => tr!("正在修改分组 {group} 可见性…", "changing visibility of group {group}…"),
        }
    }

    /// Whether this group gets deleted (itself and its subgroups)
    pub fn covers(&self, profile: &str, group: &str) -> bool {
        match self {
            Act::Delete { profile: p, group: top, .. } => p == profile && within(group, top),
            Act::Create { .. } | Act::Edit { .. } | Act::Visibility { .. } => false,
        }
    }

    /// An edit to a group, done in reverse (^Z)
    pub fn undo(&self) -> Option<Act> {
        match self {
            Act::Create { .. } | Act::Delete { .. } => None,
            Act::Edit { profile, group, to, dir } => Some(Act::Edit {
                profile: profile.clone(),
                group: to.clone(),
                to: group.clone(),
                dir: dir.as_ref().map(|(was, now)| (now.clone(), was.clone())),
            }),
            Act::Visibility { group, visibility } => Some(Act::Visibility {
                group: group.clone(),
                visibility: match visibility {
                    aca_core::acl::Visibility::Private => aca_core::acl::Visibility::Share,
                    aca_core::acl::Visibility::Share => aca_core::acl::Visibility::Private,
                },
            }),
        }
    }
}

/// What the run loop runs in the background (`Job::Group`)
pub fn job(a: &Act) -> Outcome {
    match a {
        Act::Delete { group, .. } => match Store::open_scoped().and_then(|store| delete(&store, group)) {
            Ok(snapshot) => {
                let n = snapshot.moved.len();
                let msg = tr!(
                    "已删除分组 {group}，{n} 个会话移入历史 · ^Z 撤销",
                    "deleted group {group}, moved {n} sessions to History · ^Z undoes"
                );
                Outcome::GroupDeleted { msg, snapshot: Box::new(snapshot) }
            }
            Err(e) => Outcome::Failed(tr!("删除分组失败:{e}", "deleting the group failed: {e}")),
        },
        Act::Edit { group, to, dir, .. } => edit(group, to, dir.as_ref().map(|d| d.1.as_str())),
        // Created: nothing more to say (the new-session box is open); not created: say so plainly
        Act::Create { group } => match Store::open_scoped().and_then(|s| s.group_create(group, "")) {
            Ok(()) => Outcome::Done(String::new()),
            Err(e) => Outcome::Failed(tr!("创建分组失败:{e}", "creating the group failed: {e}")),
        },
        Act::Visibility { group, visibility } => match Store::open_scoped().and_then(|s| s.group_set_visibility(group, *visibility)) {
            Ok(()) => {
                let label = match visibility {
                    aca_core::acl::Visibility::Private => t!("私有 (private)", "private"),
                    aca_core::acl::Visibility::Share => t!("共享 (share)", "share"),
                };
                Outcome::Done(tr!("分组 {group} 已设为{label}", "group {group} set to {label}"))
            }
            Err(e) => Outcome::Failed(tr!("修改可见性失败:{e}", "changing visibility failed: {e}")),
        },
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Deleted {
    pub group: String,
    pub undo_key: String,
    pub groups: Vec<aca_core::store::Group>,
    #[serde(default)]
    pub mounts: HashMap<String, aca_core::store::GroupMounts>,
    /// All registrations, including previously archived and historical ones: id, original group and position.
    pub sessions: Vec<(String, String, i64)>,
    /// Only transitions made by this operation: id and token.
    pub moved: Vec<(String, String)>,
    pub start: Vec<String>,
    pub spaces: Vec<(crate::spaces::Group, Option<char>)>,
}

fn parent(group: &str) -> &str {
    group.rsplit_once('/').map_or("", |(up, _)| up)
}

/// Sidebar requests run in separate processes. Only a random handle crosses the CLI boundary.
pub(crate) fn group_undo_path(key: &str) -> Res<std::path::PathBuf> {
    if key.len() != 36 || !key.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(t!("无效的分组撤销凭据", "invalid group undo token").into());
    }
    Ok(aca_core::paths::state_dir().join("ui/group-undo").join(key))
}

fn delete(store: &Store, group: &str) -> Res<Deleted> {
    store.can_remove_group_to(group)?;
    let subtree = || -> Res<Vec<_>> { Ok(store.groups()?.into_iter().filter(|g| within(&g.path, group)).collect()) };
    let members = || -> Res<Vec<_>> { Ok(store.sessions(true)?.into_iter().filter(|s| within(&s.group, group)).collect()) };
    let sessions = members()?;
    let bindings = store.group_snapshot(group)?;
    let mut snapshot = Deleted {
        group: group.into(),
        undo_key: aca_core::paths::uuid4(),
        groups: subtree()?,
        mounts: bindings.iter().map(|(g, _)| (g.path.clone(), g.mounts.clone())).collect(),
        sessions: sessions.iter().map(|s| (s.id.clone(), s.group.clone(), s.order)).collect(),
        ..Deleted::default()
    };
    if !snapshot.groups.iter().any(|g| g.path == group) {
        return Err(tr!("没有分组 {group}", "no group {group}"));
    }
    let undo = group_undo_path(&snapshot.undo_key)?;
    let cfg = aca_core::config::load();
    let result = (|| {
        for s in sessions.iter().filter(|s| s.archived == 0 && s.history == 0) {
            let session::ToHistoryOutcome::Moved { token, was_running, .. } =
                ops::move_to_history(store, &cfg, &s.id, HistoryMode::Manual)?
            else {
                return Err(tr!("{} 未移入历史", "{} wasn't moved to History", s.id));
            };
            if was_running {
                snapshot.start.push(s.id.clone());
            }
            snapshot.moved.push((s.id.clone(), token));
        }
        // Session locks precede SQLite transactions. Revalidate membership once the write lock is held.
        store.edit(|| {
            store.can_remove_group_to(group)?;
            let current = members()?;
            if store.group_snapshot(group)? != bindings
                || subtree()? != snapshot.groups
                || current.len() != sessions.len()
                || current.iter().any(|s| {
                    s.history == 0 && s.archived == 0
                        || !sessions.iter().any(|old| old.id == s.id && old.group == s.group && old.created == s.created)
                })
            {
                return Err(t!("分组已变化，请重试", "group changed, retry").into());
            }
            // Persist the checked snapshot before dropping any bindings. History never uses the expiring trash.
            if store.is_disk() {
                let text = serde_json::to_string(&(store.caller_id(), &snapshot)).map_err(|e| e.to_string())?;
                aca_core::paths::write_private(&undo, &text)
                    .map_err(|e| tr!("无法保存撤销凭据:{e}", "couldn't save undo token: {e}"))?;
            }
            for s in current {
                store.set_group(&s.id, parent(group))?;
            }
            store.notes_bin_group(group, &snapshot.undo_key)?;
            store.group_drop(group)?;
            Ok(())
        })
    })();
    if let Err(mut e) = result {
        if store.is_disk() {
            let _ = std::fs::remove_file(undo);
        }
        for (id, token) in &snapshot.moved {
            if let Err(problem) = session::from_history(store, id, Some(token)) {
                e += &tr!(" · {id} 恢复失败:{problem}", " · couldn't restore {id}: {problem}");
            } else if snapshot.start.contains(id)
                && let Err(problem) = crate::create::start(id)
            {
                e += &tr!(" · {id} 启动失败:{problem}", " · couldn't start {id}: {problem}");
            }
        }
        return Err(e);
    }
    session::notify_mount_change(session::MountChange::GroupChanged { group: group.into() });
    ops::refresh_cards(snapshot.moved.iter().map(|(id, _)| id.clone()).collect());
    Ok(snapshot)
}

pub fn restore(store: &Store, snapshot: &Deleted) -> Res<String> {
    let group = &snapshot.group;
    let specs: Vec<_> = snapshot.groups.iter().map(|g| aca_core::store::GroupRestoreSpec {
        path: g.path.clone(),
        order: g.order,
        dir: g.default_path.clone(),
        mounts: snapshot.mounts.get(&g.path).cloned().unwrap_or_default(),
    }).collect();
    let conflicts = store.edit(|| {
        let report = store.group_restore_atomic(&snapshot.undo_key, &specs)?;
        for (id, path, order) in &snapshot.sessions {
            let current = store.get(id)?;
            if current.id == *id && current.group == *path && !report.conflicts.contains(path) {
                continue;
            }
            if current.id != *id || current.group != parent(group) {
                return Err(tr!("{id} 的分组已变化", "group changed for {id}"));
            }
            store.set_group(id, path)?;
            store.set_order(id, *order)?;
        }
        store.notes_unbin_with(&snapshot.undo_key)?;
        Ok(report.conflicts)
    })?;
    session::notify_mount_change(session::MountChange::GroupChanged { group: group.into() });
    let mut msg = tr!("已恢复分组 {group}", "restored group {group}");
    if !conflicts.is_empty() {
        let names = conflicts.join(", ");
        msg += &tr!(" · 同名分组已存在，保留现有挂载：{names}", " · kept current mounts of recreated groups: {names}");
    }
    for (id, token) in &snapshot.moved {
        if !aca_core::runtime::try_load(id).is_ok_and(|r| r.history_token == *token) {
            msg += &tr!(" · {id} 历史记录已变更或不可读", " · History changed or unreadable for {id}");
            continue;
        }
        if let Err(e) = session::from_history(store, id, Some(token)) {
            msg += &tr!(" · {id} 未恢复:{e}", " · {id} wasn't restored: {e}");
            continue;
        }
        if let Some(g) = snapshot.groups.iter().find(|g| g.router == *id)
            && !conflicts.contains(&g.path)
            && let Err(e) = store.group_set_router(&g.path, id)
        {
            msg += &tr!(" · 路由未恢复:{e}", " · router wasn't restored: {e}");
        }
        if snapshot.start.contains(id)
            && let Err(e) = crate::create::start(id)
        {
            msg += &tr!(" · {id} 启动失败:{e}", " · couldn't start {id}: {e}");
        }
    }
    Ok(msg)
}

/// Rename, change the default directory. The directory is checked first (if it clashes with another group's, nothing changes),
/// then the rename, then the directory is recorded
fn edit(group: &str, to: &str, dir: Option<&str>) -> Outcome {
    let store = match Store::open_scoped() {
        Ok(s) => s,
        Err(e) => return Outcome::Failed(tr!("修改分组失败:{e}", "changing the group failed: {e}")),
    };
    if let Err(e) = store.check_group_rename(group, to) {
        return Outcome::Failed(tr!("修改分组失败:{e}", "changing the group failed: {e}"));
    }
    if let Some(d) = dir.filter(|d| !d.is_empty())
        && let Err(e) = store.check_dir_free(group, d)
    {
        return Outcome::Failed(tr!("未修改:{e}", "unchanged: {e}"));
    }
    let mut said = vec![];
    if to != group {
        if let Err(e) = rename_all(&store, group, to) {
            return Outcome::Failed(tr!("重命名分组失败:{e}", "renaming the group failed: {e}"));
        }
        said.push(tr!("分组 {group} 已重命名为 {to}", "group {group} renamed to {to}"));
    }
    if let Some(d) = dir {
        if let Err(e) = store.group_set_dir(to, d) {
            return Outcome::Failed(tr!(
                "{}默认目录修改失败:{e}",
                "{}default directory not changed: {e}",
                if said.is_empty() { "" } else { t!("已重命名,", "renamed, ") }
            ));
        }
        let d = if d.is_empty() { t!("已清除", "forgotten").to_string() } else { aca_records::words::tilde(d) };
        said.push(if said.is_empty() {
            tr!("分组 {to} 的默认目录:{d}", "default directory of group {to}: {d}")
        } else {
            tr!("默认目录:{d}", "default directory: {d}")
        });
    }
    Outcome::Done(said.join(" · "))
}

/// The registry's groups in tree order (each parent followed by its subgroups, siblings by sort_order then name), with how many
/// sessions each has
pub fn load() -> Vec<Row> {
    let Ok(store) = Store::open_scoped() else { return vec![] };
    rows_of(&store)
}

fn rows_of(store: &Store) -> Vec<Row> {
    let order: HashMap<String, i64> = store.groups().unwrap_or_default().into_iter().map(|g| (g.path, g.order)).collect();
    let mut counts: HashMap<String, (usize, usize, Vec<String>)> = HashMap::new();
    for s in store.sessions(true).unwrap_or_default() {
        let c = counts.entry(s.group).or_default();
        if s.archived > 0 {
            c.2.push(s.id)
        } else if s.history > 0 {
            c.1 += 1
        } else {
            c.0 += 1
        }
    }
    let ranks = crate::data::group_ranks(order.keys().map(String::as_str), &order);
    let mut paths: Vec<&String> = order.keys().collect();
    paths.sort_by_key(|p| ranks[p.as_str()]);
    paths
        .into_iter()
        .map(|p| {
            let (main, history, archived) = counts.remove(p.as_str()).unwrap_or_default();
            Row { profile: crate::data::REGISTERED.into(), path: p.clone(), main, history, archived }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binding_added_during_archival_cancels_the_whole_drop() {
        let store = Store::memory();
        store.group_create("a/b", "").unwrap();
        let mut bin = aca_core::trash::Trash::default();
        let note = store.note_add("a", "keep", "").unwrap();
        let result = bin.delete_group(&store, "default", "a", |_| None, |_| store.group_bind_mcp("a/b", "new"));
        assert!(result.is_err());
        assert!(store.group_mounts("a/b").unwrap().mcps.contains("new"));
        assert!(store.note(&note.id).is_ok());
        assert!(bin.items[0].pending);
        assert_eq!(bin.items[0].groups.len(), 2);
    }

    #[test]
    fn the_act_knows_what_goes() {
        let a = Act::Delete { profile: "default".into(), group: "fun/app".into() };
        assert!(a.covers("default", "fun/app") && a.covers("default", "fun/app/old"));
        assert!(!a.covers("default", "fun") && !a.covers("default", "fun/apple") && !a.covers("firm", "fun/app"));
        assert_eq!(a.doing(), "正在删除分组 fun/app…");
        // Deletion uses its own snapshot for undo.
        assert_eq!(a.undo(), None);
    }

    #[test]
    fn the_scratch_group_is_whichever_works_in_the_scratch_directory_and_is_made_when_none_does() {
        let store = Store::memory();
        let root = std::env::temp_dir().join(format!("aca-scratch-{}-{}", std::process::id(), aca_core::paths::short_id()));
        let at = |p: &str| root.join(p).to_string_lossy().into_owned();
        let default = |g: &str| store.groups().unwrap().into_iter().find(|x| x.path == g).map(|x| x.default_path);
        // None works there yet: the directory is made, and a group named for what it's for
        assert_eq!(ensure_scratch(&store, &at("home")).unwrap(), "随手问");
        assert!(root.join("home").is_dir());
        assert_eq!(default("随手问"), Some(aca_core::paths::real(&at("home"))));
        // Asked again, or with the directory written another way: the same one, nothing new
        assert_eq!(ensure_scratch(&store, &format!("{}/", at("home"))).unwrap(), "随手问");
        assert_eq!(store.groups().unwrap().len(), 1);
        // It goes by the directory, not by the name: renamed, it's still the one
        store.group_rename("随手问", "loose").unwrap();
        assert_eq!(ensure_scratch(&store, &at("home")).unwrap(), "loose");
        // The directory moved elsewhere and the name is taken by a group that works somewhere: named after the directory
        store.group_create_in("随手问", &at("home")).unwrap_err();
        store.group_create("随手问", "").unwrap();
        std::fs::create_dir_all(root.join("taken")).unwrap();
        store.group_set_dir("随手问", &at("taken")).unwrap();
        assert_eq!(ensure_scratch(&store, &at("other/asks")).unwrap(), "asks");
        assert_eq!(default("asks"), Some(aca_core::paths::real(&at("other/asks"))));
        // A group of that name with no directory yet becomes it
        store.group_set_dir("随手问", "").unwrap();
        assert_eq!(ensure_scratch(&store, &at("third")).unwrap(), "随手问");
        // Found from the list of groups: by directory; nothing set, or nobody there = none
        let groups: Vec<(String, String)> = store.groups().unwrap().into_iter().map(|g| (g.path, g.default_path)).collect();
        assert_eq!(scratch_in(&groups, &at("home")).as_deref(), Some("loose"));
        assert_eq!(scratch_in(&groups, ""), None);
        assert_eq!(scratch_in(&groups, &at("nowhere")), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_rename_reaches_subgroups_only() {
        assert_eq!(renamed("fun", "fun", "play").as_deref(), Some("play"));
        assert_eq!(renamed("fun/app/old", "fun/app", "deck").as_deref(), Some("deck/old"));
        assert_eq!(renamed("fun/apple", "fun/app", "deck"), None);
        assert_eq!(renamed("fun", "fun/app", "deck"), None);
        // Undo: both name and directory reversed
        let a = Act::Edit { profile: "default".into(), group: "a".into(), to: "b/a".into(), dir: Some(("/x".into(), String::new())) };
        let back = Act::Edit { profile: "default".into(), group: "b/a".into(), to: "a".into(), dir: Some((String::new(), "/x".into())) };
        assert_eq!(a.undo(), Some(back));
        assert_eq!(a.doing(), "正在修改分组 a…");
        assert!(!a.covers("default", "a"));
    }

    #[test]
    fn spaces_and_the_saved_view_follow_a_renamed_group() {
        let dir = std::env::temp_dir().join(format!("aca-groups-rename-{}", std::process::id()));
        let path = dir.join("spaces");
        aca_records::paths::write_atomic(&path, "group\tdefault\tfun/app\th\ngroup\tdefault\tfun/apple\t2\ngroup\t\t-\t3\n").unwrap();
        let mut sp = crate::spaces::Spaces::open(Some(path.clone()));
        sp.rename_group("default", "fun/app", "deck").unwrap();
        let again = crate::spaces::Spaces::open(Some(path));
        assert_eq!((again.group_of("default", "deck"), again.group_of("default", "fun/app")), (Some('h'), None));
        assert_eq!((again.group_of("default", "fun/apple"), again.group_of("", "-")), (Some('2'), Some('3')));
        let _ = std::fs::remove_dir_all(dir);
        let mut v = crate::state::View { group: Some("fun/app/old".into()), ..Default::default() };
        assert!(v.rename_group("fun/app", "deck"));
        assert_eq!(v.group.as_deref(), Some("deck/old"));
        assert!(!v.rename_group("nope", "x"));
    }

    #[test]
    fn rows_read_groups_and_counts_from_the_registry() {
        let store = Store::memory();
        let mk = |id: &str, group: &str, archived: u64| aca_core::store::Session {
            id: id.into(),
            title: id.into(),
            tool: "shell".into(),
            group: group.into(),
            dir: "/".into(),
            created: 1,
            archived,
            ..Default::default()
        };
        store.group_create("fun/app", "").unwrap();
        store.group_create("empty", "").unwrap();
        for s in [mk("a", "fun", 0), mk("b", "fun/app", 0), mk("c", "fun/app", 9)] {
            store.insert(&s).unwrap();
        }
        let got: Vec<(String, usize, Vec<String>)> = rows_of(&store).into_iter().map(|r| (r.path, r.main, r.archived)).collect();
        assert_eq!(got, [("fun".into(), 1, vec![]), ("fun/app".into(), 1, vec!["c".to_string()]), ("empty".into(), 0, vec![])]);
    }
}
