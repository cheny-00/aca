use std::fs::{self, File};
use std::io::ErrorKind;
use std::ops::ControlFlow;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use aca_core::agent::How;
use aca_core::config::Config;
use aca_core::paths::{self, Res};
use aca_core::store::{Session, Store};
use aca_core::{runtime, status, t, tr};
use serde::{Deserialize, Serialize};

use crate::agent::{Agent, agent_of_tool, builtin};
use crate::{dialog, statusline, transcript};

const VERSION: u32 = 1;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardFingerprint {
    pub conv: String,
    pub account: String,
    pub dir: String,
    pub title: String,
    pub group: String,
    pub history_at: u64,
    pub transcript_mtime: u64,
    pub transcript_len: u64,
    pub runtime_ts: u64,
    #[serde(default)]
    pub last_active: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_activity: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<transcript::VerifiedHeader>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub version: u32,
    pub id: String,
    pub title: String,
    pub group: String,
    pub tool: String,
    pub account: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    pub dir: String,
    pub branch: String,
    pub conv: String,
    pub resumable: bool,
    pub created_at: u64,
    pub active_at: u64,
    pub history_at: u64,
    pub turn_count: u32,
    pub first_prompt: String,
    pub last_reply: String,
    pub files: Vec<String>,
    pub fingerprint: CardFingerprint,
    pub updated_at: u64,
}

impl Card {
    /// Whether this card has been archived into History (`false` = stopped entry still in the main list).
    pub fn in_history(&self) -> bool {
        self.history_at > 0
    }
}

fn dir() -> Res<PathBuf> {
    let root = paths::state_dir().join("history");
    if root.is_symlink() {
        return Err(t!("历史卡片目录不能是软链", "history card directory cannot be a symlink").into());
    }
    Ok(root)
}

fn error(e: impl std::fmt::Display) -> String {
    tr!("历史卡片读写失败: {e}", "history card storage error: {e}")
}

fn lock(id: &str) -> Res<File> {
    runtime::check_id(id)?;
    let root = dir()?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&root).map_err(error)?;
    let path = root.join(format!("{id}.lock"));
    if path.is_symlink() {
        return Err(t!("历史卡片锁不能是软链", "history card lock cannot be a symlink").into());
    }
    let file = File::options().create(true).append(true).open(path).map_err(error)?;
    file.lock().map_err(error)?;
    Ok(file)
}

fn delete(id: &str) -> Res<bool> {
    match fs::remove_file(dir()?.join(format!("{id}.json"))) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(error(e)),
    }
}

pub fn remove_card(id: &str) -> Res<()> {
    let _guard = lock(id)?;
    delete(id).map(drop)
}

pub fn prune_orphans(store: &Store) -> Res<usize> {
    if !store.is_owner() {
        return Ok(0);
    }
    let ids = store.raw_session_ids(true)?;
    let entries = match fs::read_dir(dir()?) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(error(e)),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry.map_err(error)?;
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".json")) else { continue };
        if ids.contains(id) || runtime::check_id(id).is_err() || !entry.file_type().map_err(error)?.is_file() {
            continue;
        }
        let _guard = lock(id)?;
        if !store.raw_session_ids(true)?.contains(id) && delete(id)? {
            removed += 1;
        }
    }
    Ok(removed)
}

pub fn refresh_card(store: &Store, cfg: &Config, id: &str) -> Res<Option<Card>> {
    runtime::check_id(id)?;
    let Some(s) = store.find(id)?.filter(|s| s.id == id && s.archived == 0) else { return Ok(None) };
    Ok(load(store, cfg, &s, false)?.map(|(card, _)| card))
}

// A full search can defer a read until higher ranked candidates finish. Pin
// the identity, not an open descriptor for every registration in the query.
pub(super) struct Record {
    agent: Agent,
    path: PathBuf,
    identity: (u64, u64, i64, i64),
}

impl Record {
    fn identity(meta: &fs::Metadata) -> (u64, u64, i64, i64) {
        (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
    }

    pub(super) fn stream(&self, visit: impl FnMut(&dialog::Turn) -> ControlFlow<()>) -> Option<()> {
        let file = File::open(&self.path).ok()?;
        if Self::identity(&file.metadata().ok()?) != self.identity {
            return None;
        }
        dialog::stream_open_turns(&self.path, file, self.agent, visit).ok()
    }
}

/// Read a cached card or synthesize a metadata-only placeholder without locking or touching transcripts.
/// Returns `true` when the on-disk card still matches the session's registration and runtime timestamps.
pub(super) fn peek(cfg: &Config, s: &Session) -> (Card, bool) {
    let agent = agent_of_tool(cfg, &s.tool);
    let r = runtime::try_load(&s.id).unwrap_or_default();
    let conv = if r.conv.is_empty() { s.conv.clone() } else { r.conv.clone() };
    let title = status::title(s, &r);
    let resumable = builtin(agent).is_some_and(|a| a.resume(&conv, &r) != How::Fresh);
    let cached = runtime::check_id(&s.id)
        .ok()
        .and_then(|()| dir().ok())
        .map(|root| root.join(format!("{}.json", s.id)))
        .filter(|path| fs::symlink_metadata(path).ok().is_some_and(|m| m.is_file()))
        .and_then(|path| fs::read(&path).ok())
        .and_then(|bytes| serde_json::from_slice::<Card>(&bytes).ok())
        .filter(|c| c.version == VERSION && c.id == s.id && c.tool == s.tool && c.created_at == s.created);
    if let Some(card) = cached {
        let fp = &card.fingerprint;
        if fp.conv == conv
            && fp.account == s.account
            && fp.dir == s.dir
            && fp.title == title
            && fp.group == s.group
            && fp.history_at == s.history
            && fp.runtime_ts == r.ts
            && fp.last_active == r.last_active
            && fp.runtime_activity == Some(r.activity_at(s.created))
            && card.resumable == resumable
        {
            return (card, true);
        }
        let branch = if card.dir == s.dir { card.branch } else { String::new() };
        return (fallback_card(agent, s, &r, title, conv, resumable, branch), false);
    }
    (fallback_card(agent, s, &r, title, conv, resumable, String::new()), false)
}

fn fallback_card(agent: Agent, s: &Session, r: &runtime::Run, title: String, conv: String, resumable: bool, branch: String) -> Card {
    let mut card = Card {
        version: VERSION,
        id: s.id.clone(),
        title,
        group: s.group.clone(),
        tool: s.tool.clone(),
        account: s.account.clone(),
        host: String::new(),
        dir: s.dir.clone(),
        branch,
        conv,
        resumable,
        created_at: s.created,
        active_at: r.activity_at(s.created),
        history_at: s.history,
        updated_at: paths::now(),
        ..Card::default()
    };
    if !matches!(agent, Agent::None | Agent::Other) {
        card.first_prompt = r.prompt.trim().chars().take(240).collect();
        card.last_reply = r.last.trim().chars().take(320).collect();
    }
    card
}

/// The caller supplies a visible registration. Keep the verified path local to this operation.
pub(super) fn load(store: &Store, cfg: &Config, s: &Session, full: bool) -> Res<Option<(Card, Option<Record>)>> {
    load_with(store, cfg, s, full, None)
}

pub(super) fn load_with(
    store: &Store,
    cfg: &Config,
    s: &Session,
    full: bool,
    locator: Option<&transcript::RecordLocator>,
) -> Res<Option<(Card, Option<Record>)>> {
    let _guard = lock(&s.id)?;
    let path = dir()?.join(format!("{}.json", s.id));
    let agent = agent_of_tool(cfg, &s.tool);
    let runtime = runtime::try_load(&s.id);
    let valid_run = runtime.is_ok();
    let r = runtime.unwrap_or_default();
    let cached = fs::symlink_metadata(&path)
        .ok()
        .filter(|m| m.is_file())
        .and_then(|_| fs::read(&path).ok())
        .and_then(|bytes| serde_json::from_slice::<Card>(&bytes).ok())
        .filter(|c| c.version == VERSION && c.id == s.id && c.tool == s.tool && c.created_at == s.created);
    let mut header = cached.as_ref().filter(|_| !full).and_then(|c| c.fingerprint.header.clone());
    let reuse = header.is_some();
    let record = if valid_run && matches!(agent, Agent::Claude | Agent::Codex | Agent::Agy) {
        transcript::session_record_with(cfg, s, &r, &mut header, locator).ok().map(|(a, _, p)| (a, p))
    } else {
        None
    };
    let meta = record.as_ref().and_then(|(_, p)| p.metadata().ok());
    let record = record.zip(meta.as_ref()).map(|((agent, path), meta)| Record { agent, path, identity: Record::identity(meta) });
    let fingerprint = CardFingerprint {
        conv: if r.conv.is_empty() { s.conv.clone() } else { r.conv.clone() },
        account: s.account.clone(),
        dir: s.dir.clone(),
        title: status::title(s, &r),
        group: s.group.clone(),
        history_at: s.history,
        transcript_mtime: meta.as_ref().and_then(|m| m.modified().ok()?.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64),
        transcript_len: meta.as_ref().map_or(0, fs::Metadata::len),
        runtime_ts: r.ts,
        last_active: r.last_active,
        runtime_activity: Some(r.activity_at(s.created)),
        header: if record.is_some() { header } else { None },
    };
    let resumable = builtin(agent).is_some_and(|a| a.resume(&fingerprint.conv, &r) != How::Fresh);
    if let Some(card) = cached
        && card.fingerprint == fingerprint
        && card.resumable == resumable
    {
        return Ok(Some((card, record)));
    }

    let work = Path::new(&s.dir);
    let mut card = Card {
        version: VERSION,
        id: s.id.clone(),
        title: fingerprint.title.clone(),
        group: s.group.clone(),
        tool: s.tool.clone(),
        account: s.account.clone(),
        host: String::new(),
        dir: s.dir.clone(),
        branch: if work.is_absolute() && work.is_dir() { statusline::branch_at(work).unwrap_or_default() } else { String::new() },
        conv: fingerprint.conv.clone(),
        resumable,
        created_at: s.created,
        active_at: r.activity_at(s.created),
        history_at: s.history,
        fingerprint,
        updated_at: paths::now(),
        ..Card::default()
    };
    // A cache hint may save a header read on a hit, but cannot authorize a fresh body read.
    if let Some(Record { agent, path: log, .. }) = &record {
        if reuse && !transcript::session_record_with(cfg, s, &r, &mut None, locator).is_ok_and(|(_, _, p)| p == *log) {
            card.fingerprint.header = None;
        } else {
            card.extract(log, *agent);
        }
    }
    if !matches!(agent, Agent::None | Agent::Other) {
        if card.first_prompt.is_empty() {
            card.first_prompt = r.prompt.trim().chars().take(240).collect();
        }
        if card.last_reply.is_empty() {
            card.last_reply = r.last.trim().chars().take(320).collect();
        }
    }

    // A slow scan can outlive a move, rename or drop. Removal shares this lock.
    let json = serde_json::to_string(&card).map_err(error)?;
    if store.find(&s.id)?.as_ref() != Some(s) {
        return Ok(None);
    }
    paths::write_atomic(&path, &json).map_err(error)?;
    Ok(Some((card, record)))
}

impl Card {
    fn extract(&mut self, log: &Path, agent: Agent) {
        let mut prompt = String::new();
        let mut reply = String::new();
        let mut files = Vec::new();
        let mut turns = 0;
        let result = dialog::stream_turns(log, agent, |turn| {
            turns = turn.number as u32;
            if prompt.is_empty() {
                prompt = turn.prompt.chars().take(240).collect();
            }
            if !turn.reply.is_empty() {
                reply = turn.reply.chars().take(320).collect();
            }
            for file in &turn.files {
                files.retain(|p| p != file);
                if files.len() == 12 {
                    files.remove(0);
                }
                files.push(file.clone());
            }
            ControlFlow::Continue(())
        });
        if result.is_ok() {
            self.turn_count = turns;
            self.first_prompt = prompt;
            self.last_reply = reply;
            self.files = files;
        }
    }
}
