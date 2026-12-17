//! Native Claude plugins and minimal plugin shells for user skills.

use std::path::{Path, PathBuf};

use aca_harness::mount as render;

use super::cache::{self, fingerprint, lift_all, write};
use crate::paths::{self, Res};
use crate::plugin::{Entry, Manifest, safe};
use crate::runtime::ArtifactRef;

/// All of Claude's copies live here: `<data dir>/claude-plugins`
pub fn claude_root() -> PathBuf {
    paths::data_dir().join("claude-plugins")
}

pub(super) fn plugin(e: &Entry, src: &Path, m: &Manifest, auto: bool, build: bool) -> Res<ArtifactRef> {
    if !auto {
        return Ok(ArtifactRef {
            source_id: e.id.clone(),
            kind: "claude".into(),
            path: src.into(),
            hash: fingerprint(src)?,
            version: m.version.clone(),
        });
    }
    cache::project(&claude_root().join(safe(&e.id)), &e.id, "claude-auto", &m.version, src, "", auto, build, |tmp| {
        ["commands", "skills"].iter().try_for_each(|d| lift_all(&tmp.join(d)))
    })
}

pub fn claude_copy(e: &Entry, src: &Path, m: &Manifest) -> Res<String> {
    Ok(plugin(e, src, m, true, true)?.path.to_string_lossy().into_owned())
}

pub(super) fn user_manifest(tmp: &Path, name: &str) -> Res<()> {
    write(&tmp.join(".claude-plugin/plugin.json"), &render::plugin_json(name, "0.0.0", name))
}
