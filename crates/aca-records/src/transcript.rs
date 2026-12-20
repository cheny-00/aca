//! Attribute a registered session's current record before reading any dialog text.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use aca_core::config::Config;
use aca_core::runtime::Run;
use aca_core::{paths, store, t, tr};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::Agent;

mod locator;
pub use locator::RecordLocator;

/// Reuse a positive JSONL header check only for the same file and project. Paths, account
/// boundaries, conversation names and candidate ambiguity are checked on every lookup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedHeader {
    agent: Agent,
    conv: String,
    project: PathBuf,
    device: u64,
    inode: u64,
    changed: (i64, i64),
    cwd_matches: bool,
}

pub(crate) fn session_record(
    cfg: &Config,
    src: &store::Session,
    r: &Run,
    header: &mut Option<VerifiedHeader>,
) -> Result<(Agent, String, PathBuf), String> {
    session_record_with(cfg, src, r, header, None)
}

pub(crate) fn session_record_with(
    cfg: &Config,
    src: &store::Session,
    r: &Run,
    header: &mut Option<VerifiedHeader>,
    locator: Option<&RecordLocator>,
) -> Result<(Agent, String, PathBuf), String> {
    let dir = Path::new(&src.dir);
    let canon = dir
        .is_absolute()
        .then(|| dir.canonicalize().ok())
        .flatten()
        .filter(|p| p.is_dir())
        .ok_or(t!("来源目录不存在或无法访问", "source directory does not exist or is inaccessible"))?;
    resolve_with(cfg, src, &canon, r, header, locator)
}

pub(crate) fn is_plain_name(s: &str) -> bool {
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
pub(crate) fn resolve_verified_transcript(
    cfg: &Config,
    src: &store::Session,
    canon_src_dir: &Path,
    r: &Run,
    header: &mut Option<VerifiedHeader>,
) -> Result<(Agent, String, PathBuf), String> {
    resolve_with(cfg, src, canon_src_dir, r, header, None)
}

fn resolve_with(
    cfg: &Config,
    src: &store::Session,
    canon_src_dir: &Path,
    r: &Run,
    header: &mut Option<VerifiedHeader>,
    locator: Option<&RecordLocator>,
) -> Result<(Agent, String, PathBuf), String> {
    let (tool, _) = aca_core::agent::of(cfg, src)?;
    let agent = crate::agent::agent_of_tool(cfg, &src.tool);
    if !matches!(agent, Agent::Claude | Agent::Codex | Agent::Agy) {
        return Err(tr!(
            "{} 的对话记录不支持上下文轮次提取",
            "{}'s conversation record does not support context turn extraction",
            src.tool
        ));
    }
    let primary = if !r.conv.is_empty() { r.conv.as_str() } else { src.conv.as_str() };
    if !is_plain_name(primary) {
        return Err(tr!("来源会话 {} 的当前对话 ID 缺失或无效", "source session {} has a missing or invalid conversation id", src.id));
    }

    if agent == Agent::Agy {
        aca_core::agent::account(cfg, &*tool, &src.account)?;
        let home = paths::home().canonicalize().map_err(|_| t!("找不到主目录", "cannot locate home directory"))?;
        let root = home.join(".gemini/antigravity-cli/brain");
        let canon_brain = root
            .canonicalize()
            .ok()
            .filter(|p| *p == root)
            .ok_or(t!("找不到 Antigravity 对话目录", "cannot find Antigravity conversation directory"))?;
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

    let mut probe = |conv: &str| match agent {
        Agent::Claude => resolve_claude_transcript(&raw_home, &canon_home, src, r, conv, canon_src_dir, header, locator),
        Agent::Codex => resolve_codex_transcript(&raw_home, &canon_home, r, conv, canon_src_dir, header, locator),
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
    Err(tr!(
        "在来源当前账号目录中找不到已核实的对话记录({})",
        "cannot find a verified conversation record in the source's current account directory ({})",
        src.id
    ))
}

pub(crate) fn verify_file_within(path: &Path, canon_root: &Path) -> Result<PathBuf, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| t!("找不到对话记录", "cannot find conversation record").to_string())?;
    if meta.file_type().is_dir() {
        return Err(t!("对话记录路径无效", "conversation record path is invalid").into());
    }
    let canon = std::fs::canonicalize(path)
        .map_err(|_| t!("对话记录路径越界或失效", "conversation record path escapes boundary or is dangling").to_string())?;
    if !canon.starts_with(canon_root) || !canon.is_file() {
        return Err(t!("对话记录路径越界(软链或非当前账号目录)", "conversation record path escapes allowed account directory").into());
    }
    Ok(canon)
}

fn check_runtime_transcript(
    raw_home: &Path,
    canon_home: &Path,
    canon_root: &Path,
    r: &Run,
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
            && std::fs::canonicalize(paths::expand(&m.from)).ok().is_some_and(|from_c| {
                std::fs::canonicalize(rt).ok().is_some_and(|c| c.starts_with(&from_c)) || rt.starts_with(paths::expand(&m.from))
            })
    });
    if stale_move {
        return Ok(None);
    }
    Err(t!("对话记录路径不在当前账号目录内,拒绝读取", "conversation record path is outside the current account directory").into())
}

/// Checks JSONL metadata (`sessionId`/`id` and `cwd`) against `(conv, canon_src_dir)`.
/// Returns `(compatible, has_matching_cwd)`.
fn check_record_meta(
    path: &Path,
    agent: Agent,
    conv: &str,
    canon_src_dir: &Path,
    header: &mut Option<VerifiedHeader>,
) -> Result<(bool, bool), String> {
    let meta = path.metadata().map_err(|e| tr!("无法读取对话记录({e})", "cannot read conversation record ({e})"))?;
    if let Some(h) = header
        && h.agent == agent
        && h.conv == conv
        && h.project == canon_src_dir
        && h.device == meta.dev()
        && h.inode == meta.ino()
        && h.changed == (meta.ctime(), meta.ctime_nsec())
    {
        return Ok((true, h.cwd_matches));
    }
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
    let compatible = cwds.is_empty() || cwd_ok;
    if compatible {
        *header = Some(VerifiedHeader {
            agent,
            conv: conv.to_owned(),
            project: canon_src_dir.to_owned(),
            device: meta.dev(),
            inode: meta.ino(),
            changed: (meta.ctime(), meta.ctime_nsec()),
            cwd_matches: cwd_ok,
        });
    }
    Ok((compatible, cwd_ok))
}

fn resolve_claude_transcript(
    raw_home: &Path,
    canon_home: &Path,
    src: &store::Session,
    r: &Run,
    conv: &str,
    canon_src_dir: &Path,
    header: &mut Option<VerifiedHeader>,
    locator: Option<&RecordLocator>,
) -> Result<Option<PathBuf>, String> {
    let Ok(canon_projects) = std::fs::canonicalize(canon_home.join("projects")) else { return Ok(None) };
    if !canon_projects.starts_with(canon_home) || !canon_projects.is_dir() {
        return Err(t!("账号 projects 目录越界或无效", "account projects directory escapes boundary or is invalid").into());
    }
    let file_name = format!("{conv}.jsonl");
    let verified_rt = check_runtime_transcript(raw_home, canon_home, &canon_projects, r, conv, |p| {
        p.file_name().and_then(|n| n.to_str()) == Some(file_name.as_str())
    })?;

    let (key_canon, key_raw) = (claude_project_key(&canon_src_dir.to_string_lossy()), claude_project_key(&src.dir));
    let folder_ok = |folder: &str| folder == key_canon || folder == key_raw;

    let warm = header.is_some();
    let mut attributed_rt = false;
    if let Some(rt) = &verified_rt {
        let (ok, cwd_ok) = check_record_meta(rt, Agent::Claude, conv, canon_src_dir, header)?;
        if !ok {
            return Err(t!("对话记录与当前会话归属不匹配", "conversation record does not match source session attribution").into());
        }
        let rt_folder = rt.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
        attributed_rt = folder_ok(rt_folder) || cwd_ok;
        if warm && attributed_rt {
            return Ok(verified_rt);
        }
    }

    let paths = if let Some(paths) = locator.and_then(|l| l.candidates(Agent::Claude, &canon_projects, &file_name)) {
        paths
    } else {
        std::fs::read_dir(&canon_projects)
            .map_err(|e| tr!("无法读取账号对话目录({e})", "cannot read account projects directory ({e})"))?
            .flatten()
            .map(|entry| entry.path().join(&file_name))
            .filter(|path| std::fs::symlink_metadata(path).is_ok())
            .collect()
    };
    let mut candidates = Vec::new();
    for candidate in paths {
        let path = verify_file_within(&candidate, &canon_projects)?;
        if path.file_name() != candidate.file_name() {
            return Err(t!(
                "对话记录文件名与当前会话对话 ID 不一致",
                "conversation record filename does not match current conversation id"
            )
            .into());
        }
        let folder = path.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy().into_owned();
        candidates.push((folder, path));
    }
    if verified_rt.is_some() {
        if !attributed_rt && candidates.iter().map(|(_, p)| p).collect::<HashSet<_>>().len() > 1 {
            return Err(t!("存在多个同名对话记录且归属不明确", "multiple same-name conversation records with ambiguous attribution").into());
        }
        return Ok(verified_rt);
    }
    if candidates.is_empty() {
        return Ok(None);
    }

    let (mut attributed, mut seen) = (Vec::new(), HashSet::new());
    for (folder, path) in candidates {
        let (ok, cwd_ok) = check_record_meta(&path, Agent::Claude, conv, canon_src_dir, header)?;
        if ok && (folder_ok(&folder) || cwd_ok) && seen.insert(path.clone()) {
            attributed.push(path);
        }
    }
    pick_unique_candidate(attributed)
}

fn resolve_codex_transcript(
    raw_home: &Path,
    canon_home: &Path,
    r: &Run,
    conv: &str,
    canon_src_dir: &Path,
    header: &mut Option<VerifiedHeader>,
    locator: Option<&RecordLocator>,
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
    if verified_rt.is_none() || header.is_none() {
        if let Some(paths) = locator.and_then(|l| l.candidates(Agent::Codex, &canon_sessions, &tail)) {
            candidates = paths;
        } else {
            collect_codex_candidates(&canon_sessions, &canon_sessions, &tail, 4, &mut candidates)?;
        }
        for candidate in &mut candidates {
            let canon = verify_file_within(candidate, &canon_sessions)?;
            if !canon.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(&tail)) {
                return Err(t!(
                    "对话记录文件名与当前会话对话 ID 不一致",
                    "conversation record filename does not match current conversation id"
                )
                .into());
            }
            *candidate = canon;
        }
    }
    if let Some(rt) = verified_rt {
        let (ok, _) = check_record_meta(&rt, Agent::Codex, conv, canon_src_dir, header)?;
        if !ok {
            return Err(t!("对话记录与当前会话归属不匹配", "conversation record does not match source session attribution").into());
        }
        return Ok(Some(rt));
    }

    if candidates.is_empty() {
        return Ok(None);
    }

    let (mut valid, mut seen) = (Vec::new(), HashSet::new());
    for path in candidates {
        let (ok, cwd_ok) = check_record_meta(&path, Agent::Codex, conv, canon_src_dir, header)?;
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
        0 => Err(t!(
            "对话记录归属未知或与会话目录不匹配,拒绝读取",
            "conversation record attribution is unknown or mismatches session directory"
        )
        .into()),
        _ => {
            Err(t!("存在多个同名对话记录且归属存在歧义,拒绝读取", "multiple same-name conversation records with ambiguous attribution")
                .into())
        }
    }
}

fn collect_codex_candidates(dir: &Path, canon_root: &Path, tail: &str, depth: usize, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if depth == 0 {
        return Ok(());
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return Ok(()) };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            collect_codex_candidates(&path, canon_root, tail, depth - 1, out)?;
        } else if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(tail)) {
            out.push(path);
        } else if kind.is_symlink()
            && let Ok(canon) = std::fs::canonicalize(&path)
            && canon.is_dir()
            && canon.starts_with(canon_root)
        {
            collect_codex_candidates(&canon, canon_root, tail, depth - 1, out)?;
        }
    }
    Ok(())
}
