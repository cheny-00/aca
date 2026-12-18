//! Only digests and the downstream's public MCP schema cross the cache boundary.
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::paths::{self, Res};
use crate::tr;

const FORMAT: u32 = 1;
const TTL: u64 = 86400;
pub(super) const MAX_TOOLS: usize = 10_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    #[default]
    Stopped,
    Starting,
    Ready,
    Draining,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaState {
    #[default]
    Missing,
    Valid,
    Stale,
}

pub(super) fn digest(value: impl Serialize) -> String {
    let mut value = serde_json::to_value(value).unwrap();
    value.sort_all_objects();
    format!("{:x}", Sha256::digest(serde_json::to_vec(&value).unwrap()))
}

#[derive(Clone, Default, PartialEq, Eq, Hash, Serialize)]
pub(super) struct SchemaCacheKey {
    pub provider_id: String,
    pub effective_cmd_digest: String,
    pub plugin_version: String,
    pub settings_digest: String,
    pub env_digest: String,
    pub scope_kind: String,
    pub effective_canonical_cwd: String,
    pub context_digest: String,
    pub protocol_version: String,
    pub cache_format_version: u32,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Schema {
    cache_format_version: u32,
    pub key_hash: String,
    pub protocol_version: String,
    pub schema_digest: String,
    cached_at: u64,
    ttl_secs: u64,
    pub tools: Vec<Value>,
}

impl Schema {
    pub fn valid_at(&self, now: u64) -> bool {
        self.cache_format_version == FORMAT && now.checked_sub(self.cached_at).is_some_and(|age| age < self.ttl_secs.min(TTL))
    }
}

fn directory() -> PathBuf {
    super::dir().join("schemas")
}

impl SchemaCacheKey {
    pub fn new() -> Self {
        Self { cache_format_version: FORMAT, ..Self::default() }
    }

    fn hash(&self, protocol: &str) -> String {
        digest(Self { protocol_version: protocol.into(), ..self.clone() })
    }

    pub fn schema(&self, protocol_version: String, tools: Vec<Value>) -> Schema {
        Schema {
            cache_format_version: FORMAT,
            key_hash: self.hash(&protocol_version),
            protocol_version,
            schema_digest: digest(&tools),
            cached_at: paths::now(),
            ttl_secs: TTL,
            tools,
        }
    }

    // Prefix by the version-independent hash so a cold gateway can find the last negotiation.
    fn entries(&self) -> impl Iterator<Item = PathBuf> {
        let prefix = format!("{}.", digest(self));
        fs::read_dir(directory()).into_iter().flatten().flatten().filter_map(move |e| {
            let name = e.file_name();
            let name = name.to_str()?;
            (name.starts_with(&prefix) && filename(name).is_some()).then(|| e.path())
        })
    }

    pub fn load(&self) -> Option<Schema> {
        self.entries().find_map(|p| {
            let schema = read(&p)?;
            (schema.valid_at(paths::now()) && schema.key_hash == self.hash(&schema.protocol_version)).then_some(schema)
        })
    }

    pub fn invalidate(&self) {
        for p in self.entries() {
            let _ = fs::remove_file(p);
        }
    }

    pub fn save(&self, schema: &Schema) -> std::io::Result<()> {
        // Legacy servers with no negotiated version remain live-only.
        if schema.protocol_version.is_empty() {
            self.invalidate();
            return Ok(());
        }
        let path = directory().join(format!("{}.{}.json", digest(self), schema.key_hash));
        for old in self.entries().filter(|p| *p != path) {
            fs::remove_file(old)?;
        }
        paths::write_private(&path, &serde_json::to_string(schema)?)
    }
}

fn filename(name: &str) -> Option<&str> {
    let (prefix, hash) = name.strip_suffix(".json")?.split_once('.')?;
    [prefix, hash].iter().all(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hash)
}

fn read(path: &Path) -> Option<Schema> {
    let hash = filename(path.file_name()?.to_str()?)?;
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > super::serve::MAX_LINE as u64 + 4096 {
        return None;
    }
    let s: Schema = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (s.key_hash == hash
        && !s.protocol_version.is_empty()
        && s.tools.len() <= MAX_TOOLS
        && s.tools.iter().all(|t| t["name"].as_str().is_some_and(|n| !n.is_empty()))
        && s.schema_digest == digest(&s.tools))
    .then_some(s)
}

/// Remove invalid or expired schemas and old schemas outside the scheduler's live set.
pub fn gc(live_keys: &HashSet<String>, max_age: Duration) -> Res<usize> {
    if super::dir().is_symlink() || directory().is_symlink() {
        return Ok(0);
    }
    let error = |e: std::io::Error| tr!("无法清理工具缓存：{e}", "cannot clean schema cache: {e}");
    let files = match fs::read_dir(directory()) {
        Ok(files) => files,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(error(e)),
    };
    let now = paths::now();
    let mut removed = 0;
    for entry in files {
        let entry = entry.map_err(error)?;
        if !entry.file_type().map_err(error)?.is_file() || entry.file_name().to_str().and_then(filename).is_none() {
            continue;
        }
        let path = entry.path();
        if read(&path).is_some_and(|s| s.valid_at(now) && (live_keys.contains(&s.key_hash) || now - s.cached_at < max_age.as_secs())) {
            continue;
        }
        match fs::remove_file(path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(error(e)),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_content_and_gc_preserve_only_live_unexpired_entries() {
        paths::keep_in(std::env::temp_dir().join(format!("aca-core-unit-{}", std::process::id())));
        let key = SchemaCacheKey { provider_id: paths::uuid4(), ..SchemaCacheKey::new() };
        let mut s = key.schema("v1".into(), vec![json!({"name":"a","inputSchema":{"b":2,"a":1}})]);
        assert_eq!(s.schema_digest, digest(json!([{"inputSchema":{"a":1,"b":2},"name":"a"}])));
        assert!(!s.valid_at(s.cached_at - 1));
        assert!(s.valid_at(s.cached_at + TTL - 1));
        assert!(!s.valid_at(s.cached_at + TTL));
        key.save(&s).unwrap();
        let live = HashSet::from([s.key_hash.clone()]);
        gc(&live, Duration::ZERO).unwrap();
        assert!(key.load().is_some());
        assert_eq!(gc(&HashSet::new(), Duration::ZERO).unwrap(), 1);
        assert!(key.load().is_none());
        s.ttl_secs = 0;
        key.save(&s).unwrap();
        assert_eq!(gc(&live, Duration::MAX).unwrap(), 1);
    }
}
