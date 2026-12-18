//! Export only skills and their assets. Conversion happens on a verified, link-free staging copy.

use std::fs;
use std::path::{Path, PathBuf};

use aca_harness::mount::{self as render, SkillDialect};

use super::cache::{self, io_error, write};
use super::{Catalog, ResolvedSkill, claude, codex};
use crate::paths::{self, Res};
use crate::plugin::safe;
use crate::runtime::ArtifactRef;
use crate::tr;

/// Warm the same caches as launch without registering plugins in any agent home.
pub fn sync_skills(catalog: &Catalog) -> Res<usize> {
    if !catalog.diagnostics.is_empty() {
        return Err(tr!("配置有误，未更新技能缓存", "invalid configuration, skill caches unchanged"));
    }
    let cfg = crate::config::load_ro()?.unwrap_or_default();
    // Account and group checks still apply at launch. Only project for eligible agent kinds.
    let allows = |agents: &[String], kind: &str| {
        agents.is_empty()
            || agents.iter().any(|name| {
                let tool = name.split_once(':').map_or(name.as_str(), |(tool, _)| tool);
                tool == kind || crate::agent::tool(&cfg, tool).is_some_and(|t| t.kind == kind)
            })
    };
    let lease = cache::lease()?;
    let mut count = 0;
    for (name, skill) in &catalog.skills {
        let source = ResolvedSkill::User { name, skill };
        for kind in ["claude", "codex", "pi", "omp"] {
            if !allows(&skill.agents, kind) {
                continue;
            }
            project(&source, &format!("user-{}", safe(name)), catalog, kind, true)?;
            count += 1;
        }
    }
    for entry in catalog.entries.iter().filter(|e| e.enabled) {
        let Some(exports) = &entry.skill_exports else { continue };
        for kind in exports.targets.iter().filter(|k| matches!(k.as_str(), "pi" | "omp")) {
            if catalog.wants.get(&entry.id).is_some_and(|w| !w.on() || !allows(&w.agents, kind)) {
                continue;
            }
            let source = ResolvedSkill::Plugin { entry, items: exports.items.get(kind).map(Vec::as_slice) };
            project(&source, &safe(&entry.id), catalog, kind, true)?;
            count += 1;
        }
    }
    drop(lease);
    Ok(count + super::agy::sync_bridged_count()?)
}

pub(super) fn project(skill: &ResolvedSkill<'_>, name: &str, catalog: &Catalog, kind: &str, build: bool) -> Res<ArtifactRef> {
    let root = match kind {
        "claude" => claude::claude_root(),
        "codex" => codex::codex_root(),
        "pi" | "omp" => paths::data_dir().join("skill-links"),
        "agy" => paths::data_dir().join("agy-plugins"),
        _ => return Err(tr!("{kind} 不支持技能", "{kind} does not support skills")),
    }
    .join(name);
    match skill {
        ResolvedSkill::User { name: id, skill } => {
            let src = PathBuf::from(paths::expand(&skill.path));
            cache::project(&root, id, kind, "0.0.0", &src, ".input", name, build, |tmp| {
                let input = tmp.join(".input");
                let skills = tmp.join("skills");
                if input.join("SKILL.md").is_file() {
                    fs::create_dir(&skills).map_err(io_error)?;
                    fs::rename(input, skills.join(safe(id))).map_err(io_error)?;
                } else {
                    export_dirs(&input, tmp, None)?;
                    fs::remove_dir_all(input).map_err(io_error)?;
                }
                if !skills.is_dir() {
                    return Err(tr!("[skills.{id}] 缺少 SKILL.md", "missing SKILL.md in [skills.{id}]"));
                }
                match kind {
                    "claude" => claude::user_manifest(tmp, name),
                    "codex" => codex::user_manifest(tmp, name),
                    _ => Ok(()),
                }
            })
        }
        ResolvedSkill::Plugin { entry, items } => {
            let (dir, m) = cache::manifest(entry)?;
            let id = &entry.id;
            let exports = m.agent.skills.as_ref();
            if !exports.is_some_and(|s| s.targets.iter().any(|t| t == kind))
                || exports.and_then(|s| s.items.get(kind).map(Vec::as_slice)) != *items
                || kind == "agy" && !m.role.is_empty()
            {
                return Err(tr!("{id} 的技能清单已变更，请同步插件", "skill exports changed for {id}, sync plugins first"));
            }
            let relative = if m.agent.dir.is_empty() { m.agent_dir("claude").unwrap_or(".") } else { &m.agent.dir };
            let src = dir.join(relative).canonicalize().map_err(io_error)?;
            if !src.starts_with(&dir) {
                return Err(tr!("{id} 的技能目录越界", "skill directory outside plugin {id}"));
            }
            let defaults = m.defaults();
            let auto = !m.agent.auto.is_empty()
                && catalog
                    .wants
                    .get(id)
                    .and_then(|w| w.settings.get(&m.agent.auto))
                    .or_else(|| defaults.get(&m.agent.auto))
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);
            let dialect = match kind {
                "pi" => SkillDialect::Pi,
                "omp" => SkillDialect::Omp,
                "agy" => SkillDialect::Agy,
                _ => SkillDialect::AutoOnly,
            };
            let delegate = kind == "agy" && id == "aca.delegate";
            let selected = items.as_ref().map(|list| list.iter().filter(|s| !delegate || *s == "delegate").cloned().collect::<Vec<_>>());
            cache::project(&root, id, kind, &m.version, &src, ".input", (auto, &selected), build, |tmp| {
                let input = tmp.join(".input");
                let skills = tmp.join("skills");
                export_dirs(&input, tmp, selected.as_deref())?;
                if auto {
                    cache::lift_all(&skills)?;
                }
                export_commands(&input.join("commands"), &skills, selected.as_deref(), dialect, auto)?;
                fs::remove_dir_all(input).map_err(io_error)?;
                if !skills.is_dir() {
                    return Err(tr!("{id} 没有可导出的技能", "no skills to export from {id}"));
                }
                Ok(())
            })
        }
    }
}

fn export_dirs(input: &Path, tmp: &Path, items: Option<&[String]>) -> Res<()> {
    let skills = tmp.join("skills");
    let nested = input.join("skills");
    let src = if nested.is_dir() { nested.as_path() } else { input };
    for entry in fs::read_dir(src).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        if !entry.path().join("SKILL.md").is_file() || !selected(&entry.file_name().to_string_lossy(), items) {
            continue;
        }
        fs::create_dir_all(&skills).map_err(io_error)?;
        fs::rename(entry.path(), skills.join(entry.file_name())).map_err(io_error)?;
    }
    for name in ["scripts", "references", "resources"] {
        let from = input.join(name);
        if from.is_dir() {
            fs::rename(from, tmp.join(name)).map_err(io_error)?;
        }
    }
    Ok(())
}

fn selected(stem: &str, items: Option<&[String]>) -> bool {
    !matches!(stem, "" | "." | "..") && !stem.contains(char::is_control) && items.is_none_or(|names| names.iter().any(|n| n == stem))
}

fn export_commands(commands: &Path, skills: &Path, items: Option<&[String]>, dialect: SkillDialect, auto: bool) -> Res<()> {
    if !commands.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(commands).map_err(io_error)? {
        let path = entry.map_err(io_error)?.path();
        if path.extension().is_none_or(|ext| ext != "md") || !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).filter(|s| selected(s, items)) else { continue };
        let target = skills.join(stem).join("SKILL.md");
        if !target.exists() {
            let text = fs::read_to_string(path.as_path()).map_err(io_error)?;
            let skill = render::command_as_skill(stem, &text, dialect, auto)
                .map_err(|_| tr!("{stem} 只允许手动调用，当前工具不支持", "{stem} requires manual invocation, unsupported by this tool"))?;
            write(&target, &skill)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_commands_require_a_capable_target_or_explicit_auto() {
        let base = std::env::temp_dir().join(paths::uuid4());
        let cmds = base.join("commands");
        let dest = base.join("skills");
        write(&cmds.join("go.md"), "---\ndisable-model-invocation: true\n---\ngo").unwrap();
        assert!(export_commands(&cmds, &dest, None, SkillDialect::AutoOnly, false).is_err());
        assert!(!dest.exists());
        export_commands(&cmds, &dest, None, SkillDialect::AutoOnly, true).unwrap();
        assert!(!fs::read_to_string(dest.join("go/SKILL.md")).unwrap().contains("disable-model-invocation"));
        fs::remove_dir_all(base).unwrap();
    }
}
