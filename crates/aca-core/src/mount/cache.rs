use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aca_harness::mount::{self as render, SkillDialect};
use sha2::{Digest, Sha256};

#[cfg(test)]
use super::codex::link_to;
use super::names::{self, Conflicts, Source};
use super::{Catalog, Plan, RELAY_SERVER, ResolvedSkill, Route, claude, codex, skills};
use super::{claude_root, codex_link, codex_root};
use crate::config::LaunchBindings;
use crate::paths::{self, Res};
use crate::plugin::{self, Entry, Manifest, decl, offer, read_manifest, safe};
use crate::runtime::{self, ArtifactRef, MountReceipt, MountState};
use crate::tr;

/// Compatibility entry point for callers preparing Claude or Codex without a session.
pub fn materialize(plan: &Plan<'_>, codex_home: Option<&Path>) -> LaunchBindings {
    let mut out = LaunchBindings::default();
    let kind = if codex_home.is_some() { "codex" } else { "claude" };
    plan.receipt(&Catalog::default(), kind, Some((&mut out, codex_home)));
    out
}

impl Plan<'_> {
    fn servers(&self, conflicts: &Conflicts<'_>) -> Vec<(String, Vec<String>)> {
        let mut servers = vec![];
        for m in self.mcps.iter().filter(|m| m.route == Route::Direct) {
            if !conflicts.allows_mcp(&m.id, m.plugin) {
                continue;
            }
            let args = if m.plugin {
                vec!["plugin".into(), "mcp".into(), m.id.clone()]
            } else {
                let Some(digest) = &m.digest else { continue };
                vec!["mcp".into(), "exec".into(), m.id.clone(), "--digest".into(), digest.clone()]
            };
            servers.push((m.transport_name(), args));
        }
        if self.needs_relay() {
            let mut args = vec!["plugin".into()];
            if self.gateway_enabled {
                args.extend(["gateway".into(), "connect".into()]);
            } else {
                args.push("tools".into());
            }
            servers.push((RELAY_SERVER.into(), args));
        }
        servers
    }

    /// Resolve the same immutable paths for launch and stale checks. Only a launch publishes them.
    pub(crate) fn receipt(&self, catalog: &Catalog, kind: &str, launch: Option<(&mut LaunchBindings, Option<&Path>)>) -> MountReceipt {
        let mut receipt = MountReceipt { version: 1, state: MountState::Committed, ..Default::default() };
        let build = launch.is_some();
        let mut dry = LaunchBindings::default();
        let (out, home) = launch.unwrap_or((&mut dry, None));
        if self.peer_enabled {
            if super::peer_bin_available() {
                out.peer_enabled = true;
                receipt.plugins.push(super::PEER_PLUGIN.to_string());
            } else {
                receipt.notes.push("aca.peer:missing-bin".into());
                if build {
                    note(&tr!(
                        "aca.peer:未找到同级 aca-peer 执行档,本次不挂载",
                        "aca.peer: sibling aca-peer binary not found; not mounted"
                    ));
                }
            }
        }
        if !plugin::MCP_AGENTS.contains(&kind) {
            return receipt;
        }
        let conflicts = self.conflicts();
        if build {
            for detail in self.notes.iter().chain(&conflicts.notes) {
                note(&names::warning(detail));
            }
            for &(id, mode) in &self.skipped {
                match mode {
                    Some(mode) => note(&offer::mcp_warning(id, mode)),
                    None => note(&tr!(
                        "{id}:它的 MCP 只通过 gateway 提供,gateway 未开启,本次不挂载",
                        "{id}: its MCP only goes through the gateway, which is off; not mounted"
                    )),
                }
            }
        }
        let mut settings = DefaultHasher::new();
        let mut servers = self.servers(&conflicts);
        let linked = if let Some(home) = home
            && !(self.dirs.is_empty() && self.skills.is_empty() && servers.is_empty())
        {
            codex_link(home).inspect_err(|err| note(err)).is_ok()
        } else {
            true
        };
        let mut record = |id: &str, name: String, projected: Res<ArtifactRef>| match projected {
            Ok(artifact) if linked => {
                let summary = if name.starts_with("user-") { name.clone() } else { id.to_string() };
                match kind {
                    "claude" => out.plugin_dirs.push(artifact.path.to_string_lossy().into_owned()),
                    "codex" => out.codex_plugins.push(name),
                    "pi" | "omp" => out.skill_dirs.push(artifact.path.join("skills").to_string_lossy().into_owned()),
                    _ => return,
                }
                receipt.plugins.push(summary);
                receipt.artifacts.push(artifact);
            }
            result => {
                if build && let Err(err) = result {
                    note(&format!("{id}: {err}"));
                }
                receipt.notes.push(format!("{id}:missing"));
            }
        };
        for &(entry, source) in &self.dirs {
            if conflicts.denied.contains(&Source::Plugin(&entry.id)) {
                continue;
            }
            let src = Path::new(source);
            let projected = manifest(entry).and_then(|(dir, m)| {
                if !src.canonicalize().map_err(io_error)?.starts_with(&dir) {
                    return Err(tr!("插件目录越界 {}", "plugin directory outside its root {}", src.display()));
                }
                if kind == "codex" {
                    codex::plugin(entry, src, &m, build && linked)
                } else {
                    let auto = auto_on(entry, &m);
                    (source, auto).hash(&mut settings);
                    claude::plugin(entry, src, &m, auto, build)
                }
            });
            record(&entry.id, safe(&entry.id), projected);
        }
        if matches!(kind, "claude" | "codex" | "pi" | "omp") {
            for skill in &self.skills {
                let (id, name) = match skill {
                    ResolvedSkill::User { name, .. } if conflicts.denied.contains(&Source::Skill(name)) => continue,
                    ResolvedSkill::User { name, .. } => (*name, format!("user-{}", safe(name))),
                    ResolvedSkill::Plugin { entry, .. } => (entry.id.as_str(), safe(&entry.id)),
                };
                let projected = skills::project(skill, &name, catalog, kind, build && linked);
                record(id, name, projected);
            }
        }
        receipt.direct_mcps = self.mcps.iter().filter(|m| m.route == Route::Direct).map(|m| m.id.clone()).collect();
        for m in &self.mcps {
            if let Some(digest) = &m.digest {
                (&m.id, digest).hash(&mut settings);
            }
        }
        receipt.has_relay = self.needs_relay() && self.gateway_enabled;
        if !self.gateway_enabled && !self.tools.is_empty() {
            self.tools.hash(&mut settings);
            receipt.direct_mcps.push(RELAY_SERVER.into());
        }
        if kind == "codex" {
            let aca = crate::agent::self_exe();
            servers.retain(|(name, args)| {
                if linked {
                    match mcp_artifact(name, &aca, args, build) {
                        Ok(artifact) => {
                            out.codex_plugins.push(format!("mcp-{name}"));
                            receipt.artifacts.push(artifact);
                            return false;
                        }
                        Err(err) if build => note(&format!("{name}: {err}")),
                        Err(_) => {}
                    }
                }
                receipt.notes.push(format!("{name}:fallback"));
                true
            });
        }
        out.mcp = servers;
        // Only settings of statically selected providers are part of the launch identity.
        for (id, want) in &catalog.wants {
            if id != super::GATEWAY_PLUGIN
                && id != super::PEER_PLUGIN
                && !want.settings.is_empty()
                && (receipt.plugins.contains(id)
                    || receipt.direct_mcps.contains(id)
                    || (!self.gateway_enabled && self.tools.iter().any(|(provider, _)| provider == id)))
            {
                id.hash(&mut settings);
                toml::to_string(&want.settings).unwrap_or_default().hash(&mut settings);
            }
        }
        receipt.settings_digest = format!("{:016x}", settings.finish());
        receipt
    }
}

/// Logs one line on why something couldn't be mounted (there's nowhere to say it while starting an agent)
pub(crate) fn note(msg: &str) {
    let log = plugin::log_file("mount");
    let _ = std::fs::create_dir_all(log.parent().unwrap());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
        let _ = writeln!(f, "{} {msg}", paths::now());
    }
}

pub(super) fn io_error(e: io::Error) -> String {
    tr!("无法处理挂载文件，{e}", "cannot access mount files, {e}")
}

pub(super) fn manifest(entry: &Entry) -> Res<(PathBuf, Manifest)> {
    let root = Path::new(&entry.path).canonicalize().map_err(io_error)?;
    let path = root.join(plugin::MANIFEST).canonicalize().map_err(io_error)?;
    if !path.starts_with(&root) || !path.is_file() {
        return Err(tr!("插件清单路径无效 {}", "invalid plugin manifest path {}", path.display()));
    }
    let (m, _) = read_manifest(&root)?;
    if m.id != entry.id {
        return Err(tr!("插件清单与注册项 {} 不符", "manifest does not match registry entry {}", entry.id));
    }
    Ok((root, m))
}

/// The copy and the read-only fingerprint traverse exactly the same bytes and permissions.
fn tree(src: &Path, dst: Option<&Path>, skip: &[&str]) -> Res<String> {
    fn visit(dir: &Path, ancestors: &mut Vec<PathBuf>, dst: Option<&Path>, skip: &[&str], hash: &mut Sha256) -> Res<()> {
        if let Some(to) = dst {
            fs::create_dir_all(to).map_err(io_error)?;
            if ancestors.len() == 1 && to.canonicalize().map_err(io_error)?.starts_with(dir) {
                return Err(tr!("缓存目录不能位于源目录内", "the cache cannot be inside the source directory"));
            }
        }
        let mut entries = fs::read_dir(dir).map_err(io_error)?.collect::<io::Result<Vec<_>>>().map_err(io_error)?;
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            let name = ent.file_name();
            if skip.iter().any(|s| name == *s && (*s != ".aca-src" || ancestors.len() == 1)) {
                continue;
            }
            let path = ent.path();
            let from = path.canonicalize().map_err(io_error)?;
            if !from.starts_with(&ancestors[0]) || ancestors.contains(&from) {
                return Err(tr!("越界或循环软链 {}", "escaping or cyclic link {}", path.display()));
            }
            let to = dst.map(|dir| dir.join(&name));
            let bytes = name.as_encoded_bytes();
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
            let meta = fs::symlink_metadata(&from).map_err(io_error)?;
            if meta.is_dir() {
                hash.update(b"d");
                ancestors.push(from.clone());
                visit(&from, ancestors, to.as_deref(), skip, hash)?;
                ancestors.pop();
                hash.update(b"end");
                continue;
            }
            if !meta.is_file() {
                return Err(tr!("拒绝特殊文件 {}", "refusing special file {}", path.display()));
            }
            let mut file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&from).map_err(io_error)?;
            let meta = file.metadata().map_err(io_error)?;
            if !meta.is_file() {
                return Err(tr!("拒绝特殊文件 {}", "refusing special file {}", path.display()));
            }
            let mode = meta.permissions().mode() & 0o777;
            hash.update(b"f");
            hash.update(mode.to_le_bytes());
            hash.update(meta.len().to_le_bytes());
            let mut output = to.map(|p| File::options().write(true).create_new(true).mode(0o600).open(p)).transpose().map_err(io_error)?;
            let mut buf = vec![0; 16384];
            loop {
                let n = file.read(&mut buf).map_err(io_error)?;
                if n == 0 {
                    break;
                }
                hash.update(&buf[..n]);
                if let Some(out) = &mut output {
                    out.write_all(&buf[..n]).map_err(io_error)?;
                }
            }
            if let Some(out) = output {
                out.set_permissions(fs::Permissions::from_mode(mode)).map_err(io_error)?;
            }
        }
        Ok(())
    }

    let root = src.canonicalize().map_err(io_error)?;
    let mut hash = Sha256::new();
    visit(&root, &mut vec![root.clone()], dst, skip, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

pub(super) fn fingerprint(src: &Path) -> Res<String> {
    tree(src, None, &[".git"])
}

fn copy_tree(src: &Path, dst: &Path, skip: &[&str]) -> Res<String> {
    tree(src, Some(dst), skip)
}

pub(super) fn lock(dir: &Path) -> Res<File> {
    fs::create_dir_all(dir).map_err(io_error)?;
    let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(dir).map_err(io_error)?;
    file.lock().map_err(io_error)?;
    Ok(file)
}

fn gc_lock() -> Res<File> {
    let data = paths::data_dir();
    fs::create_dir_all(&data).map_err(io_error)?;
    File::options()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(data.join(".mount-gc.lock"))
        .map_err(io_error)
}

/// Keep the shared lock until the pending receipt or global index is visible.
pub(crate) fn lease() -> Res<File> {
    let file = gc_lock()?;
    file.lock_shared().map_err(io_error)?;
    Ok(file)
}

fn artifact(root: &Path, id: &str, kind: &str, version: &str, inputs: impl serde::Serialize) -> ArtifactRef {
    let key = serde_json::to_vec(&("aca-projection-v2", id, kind, version, inputs)).unwrap();
    let hash = format!("{:x}", Sha256::digest(key));
    ArtifactRef { source_id: id.into(), kind: kind.into(), path: root.join(format!("v-{hash}")), hash, version: version.into() }
}

/// Hash again while copying so a source edit between selection and publication cannot poison a version.
pub(super) fn project(
    root: &Path,
    id: &str,
    kind: &str,
    version: &str,
    src: &Path,
    subdir: &str,
    settings: impl serde::Serialize,
    build: bool,
    convert: impl FnOnce(&Path) -> Res<()>,
) -> Res<ArtifactRef> {
    let skip: &[&str] = if kind == "codex" && subdir.is_empty() { &[".git", ".mcp.json"] } else { &[".git"] };
    let digest = tree(src, None, skip)?;
    let artifact = artifact(root, id, kind, version, (&digest, settings));
    if build {
        rebuilt(&artifact, |tmp| {
            if copy_tree(src, &tmp.join(subdir), skip)? != digest {
                return Err(tr!("复制 {id} 时源文件已改变", "source changed while copying {id}"));
            }
            convert(tmp)
        })?;
    }
    Ok(artifact)
}

fn rebuilt(artifact: &ArtifactRef, build: impl FnOnce(&Path) -> Res<()>) -> Res<()> {
    let path = &artifact.path;
    let root = path.parent().unwrap();
    let _guard = lock(root)?;
    let local = matches!(artifact.kind.as_str(), "codex" | "codex-mcp" | "claude-auto");
    if local {
        codex::recover(root)?;
    }
    if path.try_exists().map_err(io_error)? {
        let marker = path.join(".aca-src");
        if !path.symlink_metadata().is_ok_and(|m| m.is_dir())
            || !marker.symlink_metadata().is_ok_and(|m| m.is_file())
            || fs::read_to_string(&marker).map_err(io_error)? != tree(path, None, &[".aca-src"])?
        {
            return Err(tr!("挂载缓存校验失败 {}", "mount cache verification failed for {}", path.display()));
        }
    } else {
        let tmp = root.join(format!(".build-{}", paths::uuid4()));
        fs::DirBuilder::new().mode(0o700).create(&tmp).map_err(io_error)?;
        let result = (|| {
            build(&tmp)?;
            let digest = tree(&tmp, None, &[".aca-src"])?;
            write(&tmp.join(".aca-src"), &digest)?;
            fs::rename(&tmp, path).map_err(io_error)
        })();
        if let Err(err) = result {
            let _ = fs::remove_dir_all(tmp);
            return Err(err);
        }
    }
    if local {
        codex::publish(root, Path::new(path.file_name().unwrap()))
            .map_err(|e| tr!("无法发布 {}/local，{e}", "cannot publish {}/local, {e}", root.display()))?;
    }
    Ok(())
}

fn children(dir: &Path) -> Res<Vec<fs::DirEntry>> {
    match fs::read_dir(dir) {
        Ok(rd) => rd.collect::<io::Result<_>>().map_err(io_error),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(io_error(e)),
    }
}

/// Re-read receipts after taking the exclusive lease: a launch can finish after the caller collected its references.
pub fn gc_sweep(live_refs: &[PathBuf], min_age: Duration) -> Res<usize> {
    let guard = gc_lock()?;
    guard.lock().map_err(io_error)?;
    let mut live = live_refs.to_vec();
    for entry in children(&paths::state_dir().join("mounts"))? {
        let path = entry.path();
        if path.extension().is_none_or(|s| s != "json") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        if let Some(record) = runtime::load_mount_record(id)? {
            if let Some(c) = record.committed.filter(|c| !c.instance_token.is_empty() || record.pending.is_some()) {
                live.extend(c.receipt.artifacts.into_iter().map(|a| a.path));
            }
            if let Some(p) = record.pending {
                live.extend(p.receipt.artifacts.into_iter().map(|a| a.path));
            }
        }
    }
    live.extend(super::agy::index_paths()?);
    let mut removed = 0;
    for base in [claude_root(), codex_root(), paths::data_dir().join("skill-links"), paths::data_dir().join("agy-plugins")] {
        if base.is_symlink() {
            continue;
        }
        for entry in children(&base)? {
            if !entry.file_type().map_err(io_error)?.is_dir() {
                continue;
            }
            let root = entry.path();
            let _lock = lock(&root)?;
            if base == codex_root() || base == claude_root() {
                codex::recover(&root)?;
            }
            let local = fs::read_link(root.join("local")).ok().map(|target| root.join(target));
            for item in children(&root)? {
                let name = item.file_name();
                let name = name.to_string_lossy();
                let path = item.path();
                let version = name.strip_prefix("v-").is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
                let staging = name.starts_with(".build-")
                    || name.starts_with(".old-")
                    || name.starts_with("local.migrating.") && local.as_ref().is_some_and(|p| p.is_dir());
                let temp = name.starts_with("local.tmp.") && item.file_type().map_err(io_error)?.is_symlink();
                if !(temp || (version || staging) && item.file_type().map_err(io_error)?.is_dir())
                    || local.as_ref() == Some(&path)
                    || live.iter().any(|p| p.starts_with(&path))
                {
                    continue;
                }
                let modified = path.symlink_metadata().and_then(|m| m.modified()).map_err(io_error)?;
                if modified.elapsed().is_ok_and(|age| age >= min_age) {
                    if temp { fs::remove_file(path) } else { fs::remove_dir_all(path) }.map_err(io_error)?;
                    removed += 1;
                }
            }
        }
    }
    Ok(removed)
}

/// Whether the on/off setting named by the manifest's `[agent] auto` is on now (no auto = off)
pub(super) fn auto_on(e: &Entry, m: &Manifest) -> bool {
    !m.agent.auto.is_empty() && decl::settings(&e.id, m).get(&m.agent.auto).and_then(toml::Value::as_bool).unwrap_or(false)
}

/// Runs [`lift`] over every `.md` under a directory (commands, SKILL.md); a missing directory isn't an error
pub(super) fn lift_all(dir: &Path) -> Res<()> {
    for ent in children(dir)? {
        let p = ent.path();
        if p.is_dir() {
            lift_all(&p)?;
        } else if p.extension().is_some_and(|x| x == "md") {
            let text = std::fs::read_to_string(&p).map_err(|e| tr!("无法读取 {}:{e}", "can't read {}: {e}", p.display()))?;
            let lifted = lift(&text);
            if lifted != text {
                write(&p, &lifted)?;
            }
        }
    }
    Ok(())
}

/// Removes the `disable-model-invocation` line from the header (between the two `---` lines); without a header or that
/// line, unchanged
pub(crate) fn lift(text: &str) -> String {
    let Some((front, body)) = text.strip_prefix("---\n").and_then(|r| r.split_once("\n---\n")) else { return text.to_string() };
    let kept: Vec<&str> = front.lines().filter(|l| l.split_once(':').is_none_or(|(k, _)| k.trim() != "disable-model-invocation")).collect();
    format!("---\n{}\n---\n{body}", kept.join("\n"))
}

pub(super) fn write(p: &Path, text: &str) -> Res<()> {
    std::fs::create_dir_all(p.parent().unwrap()).map_err(io_error)?;
    std::fs::write(p, text).map_err(|e| tr!("无法写入 {}:{e}", "can't write {}: {e}", p.display()))
}

/// Claude's slash commands (`commands/<name>.md`) become Codex skills (`skills/<name>/SKILL.md`): the header's description
/// is carried over, and `$ARGUMENTS` is replaced with a sentence explaining it. Not converted if a skill with that name
/// already exists
pub(super) fn commands_to_skills(dir: &Path) -> Res<()> {
    let cmds = dir.join("commands");
    for ent in children(&cmds)? {
        let p = ent.path();
        if p.extension().is_none_or(|x| x != "md") {
            continue;
        }
        let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
        let skill = dir.join("skills").join(&stem).join("SKILL.md");
        if skill.exists() {
            continue;
        }
        let text = std::fs::read_to_string(&p).map_err(io_error)?;
        write(&skill, &command_as_skill(&stem, &text))?;
    }
    Ok(())
}

pub(crate) fn command_as_skill(name: &str, text: &str) -> String {
    render::command_as_skill(name, text, SkillDialect::Codex, true).expect("Codex allows automatic invocation")
}

/// Variables aca puts in the agent's environment when starting a session that MCP servers need (Codex's plugin MCP servers
/// pass them along by name from its own environment)
pub const MCP_ENV: &[&str] =
    &["ACA_SESSION_ID", "ACA_TOOL", "ACA_BIN", "ACA_HOME", "ACA_TMUX_SOCKET", "ACA_BACKEND", "ACA_RUN_GEN", "ACA_INSTANCE_TOKEN"];

/// An MCP server for Codex: a plugin holding only `.mcp.json`, `codex-plugins/mcp-<name>/local/`, left alone if its content
/// didn't change. Returns the plugin name.
///
/// Why not `-c mcp_servers.<name>={…}`: to title a conversation, Codex (0.162, 0.163) starts another thread, and turns off
/// every MCP server by putting `mcp_servers = { <name> = { enabled = false }, … }` in the request; that merges into the
/// same layer as the command line's `-c` and replaces the table by key, so the command given with `-c` is lost, the thread
/// fails with `invalid transport in mcp_servers.<name>`, and the conversation never gets a title. MCP servers brought by
/// plugins aren't in `mcp_servers`, and that thread turns off plugins without touching them. Things that differ per
/// session, like the session id, aren't written into the file: `env_vars` has Codex pass them from its own environment
pub fn codex_mcp_copy(name: &str, aca: &str, args: &[String]) -> Res<String> {
    mcp_artifact(name, aca, args, true)?;
    Ok(format!("mcp-{name}"))
}

fn mcp_artifact(name: &str, aca: &str, args: &[String], build: bool) -> Res<ArtifactRef> {
    if name.is_empty() || safe(name) != name {
        return Err(tr!("MCP 缓存名称无效", "invalid MCP cache name"));
    }
    let plugin = format!("mcp-{name}");
    let mcp = codex_mcp_json(name, aca, args);
    let manifest = render::plugin_json(&plugin, "0.0.0", &format!("aca: MCP {name}"));
    let a = artifact(&codex_root().join(&plugin), name, "codex-mcp", "0.0.0", (&mcp, &manifest));
    if build {
        rebuilt(&a, |tmp| {
            write(&tmp.join(".mcp.json"), &mcp)?;
            write(&tmp.join(".codex-plugin/plugin.json"), &manifest)
        })?;
    }
    Ok(a)
}

/// The `.mcp.json` of [`codex_mcp_copy`]
fn codex_mcp_json(name: &str, aca: &str, args: &[String]) -> String {
    render::mcp_json(name, aca, args, MCP_ENV)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_include_the_converter_inputs_and_cached_bytes_are_verified() {
        let base = std::env::temp_dir().join(paths::uuid4());
        let src = base.join("src");
        let root = base.join("cache");
        write(&src.join("SKILL.md"), "first").unwrap();
        let build = |id, kind, auto| project(&root, id, kind, "1", &src, "", auto, true, |_| Ok(()));
        let original = build("a", "pi", false).unwrap();
        for different in [build("b", "pi", false), build("a", "omp", false), build("a", "pi", true)] {
            assert_ne!(different.unwrap().path, original.path);
        }
        write(&original.path.join("SKILL.md"), "other").unwrap();
        assert!(build("a", "pi", false).is_err());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_walker_checks_content_links_cycles_and_special_files_on_both_passes() {
        use std::os::unix::{fs::symlink, net::UnixListener};
        let base = std::env::temp_dir().join(format!("aca-tree-{}", paths::short_id()));
        let src = base.join("src");
        let file = src.join("run");
        write(&file, "first").unwrap();
        let timestamp = fs::metadata(&file).unwrap().modified().unwrap();
        let digest = fingerprint(&src).unwrap();
        write(&file, "other").unwrap();
        File::options().write(true).open(&file).unwrap().set_modified(timestamp).unwrap();
        assert_ne!(fingerprint(&src).unwrap(), digest);
        let alias = src.join("alias");
        symlink("run", &alias).unwrap();
        copy_tree(&src, &base.join("copy"), &[]).unwrap();
        assert_eq!(fs::read_to_string(base.join("copy/alias")).unwrap(), "other");
        fs::remove_file(&alias).unwrap();
        for target in [".", "../copy/run"] {
            symlink(target, &alias).unwrap();
            assert!(fingerprint(&src).is_err());
            assert!(copy_tree(&src, &base.join(paths::short_id()), &[]).is_err());
            fs::remove_file(&alias).unwrap();
        }
        let _socket = UnixListener::bind(&alias).unwrap();
        assert!(fingerprint(&src).is_err());
        assert!(copy_tree(&src, &base.join("socket"), &[]).is_err());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_late_transport_collision_cannot_overwrite_either_server() {
        use crate::mount::ResolvedMcp;
        let mut plan = Plan::default();
        for (id, plugin) in [("demo", true), ("aca.demo", false), ("keep", false)] {
            plan.mcps.push(ResolvedMcp { id: id.into(), plugin, route: Route::Direct, digest: (!plugin).then(|| "digest".into()) });
        }
        let conflicts = plan.conflicts();
        assert!(conflicts.notes.iter().any(|n| n.contains("plugin[demo]") && n.contains("[mcps.aca.demo]")));
        let servers = plan.servers(&conflicts);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].0, "keep");
    }

    #[test]
    fn a_claude_command_turns_into_a_codex_skill() {
        let cmd = "---\ndescription: 派活给 worker\ndisable-model-invocation: true\n---\n\n做这件事:$ARGUMENTS\n";
        let s = command_as_skill("delegate", cmd);
        assert!(s.starts_with("---\nname: delegate\ndescription: 派活给 worker\n---\n做这件事:(what the user"), "{s}");
        assert!(!s.contains("disable-model-invocation"));
        // Without a header: the description is its command name
        assert!(command_as_skill("x", "hello").contains("description: /x\n"));
    }

    #[test]
    fn lifting_takes_only_the_no_model_invocation_line_out_of_the_head() {
        let cmd = "---\ndescription: 派活给 worker\ndisable-model-invocation: true\nargument-hint: [task]\n---\n\ndisable-model-invocation: 正文里的不动\n";
        assert_eq!(lift(cmd), "---\ndescription: 派活给 worker\nargument-hint: [task]\n---\n\ndisable-model-invocation: 正文里的不动\n");
        // No header, or no such line in it: unchanged
        for same in ["hello\n", "---\ndescription: x\n---\nhi\n"] {
            assert_eq!(lift(same), same);
        }
        // In the copy, commands and skills are processed, other files (.mcp.json too) copied as is; the plugin directory itself
        // is untouched
        let tmp = std::env::temp_dir().join(format!("aca-lift-{}", paths::short_id()));
        let (src, dst) = (tmp.join("src"), tmp.join("dst"));
        write(&src.join("commands/go.md"), cmd).unwrap();
        write(&src.join("skills/s/SKILL.md"), "---\nname: s\ndisable-model-invocation: true\n---\nx\n").unwrap();
        write(&src.join(".mcp.json"), "{}").unwrap();
        copy_tree(&src, &dst, &[".git"]).unwrap();
        ["commands", "skills", "nope"].iter().try_for_each(|d| lift_all(&dst.join(d))).unwrap();
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
        assert!(!read(dst.join("commands/go.md")).contains("disable-model-invocation: true"));
        assert_eq!(read(dst.join("skills/s/SKILL.md")), "---\nname: s\n---\nx\n");
        assert!(dst.join(".mcp.json").is_file() && read(src.join("commands/go.md")) == cmd);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_codex_copy_names_the_variables_to_pass_not_the_session() {
        let args = vec!["plugin".to_string(), "mcp".into(), "aca.delegate".into()];
        // The copy doesn't write the session id, only which variables to pass from Codex's environment
        let j: serde_json::Value = serde_json::from_str(&codex_mcp_json("aca-delegate", "/bin/aca", &args)).unwrap();
        let s = &j["mcpServers"]["aca-delegate"];
        assert_eq!((s["command"].as_str(), s["args"][2].as_str()), (Some("/bin/aca"), Some("aca.delegate")));
        assert!(s["env_vars"].as_array().unwrap().iter().any(|v| v == "ACA_SESSION_ID") && s.get("env").is_none());
    }

    #[test]
    fn the_codex_copy_is_rebuilt_only_when_the_plugin_changes_and_the_link_never_clobbers() {
        let tmp = std::env::temp_dir().join(format!("aca-mount-{}", paths::short_id()));
        let src = tmp.join("src");
        write(&src.join(".claude-plugin/plugin.json"), "{\"name\":\"x\"}").unwrap();
        write(&src.join("commands/hi.md"), "---\ndescription: say hi\n---\nhi\n").unwrap();
        write(&src.join(".mcp.json"), "{}").unwrap();
        let dst = tmp.join("dst");
        copy_tree(&src, &dst, &[".git", ".mcp.json"]).unwrap();
        commands_to_skills(&dst).unwrap();
        assert!(dst.join("skills/hi/SKILL.md").is_file() && dst.join("commands/hi.md").is_file() && !dst.join(".mcp.json").exists());
        assert_eq!(fingerprint(&src), fingerprint(&src));
        write(&src.join("commands/more.md"), "x").unwrap();
        assert_ne!(fingerprint(&src), fingerprint(&dst));
        // Something else is already at that spot in CODEX_HOME: left alone
        let home = tmp.join("codex");
        write(&home.join("plugins/cache/aca/keep"), "mine").unwrap();
        assert!(codex_link(&home).is_err());
        assert!(home.join("plugins/cache/aca/keep").is_file());
        // A link elsewhere whose target still exists: also left alone; one whose target is gone: replaced with ours
        let other = tmp.join("codex2");
        let link = other.join("plugins/cache/aca");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        let mine = tmp.join("mine");
        std::os::unix::fs::symlink(&src, &link).unwrap();
        assert!(link_to(&other, &mine).is_err());
        assert_eq!(std::fs::read_link(&link).unwrap(), src);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(tmp.join("gone"), &link).unwrap();
        link_to(&other, &mine).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), mine);
        assert!(mine.is_dir());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
