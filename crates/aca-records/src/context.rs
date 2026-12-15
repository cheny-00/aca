//! Local-only selected context handoff (X1).
//!
//! Builds a verified, strictly budgeted context bundle from explicit 1-based turn ranges
//! and tracked Git workspace diffs (including staged changes; never untracked files) of
//! registered ACA sessions, enforces caller and target ACL visibility plus transcript/path
//! attribution checks, and commits a program-named `0600` atomic file under
//! `<state_dir>/context/` only when explicitly written.
//!
//! Reusable by both `aca context` and the X2 TUI staging basket (current-target paste or
//! opening material for a new session).

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::Value;

use aca_core::acl::{self, Actor};
use aca_core::config::Config;
use aca_core::paths;
use aca_core::store::{self, Store};
use aca_core::{t, tr};

use crate::agent::Agent;
use crate::dialog;

pub const DEFAULT_BUDGET: usize = 32 * 1024;
pub const MIN_BUDGET: usize = 128;
pub const MAX_BUDGET: usize = 256 * 1024;
pub const MAX_SELECTIONS: usize = 32;
pub const MAX_TURNS_PER_SELECTION: usize = 50;
pub const KEEP_DAYS: u64 = 30;

const KEEP: Duration = Duration::from_secs(KEEP_DAYS * 86_400);
const MAX_DIFF_READ_BYTES: usize = 2 * 1024 * 1024;
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Destination of a local context handoff bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Existing registered session (CLI `--to` and X2 current-target paste).
    Session(String),
    /// New session X2 is about to create; creating/sending remains X2's responsibility.
    NewSession { group: String, tool: String, account: String, title: String },
}

/// One ordered item selected from a registered ACA session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    /// Explicit 1-based inclusive turn range `start..=end` of `session`.
    Turns { session: String, start: usize, end: usize },
    /// Tracked Git workspace diff (including staged changes; never untracked files) of `session`.
    Diff { session: String },
}

/// Caller request for previewing or writing a context bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub target: Target,
    pub items: Vec<Selection>,
    pub budget: usize,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct TargetInfo {
    pub kind: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub title: String,
    pub group: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct TurnWindow {
    pub start: usize,
    pub end: usize,
    pub total: usize,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ItemSummary {
    pub order: usize,
    pub kind: &'static str,
    pub source_id: String,
    pub source_title: String,
    pub tool: String,
    pub account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turns: Option<TurnWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub bytes: usize,
    pub truncated: bool,
}

/// Verified preview snapshot. Passing this to [`write_preview`] re-verifies live identity,
/// attribution, paths, and permissions before committing the `0600` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub token: String,
    pub target: TargetInfo,
    pub budget: usize,
    pub bytes: usize,
    pub truncated: bool,
    pub items: Vec<ItemSummary>,
    pub content: String,
    canonical_request: Request,
    pinned: PinnedPlan,
}

/// Result of atomically writing a verified `0600` context bundle file.
#[derive(Clone, Debug, Serialize)]
pub struct Delivered {
    pub path: PathBuf,
    pub token: String,
    pub target: TargetInfo,
    pub budget: usize,
    pub bytes: usize,
    pub truncated: bool,
    pub items: Vec<ItemSummary>,
    pub content: String,
    /// Concise note X2 can paste into the target or pass as a new session's opening material.
    pub handoff_note: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PinnedTarget {
    kind: &'static str,
    id: String,
    group: String,
    tool: String,
    account: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PinnedItem {
    kind: &'static str,
    source_id: String,
    group: String,
    tool: String,
    account: String,
    conv: String,
    canon_path: PathBuf,
    turns: Option<(usize, usize, usize)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PinnedPlan {
    target: PinnedTarget,
    items: Vec<PinnedItem>,
}

struct RenderedSection {
    summary: ItemSummary,
    heading: String,
    body: String,
    pre_truncated: bool,
    pinned: PinnedItem,
    canonical_selection: Selection,
}

/// Directory holding local X1 context handoff bundles (`<state_dir>/context`).
pub fn context_dir() -> PathBuf {
    paths::state_dir().join("context")
}

/// Validates that a selector names a registered ACA session, never a file or directory path.
pub fn validate_session_selector(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed != raw
        || trimmed.contains(['/', '\\', '\0'])
        || trimmed.contains("..")
        || trimmed.starts_with(['.', '~'])
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(tr!(
            "选择器只接受已登记的 ACA 会话 ID,不接受文件或路径:{raw}",
            "selector only accepts a registered ACA session id, not a file or path: {raw}"
        ));
    }
    Ok(trimmed)
}

/// Parses `--turns <source_id>:<start>..<end>` (1-based inclusive).
pub fn parse_turns_spec(raw: &str) -> Result<Selection, String> {
    let (sess, range) = raw.rsplit_once(':').ok_or_else(|| {
        tr!("--turns 须写为 <源ID>:<起>..<止>(例如 ab12:1..3):{raw}", "--turns must be <SOURCE_ID>:<START>..<END> (e.g. ab12:1..3): {raw}")
    })?;
    let session = validate_session_selector(sess)?.to_string();
    let (a, b) = range.split_once("..=").or_else(|| range.split_once("..")).ok_or_else(|| {
        tr!("轮次须指定明确的 <起>..<止> 范围:{raw}", "turns must specify an explicit <START>..<END> range: {raw}")
    })?;
    if a.is_empty() || b.is_empty() {
        return Err(tr!(
            "轮次范围不能为空端点,不允许整段复制:{raw}",
            "open-ended turn ranges are not allowed; specify explicit <START>..<END>: {raw}"
        ));
    }
    let start = a.parse::<usize>().ok().filter(|&n| n >= 1)
        .ok_or_else(|| tr!("起始轮次须为正整数:{raw}", "start turn must be a positive integer: {raw}"))?;
    let end = b.parse::<usize>().ok().filter(|&n| n >= start)
        .ok_or_else(|| tr!("结束轮次须不小于起始轮次:{raw}", "end turn must be >= start turn: {raw}"))?;
    if end - start + 1 > MAX_TURNS_PER_SELECTION {
        return Err(tr!(
            "单次最多选择 {MAX_TURNS_PER_SELECTION} 轮(请求了 {} 轮)",
            "at most {MAX_TURNS_PER_SELECTION} turns per selection (requested {})",
            end - start + 1
        ));
    }
    Ok(Selection::Turns { session, start, end })
}

/// Parses `--diff <source_id>`.
pub fn parse_diff_spec(raw: &str) -> Result<Selection, String> {
    Ok(Selection::Diff { session: validate_session_selector(raw)?.to_string() })
}

/// One local ACL-visible registered source session available to the X2 staging basket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceEntry {
    pub id: String,
    pub title: String,
    pub group: String,
    pub tool: String,
    pub account: String,
    pub dir: String,
}

/// One 1-based selectable turn of a verified registered source session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnEntry {
    pub index: usize,
    pub snippet: String,
}

/// Lightweight live ACL snapshot for periodic basket refresh (SQLite & sandbox metadata only;
/// never calls backend/tmux, never reads transcripts, never runs Git).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveAccess {
    pub target_ok: bool,
    pub sources: Vec<(String, String)>,
    pub groups: Vec<String>,
}

/// Evaluates lightweight live visibility for `target`, visible `(source_id, group)` pairs, and visible groups.
pub fn live_access(store: &Store, cfg: &Config, target: Option<&Target>) -> Result<LiveAccess, String> {
    let caller_actor = store.live_actor()?;
    let policy = store.visibility_policy()?;
    let groups: Vec<String> = store.groups()?.into_iter().map(|g| g.path).collect();

    let target_check = match target {
        Some(Target::Session(raw_key)) => {
            if validate_session_selector(raw_key).is_err() {
                return Ok(LiveAccess { target_ok: false, sources: Vec::new(), groups });
            }
            let Ok(s) = store.get(raw_key) else {
                return Ok(LiveAccess { target_ok: false, sources: Vec::new(), groups });
            };
            if aca_core::sandbox::cage_of_session(cfg, &s).is_some() {
                return Ok(LiveAccess { target_ok: false, sources: Vec::new(), groups });
            }
            let Ok((ag, _)) = aca_core::agent::of(cfg, &s) else {
                return Ok(LiveAccess { target_ok: false, sources: Vec::new(), groups });
            };
            if aca_core::agent::account(cfg, &*ag, &s.account).is_err() {
                return Ok(LiveAccess { target_ok: false, sources: Vec::new(), groups });
            }
            let actor = Actor::session(s.id.clone(), s.group);
            let target_store = if store.is_disk() {
                Some(Store::open()?.scoped_to_session(&s.id)?)
            } else {
                None
            };
            Some((actor, target_store))
        }
        Some(Target::NewSession { group, tool, account, .. }) => {
            let norm_group = acl::normalize_group(group);
            if !norm_group.is_empty() && store.can_create_in_group(&norm_group).is_err() {
                return Ok(LiveAccess { target_ok: false, sources: Vec::new(), groups });
            }
            if !tool.is_empty() {
                let Ok((ag, _)) = aca_core::agent::resolve(cfg, tool) else {
                    return Ok(LiveAccess { target_ok: false, sources: Vec::new(), groups });
                };
                if aca_core::agent::account(cfg, &*ag, account).is_err()
                    || aca_core::sandbox::cage_of(cfg, ag.name(), account).is_some()
                {
                    return Ok(LiveAccess { target_ok: false, sources: Vec::new(), groups });
                }
            }
            Some((Actor::session("", norm_group), None))
        }
        None => None,
    };

    let mut sources = Vec::new();
    for s in store.sessions(false)? {
        if !policy.can_see_session(&caller_actor, &s.group) {
            continue;
        }
        if let Some((target_actor, target_store)) = &target_check
            && (!policy.can_see_session(target_actor, &s.group)
                || target_store.as_ref().is_some_and(|ts| !ts.get(&s.id).ok().is_some_and(|got| got.id == s.id)))
        {
            continue;
        }
        if aca_core::sandbox::cage_of_session(cfg, &s).is_some() {
            continue;
        }
        sources.push((s.id, s.group));
    }
    Ok(LiveAccess { target_ok: true, sources, groups })
}

/// Lists local ACL-visible registered sessions that can serve as sources (optionally filtered for `target`).
pub fn list_sources(store: &Store, cfg: &Config, target: Option<&Target>) -> Result<Vec<SourceEntry>, String> {
    let caller_actor = store.live_actor()?;
    let policy = store.visibility_policy()?;
    let target_check = match target {
        Some(t) => {
            let (info, actor, _, _) = resolve_target(store, cfg, t)?;
            let target_store = if store.is_disk() && !info.id.is_empty() {
                Some(Store::open()?.scoped_to_session(&info.id)?)
            } else {
                None
            };
            Some((actor, target_store))
        }
        None => None,
    };
    let mut out = Vec::new();
    for s in store.sessions(false)? {
        if !policy.can_see_session(&caller_actor, &s.group) {
            continue;
        }
        if let Some((target_actor, target_store)) = &target_check
            && (!policy.can_see_session(target_actor, &s.group)
                || target_store.as_ref().is_some_and(|ts| !ts.get(&s.id).ok().is_some_and(|got| got.id == s.id)))
        {
            continue;
        }
        if aca_core::sandbox::cage_of_session(cfg, &s).is_some() {
            continue;
        }
        let title = aca_core::status::one(cfg, &s, false).title;
        out.push(SourceEntry { id: s.id, title, group: s.group, tool: s.tool, account: s.account, dir: s.dir });
    }
    Ok(out)
}

/// Lists verified 1-based turns for a registered source session under live caller/target ACL and attribution checks.
pub fn list_turns(store: &Store, cfg: &Config, target: &Target, source: &str) -> Result<Vec<TurnEntry>, String> {
    validate_session_selector(source)?;
    let caller_actor = store.live_actor()?;
    let policy = store.visibility_policy()?;
    let (target_info, target_actor, _, _) = resolve_target(store, cfg, target)?;
    let target_store = if store.is_disk() && !target_info.id.is_empty() {
        Some(Store::open()?.scoped_to_session(&target_info.id)?)
    } else {
        None
    };
    let src = resolve_source_session(store, target_store.as_ref(), &policy, &target_actor, cfg, source)?;
    let canon_src_dir = verify_dir_allowed(store, cfg, &caller_actor, &target_actor, Path::new(&src.dir), false)?;
    let (agent, _conv, canon_log) = resolve_verified_transcript(cfg, &src, &canon_src_dir)?;
    let d = dialog::dialog_turns_only(&canon_log, agent)?;
    Ok(dialog::turn_snippets(&d).into_iter().map(|(index, snippet)| TurnEntry { index, snippet }).collect())
}

/// Builds a verified, strictly budgeted preview without writing any files or delivering anything.
pub fn preview(store: &Store, cfg: &Config, req: &Request) -> Result<Preview, String> {
    build_preview(store, cfg, req)
}

/// Re-verifies every permission, identity, attribution, and path live against the registry
/// and filesystem, then atomically writes a `0600` file under `<state_dir>/context/` and
/// prunes only expired files created by this feature (>30 days).
pub fn write_preview(store: &Store, cfg: &Config, pv: &Preview) -> Result<Delivered, String> {
    let fresh_store;
    let fresh_cfg;
    let (active_store, active_cfg) = if store.is_disk() {
        fresh_store = store.reopen_live()?;
        fresh_cfg = aca_core::config::load();
        (&fresh_store, &fresh_cfg)
    } else {
        let _ = store.live_actor()?;
        let _ = store.visibility_policy()?;
        (store, cfg)
    };
    let rechecked = build_preview(active_store, active_cfg, &pv.canonical_request)?;
    if rechecked.pinned != pv.pinned || rechecked.token != pv.token {
        return Err(t!("预览后上下文来源、归属或权限已变化,已取消写入", "context source, attribution, or permissions changed after preview; write aborted").into());
    }
    let (dir, path) = write_private_bundle(&rechecked.content)?;
    let _ = prune_expired_in(&dir, SystemTime::now(), Some(&path));
    let handoff_note = format_handoff_note(&path, &rechecked.target, &rechecked.items, rechecked.bytes, rechecked.truncated);
    Ok(Delivered {
        path,
        token: rechecked.token,
        target: rechecked.target,
        budget: rechecked.budget,
        bytes: rechecked.bytes,
        truncated: rechecked.truncated,
        items: rechecked.items,
        content: rechecked.content,
        handoff_note,
    })
}

/// Previews, optionally checks `expected_token` from an earlier preview, then re-verifies and writes.
pub fn deliver(store: &Store, cfg: &Config, req: &Request, expected_token: Option<&str>) -> Result<Delivered, String> {
    let pv = preview(store, cfg, req)?;
    if let Some(want) = expected_token
        && pv.token.as_str() != want.trim()
    {
        return Err(t!("预览后上下文来源、归属或权限已变化,已取消写入", "context source, attribution, or permissions changed after preview; write aborted").into());
    }
    write_preview(store, cfg, &pv)
}

/// Formats a concise bilingual note pointing the target to the `0600` local bundle file.
pub fn format_handoff_note(path: &Path, target: &TargetInfo, items: &[ItemSummary], bytes: usize, truncated: bool) -> String {
    let count = items.len();
    let trunc = if truncated { t!("(已按预算截断)", " (truncated to budget)") } else { "" };
    let dest = if target.id.is_empty() { target.title.as_str() } else { target.id.as_str() };
    tr!(
        "已准备本机上下文交接材料({count} 项,{bytes} 字节{trunc},目标 {dest}),请先读取: {}",
        "Prepared local context handoff bundle ({count} items, {bytes} bytes{trunc}, target {dest}); read: {}",
        path.display()
    )
}

/// Deletes expired (`> 30` days) bundle files created by this feature inside `<state_dir>/context/`.
pub fn prune_expired() -> usize {
    let state = paths::state_dir();
    let Ok(state_meta) = std::fs::symlink_metadata(&state) else { return 0 };
    if state_meta.file_type().is_symlink() || !state_meta.file_type().is_dir() {
        return 0;
    }
    let dir = context_dir();
    let Ok(dir_meta) = std::fs::symlink_metadata(&dir) else { return 0 };
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return 0;
    }
    let (Ok(canon_state), Ok(canon_dir)) = (std::fs::canonicalize(&state), std::fs::canonicalize(&dir)) else {
        return 0;
    };
    if canon_dir != canon_state.join("context") {
        return 0;
    }
    prune_expired_in(&canon_dir, SystemTime::now(), None)
}

/// Deletes expired (`> 30` days) bundle files created by this feature inside `dir`.
/// Never follows symlinks and never touches unrelated files.
pub fn prune_expired_in(dir: &Path, now: SystemTime, keep_path: Option<&Path>) -> usize {
    let Ok(dir_meta) = std::fs::symlink_metadata(dir) else { return 0 };
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return 0;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for entry in rd.flatten() {
        let path = entry.path();
        if keep_path.is_some_and(|k| k == path) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if !is_owned_bundle_name(name) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        let old = meta.file_type().is_file() && meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age > KEEP);
        if old && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn is_owned_bundle_name(name: &str) -> bool {
    let Some((ts, hex)) = name.strip_prefix("aca-ctx-").and_then(|s| s.strip_suffix(".md")).and_then(|r| r.split_once('-')) else {
        return false;
    };
    !ts.is_empty() && ts.bytes().all(|b| b.is_ascii_digit()) && hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn verify_delivery_dir() -> Result<PathBuf, String> {
    let state = paths::state_dir();
    let dir = context_dir();
    let base = if state.file_name() == Some(std::ffi::OsStr::new("state")) {
        state.parent().unwrap_or(&state).to_path_buf()
    } else {
        paths::home()
    };
    let rel = dir
        .strip_prefix(&base)
        .map_err(|_| tr!("状态目录路径异常:{}", "unexpected state context directory path: {}", dir.display()))?;

    let mut cur = base.clone();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() || !m.file_type().is_dir() => {
                return Err(tr!("状态目录不可写或类型非法:{}", "state context directory is not a writable real directory: {}", cur.display()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Err(err) = std::fs::create_dir(&cur)
                    && err.kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(tr!("无法创建上下文目录 {}:{err}", "can't create context directory {}: {err}", cur.display()));
                }
                if cur == dir {
                    let _ = std::fs::set_permissions(&cur, std::fs::Permissions::from_mode(0o700));
                }
                let m = std::fs::symlink_metadata(&cur)
                    .map_err(|e| tr!("无法核查上下文目录 {}:{e}", "can't inspect context directory {}: {e}", cur.display()))?;
                if m.file_type().is_symlink() || !m.file_type().is_dir() {
                    return Err(tr!("状态目录类型非法:{}", "state context directory is invalid: {}", cur.display()));
                }
            }
            Err(e) => return Err(tr!("无法访问上下文目录 {}:{e}", "can't access context directory {}: {e}", cur.display())),
        }
    }

    let canon_base = std::fs::canonicalize(&base)
        .map_err(|e| tr!("无法规范化状态根目录 {}:{e}", "can't canonicalize state base {}: {e}", base.display()))?;
    let canon_state = std::fs::canonicalize(&state)
        .map_err(|e| tr!("无法规范化状态目录 {}:{e}", "can't canonicalize state directory {}: {e}", state.display()))?;
    let canon_dir = std::fs::canonicalize(&dir)
        .map_err(|e| tr!("无法规范化上下文目录 {}:{e}", "can't canonicalize context directory {}: {e}", dir.display()))?;
    if !canon_state.starts_with(&canon_base) || canon_dir != canon_state.join("context") {
        return Err(tr!("状态目录路径越界:{}", "state context directory escapes expected state boundary: {}", dir.display()));
    }
    Ok(canon_dir)
}

fn write_private_bundle(content: &str) -> Result<(PathBuf, PathBuf), String> {
    let dir = verify_delivery_dir()?;
    let dest = dir.join(format!("aca-ctx-{}-{}{}.md", paths::now(), paths::short_id(), paths::short_id()));
    let tmp = dir.join(format!(".aca-ctx-{}-{}.tmp", std::process::id(), paths::short_id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| tr!("无法创建临时文件:{e}", "can't create temp file: {e}"))?;

    if let Err(e) = finish_write(file, content, &tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(tr!("写入上下文文件失败:{e}", "failed to write context bundle: {e}"));
    }
    Ok((dir, dest))
}

fn finish_write(mut file: File, content: &str, tmp: &Path, dest: &Path) -> std::io::Result<()> {
    file.write_all(content.as_bytes())?;
    file.flush()?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    drop(file);
    std::fs::rename(tmp, dest)
}

fn build_preview(store: &Store, cfg: &Config, req: &Request) -> Result<Preview, String> {
    if req.items.is_empty() {
        return Err(t!("至少需要一个 --turns 或 --diff 选择项", "at least one --turns or --diff selection is required").into());
    }
    if req.items.len() > MAX_SELECTIONS {
        return Err(tr!("最多选择 {MAX_SELECTIONS} 项(当前 {} 项)", "at most {MAX_SELECTIONS} selections allowed (got {})", req.items.len()));
    }
    if !(MIN_BUDGET..=MAX_BUDGET).contains(&req.budget) {
        return Err(tr!("--budget 须在 {MIN_BUDGET}..={MAX_BUDGET} 字节之间(当前 {})", "--budget must be within {MIN_BUDGET}..={MAX_BUDGET} bytes (got {})", req.budget));
    }

    let caller_actor = store.live_actor()?;
    let policy = store.visibility_policy()?;
    let (target_info, target_actor, pinned_target, canonical_target) = resolve_target(store, cfg, &req.target)?;
    let target_store = if store.is_disk() && !target_info.id.is_empty() {
        Some(Store::open()?.scoped_to_session(&target_info.id)?)
    } else {
        None
    };

    let off = crate::usage::local_offset();
    let mut rendered = Vec::with_capacity(req.items.len());
    for (idx, sel) in req.items.iter().enumerate() {
        let order = idx + 1;
        match sel {
            Selection::Turns { session, start, end } => {
                validate_session_selector(session)?;
                if *start == 0 || *end < *start || *end - *start + 1 > MAX_TURNS_PER_SELECTION {
                    return Err(tr!("轮次范围 {start}..{end} 无效(单次上限 {MAX_TURNS_PER_SELECTION} 轮)", "invalid turn range {start}..{end} (max {MAX_TURNS_PER_SELECTION} turns per selection)"));
                }
                let src = resolve_source_session(store, target_store.as_ref(), &policy, &target_actor, cfg, session)?;
                let canon_src_dir = verify_dir_allowed(store, cfg, &caller_actor, &target_actor, Path::new(&src.dir), false)?;
                let (agent, conv, canon_log) = resolve_verified_transcript(cfg, &src, &canon_src_dir)?;
                let (body, total) = dialog::render_turn_range(&dialog::dialog_turns_only(&canon_log, agent)?, agent, *start, *end, off)?;
                let title = aca_core::status::one(cfg, &src, false).title;
                let heading = tr!("## {order}. 对话轮次 · {}「{title}」· {start}..{end}/{total}\n\n", "## {order}. Turns · {} “{title}” · {start}..{end}/{total}\n\n", src.id);
                rendered.push(RenderedSection {
                    summary: ItemSummary {
                        order,
                        kind: "turns",
                        source_id: src.id.clone(),
                        source_title: title,
                        tool: src.tool.clone(),
                        account: src.account.clone(),
                        turns: Some(TurnWindow { start: *start, end: *end, total }),
                        branch: None,
                        bytes: body.len(),
                        truncated: false,
                    },
                    heading,
                    body,
                    pre_truncated: false,
                    pinned: PinnedItem {
                        kind: "turns",
                        source_id: src.id.clone(),
                        group: src.group.clone(),
                        tool: src.tool.clone(),
                        account: src.account.clone(),
                        conv,
                        canon_path: canon_log,
                        turns: Some((*start, *end, total)),
                    },
                    canonical_selection: Selection::Turns { session: src.id, start: *start, end: *end },
                });
            }
            Selection::Diff { session } => {
                validate_session_selector(session)?;
                let src = resolve_source_session(store, target_store.as_ref(), &policy, &target_actor, cfg, session)?;
                let canon_src_dir = verify_dir_allowed(store, cfg, &caller_actor, &target_actor, Path::new(&src.dir), true)?;
                let (branch, canon_top, body, git_cut) = extract_diff(store, cfg, &caller_actor, &target_actor, &src, &canon_src_dir)?;
                let title = aca_core::status::one(cfg, &src, false).title;
                let heading = tr!("## {order}. 工作区改动 · {}「{title}」· 分支 {branch}\n\n", "## {order}. Workspace Diff · {} “{title}” · branch {branch}\n\n", src.id);
                rendered.push(RenderedSection {
                    summary: ItemSummary {
                        order,
                        kind: "diff",
                        source_id: src.id.clone(),
                        source_title: title,
                        tool: src.tool.clone(),
                        account: src.account.clone(),
                        turns: None,
                        branch: Some(branch),
                        bytes: body.len(),
                        truncated: git_cut,
                    },
                    heading,
                    body: format!("```diff\n{body}\n```\n"),
                    pre_truncated: git_cut,
                    pinned: PinnedItem {
                        kind: "diff",
                        source_id: src.id.clone(),
                        group: src.group.clone(),
                        tool: src.tool.clone(),
                        account: src.account.clone(),
                        conv: String::new(),
                        canon_path: canon_top,
                        turns: None,
                    },
                    canonical_selection: Selection::Diff { session: src.id },
                });
            }
        }
    }

    let (content, truncated, items) = assemble_bundle(&target_info, &rendered, req.budget);
    let pinned = PinnedPlan { target: pinned_target, items: rendered.iter().map(|s| s.pinned.clone()).collect() };
    let canonical_request = Request {
        target: canonical_target,
        items: rendered.into_iter().map(|s| s.canonical_selection).collect(),
        budget: req.budget,
    };
    let token = compute_token(&pinned, &content);
    let bytes = content.len();
    Ok(Preview { token, target: target_info, budget: req.budget, bytes, truncated, items, content, canonical_request, pinned })
}

fn resolve_target(store: &Store, cfg: &Config, target: &Target) -> Result<(TargetInfo, Actor, PinnedTarget, Target), String> {
    match target {
        Target::Session(raw_key) => {
            validate_session_selector(raw_key)?;
            let s = store.get(raw_key)?;
            if let Some((name, _)) = aca_core::sandbox::cage_of_session(cfg, &s) {
                return Err(tr!("目标会话 {} 在封闭沙箱 {name} 中,禁止本机上下文交接", "target session {} is inside closed sandbox {name}; local context handoff is refused", s.id));
            }
            let (ag, _) = aca_core::agent::of(cfg, &s)?;
            let _ = aca_core::agent::account(cfg, &*ag, &s.account)?;
            let title = aca_core::status::one(cfg, &s, false).title;
            let info = TargetInfo { kind: "session", id: s.id.clone(), title, group: s.group.clone() };
            let actor = Actor::session(s.id.clone(), s.group.clone());
            let pinned = PinnedTarget { kind: "session", id: s.id.clone(), group: s.group.clone(), tool: s.tool.clone(), account: s.account.clone() };
            Ok((info, actor, pinned, Target::Session(s.id)))
        }
        Target::NewSession { group, tool, account, title } => {
            let norm_group = acl::normalize_group(group);
            if !norm_group.is_empty() {
                store.can_create_in_group(&norm_group)?;
            }
            if !tool.is_empty() {
                let (ag, _) = aca_core::agent::resolve(cfg, tool)?;
                let _ = aca_core::agent::account(cfg, &*ag, account)?;
                if let Some((name, _)) = aca_core::sandbox::cage_of(cfg, ag.name(), account) {
                    return Err(tr!("目标账号在封闭沙箱 {name} 中,禁止本机上下文交接", "target account is inside closed sandbox {name}; local context handoff is refused"));
                }
            }
            let label = if title.trim().is_empty() { t!("新会话", "new session").to_string() } else { title.trim().to_string() };
            let info = TargetInfo { kind: "new_session", id: String::new(), title: label.clone(), group: norm_group.clone() };
            let actor = Actor::session("", norm_group.clone());
            let pinned = PinnedTarget { kind: "new_session", id: String::new(), group: norm_group.clone(), tool: tool.clone(), account: account.clone() };
            Ok((info, actor, pinned, Target::NewSession { group: norm_group, tool: tool.clone(), account: account.clone(), title: label }))
        }
    }
}

fn resolve_source_session(
    caller_store: &Store,
    target_store: Option<&Store>,
    policy: &acl::GroupPolicy,
    target_actor: &Actor,
    cfg: &Config,
    raw_key: &str,
) -> Result<store::Session, String> {
    // Check caller visibility first; hidden and missing sessions fail identically without leaks.
    let src = caller_store.get(raw_key)?;
    if !policy.can_see_session(target_actor, &src.group)
        || target_store.is_some_and(|ts| !ts.get(&src.id).ok().is_some_and(|got| got.id == src.id))
    {
        return Err(tr!("目标无权读取来源会话 {}", "target cannot read source session {}", src.id));
    }
    if let Some((name, _)) = aca_core::sandbox::cage_of_session(cfg, &src) {
        return Err(tr!("来源会话 {} 在封闭沙箱 {name} 中,禁止本机上下文交接", "source session {} is inside closed sandbox {name}; local context handoff is refused", src.id));
    }
    if let Some((name, sb)) = aca_core::sandbox::of_session(cfg, &src)
        && !sb.dirs.is_empty()
        && !sb.holds(Path::new(&src.dir))
    {
        return Err(tr!("来源会话 {} 的目录不在沙箱 {name} 允许的目录中", "source session {}'s directory is outside sandbox {name}'s allowed directories", src.id));
    }
    Ok(src)
}

fn verify_dir_allowed(store: &Store, cfg: &Config, caller: &Actor, target: &Actor, dir: &Path, include_ancestors: bool) -> Result<PathBuf, String> {
    if !dir.is_absolute() {
        return Err(t!("来源目录无效", "source directory is invalid").into());
    }
    let canon = std::fs::canonicalize(dir).map_err(|_| t!("来源目录不存在或无法访问", "source directory does not exist or is inaccessible").to_string())?;
    if !canon.is_dir() {
        return Err(t!("来源路径不是目录", "source path is not a directory").into());
    }
    if store.is_restricted_group_dir(caller, &canon, include_ancestors)? || store.is_restricted_group_dir(target, &canon, include_ancestors)? {
        return Err(t!("来源目录受限于访问边界", "source directory is restricted by access policy").into());
    }
    if is_excluded_host_dir(cfg, &canon) {
        return Err(t!("来源目录位于排除目录中,拒绝读取", "source directory is in an excluded directory").into());
    }
    Ok(canon)
}

fn is_excluded_host_dir(cfg: &Config, canon: &Path) -> bool {
    if canon == Path::new("/") || ["/etc", "/private/etc", "/System", "/usr", "/dev", "/proc", "/sys"].iter().any(|s| canon.starts_with(s)) {
        return true;
    }
    let mut blocked: Vec<PathBuf> = vec![paths::config_dir(), paths::data_dir(), paths::state_dir()];
    let home = paths::home();
    if !home.as_os_str().is_empty() {
        let canon_home = std::fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
        if canon == canon_home || canon == home {
            return true;
        }
        for sub in [".ssh", ".gnupg", ".aws", ".kube", ".docker", ".omp", ".claude", ".codex", ".gemini"] {
            blocked.push(home.join(sub));
            blocked.push(canon_home.join(sub));
        }
    }
    blocked.extend(cfg.accounts.values().flat_map(|m| m.values()).filter(|a| !a.home.is_empty()).map(|a| PathBuf::from(paths::expand(&a.home))));
    for sb in cfg.sandbox.values().filter(|b| !b.workspace.trim().is_empty()) {
        blocked.extend(["claude", "codex", "pi", "omp", "opencode", "agy"].into_iter().map(|k| sb.home(k)));
    }
    blocked.into_iter().filter(|p| !p.as_os_str().is_empty()).any(|raw| {
        std::fs::canonicalize(&raw).map_or_else(|_| canon.starts_with(&raw), |c| canon.starts_with(&c))
    })
}

fn is_plain_name(s: &str) -> bool {
    !s.is_empty() && !s.contains(['/', '\\', '\0']) && s != "." && s != ".."
}

fn same_canon_dir(a: &str, b: &Path) -> bool {
    !a.is_empty() && std::fs::canonicalize(paths::expand(a)).ok().is_some_and(|c| c == b)
}

fn cwd_matches_dir(cwd: &str, canon_src_dir: &Path) -> bool {
    if cwd.is_empty() {
        return false;
    }
    let expanded = paths::expand(cwd);
    let c = std::fs::canonicalize(&expanded).unwrap_or_else(|_| PathBuf::from(&expanded));
    c == canon_src_dir || c.starts_with(canon_src_dir) || canon_src_dir.starts_with(&c)
}

fn claude_project_key(dir: &str) -> String {
    dir.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Verifies tool, account config directory, current conversation id, canonical transcript
/// path, symlink boundaries, rehomed copies, and same-name record attribution.
fn resolve_verified_transcript(cfg: &Config, src: &store::Session, canon_src_dir: &Path) -> Result<(Agent, String, PathBuf), String> {
    let _ = aca_core::agent::of(cfg, src)?;
    let agent = crate::agent::agent_of_tool(cfg, &src.tool);
    if !matches!(agent, Agent::Claude | Agent::Codex | Agent::Agy) {
        return Err(tr!("{} 的对话记录不支持上下文轮次提取", "{}'s conversation record does not support context turn extraction", src.tool));
    }
    let r = aca_core::runtime::load(&src.id);
    let primary = if !r.conv.is_empty() { r.conv.as_str() } else { src.conv.as_str() };
    if !is_plain_name(primary) {
        return Err(tr!("来源会话 {} 的当前对话 ID 缺失或无效", "source session {} has a missing or invalid conversation id", src.id));
    }

    if agent == Agent::Agy {
        let canon_brain = std::fs::canonicalize(paths::home().join(".gemini/antigravity-cli/brain"))
            .map_err(|_| t!("找不到 Antigravity 对话目录", "cannot find Antigravity conversation directory").to_string())?;
        let conv_dir = canon_brain.join(primary);
        let canon_log = verify_file_within(&conv_dir.join(".system_generated/logs/transcript_full.jsonl"), &conv_dir)?;
        if !r.transcript.is_empty() && verify_file_within(Path::new(&r.transcript), &conv_dir)? != canon_log {
            return Err(t!("对话记录路径归属不一致", "conversation record path attribution mismatch").into());
        }
        return Ok((Agent::Agy, primary.to_string(), canon_log));
    }

    let raw_home = aca_core::agent::home(cfg, &src.tool, &src.account)?
        .ok_or_else(|| t!("无法确定来源账号的配置目录", "cannot determine source account config directory").to_string())?;
    let canon_home = std::fs::canonicalize(&raw_home)
        .map_err(|_| t!("来源账号配置目录不存在或无法访问", "source account config directory does not exist").to_string())?;
    if !canon_home.is_dir() {
        return Err(t!("来源账号配置目录无效", "source account config directory is invalid").into());
    }

    // After Claude rehome (`in_copy = true`), before the first turn on the new account,
    // the copied transcript inside the new account still uses `r.fork_from`.
    let rehome_fork = (!r.fork_from.is_empty()
        && is_plain_name(&r.fork_from)
        && r.moves.last().is_some_and(|m| m.conv == r.fork_from && same_canon_dir(&m.to, &canon_home)))
    .then_some(r.fork_from.as_str());

    let probe = |conv: &str| match agent {
        Agent::Claude => resolve_claude_transcript(&raw_home, &canon_home, src, &r, conv, canon_src_dir),
        Agent::Codex => resolve_codex_transcript(&raw_home, &canon_home, &r, conv, canon_src_dir),
        _ => unreachable!(),
    };
    if let Some(log) = probe(primary)? {
        return Ok((agent, primary.to_string(), log));
    }
    if let Some(fork_conv) = rehome_fork
        && let Some(log) = probe(fork_conv)?
    {
        return Ok((agent, fork_conv.to_string(), log));
    }
    Err(tr!("在来源当前账号目录中找不到已核实的对话记录({})", "cannot find a verified conversation record in the source's current account directory ({})", src.id))
}

fn verify_file_within(path: &Path, canon_root: &Path) -> Result<PathBuf, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| t!("找不到对话记录", "cannot find conversation record").to_string())?;
    if meta.file_type().is_dir() {
        return Err(t!("对话记录路径无效", "conversation record path is invalid").into());
    }
    let canon = std::fs::canonicalize(path).map_err(|_| t!("对话记录路径越界或失效", "conversation record path escapes boundary or is dangling").to_string())?;
    if !canon.starts_with(canon_root) || !canon.is_file() {
        return Err(t!("对话记录路径越界(软链或非当前账号目录)", "conversation record path escapes allowed account directory").into());
    }
    Ok(canon)
}

fn check_runtime_transcript(
    raw_home: &Path,
    canon_home: &Path,
    canon_root: &Path,
    r: &aca_core::runtime::Run,
    conv: &str,
    matches_name: impl Fn(&Path) -> bool,
) -> Result<Option<PathBuf>, String> {
    if r.transcript.is_empty() {
        return Ok(None);
    }
    let rt = Path::new(&r.transcript);
    let canon_rt = std::fs::canonicalize(rt).ok();

    if (rt.starts_with(raw_home) || rt.starts_with(canon_home))
        && !canon_rt.as_ref().is_some_and(|c| c.starts_with(canon_root) && c.is_file())
    {
        if std::fs::symlink_metadata(rt).is_ok() {
            return Err(t!("对话记录软链越界,拒绝读取", "conversation record symlink escapes allowed directory").into());
        }
        return if !r.fork_from.is_empty() && conv != r.fork_from {
            Ok(None)
        } else {
            Err(t!("找不到对话记录", "cannot find conversation record").into())
        };
    }

    if let Some(c) = canon_rt
        && c.starts_with(canon_root)
    {
        if !c.is_file() {
            return Err(t!("对话记录路径无效", "conversation record path is invalid").into());
        }
        if matches_name(&c) {
            return Ok(Some(c));
        }
        return if !r.fork_from.is_empty() && conv != r.fork_from {
            Ok(None)
        } else {
            Err(t!("对话记录文件名与当前会话对话 ID 不一致", "conversation record filename does not match current conversation id").into())
        };
    }

    // Stale pre-rehome pointer recorded in `r.moves`: ignore it and search current `canon_root`.
    let stale_move = r.moves.iter().any(|m| {
        same_canon_dir(&m.to, canon_home)
            && !m.from.is_empty()
            && std::fs::canonicalize(paths::expand(&m.from))
                .ok()
                .is_some_and(|from_c| std::fs::canonicalize(rt).ok().is_some_and(|c| c.starts_with(&from_c)) || rt.starts_with(paths::expand(&m.from)))
    });
    if stale_move {
        return Ok(None);
    }
    Err(t!("对话记录路径不在当前账号目录内,拒绝读取", "conversation record path is outside the current account directory").into())
}

/// Checks JSONL metadata (`sessionId`/`id` and `cwd`) against `(conv, canon_src_dir)`.
/// Returns `(compatible, has_matching_cwd)`.
fn check_record_meta(path: &Path, agent: Agent, conv: &str, canon_src_dir: &Path) -> Result<(bool, bool), String> {
    let f = File::open(path).map_err(|e| tr!("无法读取对话记录({e})", "cannot read conversation record ({e})"))?;
    let (mut ids, mut cwds) = (Vec::new(), Vec::new());
    let push_uniq = |v: &mut Vec<String>, val: Option<&str>| {
        if let Some(s) = val.filter(|s| !s.is_empty())
            && !v.iter().any(|x| x == s)
        {
            v.push(s.to_string());
        }
    };
    for line in BufReader::new(f).lines().take(512).flatten() {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        match agent {
            Agent::Claude if v["isSidechain"] != true => {
                push_uniq(&mut ids, v["sessionId"].as_str());
                push_uniq(&mut cwds, v["cwd"].as_str());
            }
            Agent::Codex => match v["type"].as_str() {
                Some("session_meta") => {
                    push_uniq(&mut ids, v["payload"]["id"].as_str());
                    push_uniq(&mut cwds, v["payload"]["cwd"].as_str());
                }
                Some("turn_context") => push_uniq(&mut cwds, v["payload"]["cwd"].as_str()),
                _ => {}
            },
            _ => {}
        }
    }
    if !ids.is_empty() && !ids.iter().any(|id| id == conv) {
        return Ok((false, false));
    }
    let cwd_ok = cwds.iter().any(|c| cwd_matches_dir(c, canon_src_dir));
    Ok((cwds.is_empty() || cwd_ok, cwd_ok))
}

fn resolve_claude_transcript(
    raw_home: &Path,
    canon_home: &Path,
    src: &store::Session,
    r: &aca_core::runtime::Run,
    conv: &str,
    canon_src_dir: &Path,
) -> Result<Option<PathBuf>, String> {
    let Ok(canon_projects) = std::fs::canonicalize(canon_home.join("projects")) else { return Ok(None) };
    if !canon_projects.starts_with(canon_home) || !canon_projects.is_dir() {
        return Err(t!("账号 projects 目录越界或无效", "account projects directory escapes boundary or is invalid").into());
    }
    let file_name = format!("{conv}.jsonl");
    let verified_rt = check_runtime_transcript(raw_home, canon_home, &canon_projects, r, conv, |p| {
        p.file_name().and_then(|n| n.to_str()) == Some(file_name.as_str())
    })?;

    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(&canon_projects)
        .map_err(|e| tr!("无法读取账号对话目录({e})", "cannot read account projects directory ({e})"))?
        .flatten()
    {
        let candidate = entry.path().join(&file_name);
        if std::fs::symlink_metadata(&candidate).is_ok() {
            candidates.push((entry.file_name().to_string_lossy().into_owned(), verify_file_within(&candidate, &canon_projects)?));
        }
    }
    if candidates.is_empty() && verified_rt.is_none() {
        return Ok(None);
    }

    let (key_canon, key_raw) = (claude_project_key(&canon_src_dir.to_string_lossy()), claude_project_key(&src.dir));
    let folder_ok = |folder: &str| folder == key_canon || folder == key_raw;

    if let Some(rt) = verified_rt {
        let (ok, cwd_ok) = check_record_meta(&rt, Agent::Claude, conv, canon_src_dir)?;
        if !ok {
            return Err(t!("对话记录与当前会话归属不匹配", "conversation record does not match source session attribution").into());
        }
        let rt_folder = rt.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
        let distinct: HashSet<&PathBuf> = candidates.iter().map(|(_, p)| p).collect();
        if !(folder_ok(rt_folder) || cwd_ok) && distinct.len() > 1 {
            return Err(t!("存在多个同名对话记录且归属不明确", "multiple same-name conversation records with ambiguous attribution").into());
        }
        return Ok(Some(rt));
    }

    let (mut attributed, mut seen) = (Vec::new(), HashSet::new());
    for (folder, path) in candidates {
        let (ok, cwd_ok) = check_record_meta(&path, Agent::Claude, conv, canon_src_dir)?;
        if ok && (folder_ok(&folder) || cwd_ok) && seen.insert(path.clone()) {
            attributed.push(path);
        }
    }
    pick_unique_candidate(attributed)
}

fn resolve_codex_transcript(
    raw_home: &Path,
    canon_home: &Path,
    r: &aca_core::runtime::Run,
    conv: &str,
    canon_src_dir: &Path,
) -> Result<Option<PathBuf>, String> {
    let Ok(canon_sessions) = std::fs::canonicalize(canon_home.join("sessions")) else { return Ok(None) };
    if !canon_sessions.starts_with(canon_home) || !canon_sessions.is_dir() {
        return Err(t!("账号 sessions 目录越界或无效", "account sessions directory escapes boundary or is invalid").into());
    }
    let tail = format!("-{conv}.jsonl");
    let verified_rt = check_runtime_transcript(raw_home, canon_home, &canon_sessions, r, conv, |p| {
        p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(&tail))
    })?;

    let mut candidates = Vec::new();
    collect_codex_candidates(&canon_sessions, &canon_sessions, &tail, 4, &mut candidates)?;
    if candidates.is_empty() && verified_rt.is_none() {
        return Ok(None);
    }

    if let Some(rt) = verified_rt {
        let (ok, _) = check_record_meta(&rt, Agent::Codex, conv, canon_src_dir)?;
        if !ok {
            return Err(t!("对话记录与当前会话归属不匹配", "conversation record does not match source session attribution").into());
        }
        return Ok(Some(rt));
    }

    let (mut valid, mut seen) = (Vec::new(), HashSet::new());
    for path in candidates {
        let (ok, cwd_ok) = check_record_meta(&path, Agent::Codex, conv, canon_src_dir)?;
        if ok && seen.insert(path.clone()) {
            valid.push((path, cwd_ok));
        }
    }
    if valid.len() > 1 {
        valid.retain(|(_, cwd_ok)| *cwd_ok);
    }
    pick_unique_candidate(valid.into_iter().map(|(p, _)| p).collect())
}

fn pick_unique_candidate(mut matched: Vec<PathBuf>) -> Result<Option<PathBuf>, String> {
    match matched.len() {
        1 => Ok(Some(matched.remove(0))),
        0 => Err(t!("对话记录归属未知或与会话目录不匹配,拒绝读取", "conversation record attribution is unknown or mismatches session directory").into()),
        _ => Err(t!("存在多个同名对话记录且归属存在歧义,拒绝读取", "multiple same-name conversation records with ambiguous attribution").into()),
    }
}

fn collect_codex_candidates(dir: &Path, canon_root: &Path, tail: &str, depth: usize, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if depth == 0 {
        return Ok(());
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return Ok(()) };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if meta.file_type().is_dir() {
            collect_codex_candidates(&path, canon_root, tail, depth - 1, out)?;
        } else if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(tail)) {
            out.push(verify_file_within(&path, canon_root)?);
        } else if meta.file_type().is_symlink()
            && let Ok(canon) = std::fs::canonicalize(&path)
            && canon.is_dir()
            && canon.starts_with(canon_root)
        {
            collect_codex_candidates(&canon, canon_root, tail, depth - 1, out)?;
        }
    }
    Ok(())
}

/// Routes `git` through `aca_core::sandbox::git` with external diff, textconv, fsmonitor, and pager disabled.
fn sandbox_git(dir: &Path, args: &[&str]) -> Command {
    let mut full = vec!["-c", "core.quotepath=off", "-c", "diff.external=", "-c", "core.fsmonitor=false", "--no-pager"];
    full.extend_from_slice(args);
    let mut cmd = aca_core::sandbox::git(dir, &full, &[("GIT_OPTIONAL_LOCKS", "0")]);
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_DIFF_OPTS")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn git_text(dir: &Path, args: &[&str]) -> Option<String> {
    let out = sandbox_git(dir, args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

fn git_capped(dir: &Path, args: &[&str]) -> Result<(String, bool), String> {
    let mut child = sandbox_git(dir, args).stdout(Stdio::piped()).spawn().map_err(|e| tr!("无法运行 git({e})", "cannot run git ({e})"))?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(t!("无法读取 git 输出", "cannot read git output").into());
    };
    let mut buf = Vec::new();
    let n = stdout.take(MAX_DIFF_READ_BYTES as u64 + 1).read_to_end(&mut buf).map_err(|e| tr!("读取 git diff 失败({e})", "failed reading git diff ({e})"))?;
    let cut = n > MAX_DIFF_READ_BYTES;
    if cut {
        let _ = child.kill();
        buf.truncate(MAX_DIFF_READ_BYTES);
        if let Some(pos) = buf.iter().rposition(|&b| b == b'\n') {
            buf.truncate(pos + 1);
        }
    }
    if !child.wait().ok().is_some_and(|s| s.success()) && !cut {
        return Err(t!("git diff 执行失败", "git diff failed").into());
    }
    Ok((String::from_utf8_lossy(&buf).into_owned(), cut))
}

fn extract_diff(
    store: &Store,
    cfg: &Config,
    caller: &Actor,
    target: &Actor,
    src: &store::Session,
    canon_src_dir: &Path,
) -> Result<(String, PathBuf, String, bool), String> {
    let top_raw = git_text(canon_src_dir, &["rev-parse", "--show-toplevel"])
        .ok_or_else(|| tr!("来源会话 {} 不在可用的 git 仓库中", "source session {} is not in an accessible git repository", src.id))?;
    let canon_top = verify_dir_allowed(store, cfg, caller, target, Path::new(&top_raw), true)?;
    if !canon_src_dir.starts_with(&canon_top) {
        return Err(t!("git 仓库根目录与会话目录不一致", "git repository root mismatches session directory").into());
    }
    let branch = git_text(&canon_top, &["symbolic-ref", "--short", "-q", "HEAD"])
        .or_else(|| git_text(&canon_top, &["rev-parse", "--short", "HEAD"]))
        .unwrap_or_else(|| "HEAD".to_string());
    let base = if git_text(&canon_top, &["rev-parse", "--verify", "-q", "HEAD"]).is_some() { "HEAD" } else { EMPTY_TREE };

    // Only Git tracked changes (working tree and staged index vs HEAD/empty tree); never collect untracked files.
    let (patch, cut) = git_capped(
        &canon_top,
        &["diff", "--no-color", "--no-ext-diff", "--no-textconv", "-M", "--src-prefix=a/", "--dst-prefix=b/", base],
    )?;

    let body = if patch.trim().is_empty() {
        t!("(无已跟踪改动)", "(no tracked changes)").to_string()
    } else {
        patch.trim_end_matches('\n').to_string()
    };
    Ok((branch, canon_top, body, cut))
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn render_header(target: &TargetInfo, sections: &[RenderedSection], budget: usize, truncated: bool) -> String {
    let mut h = String::new();
    let grp = if target.group.is_empty() { t!("(未分组)", "(ungrouped)") } else { target.group.as_str() };
    let target_label = if target.id.is_empty() {
        tr!("{} (新会话,分组 {grp})", "{} (new session, group {grp})", target.title)
    } else {
        tr!("{}「{}」(分组 {grp})", "{} “{}” (group {grp})", target.id, target.title)
    };
    let status = if truncated { tr!("{budget} 字节(已截断)", "{budget} bytes (truncated)") } else { tr!("{budget} 字节", "{budget} bytes") };
    let _ = writeln!(h, "{}", t!("# ACA 上下文交接", "# ACA Context Handoff"));
    let _ = writeln!(h, "{}", tr!("- 目标:{target_label}", "- Target: {target_label}"));
    let _ = writeln!(h, "{}", tr!("- 预算:{status}", "- Budget: {status}"));
    let _ = writeln!(h, "{}", t!("- 来源(按顺序):", "- Sources (in order):"));
    for s in sections {
        let it = &s.summary;
        let who = if it.account.is_empty() { it.tool.clone() } else { format!("{}:{}", it.tool, it.account) };
        if let Some(tw) = &it.turns {
            let _ = writeln!(h, "  {}. [{}] {}「{}」({who}) {}..{}/{}", it.order, t!("轮次", "turns"), it.source_id, it.source_title, tw.start, tw.end, tw.total);
        } else if let Some(branch) = &it.branch {
            let _ = writeln!(h, "  {}. [{}] {}「{}」({who}) {branch}", it.order, t!("改动", "diff"), it.source_id, it.source_title);
        }
    }
    h.push('\n');
    h
}

fn assemble_bundle(target: &TargetInfo, sections: &[RenderedSection], budget: usize) -> (String, bool, Vec<ItemSummary>) {
    let any_pre = sections.iter().any(|s| s.pre_truncated);
    let mut full = render_header(target, sections, budget, any_pre);
    for (i, s) in sections.iter().enumerate() {
        if i > 0 && !full.ends_with("\n\n") {
            full.push('\n');
        }
        full.push_str(&s.heading);
        full.push_str(&s.body);
        if !full.ends_with('\n') {
            full.push('\n');
        }
    }
    if full.len() <= budget {
        let items = sections.iter().map(|s| ItemSummary { bytes: s.heading.len() + s.body.len(), truncated: s.pre_truncated, ..s.summary.clone() }).collect();
        return (full, any_pre, items);
    }

    let marker = tr!("\n... [已截断,预算 {budget} 字节]\n", "\n... [truncated, budget {budget} bytes]\n");
    let short_mark = t!("\n[已截断]", "\n[truncated]");
    let clamp = |text: &str| {
        let mut s = truncate_utf8(text, budget.saturating_sub(short_mark.len())).to_string();
        if s.len() + short_mark.len() <= budget {
            s.push_str(short_mark);
        }
        s
    };

    let mut out = render_header(target, sections, budget, true);
    if out.len() + short_mark.len() >= budget {
        let items = sections.iter().map(|s| ItemSummary { bytes: 0, truncated: true, ..s.summary.clone() }).collect();
        return (clamp(&out), true, items);
    }

    let mut summaries = Vec::with_capacity(sections.len());
    let (mut marker_written, mut exhausted) = (false, false);
    for (i, s) in sections.iter().enumerate() {
        if exhausted {
            summaries.push(ItemSummary { bytes: 0, truncated: true, ..s.summary.clone() });
            continue;
        }
        let sep = if i > 0 && !out.ends_with("\n\n") { "\n" } else { "" };
        let piece_len = sep.len() + s.heading.len() + s.body.len() + usize::from(!s.body.ends_with('\n'));
        let reserve = if i + 1 < sections.len() { marker.len() } else { 0 };
        if out.len() + piece_len + reserve <= budget {
            out.push_str(sep);
            out.push_str(&s.heading);
            out.push_str(&s.body);
            if !out.ends_with('\n') {
                out.push('\n');
            }
            summaries.push(ItemSummary { bytes: s.heading.len() + s.body.len(), truncated: s.pre_truncated, ..s.summary.clone() });
            continue;
        }
        let chosen = if out.len() + marker.len() <= budget { marker.as_str() } else { short_mark };
        let avail = budget.saturating_sub(out.len() + chosen.len());
        let prefix = sep.len() + s.heading.len();
        let written = if avail > prefix {
            out.push_str(sep);
            out.push_str(&s.heading);
            let slice = truncate_utf8(&s.body, avail - prefix);
            out.push_str(slice);
            s.heading.len() + slice.len()
        } else {
            0
        };
        if out.len() + chosen.len() <= budget {
            out.push_str(chosen);
            marker_written = true;
        }
        summaries.push(ItemSummary { bytes: written, truncated: true, ..s.summary.clone() });
        exhausted = true;
    }
    if !marker_written {
        out = clamp(&out);
    }
    (out, true, summaries)
}

/// Deterministic 128-bit FNV-1a fingerprint pinning verified target, source identities,
/// canonical paths, and rendered content (no new dependency required).
fn compute_token(pinned: &PinnedPlan, content: &str) -> String {
    let (mut h1, mut h2) = (0xcbf29ce484222325u64, 0x84222325cbf29ce4u64);
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h1 = (h1 ^ u64::from(b)).wrapping_mul(0x100000001b3);
            h2 = (h2 ^ u64::from(b.wrapping_add(0x5a))).wrapping_mul(0x100000001b3);
        }
        h1 = (h1 ^ 0xff).wrapping_mul(0x100000001b3);
        h2 = (h2 ^ 0xaa).wrapping_mul(0x100000001b3);
    };
    for f in [pinned.target.kind.as_bytes(), pinned.target.id.as_bytes(), pinned.target.group.as_bytes(), pinned.target.tool.as_bytes(), pinned.target.account.as_bytes()] {
        feed(f);
    }
    for it in &pinned.items {
        for f in [it.kind.as_bytes(), it.source_id.as_bytes(), it.group.as_bytes(), it.tool.as_bytes(), it.account.as_bytes(), it.conv.as_bytes(), it.canon_path.as_os_str().as_encoded_bytes()] {
            feed(f);
        }
        if let Some((a, b, t)) = it.turns {
            for n in [a, b, t] {
                feed(&n.to_le_bytes());
            }
        }
    }
    feed(content.as_bytes());
    format!("{h1:016x}{h2:016x}")
}
