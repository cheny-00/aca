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

fn cwd_matches_former(cwd: &str, former: &str) -> bool {
    if cwd.is_empty() || former.is_empty() {
        return false;
    }
    let expanded = paths::expand(former);
    let base = std::fs::canonicalize(&expanded).unwrap_or_else(|_| PathBuf::from(&expanded));
    cwd_matches_dir(cwd, &base)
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

/// Checks JSONL metadata (`sessionId`/`id` and `cwd`) against `(conv, canon_src_dir, former_dirs)`.
/// Returns `(compatible, has_matching_cwd)`. `former_dirs` only relaxes `compatible`, never `cwd_ok`,
/// and never populates `VerifiedHeader`.
fn check_record_meta(
    path: &Path,
    agent: Agent,
    conv: &str,
    canon_src_dir: &Path,
    former_dirs: &[String],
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
        *header = None;
        return Ok((false, false));
    }
    let cwd_ok = cwds.iter().any(|c| cwd_matches_dir(c, canon_src_dir));
    let direct_ok = cwds.is_empty() || cwd_ok;
    let former_ok = !direct_ok && cwds.iter().any(|c| former_dirs.iter().any(|d| cwd_matches_former(c, d)));
    let compatible = direct_ok || former_ok;
    if direct_ok {
        *header = Some(VerifiedHeader {
            agent,
            conv: conv.to_owned(),
            project: canon_src_dir.to_owned(),
            device: meta.dev(),
            inode: meta.ino(),
            changed: (meta.ctime(), meta.ctime_nsec()),
            cwd_matches: cwd_ok,
        });
    } else {
        *header = None;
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

    let (key_canon, key_raw) = (
        aca_core::agent::claude_project_key(&canon_src_dir.to_string_lossy()),
        aca_core::agent::claude_project_key(&src.dir),
    );
    let folder_ok = |folder: &str| folder == key_canon || folder == key_raw;

    let warm = header.is_some();
    let mut attributed_rt = false;
    if let Some(rt) = &verified_rt {
        let (ok, cwd_ok) = check_record_meta(rt, Agent::Claude, conv, canon_src_dir, &r.former_dirs, header)?;
        if !ok {
            return Err(t!("对话记录与当前会话归属不匹配", "conversation record does not match source session attribution").into());
        }
        let rt_folder = rt.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
        attributed_rt = folder_ok(rt_folder) || cwd_ok;
        if warm && header.is_some() && attributed_rt {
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
            *header = None;
            return Err(t!("存在多个同名对话记录且归属不明确", "multiple same-name conversation records with ambiguous attribution").into());
        }
        return Ok(verified_rt);
    }
    if candidates.is_empty() {
        return Ok(None);
    }

    let (mut attributed, mut seen) = (Vec::new(), HashSet::new());
    for (folder, path) in candidates {
        let mut cand_header = header.clone();
        let (ok, cwd_ok) = check_record_meta(&path, Agent::Claude, conv, canon_src_dir, &r.former_dirs, &mut cand_header)?;
        if ok && (folder_ok(&folder) || cwd_ok) && seen.insert(path.clone()) {
            attributed.push((folder, path, cand_header));
        }
    }
    if attributed.len() > 1 {
        let here: Vec<_> = attributed.iter().filter(|(folder, _, _)| folder_ok(folder)).cloned().collect();
        if !here.is_empty() {
            attributed = here;
        }
    }
    if attributed.len() == 1 {
        let (_, path, chosen_header) = attributed.remove(0);
        *header = chosen_header;
        Ok(Some(path))
    } else {
        *header = None;
        pick_unique_candidate(attributed.into_iter().map(|(_, p, _)| p).collect())
    }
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
        let (ok, _) = check_record_meta(&rt, Agent::Codex, conv, canon_src_dir, &r.former_dirs, header)?;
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
        let mut cand_header = header.clone();
        let (ok, cwd_ok) = check_record_meta(&path, Agent::Codex, conv, canon_src_dir, &r.former_dirs, &mut cand_header)?;
        if ok && seen.insert(path.clone()) {
            valid.push((path, cwd_ok, cand_header));
        }
    }
    if valid.len() > 1 {
        valid.retain(|(_, cwd_ok, _)| *cwd_ok);
    }
    if valid.len() == 1 {
        let (path, _, chosen_header) = valid.remove(0);
        *header = chosen_header;
        Ok(Some(path))
    } else {
        *header = None;
        pick_unique_candidate(valid.into_iter().map(|(p, _, _)| p).collect())
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::process::Command;

    use aca_core::agent::claude_project_key;
    use aca_core::runtime;
    use aca_core::store::{Session, Store};
    use serde_json::json;

    use crate::{context, dialog, history};

    fn isolated() -> bool {
        if std::env::var_os("ACA_TEST_MOVED_DIR").is_some() {
            return false;
        }
        let root = std::env::temp_dir().join(format!("aca-moved-{}", paths::short_id()));
        fs::create_dir_all(&root).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--test-threads=1", "--nocapture"])
            .env("ACA_TEST_MOVED_DIR", "1")
            .env("HOME", &root)
            .env("ACA_HOME", &root)
            .env("ACA_TMUX_SOCKET", root.file_name().unwrap())
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&root);
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        true
    }

    fn write_file(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn claude_lines(conv: &str, cwd: &Path, count: usize) -> String {
        let mut out = String::new();
        for i in 0..count {
            let line = if i % 2 == 0 {
                json!({"type":"user","sessionId":conv,"cwd":cwd,"message":{"content":format!("turn prompt {i}")}})
            } else {
                json!({"type":"assistant","sessionId":conv,"cwd":cwd,"message":{"content":format!("turn reply {i}")}})
            };
            out.push_str(&line.to_string());
            out.push('\n');
        }
        out
    }

    fn codex_lines(conv: &str, cwd: &Path, count: usize) -> String {
        let mut out = String::new();
        out.push_str(&json!({"type":"session_meta","payload":{"id":conv,"cwd":cwd}}).to_string());
        out.push('\n');
        for i in 1..count {
            let line = match i % 3 {
                1 => json!({"type":"turn_context","payload":{"cwd":cwd}}),
                2 => json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("prompt {i}")}]}}),
                _ => json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":format!("reply {i}")}]}}),
            };
            out.push_str(&line.to_string());
            out.push('\n');
        }
        out
    }

    fn register_session(st: &Store, id: &str, tool: &str, dir: &Path, conv: &str, group: &str) -> Session {
        let s = Session {
            id: id.into(),
            title: id.into(),
            tool: tool.into(),
            group: group.into(),
            dir: dir.display().to_string(),
            conv: conv.into(),
            created: 1,
            history: 3,
            ..Default::default()
        };
        st.insert(&s).unwrap();
        s
    }

    #[test]
    fn moved_dir_claude_600_lines_sibling_card_has_turns() {
        if isolated() {
            return;
        }
        let home = paths::home();
        let (old_dir, new_dir) = (home.join("old-sibling"), home.join("new-sibling"));
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let st = Store::memory();
        let cfg = Config::default();
        let conv = "c-600";
        let s = register_session(&st, "cc600", "claude", &new_dir, conv, "team");
        let new_log = home.join(".claude/projects").join(claude_project_key(&new_dir.to_string_lossy())).join(format!("{conv}.jsonl"));
        write_file(&new_log, &claude_lines(conv, &old_dir, 600));
        runtime::try_update(&s.id, |r| {
            r.ts = 10;
            r.conv = conv.into();
            r.transcript = new_log.display().to_string();
            r.note_former_dir(&old_dir.to_string_lossy());
        })
        .unwrap();
        let r = runtime::load(&s.id);
        let mut header = None;
        let (agent, got_conv, path) = session_record(&cfg, &s, &r, &mut header).unwrap();
        assert_eq!((agent, got_conv.as_str(), path), (Agent::Claude, conv, new_log.canonicalize().unwrap()));
        assert!(header.is_none());
        let card = history::refresh_card(&st, &cfg, &s.id).unwrap().unwrap();
        assert!(card.turn_count > 0, "expected turns > 0, got {}", card.turn_count);
        assert!(card.fingerprint.header.is_none());
    }

    #[test]
    fn moved_dir_codex_600_lines_sibling_card_has_turns() {
        if isolated() {
            return;
        }
        let home = paths::home();
        let (old_dir, new_dir) = (home.join("old-codex"), home.join("new-codex"));
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let st = Store::memory();
        let cfg = Config::default();
        let conv = "cx-600";
        let s = register_session(&st, "cx600", "codex", &new_dir, conv, "team");
        let log = home.join(format!(".codex/sessions/2026/12/28/rollout-2026-12-28T00-00-00-{conv}.jsonl"));
        write_file(&log, &codex_lines(conv, &old_dir, 600));
        runtime::try_update(&s.id, |r| {
            r.ts = 10;
            r.conv = conv.into();
            r.transcript = log.display().to_string();
            r.note_former_dir(&old_dir.to_string_lossy());
        })
        .unwrap();
        let r = runtime::load(&s.id);
        let mut header = None;
        let (agent, got_conv, path) = session_record(&cfg, &s, &r, &mut header).unwrap();
        assert_eq!((agent, got_conv.as_str(), path), (Agent::Codex, conv, log.canonicalize().unwrap()));
        assert!(header.is_none());
        let card = history::refresh_card(&st, &cfg, &s.id).unwrap().unwrap();
        assert!(card.turn_count > 0, "expected turns > 0, got {}", card.turn_count);
        assert!(card.fingerprint.header.is_none());
    }

    #[test]
    fn moved_dir_unrelated_dir_is_rejected() {
        if isolated() {
            return;
        }
        let home = paths::home();
        let (other_dir, new_dir, former_dir) = (home.join("other"), home.join("current"), home.join("former"));
        for d in [&other_dir, &new_dir, &former_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let cfg = Config::default();
        let claude_s = Session { id: "c1".into(), tool: "claude".into(), dir: new_dir.display().to_string(), conv: "cc1".into(), ..Default::default() };
        let claude_log = home.join(".claude/projects").join(claude_project_key(&new_dir.to_string_lossy())).join("cc1.jsonl");
        write_file(&claude_log, &claude_lines("cc1", &other_dir, 4));
        let mut r = Run { conv: "cc1".into(), transcript: claude_log.display().to_string(), ..Default::default() };
        r.note_former_dir(&former_dir.to_string_lossy());
        assert!(session_record(&cfg, &claude_s, &r, &mut None).is_err());

        let codex_s = Session { id: "x1".into(), tool: "codex".into(), dir: new_dir.display().to_string(), conv: "cx1".into(), ..Default::default() };
        let codex_log = home.join(".codex/sessions/2026/12/28/rollout-2026-12-28T00-00-00-cx1.jsonl");
        write_file(&codex_log, &codex_lines("cx1", &other_dir, 6));
        let mut xr = Run { conv: "cx1".into(), transcript: codex_log.display().to_string(), ..Default::default() };
        xr.note_former_dir(&former_dir.to_string_lossy());
        assert!(session_record(&cfg, &codex_s, &xr, &mut None).is_err());
    }

    #[test]
    fn moved_dir_claude_sibling_dual_files_empty_transcript_picks_new_key() {
        if isolated() {
            return;
        }
        let home = paths::home();
        let (old_dir, new_dir) = (home.join("aaa-old"), home.join("zzz-new"));
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let conv = "dual-sib";
        let old_log = home.join(".claude/projects").join(claude_project_key(&old_dir.to_string_lossy())).join(format!("{conv}.jsonl"));
        let new_log = home.join(".claude/projects").join(claude_project_key(&new_dir.to_string_lossy())).join(format!("{conv}.jsonl"));
        write_file(&old_log, &claude_lines(conv, &old_dir, 4));
        write_file(&new_log, &claude_lines(conv, &old_dir, 6));
        let s = Session { id: "sib".into(), tool: "claude".into(), dir: new_dir.display().to_string(), conv: conv.into(), ..Default::default() };
        let mut r = Run { conv: conv.into(), ..Default::default() };
        r.note_former_dir(&old_dir.to_string_lossy());
        let (_, _, got) = session_record(&Config::default(), &s, &r, &mut None).unwrap();
        assert_eq!(got, new_log.canonicalize().unwrap());
    }

    #[test]
    fn moved_dir_claude_nested_dual_files_empty_transcript_picks_new_key() {
        if isolated() {
            return;
        }
        let home = paths::home();
        let main_dir = home.join("repo");
        let wt_dir = main_dir.join(".worktrees/feat");
        fs::create_dir_all(&wt_dir).unwrap();
        let conv = "dual-nest";
        let wt_log = home.join(".claude/projects").join(claude_project_key(&wt_dir.to_string_lossy())).join(format!("{conv}.jsonl"));
        let main_log = home.join(".claude/projects").join(claude_project_key(&main_dir.to_string_lossy())).join(format!("{conv}.jsonl"));
        write_file(&wt_log, &claude_lines(conv, &wt_dir, 4));
        write_file(&main_log, &claude_lines(conv, &wt_dir, 6));
        let s = Session { id: "nest".into(), tool: "claude".into(), dir: main_dir.display().to_string(), conv: conv.into(), ..Default::default() };
        let mut r = Run { conv: conv.into(), ..Default::default() };
        r.note_former_dir(&wt_dir.to_string_lossy());
        let (_, _, got) = session_record(&Config::default(), &s, &r, &mut None).unwrap();
        assert_eq!(got, main_log.canonicalize().unwrap());
    }

    #[test]
    fn moved_dir_claude_dual_files_neither_in_new_key_remains_ambiguous() {
        if isolated() {
            return;
        }
        let home = paths::home();
        let parent = home.join("ws");
        let cur = parent.join("app");
        let child = cur.join("sub");
        let unrelated = home.join("other");
        for d in [&parent, &cur, &child, &unrelated] {
            fs::create_dir_all(d).unwrap();
        }
        let conv = "ambig";
        let parent_log = home.join(".claude/projects").join(claude_project_key(&parent.to_string_lossy())).join(format!("{conv}.jsonl"));
        let child_log = home.join(".claude/projects").join(claude_project_key(&child.to_string_lossy())).join(format!("{conv}.jsonl"));
        write_file(&parent_log, &claude_lines(conv, &cur, 2));
        write_file(&child_log, &claude_lines(conv, &cur, 2));
        let s = Session { id: "amb".into(), tool: "claude".into(), dir: cur.display().to_string(), conv: conv.into(), ..Default::default() };
        let r = Run { conv: conv.into(), ..Default::default() };
        assert!(session_record(&Config::default(), &s, &r, &mut None).is_err());

        // An unattributed file sitting in the current directory key must not bypass attribution.
        let cur_log = home.join(".claude/projects").join(claude_project_key(&cur.to_string_lossy())).join(format!("{conv}.jsonl"));
        write_file(&cur_log, &claude_lines(conv, &unrelated, 2));
        assert!(session_record(&Config::default(), &s, &r, &mut None).is_err());
    }

    #[test]
    fn moved_dir_clearing_former_dirs_rejects_and_invalidates_card() {
        if isolated() {
            return;
        }
        let home = paths::home();
        let (old_dir, new_dir) = (home.join("old-clear"), home.join("new-clear"));
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let st = Store::memory();
        let cfg = Config::default();

        for (id, tool, conv) in [("cc-clr", "claude", "c-clr"), ("cx-clr", "codex", "x-clr")] {
            let s = register_session(&st, id, tool, &new_dir, conv, "team");
            let log = if tool == "claude" {
                let p = home.join(".claude/projects").join(claude_project_key(&new_dir.to_string_lossy())).join(format!("{conv}.jsonl"));
                write_file(&p, &claude_lines(conv, &old_dir, 4));
                p
            } else {
                let p = home.join(format!(".codex/sessions/2026/12/28/rollout-2026-12-28T00-00-00-{conv}.jsonl"));
                write_file(&p, &codex_lines(conv, &old_dir, 6));
                p
            };
            runtime::try_update(&s.id, |r| {
                r.ts = 20;
                r.conv = conv.into();
                r.transcript = log.display().to_string();
                r.note_former_dir(&old_dir.to_string_lossy());
            })
            .unwrap();
            let first = history::refresh_card(&st, &cfg, &s.id).unwrap().unwrap();
            assert!(first.turn_count > 0, "{tool}");
            assert!(first.fingerprint.header.is_none(), "{tool}");

            runtime::try_update(&s.id, |r| {
                r.former_dirs.clear();
            })
            .unwrap();
            let r = runtime::load(&s.id);
            assert!(session_record(&cfg, &s, &r, &mut None).is_err(), "{tool}");
            let second = history::refresh_card(&st, &cfg, &s.id).unwrap().unwrap();
            assert_eq!(second.turn_count, 0, "{tool}: card must not be reused after clearing former_dirs");
            assert_eq!(second.fingerprint.transcript_len, 0, "{tool}");
        }
    }

    #[test]
    fn moved_dir_former_dir_does_not_set_cwd_ok_or_cache_header() {
        let root = std::env::temp_dir().join(format!("aca-meta-{}", paths::short_id()));
        let new_dir = root.join("new");
        let gone_dir = root.join("gone-worktree");
        let gone_sub = gone_dir.join("sub");
        fs::create_dir_all(&new_dir).unwrap();
        let log = root.join("c-gone.jsonl");
        write_file(&log, &claude_lines("c-gone", &gone_sub, 4));
        let canon_new = new_dir.canonicalize().unwrap();
        let meta = log.metadata().unwrap();
        let mut stale = Some(VerifiedHeader {
            agent: Agent::Claude,
            conv: "c-gone".into(),
            project: root.join("other"),
            device: meta.dev(),
            inode: meta.ino(),
            changed: (meta.ctime(), meta.ctime_nsec()),
            cwd_matches: true,
        });
        let former = vec![gone_dir.to_string_lossy().into_owned()];
        let (compat, cwd_ok) = check_record_meta(&log, Agent::Claude, "c-gone", &canon_new, &former, &mut stale).unwrap();
        assert_eq!((compat, cwd_ok), (true, false));
        assert!(stale.is_none(), "former_dirs match must clear any incoming VerifiedHeader");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn moved_dir_dialog_context_and_search_use_former_dirs() {
        if isolated() {
            return;
        }
        let home = paths::home();
        let (old_dir, new_dir) = (home.join("old-vis"), home.join("new-vis"));
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let st = Store::memory();
        let cfg = Config::default();
        let conv = "vis-1";
        let s = register_session(&st, "vis1", "claude", &new_dir, conv, "team");
        let log = home.join(".claude/projects").join(claude_project_key(&new_dir.to_string_lossy())).join(format!("{conv}.jsonl"));
        write_file(
            &log,
            &[
                json!({"type":"user","sessionId":conv,"cwd":old_dir,"message":{"content":"unique-moved-phrase"}}).to_string(),
                json!({"type":"assistant","sessionId":conv,"cwd":old_dir,"message":{"content":"unique-moved-reply"}}).to_string(),
            ]
            .join("\n"),
        );
        runtime::try_update(&s.id, |r| {
            r.ts = 30;
            r.conv = conv.into();
            r.transcript = log.display().to_string();
            r.note_former_dir(&old_dir.to_string_lossy());
        })
        .unwrap();

        let dst = register_session(&st, "vis2", "claude", &new_dir, "vis-dst", "team");
        let non_owner = st.scoped_to_session(&dst.id).unwrap();
        let visible = non_owner.get(&s.id).unwrap();
        let out = dialog::turns(&cfg, &visible, 1).unwrap();
        assert!(out.contains("unique-moved-phrase") && out.contains("unique-moved-reply"), "{out}");

        let ctx_req = context::Request {
            target: context::Target::Session(dst.id.clone()),
            items: vec![context::Selection::Turns { session: s.id.clone(), start: 1, end: 1 }],
            budget: 4000,
        };
        let pv = context::preview(&non_owner, &cfg, &ctx_req).unwrap();
        assert!(pv.content.contains("unique-moved-phrase"), "{}", pv.content);

        let q = history::Query { text: "unique-moved-phrase", scope: history::Scope::History, group: None, full: true, limit: None };
        let hits = history::search(&non_owner, &cfg, &q, &HashMap::new()).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].card.id, s.id);
    }

    #[test]
    fn moved_dir_claude_project_key_utf16_matches_emoji_and_cjk() {
        assert_eq!(claude_project_key("/a/專案 測試"), "-a------");
        // Emoji occupies 2 UTF-16 code units, so it produces two dashes rather than one.
        assert_eq!(claude_project_key("/a/p😀q"), "-a-p--q");
        assert_eq!(claude_project_key("/a/a.b_c"), "-a-a-b-c");
        let dir200 = format!("/{}", "a".repeat(199));
        assert_eq!(claude_project_key(&dir200).len(), 200);
        let dir_emoji = format!("/{}😀", "a".repeat(197));
        assert_eq!(claude_project_key(&dir_emoji).len(), 200);
    }
}
