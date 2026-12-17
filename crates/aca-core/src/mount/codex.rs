//! Codex follows the shared cache root and each plugin's relative local link.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use aca_harness::mount as render;

use super::cache::{self, commands_to_skills, io_error, write};
use crate::paths::{self, Res};
use crate::plugin::{Entry, Manifest, safe};
use crate::runtime::ArtifactRef;
use crate::tr;

/// All of Codex's copies live here: `<data dir>/codex-plugins`
pub fn codex_root() -> PathBuf {
    paths::data_dir().join("codex-plugins")
}

/// Links `CODEX_HOME/plugins/cache/aca` to [`codex_root`]. Leaves it if already linked; anything else there (another
/// directory, a link elsewhere) is left alone, Err. A link whose target is gone gets replaced: tests that pair a sandbox
/// `ACA_HOME` with the real `CODEX_HOME` leave those behind, and without replacing it we'd keep falling back to
/// `-c mcp_servers` and Codex couldn't make titles
pub fn codex_link(home: &Path) -> Res<()> {
    link_to(home, &codex_root())
}

pub(super) fn link_to(home: &Path, target: &Path) -> Res<()> {
    let cache = home.join("plugins").join("cache");
    let _guard = cache::lock(&cache)?;
    let link = cache.join("aca");
    if target.is_symlink() {
        return Err(tr!("Codex 插件根目录不能是软链", "the Codex plugin root cannot be a symlink"));
    }
    if link.symlink_metadata().is_ok() {
        match fs::read_link(&link) {
            Ok(t) if t == target => return fs::create_dir_all(target).map_err(io_error),
            Ok(_) if !link.try_exists().map_err(io_error)? => fs::remove_file(&link).map_err(io_error)?,
            _ => {
                return Err(tr!(
                    "{} 已被占用,未修改:Codex 本次只挂载 MCP",
                    "{} already holds something else; left alone: Codex only gets MCP this time",
                    link.display()
                ));
            }
        }
    }
    std::fs::create_dir_all(target).map_err(|e| tr!("无法创建 {}:{e}", "can't create {}: {e}", target.display()))?;
    std::os::unix::fs::symlink(target, &link).map_err(|e| tr!("无法链接 {}:{e}", "can't link {}: {e}", link.display()))
}

/// A crash between moving a legacy directory and linking its replacement must not strand the old copy.
pub(super) fn recover(root: &Path) -> Res<()> {
    let local = root.join("local");
    if local.is_symlink() || local.try_exists().map_err(io_error)? {
        return Ok(());
    }
    for entry in fs::read_dir(root).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        if entry.file_name().to_string_lossy().starts_with("local.migrating.") && entry.file_type().map_err(io_error)?.is_dir() {
            return fs::rename(entry.path(), &local).map_err(io_error);
        }
    }
    Ok(())
}

pub(super) fn publish(root: &Path, target: &Path) -> Res<()> {
    let local = root.join("local");
    if local.is_symlink() {
        if fs::read_link(&local).map_err(io_error)? == target {
            return Ok(());
        }
        let tmp = root.join(format!("local.tmp.{}", paths::uuid4()));
        symlink(target, &tmp).map_err(io_error)?;
        if let Err(e) = fs::rename(&tmp, &local) {
            let _ = fs::remove_file(tmp);
            return Err(io_error(e));
        }
    } else if local.is_dir() {
        let old = root.join(format!("local.migrating.{}", paths::uuid4()));
        fs::rename(&local, &old).map_err(io_error)?;
        if let Err(e) = symlink(target, &local) {
            fs::rename(&old, &local).map_err(io_error)?;
            return Err(io_error(e));
        }
        fs::remove_dir_all(old).map_err(io_error)?;
    } else {
        symlink(target, local).map_err(io_error)?;
    }
    Ok(())
}

pub(super) fn plugin(e: &Entry, src: &Path, m: &Manifest, build: bool) -> Res<ArtifactRef> {
    let name = safe(&e.id);
    let manifest = render::plugin_json(&name, &m.version, &m.description);
    cache::project(&codex_root().join(&name), &e.id, "codex", &m.version, src, "", &manifest, build, |tmp| {
        commands_to_skills(tmp)?;
        write(&tmp.join(".codex-plugin/plugin.json"), &manifest)
    })
}

pub fn codex_copy(e: &Entry, src: &Path, m: &Manifest) -> Res<String> {
    plugin(e, src, m, true)?;
    Ok(safe(&e.id))
}

pub(super) fn user_manifest(tmp: &Path, name: &str) -> Res<()> {
    write(&tmp.join(".codex-plugin/plugin.json"), &render::plugin_json(name, "0.0.0", name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupted_migration_recovers_and_a_failed_symlink_rolls_back() {
        let root = std::env::temp_dir().join(paths::uuid4());
        let old = root.join("local.migrating.crashed");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("keep"), "previous").unwrap();
        recover(&root).unwrap();
        let local = root.join("local");
        assert_eq!(fs::read_to_string(local.join("keep")).unwrap(), "previous");
        // A NUL in the target makes symlink fail even for a privileged test runner.
        assert!(publish(&root, Path::new("v-\0")).is_err());
        assert_eq!(fs::read_to_string(local.join("keep")).unwrap(), "previous");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::create_dir(root.join("v-new")).unwrap();
        publish(&root, Path::new("v-new")).unwrap();
        assert_eq!(fs::read_link(&local).unwrap(), Path::new("v-new"));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }
}
