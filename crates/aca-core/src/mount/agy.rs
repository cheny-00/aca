//! The global bridge never derives permission from a session, group, or account.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use aca_harness::mount::agy_skills_json;
use serde::Deserialize;

use super::cache::{self, io_error};
use super::{Catalog, ResolvedSkill, skills};
use crate::paths::{self, Res};
use crate::plugin::safe;
use crate::{t, tr};

fn index() -> PathBuf {
    paths::data_dir().join("agy-skills.json")
}

pub(super) fn index_paths() -> Res<Vec<PathBuf>> {
    #[derive(Deserialize)]
    struct Index {
        entries: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        path: PathBuf,
    }
    match fs::read(index()) {
        Ok(bytes) => {
            let index: Index = serde_json::from_slice(&bytes).map_err(|_| tr!("agy 技能索引损坏", "corrupt agy skills index"))?;
            Ok(index.entries.into_iter().map(|e| e.path).collect())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(io_error(e)),
    }
}

fn unscoped(agents: &[String]) -> bool {
    agents.is_empty() || agents.iter().any(|a| a == "agy")
}

fn publish(catalog: &Catalog) -> Res<Vec<PathBuf>> {
    if !catalog.diagnostics.is_empty() || !catalog.conflicts(true).notes.is_empty() {
        return Err(t!("配置有误，保留上次的 agy 技能索引", "invalid configuration, keeping the previous agy skills index").into());
    }
    let mut dirs = vec![];
    let denied = |id: &str| cache::note(&tr!("{id} 未授权 agy 全局使用", "{id} does not allow global agy access"));
    for (name, skill) in &catalog.skills {
        if !skill.global {
            continue;
        }
        if !unscoped(&skill.agents) {
            denied(name);
            continue;
        }
        let source = ResolvedSkill::User { name, skill };
        let artifact = skills::project(&source, &format!("user-{}", safe(name)), catalog, "agy", true)?;
        dirs.push(artifact.path.join("skills"));
    }
    for entry in &catalog.entries {
        let want = catalog.wants.get(&entry.id);
        if !entry.enabled || !entry.role.is_empty() || want.is_some_and(|w| !w.on()) {
            continue;
        }
        let Some(exports) = &entry.skill_exports else { continue };
        let Some(items) = exports.items.get("agy").filter(|items| !items.is_empty()) else { continue };
        if !exports.targets.iter().any(|t| t == "agy") {
            continue;
        }
        if want.is_some_and(|w| !unscoped(&w.agents) || !w.reaches("agy", "agy", ""))
            || entry.id == "aca.delegate" && !items.iter().any(|s| s == "delegate")
        {
            denied(&entry.id);
            continue;
        }
        let source = ResolvedSkill::Plugin { entry, items: Some(items) };
        let artifact = skills::project(&source, &safe(&entry.id), catalog, "agy", true)?;
        dirs.push(artifact.path.join("skills"));
    }
    dirs.sort();
    let paths = dirs
        .iter()
        .map(|dir| dir.to_str().ok_or_else(|| tr!("agy 技能路径必须是 UTF-8", "agy skill paths must be UTF-8")))
        .collect::<Res<Vec<_>>>()?;
    let text = agy_skills_json(&paths);
    let path = index();
    // Each path includes the source, converter and settings digest. Unchanged launches leave the index alone.
    if path.symlink_metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o777 == 0o600)
        && fs::read_to_string(&path).is_ok_and(|old| old == text)
    {
        return Ok(dirs);
    }
    let tmp = path.with_extension(format!("{}.tmp", paths::uuid4()));
    let mut file = File::options().write(true).create_new(true).mode(0o600).open(&tmp).map_err(io_error)?;
    let result = (|| {
        file.write_all(text.as_bytes())?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(tmp);
        return Err(io_error(e));
    }
    Ok(dirs)
}

pub fn sync_agy_global(catalog: &Catalog) -> Res<Vec<PathBuf>> {
    let _lease = cache::lease()?;
    let _lock = cache::lock(&paths::data_dir().join("agy-plugins"))?;
    publish(catalog)
}

/// With no opt-in, do not even open the user's Gemini configuration.
pub fn sync_agy_global_if_bridged() -> Res<()> {
    sync_bridged_count().map(|_| ())
}

pub(super) fn sync_bridged_count() -> Res<usize> {
    #[derive(Deserialize)]
    struct Bridge {
        state: String,
        aca_index_path: PathBuf,
        target_path: PathBuf,
    }
    let setup = paths::state_dir().join("setup");
    let bridged = match fs::read(setup.join("agy-skills.json")) {
        Ok(bytes) => {
            let bridge: Bridge =
                serde_json::from_slice(&bytes).map_err(|_| tr!("agy 技能恢复记录损坏", "invalid agy skills recovery record"))?;
            bridge.state == "committed"
                && bridge.aca_index_path == index()
                && bridge.target_path == paths::home().join(".gemini/config/skills.json")
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => setup.join("agy-skills.external").try_exists().map_err(io_error)?,
        Err(e) => return Err(io_error(e)),
    };
    if !bridged {
        return Ok(0);
    }
    let _lease = cache::lease()?;
    let _lock = cache::lock(&paths::data_dir().join("agy-plugins"))?;
    // Read after locking so an older change notification cannot overwrite a newer one.
    Ok(publish(&Catalog::load()?)?.len())
}

pub fn on_plugin_changed() {
    if let Err(err) = sync_agy_global_if_bridged() {
        cache::note(&err);
    }
}
