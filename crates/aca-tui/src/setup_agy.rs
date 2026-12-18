//! Reversible, per-ACA_HOME edits to Antigravity's global skills.json.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::ops::Range;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use aca_core::{t, tr};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{put, skip};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Action {
    On,
    Off,
    Status,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Status {
    Off,
    Owned,
    External,
}

pub(crate) struct Bridge {
    home: PathBuf,
    target: PathBuf,
    index: PathBuf,
    record: PathBuf,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Pending,
    Committed,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recovery {
    version: u32,
    state: Phase,
    target_path: PathBuf,
    resolved_target_path: PathBuf,
    dir_created_by_aca: bool,
    existed_before: bool,
    original_sha256: String,
    original_bytes_backup: String,
    post_edit_sha256: String,
    inserted_entry_json: Value,
    aca_index_path: PathBuf,
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn conflict() -> &'static str {
    t!("skills.json 或其链接目标已变更，无法安全修改", "skills.json or its link target changed, refusing an unsafe edit")
}

fn bad_record() -> &'static str {
    t!("agy 技能恢复记录已损坏或与当前路径不符", "invalid agy skills recovery record or mismatched paths")
}

fn invalid() -> &'static str {
    t!(
        "skills.json 必须是无重复键的严格 JSON 对象，inherits 必须是数组",
        "skills.json must be a strict JSON object with unique keys and an array for inherits"
    )
}

// serde_json accepts repeated names. Check even escaped names and nested objects before trusting any path or filter.
fn strict(text: &str) -> Result<(Value, Option<usize>)> {
    let value: Value = serde_json::from_str(text).map_err(|_| anyhow::anyhow!(invalid()))?;
    ensure!(value.is_object(), invalid());
    let bytes = text.as_bytes();
    let mut stack = Vec::new();
    let mut inherits = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => stack.push(HashSet::<String>::new()),
            b'}' => {
                stack.pop();
            }
            b'"' => {
                let end = skip(bytes, i).context(invalid())?;
                if let Some(rest) = text[end..].trim_start().strip_prefix(':') {
                    let key: String = serde_json::from_str(&text[i..end])?;
                    if stack.len() == 1 && key == "inherits" {
                        inherits = Some(text.len() - rest.trim_start().len());
                    }
                    ensure!(stack.last_mut().context(invalid())?.insert(key), invalid());
                }
                i = end;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    Ok((value, inherits))
}

/// Ranges refer to the original UTF-8, so even number spellings and whitespace outside an edit survive.
struct Document<'a> {
    text: &'a str,
    root: Value,
    array: Option<usize>,
    nodes: Vec<Range<usize>>,
}

impl<'a> Document<'a> {
    fn parse(text: &'a str) -> Result<Self> {
        let (root, array) = strict(text)?;
        let mut nodes = vec![];
        if let Some(open) = array {
            let mut at = open + 1;
            for _ in root["inherits"].as_array().context(invalid())? {
                let start = text.len() - text[at..].trim_start().len();
                let end = skip(text.as_bytes(), start).context(invalid())?;
                nodes.push(start..end);
                at = text.len() - text[end..].trim_start().len() + 1;
            }
        }
        Ok(Self { text, root, array, nodes })
    }

    fn matching(&self, b: &Bridge) -> Result<Vec<usize>> {
        let mut hits = vec![];
        let index = b.index.canonicalize().ok();
        let equivalent = |path: &Path| path == b.index || index.as_ref().is_some_and(|p| path.canonicalize().is_ok_and(|real| real == *p));
        for (i, node) in self.root["inherits"].as_array().into_iter().flatten().enumerate() {
            let Some(path) = node["path"].as_str() else { continue };
            let path = path.strip_prefix("~/").map_or_else(|| PathBuf::from(path), |p| b.home.join(p));
            if !path.is_absolute() || !equivalent(&path) {
                continue;
            }
            ensure!(
                node.get("include_only").is_none() && node.get("exclude").is_none(),
                t!(
                    "同一 agy 索引已有 include_only 或 exclude，保留原过滤条件",
                    "this agy index already has include_only or exclude, keeping its filters"
                )
            );
            hits.push(i);
        }
        Ok(hits)
    }

    fn append(&self, node: &Value) -> Result<String> {
        let Some(open) = self.array else {
            return put(self.text, "inherits", Some(&format!("[{node}]"))).context(invalid());
        };
        let mut text = self.text.to_owned();
        match self.nodes.last() {
            Some(last) => text.insert_str(last.end, &format!(",{node}")),
            None => text.insert_str(open + 1, &node.to_string()),
        }
        Ok(text)
    }

    fn remove(&self, i: usize) -> String {
        let mut range = self.nodes[i].clone();
        if i > 0 {
            range.start = self.nodes[i - 1].end;
        } else if let Some(next) = self.nodes.get(1) {
            range.end = next.start;
        }
        let mut text = self.text.to_owned();
        text.replace_range(range, "");
        text
    }
}

struct Snapshot {
    resolved: PathBuf,
    link: Option<PathBuf>,
    mode: u32,
    text: Option<String>,
    sha256: String,
}

impl Snapshot {
    fn read(path: &Path) -> Result<Self> {
        let (resolved, link, mode, text) = match fs::symlink_metadata(path) {
            Ok(meta) => {
                let link = meta.is_symlink().then(|| fs::read_link(path)).transpose()?;
                let resolved = path.canonicalize()?;
                let meta = fs::metadata(&resolved)?;
                ensure!(meta.is_file(), conflict());
                (resolved, link, meta.permissions().mode(), Some(fs::read_to_string(path)?))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let dir = path.parent().unwrap();
                (dir.canonicalize()?.join("skills.json"), None, 0o600, None)
            }
            Err(e) => return Err(e.into()),
        };
        let sha256 = digest(text.as_deref().unwrap_or_default());
        Ok(Self { resolved, link, mode, text, sha256 })
    }

    fn verify(&self, target: &Path) -> Result<()> {
        let now = Self::read(target).context(conflict())?;
        ensure!(
            self.sha256 == now.sha256
                && self.text.is_some() == now.text.is_some()
                && self.resolved == now.resolved
                && self.link == now.link
                && self.mode == now.mode,
            conflict()
        );
        Ok(())
    }
}

/// Keep the temp file private while writing, then verify immediately before swapping it into place.
fn atomic(path: &Path, text: &str, mode: u32, verify: impl FnOnce() -> Result<()>) -> Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().unwrap();
    let (tmp, mut file) = loop {
        let tmp = dir.join(format!(".aca-skills-{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };
    let result = (|| {
        file.write_all(text.as_bytes())?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        verify()?;
        fs::rename(&tmp, path)?;
        File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

impl Bridge {
    pub(crate) fn configure(&self, action: Action) -> aca_core::paths::Res<String> {
        use aca_core::mount::{Catalog, agy};
        if action == Action::On {
            self.apply(Action::Status)?;
            agy::sync_agy_global(&Catalog::load()?)?;
        }
        let status = self.apply(action)?;
        // An existing user-managed inherits entry must never become an ACA recovery record.
        let external = self.record.with_extension("external");
        if status == Status::External && action == Action::On {
            aca_core::paths::write_private(&external, "on").map_err(|e| tr!("无法记录 agy 设置，{e}", "cannot save agy setting, {e}"))?;
        } else if let Err(e) = fs::remove_file(external)
            && e.kind() != ErrorKind::NotFound
        {
            return Err(tr!("无法清除 agy 设置，{e}", "cannot clear agy setting, {e}"));
        }
        Ok(match status {
            Status::Owned => t!("已开启 agy 全局技能", "agy global skills enabled"),
            Status::Off => t!("已关闭 agy 全局技能", "agy global skills disabled"),
            Status::External => t!("保留已有的 agy 技能继承项", "kept your existing agy skills inheritance"),
        }
        .into())
    }

    pub(crate) fn new(home: &Path, data: &Path, state: &Path) -> Self {
        Self {
            home: home.into(),
            target: home.join(".gemini/config/skills.json"),
            index: data.join("agy-skills.json"),
            record: state.join("setup/agy-skills.json"),
        }
    }

    fn load(&self) -> Result<Option<Recovery>> {
        match fs::symlink_metadata(&self.record) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(meta) => ensure!(meta.is_file(), bad_record()),
        }
        let text = fs::read_to_string(&self.record)?;
        let (value, _) = strict(&text).context(bad_record())?;
        let r: Recovery = serde_json::from_value(value).map_err(|_| anyhow::anyhow!(bad_record()))?;
        ensure!(
            r.version == 1
                && r.target_path == self.target
                && r.aca_index_path == self.index
                && r.inserted_entry_json == json!({"path": self.index})
                && r.existed_before != r.original_bytes_backup.is_empty()
                && !(r.existed_before && r.dir_created_by_aca)
                && digest(&r.original_bytes_backup) == r.original_sha256,
            bad_record()
        );
        let original = Document::parse(if r.existed_before { &r.original_bytes_backup } else { "{}\n" }).context(bad_record())?;
        ensure!(
            original.matching(self)?.is_empty() && digest(&original.append(&r.inserted_entry_json)?) == r.post_edit_sha256,
            bad_record()
        );
        Ok(Some(r))
    }

    fn save(&self, r: &Recovery) -> Result<()> {
        fs::create_dir_all(self.record.parent().unwrap())?;
        atomic(&self.record, &serde_json::to_string_pretty(r)?, 0o600, || Ok(()))
            .context(t!("无法保存 agy 技能恢复记录", "could not persist agy skills recovery record"))
    }

    fn forget(&self, remove_dir: bool) -> Result<()> {
        if remove_dir {
            match fs::remove_dir(self.target.parent().unwrap()) {
                Err(e) if !matches!(e.kind(), ErrorKind::DirectoryNotEmpty | ErrorKind::NotFound) => return Err(e.into()),
                _ => {}
            }
        }
        fs::remove_file(&self.record)?;
        Ok(())
    }

    pub(crate) fn apply(&self, action: Action) -> aca_core::paths::Res<Status> {
        self.edit(action, || Ok(())).map_err(|e| tr!("无法处理 {}，{e:#}", "could not process {}, {e:#}", self.target.display()))
    }

    fn edit(&self, action: Action, before_swap: impl FnOnce() -> Result<()>) -> Result<Status> {
        ensure!(
            self.home.is_absolute() && self.index.is_absolute() && self.index.to_str().is_some(),
            t!("agy 技能配置需要绝对路径", "agy skill configuration requires absolute paths")
        );
        // One target per HOME. This stable lock covers missing files and survives renames across different ACA_HOMEs.
        let anchor = File::open(&self.home)?;
        anchor.lock()?;
        let _target_lock = if self.target.try_exists()? {
            ensure!(fs::metadata(&self.target)?.is_file(), conflict());
            let file = File::open(&self.target)?;
            file.lock()?;
            Some(file)
        } else {
            None
        };
        let record = self.load()?;
        let dir = self.target.parent().unwrap();
        let mut created = false;
        if !dir.try_exists()? {
            ensure!(record.is_none(), conflict());
            if action != Action::On {
                return Ok(Status::Off);
            }
            fs::create_dir_all(dir.parent().unwrap())?;
            fs::create_dir(dir)?;
            created = true;
        }
        let current = Snapshot::read(&self.target)?;
        ensure!(!created || current.text.is_none(), conflict());
        let doc = Document::parse(current.text.as_deref().unwrap_or("{}\n"))?;
        let hits = doc.matching(self)?;
        let verify = || {
            before_swap()?;
            current.verify(&self.target)
        };

        let install = |mut r: Recovery, next: &str, verify| {
            atomic(&current.resolved, next, current.mode, verify)?;
            r.state = Phase::Committed;
            self.save(&r)?;
            Ok(Status::Owned)
        };

        if let Some(mut r) = record {
            ensure!(r.resolved_target_path == current.resolved, conflict());
            if r.state == Phase::Pending && current.sha256 == r.original_sha256 && current.text.is_some() == r.existed_before {
                // Nothing was installed. Retry with the same backup, or discard just the unfinished transaction.
                if action != Action::On {
                    self.forget(r.dir_created_by_aca)?;
                    return Ok(Status::Off);
                }
                let next = doc.append(&r.inserted_entry_json)?;
                return install(r, &next, verify);
            }
            let unchanged = current.sha256 == r.post_edit_sha256;
            if r.state == Phase::Pending {
                ensure!(unchanged, conflict());
                r.state = Phase::Committed;
                self.save(&r)?;
            }
            let [i] = hits.as_slice() else { bail!(conflict()) };
            ensure!(doc.root["inherits"][*i] == r.inserted_entry_json, conflict());
            if action != Action::Off {
                return Ok(Status::Owned);
            }
            let empty = !r.existed_before && doc.nodes.len() == 1 && doc.root.as_object().unwrap().len() == 1;
            if empty {
                verify()?;
                fs::remove_file(&current.resolved)?;
                File::open(dir)?.sync_all()?;
            } else {
                let next = if unchanged { r.original_bytes_backup } else { doc.remove(*i) };
                atomic(&current.resolved, &next, current.mode, verify)?;
            }
            self.forget(empty && r.dir_created_by_aca)?;
            return Ok(Status::Off);
        }

        if !hits.is_empty() {
            return Ok(Status::External);
        }
        if action != Action::On {
            return Ok(Status::Off);
        }
        let node = json!({"path": self.index});
        let next = doc.append(&node)?;
        let r = Recovery {
            version: 1,
            state: Phase::Pending,
            target_path: self.target.clone(),
            resolved_target_path: current.resolved.clone(),
            dir_created_by_aca: created,
            existed_before: current.text.is_some(),
            original_sha256: current.sha256.clone(),
            original_bytes_backup: current.text.clone().unwrap_or_default(),
            post_edit_sha256: digest(&next),
            inserted_entry_json: node,
            aca_index_path: self.index.clone(),
        };
        if let Err(e) = self.save(&r) {
            if created && !self.record.try_exists()? {
                let _ = fs::remove_dir(dir);
            }
            return Err(e);
        }
        install(r, &next, verify)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, symlink};

    use super::*;
    use Action::*;

    struct Home(PathBuf);

    impl Home {
        fn new() -> Self {
            let home = std::env::temp_dir().join(format!("aca-agy-{}", aca_core::paths::short_id()));
            fs::create_dir(&home).unwrap();
            Self(home.canonicalize().unwrap())
        }

        fn bridge(&self, name: &str) -> Bridge {
            let base = self.0.join(name);
            Bridge::new(&self.0, &base.join("data"), &base.join("state"))
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn json(path: &Path) -> Value {
        serde_json::from_str(&read(path)).unwrap()
    }

    #[test]
    fn missing_config_is_created_and_only_our_empty_directory_is_removed() {
        let home = Home::new();
        let b = home.bridge("aca space");
        let dir = b.target.parent().unwrap();
        assert_eq!(b.apply(Status).unwrap(), super::Status::Off);
        assert!(!dir.exists());
        for existing in [false, true] {
            if existing {
                fs::create_dir(dir).unwrap();
            }
            b.apply(On).unwrap();
            assert_eq!(json(&b.target), json!({"inherits":[{"path": b.index}]}));
            let saved = json(&b.record);
            assert_eq!(saved["dir_created_by_aca"], !existing);
            assert_eq!(saved["existed_before"], false);
            assert_eq!(saved["state"], "committed");
            assert_eq!(fs::metadata(&b.record).unwrap().mode() & 0o777, 0o600);
            b.apply(Off).unwrap();
            assert!(!b.target.exists() && !b.record.exists());
            assert_eq!(dir.exists(), existing);
        }
    }

    #[test]
    fn repeated_on_keeps_the_first_backup_and_off_is_byte_exact_through_a_symlink() {
        let home = Home::new();
        let b = home.bridge("aca");
        let file = b.target.with_file_name("shared.json");
        let original = " \r\n{\r\n\t\"n\": 1.20e+3, \"inh\\u0065rits\" : [ {\"path\":\"./x\"}  ]\r\n}\r\n";
        write(&file, original);
        fs::set_permissions(&file, Permissions::from_mode(0o640)).unwrap();
        symlink("shared.json", &b.target).unwrap();
        b.apply(On).unwrap();
        let edited = read(&file);
        assert_eq!(edited, original.replace("}  ]", &format!("}},{}  ]", json!({"path":b.index}))));
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o640);
        let backup = read(&b.record);
        let ino = fs::metadata(&b.record).unwrap().ino();
        b.apply(On).unwrap();
        assert_eq!(read(&b.record), backup);
        assert_eq!(fs::metadata(&b.record).unwrap().ino(), ino);
        assert_eq!(read(&file), edited);
        b.apply(Off).unwrap();
        assert_eq!(read(&file), original);
        assert_eq!(fs::read_link(&b.target).unwrap(), Path::new("shared.json"));
        assert_eq!(fs::metadata(file).unwrap().mode() & 0o777, 0o640);
    }

    #[test]
    fn malformed_or_ambiguous_input_is_never_written() {
        let home = Home::new();
        let b = home.bridge("aca");
        for s in [
            "",
            "[]",
            "not JSON",
            "{ // comment\n}",
            "{/*foo*/}",
            r#"{"x":true,}"#,
            r#"{"inherits":[{},]}"#,
            r#"{"inherits":null}"#,
            r#"{"inherits":{}}"#,
            r#"{"inherits":[],"inh\u0065rits":[]}"#,
            r#"{"x":{"k":1,"k":2}}"#,
            r#"{"inherits":[{"path":"x","path":"y"}]}"#,
        ] {
            write(&b.target, s);
            let ino = fs::metadata(&b.target).unwrap().ino();
            assert!(b.apply(On).is_err(), "{s}");
            assert_eq!(read(&b.target), s);
            assert_eq!(fs::metadata(&b.target).unwrap().ino(), ino);
            assert!(!b.record.parent().unwrap().exists());
            assert_eq!(fs::read_dir(b.target.parent().unwrap()).unwrap().count(), 1);
        }
    }

    #[test]
    fn existing_paths_and_filters_are_never_claimed_or_widened() {
        let home = Home::new();
        let b = home.bridge("aca");
        write(&b.index, "{}");
        let alias = b.home.join("other.json");
        symlink(&b.index, &alias).unwrap();
        for path in [b.index.to_str().unwrap(), "~/aca/data/agy-skills.json", alias.to_str().unwrap()] {
            let original = json!({"inherits":[{"path": path}]}).to_string();
            write(&b.target, &original);
            for action in [On, Status, Off] {
                assert_eq!(b.apply(action).unwrap(), super::Status::External);
            }
            assert_eq!(read(&b.target), original);
            for filter in ["include_only", "exclude"] {
                let text = json!({"inherits":[{"path":path, filter:["one"]}]}).to_string();
                write(&b.target, &text);
                assert!(b.apply(On).unwrap_err().contains("include_only"));
                assert_eq!(read(&b.target), text);
            }
            assert!(!b.record.exists());
        }
        let relative = r#"{"inherits":[{"path":"aca/data/agy-skills.json"}]}"#;
        write(&b.target, relative);
        b.apply(On).unwrap();
        assert_eq!(json(&b.target)["inherits"].as_array().unwrap().len(), 2);
        b.apply(Off).unwrap();
        assert_eq!(read(&b.target), relative);
    }

    #[test]
    fn pending_is_durable_before_swap_and_all_actions_reconcile_a_failed_install() {
        let home = Home::new();
        let b = home.bridge("aca");
        for action in [Status, Off, On] {
            let err = b
                .edit(On, || {
                    assert!(!b.target.exists());
                    assert_eq!(json(&b.record)["state"], "pending");
                    assert_eq!(fs::metadata(&b.record)?.mode() & 0o777, 0o600);
                    bail!("swap failed")
                })
                .unwrap_err();
            assert_eq!(err.to_string(), "swap failed");
            assert!(!b.target.exists());
            let status = b.apply(action).unwrap();
            if action == On {
                assert_eq!(status, super::Status::Owned);
                assert_eq!(json(&b.record)["state"], "committed");
                b.apply(Off).unwrap();
            } else {
                assert_eq!(status, super::Status::Off);
            }
            assert!(!b.record.exists());
            assert!(!b.target.parent().unwrap().exists());
        }
    }

    #[test]
    fn pending_after_a_successful_swap_is_committed_without_losing_the_backup() {
        let home = Home::new();
        let b = home.bridge("aca");
        let original = "{ \"inherits\": [ ] }\n";
        write(&b.target, original);
        for action in [Status, On, Off] {
            b.apply(On).unwrap();
            let mut r = json(&b.record);
            r["state"] = json!("pending");
            write(&b.record, &r.to_string());
            b.apply(action).unwrap();
            if action != Off {
                assert_eq!(json(&b.record)["state"], "committed");
                b.apply(Off).unwrap();
            }
            assert_eq!(read(&b.target), original);
            assert!(!b.record.exists());
        }
    }

    #[test]
    fn a_racing_writer_or_link_retarget_wins_even_with_identical_link_contents() {
        let home = Home::new();
        let b = home.bridge("aca");
        let first = b.target.with_file_name("first");
        let second = b.target.with_file_name("second");
        write(&first, "{}");
        write(&second, "{}");
        symlink(&first, &b.target).unwrap();
        assert!(
            b.edit(On, || {
                fs::remove_file(&b.target)?;
                symlink(&second, &b.target)?;
                Ok(())
            })
            .is_err()
        );
        assert_eq!((read(&first), read(&second)), ("{}".into(), "{}".into()));
        assert!(b.apply(Off).is_err());
        fs::remove_file(&b.target).unwrap();
        symlink(&first, &b.target).unwrap();
        b.apply(Status).unwrap();
        let user_edit = r#"{"other":true}"#;
        assert!(
            b.edit(On, || {
                write(&first, user_edit);
                Ok(())
            })
            .is_err()
        );
        assert_eq!(read(&first), user_edit);
        assert_eq!(json(&b.record)["state"], "pending");
        for action in [Status, On, Off] {
            assert!(b.apply(action).is_err());
            assert_eq!(read(&first), user_edit);
        }
        write(&first, "{}");
        b.apply(On).unwrap();
        assert!(
            b.edit(Off, || {
                write(&first, user_edit);
                Ok(())
            })
            .is_err()
        );
        assert_eq!(read(&first), user_edit);
        assert_eq!(json(&b.record)["state"], "committed");
    }

    #[test]
    fn later_user_edits_survive_and_changed_or_ambiguous_owned_nodes_are_protected() {
        let home = Home::new();
        let b = home.bridge("aca");
        b.apply(On).unwrap();
        let node = json!({"path": b.index});
        for changed in [
            json!([{"path":"changed"}]),
            json!([{"path":b.index,"enabled":false}]),
            json!([{"path":b.index,"exclude":[]}]),
            json!([node, node]),
            json!([]),
        ] {
            let text = json!({"inherits":changed}).to_string();
            write(&b.target, &text);
            assert!(b.apply(Off).is_err());
            assert!(b.apply(On).is_err());
            assert_eq!(read(&b.target), text);
        }
        let edited = format!(r#"{{"x": 1.2300, "inherits": [{node},  {{ "path":"user" }}]}}"#);
        write(&b.target, &edited);
        b.apply(On).unwrap();
        b.apply(Off).unwrap();
        assert_eq!(read(&b.target), r#"{"x": 1.2300, "inherits": [{ "path":"user" }]}"#);
        b.apply(On).unwrap();
        let changed = read(&b.target).replace("1.2300", "9.0");
        write(&b.target, &changed);
        b.apply(Off).unwrap();
        assert_eq!(read(&b.target), r#"{"x": 9.0, "inherits": [{ "path":"user" }]}"#);
    }

    #[test]
    fn bad_recovery_data_and_failed_backup_writes_leave_the_target_alone() {
        let home = Home::new();
        let b = home.bridge("aca");
        write(&b.target, "{}");
        let dir = b.record.parent().unwrap();
        write(dir, "blocked");
        assert!(b.apply(On).is_err());
        assert_eq!(read(&b.target), "{}");
        fs::remove_file(dir).unwrap();
        b.apply(On).unwrap();
        let installed = read(&b.target);
        let saved = json(&b.record);
        write(&b.record, "{");
        assert!(b.apply(Off).is_err());
        for (field, value) in [
            ("version", json!(0)),
            ("original_bytes_backup", json!("{ }")),
            ("state", json!("unknown")),
            ("inserted_entry_json", json!({"path":"other"})),
            ("post_edit_sha256", json!("bad")),
            ("aca_index_path", json!("/other")),
            ("resolved_target_path", json!("/other")),
        ] {
            let mut broken = saved.clone();
            broken[field] = value;
            write(&b.record, &broken.to_string());
            assert!(b.apply(Off).is_err(), "{field}");
            assert_eq!(read(&b.target), installed);
            assert_eq!(json(&b.record), broken);
        }
    }

    #[test]
    fn concurrent_aca_homes_only_remove_their_own_nodes() {
        let home = Home::new();
        let a = home.bridge("a");
        let b = home.bridge("b");
        let initial = r#"{"inherits":[{"path":"user"}]}"#;
        write(&a.target, initial);
        std::thread::scope(|s| {
            let one = s.spawn(|| a.apply(On).unwrap());
            b.apply(On).unwrap();
            one.join().unwrap();
        });
        assert_eq!(json(&a.target)["inherits"].as_array().unwrap().len(), 3);
        a.apply(Off).unwrap();
        assert_eq!(json(&b.target), json!({"inherits":[{"path":"user"},{"path":b.index}]}));
        b.apply(Off).unwrap();
        assert_eq!(read(&a.target), initial);
    }

    #[test]
    fn off_leaves_other_files_and_an_intervening_creation_alone() {
        let home = Home::new();
        let b = home.bridge("aca");
        let sibling = b.target.with_file_name("user.json");
        b.apply(On).unwrap();
        write(&sibling, "{}");
        b.apply(Off).unwrap();
        assert!(!b.target.exists());
        assert_eq!(read(&sibling), "{}");
        assert!(
            b.edit(On, || {
                write(&b.target, "{}");
                Ok(())
            })
            .is_err()
        );
        assert_eq!(read(&b.target), "{}");
        assert!(b.apply(Off).is_err());
        assert_eq!(read(&b.target), "{}");
    }
}
