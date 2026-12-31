//! Change a registered session's working directory while keeping its conversation and registration.
//!
//! All foreseeable refusals run before stopping the process (complete mediation, zero side effects on refusal).

use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use super::*;
use crate::agent::ChdirConv;

/// When [`chdir`] should start the session in its new directory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChdirStart {
    /// Restart only when the session was already running.
    #[default]
    IfRunning,
    /// Always start in the new directory (`aca restart --dir`).
    Always,
    /// Require the session to be stopped and leave it stopped (`aca chdir --no-restart`).
    Never,
}

/// Options for [`chdir`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChdirOpts {
    pub fresh: bool,
    pub start: ChdirStart,
}

/// Outcome of [`chdir`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChdirResult {
    pub id: String,
    pub dir: String,
    pub from: String,
    pub copied: usize,
    pub restarted: bool,
    pub notes: Vec<String>,
}

const SPOKEN_EVENTS: &[&str] = &["UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop", "StopFailure"];

const PATH_FLAGS: &[&str] = &[
    "--add-dir",
    "--mcp-config",
    "--plugin-dir",
    "--skill",
    "--session-dir",
    "--append-system-prompt-file",
    "--system-prompt-file",
    "--log-file",
    "--project",
];

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn push_note(notes: &mut Vec<String>, note: String) {
    if !note.is_empty() && !notes.iter().any(|n| n == &note) {
        notes.push(note);
    }
}

fn validate_settings_json(path: &Path, raw: &str) -> Res<()> {
    let text = fs::read_to_string(path).map_err(|e| {
        tr!("参数 --settings {raw} 指向的文件 {} 无法读取:{e}", "argument --settings {raw} cannot be read at {}: {e}", path.display())
    })?;
    let val: Value = serde_json::from_str(&text)
        .map_err(|e| tr!("参数 --settings {raw} 不是有效的 JSON:{e}", "argument --settings {raw} is not valid JSON: {e}"))?;
    if !val.is_object() {
        return Err(tr!("参数 --settings {raw} 不是 JSON 对象", "argument --settings {raw} is not a JSON object"));
    }
    Ok(())
}

fn validate_inline_settings(raw: &str) -> Res<()> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| tr!("参数 --settings 不是有效的 JSON:{e}", "argument --settings is not valid JSON: {e}"))?;
    if !val.is_object() {
        return Err(t!("参数 --settings 不是 JSON 对象", "argument --settings is not a JSON object").into());
    }
    Ok(())
}

/// Validates and (for session-level args) rewrites relative `--settings` arguments.
fn inspect_settings_args(args: &[String], old_dir: &Path, new_dir: &Path, rewrite: bool, notes: &mut Vec<String>) -> Res<Vec<String>> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let (inline_eq, raw_val) = if args[i] == "--settings" {
            if i + 1 >= args.len() {
                return Err(t!("参数 --settings 缺少值", "argument --settings is missing a value").into());
            }
            (false, args[i + 1].as_str())
        } else if let Some(v) = args[i].strip_prefix("--settings=") {
            if v.is_empty() {
                return Err(t!("参数 --settings= 缺少值", "argument --settings= is missing a value").into());
            }
            (true, v)
        } else {
            out.push(args[i].clone());
            i += 1;
            continue;
        };

        let mut final_val = raw_val.to_string();
        if raw_val.trim_start().starts_with('{') {
            validate_inline_settings(raw_val)?;
        } else {
            let expanded = paths::expand(raw_val);
            if !Path::new(&expanded).is_absolute() {
                if rewrite {
                    let old_file = old_dir.join(&expanded);
                    if old_file.is_file() {
                        validate_settings_json(&old_file, raw_val)?;
                        let abs = fs::canonicalize(&old_file).unwrap_or(old_file);
                        final_val = abs.to_string_lossy().into_owned();
                    } else {
                        let new_file = new_dir.join(&expanded);
                        validate_settings_json(&new_file, raw_val)?;
                        push_note(
                            notes,
                            tr!(
                                "参数 --settings {raw_val} 将按新目录解析({})",
                                "argument --settings {raw_val} will resolve under the new directory ({})",
                                new_file.display()
                            ),
                        );
                    }
                } else {
                    let new_file = new_dir.join(&expanded);
                    validate_settings_json(&new_file, raw_val)?;
                    push_note(
                        notes,
                        tr!(
                            "工具/账号层的 --settings {raw_val} 将按新目录解析({})",
                            "tool/account --settings {raw_val} will resolve under the new directory ({})",
                            new_file.display()
                        ),
                    );
                }
            }
        }

        if inline_eq {
            out.push(format!("--settings={final_val}"));
            i += 1;
        } else {
            out.push("--settings".into());
            out.push(final_val);
            i += 2;
        }
    }
    Ok(out)
}

fn points_to_old_dir(val: &str, old_dir: &str) -> bool {
    if val.is_empty() || old_dir.is_empty() {
        return false;
    }
    let old_exp = paths::expand(old_dir);
    let old_path = fs::canonicalize(&old_exp).unwrap_or_else(|_| normalize_lexical(Path::new(&old_exp)));
    let val_exp = paths::expand(val);
    let raw_target = if Path::new(&val_exp).is_absolute() {
        PathBuf::from(&val_exp)
    } else {
        Path::new(&old_exp).join(&val_exp)
    };
    let target = fs::canonicalize(&raw_target).unwrap_or_else(|_| normalize_lexical(&raw_target));
    val == old_dir || target == old_path || target.starts_with(&old_path)
}

fn check_codex_cd_args(args: &[String], old_dir: &str) -> Res<()> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-C" || a == "--cd" {
            if let Some(val) = args.get(i + 1)
                && points_to_old_dir(val, old_dir)
            {
                return Err(tr!(
                    "参数 {a} {val} 指向旧目录，请先调整参数后再更换目录",
                    "argument {a} {val} points to the old directory; adjust it before changing directories"
                ));
            }
            i += 2;
        } else if let Some(val) = a.strip_prefix("-C").filter(|v| !v.is_empty()) {
            if points_to_old_dir(val, old_dir) {
                return Err(tr!(
                    "参数 {a} 指向旧目录，请先调整参数后再更换目录",
                    "argument {a} points to the old directory; adjust it before changing directories"
                ));
            }
            i += 1;
        } else if let Some(val) = a.strip_prefix("--cd=") {
            if points_to_old_dir(val, old_dir) {
                return Err(tr!(
                    "参数 {a} 指向旧目录，请先调整参数后再更换目录",
                    "argument {a} points to the old directory; adjust it before changing directories"
                ));
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    Ok(())
}

fn looks_relative(val: &str) -> bool {
    val.starts_with("./") || val.starts_with("../") || val == "." || val == ".."
}

fn warn_other_relative_args(args: &[String], is_codex: bool, notes: &mut Vec<String>) {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--settings" {
            i += 2;
            continue;
        }
        if a.starts_with("--settings=") {
            i += 1;
            continue;
        }
        if is_codex {
            if a == "-C" || a == "--cd" {
                i += 2;
                continue;
            }
            if (a.starts_with("-C") && a.len() > 2) || a.starts_with("--cd=") {
                i += 1;
                continue;
            }
        }
        if PATH_FLAGS.contains(&a) {
            if let Some(v) = args.get(i + 1)
                && !v.is_empty()
                && !v.starts_with('-')
                && !v.starts_with('~')
                && !Path::new(v).is_absolute()
            {
                push_note(
                    notes,
                    tr!(
                        "参数 {a} {v} 可能是相对路径，切换目录后请确认路径是否仍然有效",
                        "argument {a} {v} looks like a relative path; verify it after changing directories"
                    ),
                );
            }
            i += 2;
            continue;
        }
        if let Some((flag, val)) = a.split_once('=') {
            if (PATH_FLAGS.contains(&flag) && !val.is_empty() && !val.starts_with('~') && !Path::new(val).is_absolute())
                || looks_relative(val)
            {
                push_note(
                    notes,
                    tr!(
                        "参数 {a} 可能是相对路径，切换目录后请确认路径是否仍然有效",
                        "argument {a} looks like a relative path; verify it after changing directories"
                    ),
                );
            }
        } else if looks_relative(a) {
            push_note(
                notes,
                tr!(
                    "参数 {a} 可能是相对路径，切换目录后请确认路径是否仍然有效",
                    "argument {a} looks like a relative path; verify it after changing directories"
                ),
            );
        }
        i += 1;
    }
}

/// Checks writability of `target_dir` (or its nearest existing ancestor) using a temporary probe file
/// that is always removed before returning, creating no new directories.
fn check_dir_writable(target_dir: &Path) -> Res<()> {
    let mut cur = target_dir;
    while !cur.exists() {
        cur = cur
            .parent()
            .ok_or_else(|| tr!("目标对话目录 {} 不可写", "destination conversation directory {} is not writable", target_dir.display()))?;
    }
    if !cur.is_dir() {
        return Err(tr!("目标路径 {} 不是目录", "destination path {} is not a directory", cur.display()));
    }
    let probe = cur.join(format!(".aca-chdir-probe-{}-{}", std::process::id(), paths::short_id()));
    match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => Err(tr!(
            "目标对话目录 {} 不可写:{e}",
            "destination conversation directory {} is not writable: {e}",
            cur.display()
        )),
    }
}

struct CopySource {
    carry: String,
    src_path: PathBuf,
    attach_if_empty: bool,
}

struct TranscriptUpdate {
    carry: String,
    target_path: PathBuf,
    attach_if_empty: bool,
}

fn unknown_has_conv(
    cfg: &Config,
    agent: &dyn agent::Agent,
    s: &Session,
    r: &Run,
    how: &How,
    conv: &str,
) -> Res<bool> {
    let home = agent::home(cfg, &s.tool, &s.account)?;
    Ok(*how != How::Fresh
        || (!r.transcript.is_empty() && Path::new(&r.transcript).is_file())
        || (!conv.is_empty() && home.as_deref().is_some_and(|h| !agent.conv_files_near(h, conv, r, &s.dir).is_empty())))
}

/// Resolves the conversation id and source file to migrate for a `Copy`-type agent, enforcing Gate 6's transcript rules.
/// Returns `Ok(Some(CopySource))` when a readable transcript exists, or `Ok(None)` when starting fresh is permitted.
fn resolve_copy_source(
    agent: &dyn agent::Agent,
    home: &Path,
    s: &Session,
    r: &Run,
    how: &How,
    conv: &str,
    notes: &mut Vec<String>,
) -> Res<Option<CopySource>> {
    match how {
        How::Resume(c) => {
            let files = agent.conv_files_near(home, c, r, &s.dir);
            let Some(first) = files.first() else {
                return Err(tr!(
                    "{} 中找不到对话 {c} 的记录，无法迁移（可使用 --fresh 开始新对话）",
                    "cannot find the record of conversation {c} under {} (use --fresh to start a new conversation)",
                    home.display()
                ));
            };
            let src = home.join(first);
            fs::File::open(&src).map_err(|e| {
                tr!("无法读取对话记录 {}:{e}", "cannot read conversation record {}: {e}", src.display())
            })?;
            Ok(Some(CopySource { carry: c.clone(), src_path: src, attach_if_empty: true }))
        }
        How::Fork(c) => {
            let files = agent.conv_files_near(home, c, r, &s.dir);
            let Some(first) = files.first() else {
                return Err(tr!(
                    "{} 中找不到对话 {c} 的记录，无法迁移（可使用 --fresh 开始新对话）",
                    "cannot find the record of conversation {c} under {} (use --fresh to start a new conversation)",
                    home.display()
                ));
            };
            let src = home.join(first);
            fs::File::open(&src).map_err(|e| {
                tr!("无法读取对话记录 {}:{e}", "cannot read conversation record {}: {e}", src.display())
            })?;
            // Unspoken forks must keep `r.transcript` empty so subsequent starts remain `How::Fork(fork_from)`.
            Ok(Some(CopySource { carry: c.clone(), src_path: src, attach_if_empty: false }))
        }
        How::Fresh => {
            if !conv.is_empty() {
                let files = agent.conv_files_near(home, conv, r, &s.dir);
                if let Some(first) = files.first() {
                    let src = home.join(first);
                    fs::File::open(&src).map_err(|e| {
                        tr!("无法读取对话记录 {}:{e}", "cannot read conversation record {}: {e}", src.display())
                    })?;
                    return Ok(Some(CopySource {
                        carry: conv.to_string(),
                        src_path: src,
                        attach_if_empty: true,
                    }));
                }
            }
            if SPOKEN_EVENTS.contains(&r.event.as_str()) {
                return Err(tr!(
                    "当前对话已说过话但找不到对话记录，无法迁移（可使用 --fresh 开始新对话）",
                    "current conversation has already spoken but its record is missing (use --fresh to start a new conversation)"
                ));
            }
            push_note(
                notes,
                t!(
                    "未找到可续接的对话记录，启动后将开始新对话",
                    "no conversation record found to resume; starting will begin a new conversation"
                )
                .into(),
            );
            Ok(None)
        }
    }
}

/// Applies post-`set_dir` state updates (`--fresh` reset or migrated transcript path),
/// always emits `session.redirected` and `GroupChanged`, and wraps any update error with recovery guidance.
fn finish_commit(
    store: &Store,
    id: &str,
    group: &str,
    old_dir: &str,
    new_dir: &str,
    fresh_conv: Option<&str>,
    transcript: Option<&TranscriptUpdate>,
) -> Res<()> {
    let update_res: Res<()> = if let Some(conv) = fresh_conv {
        store.set_conv(id, conv).and_then(|()| runtime::try_update(id, reset_fresh_run).map(|_| ()))
    } else if let Some(tu) = transcript {
        let expected_name = format!("{}.jsonl", tu.carry);
        let target_str = tu.target_path.display().to_string();
        runtime::try_update(id, |run| {
            let matches_carry =
                Path::new(&run.transcript).file_name().and_then(|n| n.to_str()) == Some(expected_name.as_str());
            if tu.attach_if_empty || matches_carry {
                run.transcript = target_str.clone();
            }
        })
        .map(|_| ())
    } else {
        Ok(())
    };

    event::emit("session.redirected", id, json!({ "dir": new_dir, "from": old_dir }));
    notify_mount_change(MountChange::GroupChanged { group: group.to_string() });

    if let Err(e) = update_res {
        return Err(post_commit_state_error(id, new_dir, fresh_conv.is_some(), &e));
    }
    Ok(())
}

/// Changes session `key`'s registered working directory to `dir`.
pub fn chdir(store: &Store, cfg: &Config, key: &str, dir: &str, opts: ChdirOpts) -> Res<ChdirResult> {
    let (_guard, s, _router_shift) = lock_session(store, cfg, key)?;
    let mut notes = Vec::new();

    // Gate 1: validate new directory and reject unchanged registration string.
    let expanded = paths::expand(dir.trim());
    let canon_new = fs::canonicalize(&expanded)
        .map_err(|e| tr!("目标目录 {} 不存在或无法访问:{e}", "target directory {} does not exist or is inaccessible: {e}", dir.trim()))?;
    if !canon_new.is_dir() {
        return Err(tr!("目标路径 {} 不是目录", "target path {} is not a directory", canon_new.display()));
    }
    let new_dir = canon_new.to_string_lossy().into_owned();
    if s.dir == new_dir {
        return Err(tr!("会话目录已是 {new_dir}", "session is already in {new_dir}"));
    }

    // Gate 2: visibility and restricted directory check for non-owners.
    if s.archived != 0 {
        return Err(tr!("{} 已归档，无法更改目录", "{} is archived and cannot change directories", s.id));
    }
    if !store.is_owner() {
        let actor = store.live_actor()?;
        if store.is_restricted_group_dir(&actor, &canon_new, true)? {
            return Err(t!("无权访问目标目录", "access to target directory is restricted").into());
        }
        let old_exp = paths::expand(&s.dir);
        match fs::canonicalize(&old_exp) {
            Ok(canon_old) => {
                if store.is_restricted_group_dir(&actor, &canon_old, true)? {
                    return Err(t!("无权更改该会话的目录", "cannot change directory for this session").into());
                }
            }
            Err(_) => {
                if store.visibility_policy()?.has_private() {
                    return Err(t!(
                        "原目录已不存在且库内存在私有分组，请由所有者操作",
                        "original directory no longer exists while private groups exist; ask the owner to run this"
                    )
                    .into());
                }
            }
        }
    }

    // Gate 3: task-ref lock, unlocked ref-group note, start_role, sandbox holds.
    store.may_detach(&s.id)?;
    if store.in_ref_project(&s.group)? {
        push_note(
            &mut notes,
            t!(
                "提示：所属分组含任务引用记录，更改目录不会修改分组与既有引用",
                "note: this group has task reference history; changing directories leaves the group and existing references unchanged"
            )
            .into(),
        );
    }
    if store.start_role(&s)?.is_some() {
        return Err(t!("不能更改路由或总台会话的目录", "cannot change the directory of a router or desk session").into());
    }
    let (agent, tool) = agent::of(cfg, &s)?;
    let acct_layer = agent::account(cfg, &*agent, &s.account)?;
    if let Some((box_name, sandbox)) = crate::sandbox::cage_of_session(cfg, &s)
        && agent.name() != "shell"
        && !sandbox.holds(&canon_new)
    {
        return Err(tr!(
            "{new_dir} 不在沙箱 {box_name} 挂载的目录中([sandbox.{box_name}] 的 dirs,或 workspace 下的 worktrees/)",
            "{new_dir} isn't in a directory mounted into sandbox {box_name} (its dirs, or worktrees/ in its workspace)"
        ));
    }

    // Gate 4: running checks (--no-restart and self-chdir).
    let r = runtime::try_load(&s.id)?;
    let preferred_kind = location::preferred(&r, backend::current_kind());
    let slot = location::View::default().resolve(&s.id, preferred_kind, &r)?;
    let is_running = matches!(slot, LocalSlot::Live(_));
    if is_running && opts.start == ChdirStart::Never {
        return Err(t!(
            "会话正在运行，不能配合 --no-restart 使用（请先停止，或去掉 --no-restart）",
            "session is running; cannot use --no-restart (stop it first, or omit --no-restart)"
        )
        .into());
    }
    let me = store.caller_id() == Some(s.id.as_str())
        || (store.is_owner() && std::env::var("ACA_SESSION_ID").is_ok_and(|id| id == s.id));
    if is_running && me {
        return Err(t!(
            "运行中的会话不能从自身内部更改自己的目录",
            "a running session cannot change its own directory from inside itself"
        )
        .into());
    }

    // Gate 5: argument validation & session relative --settings rewrite.
    let old_path = PathBuf::from(paths::expand(&s.dir));
    let layer_args: Vec<String> = tool.args.iter().chain(&acct_layer.args).cloned().collect();
    let _ = inspect_settings_args(&layer_args, &old_path, &canon_new, false, &mut notes)?;
    let new_args = inspect_settings_args(&s.args, &old_path, &canon_new, true, &mut notes)?;
    let is_codex = agent.name() == "codex";
    if is_codex {
        check_codex_cd_args(&layer_args, &s.dir)?;
        check_codex_cd_args(&new_args, &s.dir)?;
    }
    warn_other_relative_args(&layer_args, is_codex, &mut notes);
    warn_other_relative_args(&new_args, is_codex, &mut notes);

    // Gate 6: non-fresh conversation compatibility, key length, writability, source readability.
    let mut copy_target: Option<(PathBuf, CopySource)> = None;
    if !opts.fresh {
        let (how, conv) = how_to_resume(cfg, &s, &r);
        match agent.chdir_conv() {
            ChdirConv::None | ChdirConv::Global => {}
            ChdirConv::Unknown => {
                if unknown_has_conv(cfg, &*agent, &s, &r, &how, &conv)? {
                    return Err(tr!(
                        "{} 暂不支持跨目录续接已有对话，请加 --fresh 开始新对话",
                        "{} does not support resuming an existing conversation across directories; pass --fresh to start a new one",
                        s.tool
                    ));
                }
            }
            ChdirConv::Copy => {
                let new_key = agent::claude_project_key(&new_dir);
                if new_key.len() > 200 {
                    return Err(tr!(
                        "目标目录项目键长度 {} 超过 200，无法安全迁移对话",
                        "target directory project key length {} exceeds 200; cannot safely migrate conversation",
                        new_key.len()
                    ));
                }
                let home = agent::home(cfg, &s.tool, &s.account)?
                    .ok_or_else(|| t!("无法确定当前账号的配置目录", "cannot determine account config directory").to_string())?;
                if let Some(source) = resolve_copy_source(&*agent, &home, &s, &r, &how, &conv, &mut notes)? {
                    let plan = agent.chdir_copy_plan(&home, &source.carry, &r, &s.dir, &new_dir);
                    if !plan.is_empty() {
                        check_dir_writable(&home.join("projects").join(&new_key))?;
                    }
                    copy_target = Some((home, source));
                }
            }
        }
    }

    let old_dir = s.dir.clone();
    let old_dir_exists = Path::new(&old_dir).is_dir();

    match slot {
        LocalSlot::Live(loc) => {
            let target_kind = loc.kind;
            let live_pane = loc.pane;
            let halt_plan = plan_halt(target_kind, old_dir_exists);
            let paused = match halt_plan {
                HaltPlan::PauseOrHaltKeepPane => {
                    let p = backend::of(target_kind).pause(&live_pane.pane)?;
                    if !p {
                        halt_confirmed(target_kind, &live_pane)?;
                    }
                    p
                }
                HaltPlan::HaltAndReleaseNative { .. } => {
                    halt_confirmed(target_kind, &live_pane)?;
                    false
                }
            };

            struct Migrated {
                session: Session,
                args: Vec<String>,
                copied: usize,
                fresh_conv: Option<String>,
                transcript: Option<TranscriptUpdate>,
            }

            // Re-read Session and Run after stopping; every failure before set_dir rolls back.
            let migrated = (|| -> Res<Migrated> {
                let s_now = store.get(&s.id)?;
                let r_now = runtime::try_load(&s.id)?;
                let (agent_now, tool_now) = agent::of(cfg, &s_now)?;
                let acct_now = agent::account(cfg, &*agent_now, &s_now.account)?;
                let layer_now: Vec<String> = tool_now.args.iter().chain(&acct_now.args).cloned().collect();
                let args_now = if s_now.args == s.args {
                    new_args.clone()
                } else {
                    let mut post_notes = Vec::new();
                    let _ = inspect_settings_args(&layer_now, &old_path, &canon_new, false, &mut post_notes)?;
                    let rewritten = inspect_settings_args(&s_now.args, &old_path, &canon_new, true, &mut post_notes)?;
                    if agent_now.name() == "codex" {
                        check_codex_cd_args(&layer_now, &old_dir)?;
                        check_codex_cd_args(&rewritten, &old_dir)?;
                    }
                    for n in post_notes {
                        push_note(&mut notes, n);
                    }
                    rewritten
                };

                let (copied, transcript) = if !opts.fresh {
                    let (how_now, conv_now) = how_to_resume(cfg, &s_now, &r_now);
                    match agent_now.chdir_conv() {
                        ChdirConv::None | ChdirConv::Global => (0, None),
                        ChdirConv::Unknown => {
                            if unknown_has_conv(cfg, &*agent_now, &s_now, &r_now, &how_now, &conv_now)? {
                                return Err(tr!(
                                    "{} 暂不支持跨目录续接已有对话，请加 --fresh 开始新对话",
                                    "{} does not support resuming an existing conversation across directories; pass --fresh to start a new one",
                                    s_now.tool
                                ));
                            }
                            (0, None)
                        }
                        ChdirConv::Copy => {
                            let home = agent::home(cfg, &s_now.tool, &s_now.account)?
                                .ok_or_else(|| t!("无法确定当前账号的配置目录", "cannot determine account config directory").to_string())?;
                            if let Some(source) = resolve_copy_source(&*agent_now, &home, &s_now, &r_now, &how_now, &conv_now, &mut notes)? {
                                let (n, dst) = copy_for_chdir(&*agent_now, &home, &source.carry, &r_now, &old_dir, &new_dir)?;
                                let target_path = dst.unwrap_or(source.src_path);
                                (
                                    n,
                                    Some(TranscriptUpdate {
                                        carry: source.carry,
                                        target_path,
                                        attach_if_empty: source.attach_if_empty,
                                    }),
                                )
                            } else {
                                (0, None)
                            }
                        }
                    }
                } else {
                    (0, None)
                };

                if !opts.fresh {
                    runtime::try_update(&s_now.id, |run| {
                        run.note_former_dir(&old_dir);
                    })?;
                }

                let fresh_conv = opts.fresh.then(|| agent_now.new_conv());
                store.set_dir(&s_now.id, &new_dir, &args_now)?;
                Ok(Migrated { session: s_now, args: args_now, copied, fresh_conv, transcript })
            })();

            let Migrated { session: s_now, args: args_now, copied, fresh_conv, transcript } = match migrated {
                Ok(ok) => ok,
                Err(err) => {
                    return Err(rollback_after_halt(store, cfg, &s, target_kind, &live_pane, old_dir_exists, paused, &err));
                }
            };

            finish_commit(store, &s_now.id, &s_now.group, &old_dir, &new_dir, fresh_conv.as_deref(), transcript.as_ref())?;

            let launch_pane = match halt_plan {
                HaltPlan::HaltAndReleaseNative { release_native: true } => {
                    if let Err(e) = backend::of(target_kind).release_session_pane(&s_now.id, &live_pane.sid, &live_pane.pane) {
                        return Err(post_commit_start_error(&s_now.id, &new_dir, &e));
                    }
                    None
                }
                _ => Some(&live_pane),
            };

            let moved_base = Session { dir: new_dir.clone(), args: args_now, ..s_now };
            let (launch_how, launch_conv) = if let Some(conv) = fresh_conv {
                (How::Fresh, conv)
            } else {
                how_to_resume(cfg, &moved_base, &runtime::load(&moved_base.id))
            };
            let moved = Session { conv: launch_conv, ..moved_base };
            // `--fresh` already persisted the new conv and cleared Run in `finish_commit`,
            // so a launch rollback never restores the old conversation.
            if let Err(e) = launch_saying_on(store, cfg, &moved, launch_pane, launch_how, None, false, target_kind) {
                return Err(post_commit_start_error(&moved.id, &new_dir, &e));
            }
            Ok(ChdirResult { id: moved.id, dir: new_dir, from: old_dir, copied, restarted: true, notes })
        }
        LocalSlot::Stopped(dead_pane) => {
            let (copied, transcript) = if let Some((home, source)) = copy_target {
                let (n, dst) = copy_for_chdir(&*agent, &home, &source.carry, &r, &old_dir, &new_dir)?;
                let target_path = dst.unwrap_or(source.src_path);
                (
                    n,
                    Some(TranscriptUpdate {
                        carry: source.carry,
                        target_path,
                        attach_if_empty: source.attach_if_empty,
                    }),
                )
            } else {
                (0, None)
            };

            if !opts.fresh {
                runtime::try_update(&s.id, |run| {
                    run.note_former_dir(&old_dir);
                })?;
            }

            let fresh_conv = opts.fresh.then(|| agent.new_conv());
            store.set_dir(&s.id, &new_dir, &new_args)?;

            finish_commit(store, &s.id, &s.group, &old_dir, &new_dir, fresh_conv.as_deref(), transcript.as_ref())?;

            let id = s.id.clone();
            let restarted = if opts.start == ChdirStart::Always {
                let target_kind = preferred_kind;
                let launch_pane = match dead_pane {
                    Some(dp) if !old_dir_exists && target_kind != backend::Kind::Tmux => {
                        if let Err(e) = backend::of(target_kind).release_session_pane(&s.id, &dp.sid, &dp.pane) {
                            return Err(post_commit_start_error(&s.id, &new_dir, &e));
                        }
                        None
                    }
                    other => other,
                };
                let moved_base = Session { dir: new_dir.clone(), args: new_args, ..s };
                let (launch_how, launch_conv) = if let Some(conv) = fresh_conv {
                    (How::Fresh, conv)
                } else {
                    how_to_resume(cfg, &moved_base, &runtime::load(&moved_base.id))
                };
                let moved = Session { conv: launch_conv, ..moved_base };
                // `--fresh` already persisted the new conv and cleared Run in `finish_commit`,
                // so a launch rollback never restores the old conversation.
                if let Err(e) = launch_saying_on(store, cfg, &moved, launch_pane.as_ref(), launch_how, None, false, target_kind) {
                    return Err(post_commit_start_error(&moved.id, &new_dir, &e));
                }
                true
            } else {
                false
            };

            Ok(ChdirResult { id, dir: new_dir, from: old_dir, copied, restarted, notes })
        }
    }
}

/// How to stop a live session before moving its directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HaltPlan {
    /// Old directory exists: try backend `pause` first (keeping the runner waiting), else `halt_confirmed`, and reuse pane.
    PauseOrHaltKeepPane,
    /// Old directory is gone: never `pause`; use `halt_confirmed` and release native (Rex/Tern) panes before opening a new tab.
    HaltAndReleaseNative { release_native: bool },
}

pub(crate) fn plan_halt(kind: backend::Kind, old_dir_exists: bool) -> HaltPlan {
    if old_dir_exists {
        HaltPlan::PauseOrHaltKeepPane
    } else {
        HaltPlan::HaltAndReleaseNative { release_native: kind != backend::Kind::Tmux }
    }
}

fn post_commit_start_error(id: &str, new_dir: &str, err: &str) -> String {
    tr!(
        "目录已更新为 {new_dir}，但启动失败({err})，请运行 aca start {id}",
        "directory updated to {new_dir}, but starting failed ({err}); run aca start {id}"
    )
}

fn post_commit_state_error(id: &str, new_dir: &str, fresh: bool, err: &str) -> String {
    if fresh {
        tr!(
            "目录已更新为 {new_dir}，但重置会话状态失败({err})，请运行 aca restart {id} --fresh",
            "directory updated to {new_dir}, but resetting session state failed ({err}); run aca restart {id} --fresh"
        )
    } else {
        tr!(
            "目录已更新为 {new_dir}，但更新会话状态失败({err})，请运行 aca start {id}",
            "directory updated to {new_dir}, but updating session state failed ({err}); run aca start {id}"
        )
    }
}

fn format_paused_rollback_error(id: &str, err: &str, restart_err: &str) -> String {
    let wait = crate::backend::again::WAIT_AT_MOST;
    tr!(
        "目录迁移失败({err})，原目录重启也失败({restart_err})；启动器正在原标签页等候，{wait} 秒内运行 aca start {id} 可接回原标签页，超时将自行结束",
        "directory change failed ({err}), and restarting in the original directory also failed ({restart_err}); the runner is waiting in its tab — run aca start {id} within {wait}s to reclaim it, or it will exit on timeout"
    )
}

/// Rolls back after halting a live session when migration fails before `set_dir` commits.
/// Keeps the original registration; restarts in place if the old directory still exists, otherwise records stop and releases native panes.
fn rollback_after_halt(
    store: &Store,
    cfg: &Config,
    s: &Session,
    target_kind: backend::Kind,
    live_pane: &Pane,
    old_dir_exists: bool,
    paused: bool,
    err: &str,
) -> String {
    let s_cur = store.get(&s.id).unwrap_or_else(|_| s.clone());
    if old_dir_exists {
        let r_cur = runtime::load(&s_cur.id);
        let (how_back, conv_back) = how_to_resume(cfg, &s_cur, &r_cur);
        match launch_on(store, cfg, &Session { conv: conv_back, ..s_cur.clone() }, Some(live_pane), how_back, target_kind) {
            Ok(()) => tr!(
                "目录迁移失败({err})，已在原目录原地重启",
                "directory change failed ({err}); restarted in original directory"
            ),
            Err(re_err) => {
                let _ = record_stop(store, &s_cur, None);
                if paused {
                    format_paused_rollback_error(&s_cur.id, err, &re_err)
                } else {
                    tr!(
                        "目录迁移失败({err})，原目录重启也失败({re_err})，会话维持停止",
                        "directory change failed ({err}), and restarting in the original directory also failed ({re_err}); session remains stopped"
                    )
                }
            }
        }
    } else {
        let _ = record_stop(store, &s_cur, None);
        let _ = backend::of(target_kind).close_after_stop(&s_cur.id, &live_pane.sid, &live_pane.pane, live_pane.dead);
        tr!(
            "目录迁移失败({err})，原目录已不存在，会话维持停止",
            "directory change failed ({err}); original directory no longer exists, session remains stopped"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::process::Command;

    use crate::acl::Visibility;
    use crate::store::{Task, references::Action as RefAction};

    fn isolated(tag: &str) -> bool {
        if std::env::var_os("ACA_TEST_CHDIR").is_some() {
            return false;
        }
        let root = std::env::temp_dir().join(format!("aca-chdir-{tag}-{}", paths::short_id()));
        fs::create_dir_all(&root).unwrap();
        let sock = format!("aca-cd-{}", paths::short_id());
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--test-threads=1", "--nocapture"])
            .env("ACA_TEST_CHDIR", "1")
            .env("HOME", &root)
            .env("ACA_HOME", &root)
            .env("ACA_TMUX_SOCKET", &sock)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("ACA_SESSION_ID")
            .output()
            .unwrap();
        let _ = Command::new("tmux").args(["-L", &sock, "kill-server"]).output();
        if let Ok(meta) = fs::metadata(&root) {
            let tmp = std::env::var("TMUX_TMPDIR").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/tmp".into());
            let _ = fs::remove_file(Path::new(&tmp).join(format!("tmux-{}", meta.uid())).join(&sock));
        }
        let _ = fs::remove_dir_all(&root);
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        true
    }

    fn write_f(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn mk_dir(name: &str) -> PathBuf {
        let p = paths::home().join(name);
        fs::create_dir_all(&p).unwrap();
        p.canonicalize().unwrap()
    }

    fn claude_log(dir: &Path, conv: &str, body: &str) -> PathBuf {
        let p = paths::home()
            .join(".claude/projects")
            .join(agent::claude_project_key(&dir.to_string_lossy()))
            .join(format!("{conv}.jsonl"));
        write_f(&p, body);
        p
    }

    fn insert_session(store: &Store, id: &str, tool: &str, dir: &Path, conv: &str, group: &str) -> Session {
        let s = Session {
            id: id.into(),
            title: format!("title-{id}"),
            tool: tool.into(),
            group: group.into(),
            dir: dir.display().to_string(),
            conv: conv.into(),
            created: 100,
            ..Default::default()
        };
        store.insert(&s).unwrap();
        s
    }

    fn snapshot_files(id: &str, extra: &[&Path]) -> (Vec<u8>, Vec<Vec<u8>>) {
        let run_bytes = fs::read(paths::run_file(id)).unwrap_or_default();
        let extras = extra.iter().map(|p| fs::read(p).unwrap_or_default()).collect();
        (run_bytes, extras)
    }

    #[test]
    fn chdir_gate_rejects_missing_or_file_target_dir() {
        if isolated("g1") {
            return;
        }
        let old = mk_dir("old");
        let file = paths::home().join("not-a-dir");
        write_f(&file, "x");
        let log = claude_log(&old, "c1", "{\"type\":\"user\"}\n");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "g001", "claude", &old, "c1", "team");
        runtime::try_update(&s.id, |r| {
            r.conv = "c1".into();
            r.transcript = log.display().to_string();
        })
        .unwrap();
        let before = (st.get(&s.id).unwrap(), snapshot_files(&s.id, &[&log]));
        assert!(chdir(&st, &Config::default(), &s.id, &paths::home().join("missing").to_string_lossy(), ChdirOpts::default()).is_err());
        assert!(chdir(&st, &Config::default(), &s.id, &file.to_string_lossy(), ChdirOpts::default()).is_err());
        assert_eq!((st.get(&s.id).unwrap(), snapshot_files(&s.id, &[&log])), before);
    }

    #[test]
    fn chdir_gate_rejects_unchanged_registered_dir() {
        if isolated("g2") {
            return;
        }
        let old = mk_dir("same");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "g002", "shell", &old, "", "team");
        let before = (st.get(&s.id).unwrap(), snapshot_files(&s.id, &[]));
        assert!(chdir(&st, &Config::default(), &s.id, &old.to_string_lossy(), ChdirOpts::default()).is_err());
        assert_eq!((st.get(&s.id).unwrap(), snapshot_files(&s.id, &[])), before);
    }

    #[test]
    fn chdir_gate_allows_symlink_old_dir_pointing_to_new_dir() {
        if isolated("g3") {
            return;
        }
        let real_dir = mk_dir("real-new");
        let link_dir = paths::home().join("link-old");
        symlink(&real_dir, &link_dir).unwrap();
        let log = claude_log(&link_dir, "c1", "{\"type\":\"user\"}\n");
        let st = Store::open().unwrap();
        let s = Session {
            id: "g003".into(),
            title: "sym".into(),
            tool: "claude".into(),
            dir: link_dir.display().to_string(),
            conv: "c1".into(),
            created: 100,
            ..Default::default()
        };
        st.insert(&s).unwrap();
        runtime::try_update(&s.id, |r| {
            r.conv = "c1".into();
            r.transcript = log.display().to_string();
        })
        .unwrap();
        let res = chdir(&st, &Config::default(), &s.id, &real_dir.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!(res.dir, real_dir.to_string_lossy());
        assert_eq!(res.copied, 1);
        let new_log = paths::home()
            .join(".claude/projects")
            .join(agent::claude_project_key(&real_dir.to_string_lossy()))
            .join("c1.jsonl");
        assert!(new_log.is_file());
    }

    #[test]
    fn chdir_gate_rejects_invisible_session_for_non_owner() {
        if isolated("g4") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        let st = Store::open().unwrap();
        st.group_create("secret", "").unwrap();
        st.group_set_visibility("secret", Visibility::Private).unwrap();
        let target = insert_session(&st, "sec1", "shell", &old, "", "secret");
        let caller = insert_session(&st, "pub1", "shell", &old, "", "public");
        let scoped = Store::open().unwrap().scoped_to_session(&caller.id).unwrap();
        let err = chdir(&scoped, &Config::default(), &target.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap_err();
        assert!(!err.contains("secret"), "{err}");
        assert_eq!(st.get(&target.id).unwrap().dir, old.to_string_lossy());
    }

    #[test]
    fn chdir_gate_rejects_non_owner_leaving_restricted_dir() {
        if isolated("g5") {
            return;
        }
        let secret_dir = mk_dir("vault-secret");
        let pub_dir = mk_dir("open-dir");
        let st = Store::open().unwrap();
        st.group_create("vault", &secret_dir.to_string_lossy()).unwrap();
        st.group_set_visibility("vault", Visibility::Private).unwrap();
        let s = insert_session(&st, "g005", "shell", &secret_dir, "", "public");
        let caller = insert_session(&st, "cal5", "shell", &pub_dir, "", "public");
        let scoped = Store::open().unwrap().scoped_to_session(&caller.id).unwrap();
        let err = chdir(&scoped, &Config::default(), &s.id, &pub_dir.to_string_lossy(), ChdirOpts::default()).unwrap_err();
        assert!(!err.contains("vault"), "{err}");
        assert_eq!(st.get(&s.id).unwrap().dir, secret_dir.to_string_lossy());
    }

    #[test]
    fn chdir_gate_rejects_non_owner_entering_restricted_dir_or_ancestor() {
        if isolated("g6") {
            return;
        }
        let parent_dir = mk_dir("ws");
        let secret_dir = mk_dir("ws/vault-dir");
        let pub_dir = mk_dir("open-dir");
        let st = Store::open().unwrap();
        st.group_create("vault", &secret_dir.to_string_lossy()).unwrap();
        st.group_set_visibility("vault", Visibility::Private).unwrap();
        let s = insert_session(&st, "g006", "shell", &pub_dir, "", "public");
        let caller = insert_session(&st, "cal6", "shell", &pub_dir, "", "public");
        let scoped = Store::open().unwrap().scoped_to_session(&caller.id).unwrap();
        // Entering the restricted directory directly.
        let err1 = chdir(&scoped, &Config::default(), &s.id, &secret_dir.to_string_lossy(), ChdirOpts::default()).unwrap_err();
        assert!(!err1.contains("vault"), "{err1}");
        // Entering an ancestor of the restricted directory (`include_ancestors = true`).
        let err2 = chdir(&scoped, &Config::default(), &s.id, &parent_dir.to_string_lossy(), ChdirOpts::default()).unwrap_err();
        assert!(!err2.contains("vault"), "{err2}");
        assert_eq!(st.get(&s.id).unwrap().dir, pub_dir.to_string_lossy());
    }

    #[test]
    fn chdir_gate_rejects_non_owner_when_old_dir_gone_and_private_group_exists() {
        if isolated("g7") {
            return;
        }
        let gone = mk_dir("gone-dir");
        let pub_dir = mk_dir("open-dir");
        let st = Store::open().unwrap();
        st.group_create("vault", "").unwrap();
        st.group_set_visibility("vault", Visibility::Private).unwrap();
        let s = insert_session(&st, "g007", "shell", &gone, "", "public");
        let caller = insert_session(&st, "cal7", "shell", &pub_dir, "", "public");
        fs::remove_dir_all(&gone).unwrap();
        let scoped = Store::open().unwrap().scoped_to_session(&caller.id).unwrap();
        let err = chdir(&scoped, &Config::default(), &s.id, &pub_dir.to_string_lossy(), ChdirOpts::default()).unwrap_err();
        assert!(!err.contains("vault"), "{err}");
        assert_eq!(st.get(&s.id).unwrap().dir, gone.to_string_lossy());
    }

    #[test]
    fn chdir_gate_rejects_ref_required_assignee_and_reviewer() {
        if isolated("g8") {
            return;
        }
        let proj = mk_dir("proj");
        let new_d = mk_dir("other");
        let st = Store::open().unwrap();
        st.group_create("grp", &proj.to_string_lossy()).unwrap();
        let router = insert_session(&st, "rt08", "claude", &proj, "c-rt", "grp");
        let worker = insert_session(&st, "wk08", "claude", &proj, "c-wk", "grp");
        let reviewer = insert_session(&st, "rv08", "claude", &proj, "c-rv", "grp");
        st.group_set_router("grp", &router.id).unwrap();
        let t = st.task_add(&Task { n: 0, group: "grp".into(), title: "task".into(), ..Default::default() }).unwrap();
        st.reference(&router.id, t.n, 1, RefAction::Publish { worker: &worker.id, reviewer: &reviewer.id, content: "spec" })
            .unwrap();
        assert!(chdir(&st, &Config::default(), &worker.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_err());
        assert!(chdir(&st, &Config::default(), &reviewer.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_err());
        assert_eq!(st.get(&worker.id).unwrap().dir, proj.to_string_lossy());
        assert_eq!(st.get(&reviewer.id).unwrap().dir, proj.to_string_lossy());
    }

    #[test]
    fn chdir_gate_warns_unlocked_ref_group_member() {
        if isolated("g9") {
            return;
        }
        let proj = mk_dir("proj");
        let new_d = mk_dir("other");
        let st = Store::open().unwrap();
        st.group_create("grp", &proj.to_string_lossy()).unwrap();
        let router = insert_session(&st, "rt09", "claude", &proj, "c-rt", "grp");
        let worker = insert_session(&st, "wk09", "claude", &proj, "c-wk", "grp");
        let reviewer = insert_session(&st, "rv09", "claude", &proj, "c-rv", "grp");
        let bystander = insert_session(&st, "by09", "shell", &proj, "", "grp");
        st.group_set_router("grp", &router.id).unwrap();
        let t = st.task_add(&Task { n: 0, group: "grp".into(), title: "task".into(), ..Default::default() }).unwrap();
        st.reference(&router.id, t.n, 1, RefAction::Publish { worker: &worker.id, reviewer: &reviewer.id, content: "spec" })
            .unwrap();
        let res = chdir(&st, &Config::default(), &bystander.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!(res.dir, new_d.to_string_lossy());
        assert!(!res.notes.is_empty(), "expected warning note for unlocked ref group member");
    }

    #[test]
    fn chdir_gate_rejects_router_and_desk_sessions() {
        if isolated("g10") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        let scratch = mk_dir("desk-scratch");
        write_f(&paths::config_dir().join("config.toml"), &format!("[scratch]\ndir = \"{}\"\n", scratch.display()));
        let st = Store::open().unwrap();
        st.group_create("grp", &old.to_string_lossy()).unwrap();
        st.group_create("desk-grp", &scratch.to_string_lossy()).unwrap();
        let rt = insert_session(&st, "rt10", "claude", &old, "c1", "grp");
        let desk = insert_session(&st, "dk10", "claude", &scratch, "c2", "desk-grp");
        st.group_set_router("grp", &rt.id).unwrap();
        st.group_set_router("desk-grp", &desk.id).unwrap();
        assert_eq!(st.start_role(&rt).unwrap(), Some(crate::store::RouterRole::Project));
        assert_eq!(st.start_role(&desk).unwrap(), Some(crate::store::RouterRole::Desk));
        assert!(chdir(&st, &Config::default(), &rt.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_err());
        assert!(chdir(&st, &Config::default(), &desk.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_err());
    }

    #[test]
    fn chdir_gate_rejects_sandbox_outside_mounted_dirs_except_shell() {
        if isolated("g11") {
            return;
        }
        let ws = mk_dir("ws");
        let mounted = mk_dir("mounted");
        let outside = mk_dir("outside");
        let cfg = crate::config::parse(&format!(
            "[sandbox.box1]\nssh = \"u@h\"\nworkspace = \"{}\"\ndirs = [\"{}\"]\n\
             [accounts.claude]\ncaged = {{ sandbox = \"box1\" }}\n",
            ws.display(),
            mounted.display()
        ));
        let st = Store::open().unwrap();
        let cc = Session {
            id: "sb11".into(),
            title: "cc".into(),
            tool: "claude".into(),
            account: "caged".into(),
            dir: mounted.display().to_string(),
            conv: "c1".into(),
            created: 100,
            ..Default::default()
        };
        st.insert(&cc).unwrap();
        assert!(chdir(&st, &cfg, &cc.id, &outside.to_string_lossy(), ChdirOpts::default()).is_err());

        let sh = Session {
            id: "sh11".into(),
            title: "sh".into(),
            tool: "shell".into(),
            account: "box1".into(),
            dir: mounted.display().to_string(),
            created: 100,
            ..Default::default()
        };
        st.insert(&sh).unwrap();
        let res = chdir(&st, &cfg, &sh.id, &outside.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!(res.dir, outside.to_string_lossy());
    }

    #[test]
    fn chdir_gate_rejects_no_restart_on_running_session() {
        if isolated("g12") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        let st = Store::open().unwrap();
        let cfg = crate::config::parse("[tools.fake]\nkind = \"shell\"\ncmd = [\"/bin/sh\", \"-c\", \"sleep 15\"]\n");
        let s = insert_session(&st, "g012", "fake", &old, "", "team");
        start(&st, &cfg, &s.id).unwrap();
        let pid_before = location::live(&s.id).unwrap().unwrap().pane.pid;
        let err = chdir(
            &st,
            &cfg,
            &s.id,
            &new_d.to_string_lossy(),
            ChdirOpts { fresh: false, start: ChdirStart::Never },
        )
        .unwrap_err();
        assert!(err.contains("--no-restart"), "{err}");
        assert_eq!(location::live(&s.id).unwrap().unwrap().pane.pid, pid_before);
        assert_eq!(st.get(&s.id).unwrap().dir, old.to_string_lossy());
    }

    #[test]
    fn chdir_gate_rejects_self_chdir_while_running_including_owner_env() {
        if isolated("g13") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        let st = Store::open().unwrap();
        let cfg = crate::config::parse("[tools.fake]\nkind = \"shell\"\ncmd = [\"/bin/sh\", \"-c\", \"sleep 15\"]\n");
        let s = insert_session(&st, "g013", "fake", &old, "", "team");
        start(&st, &cfg, &s.id).unwrap();
        // Scoped session calling chdir on itself.
        let scoped = Store::open().unwrap().scoped_to_session(&s.id).unwrap();
        assert!(chdir(&scoped, &cfg, &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_err());
        // Owner store with ACA_SESSION_ID set to the same running session.
        // SAFETY: isolated single-threaded child process.
        unsafe { std::env::set_var("ACA_SESSION_ID", &s.id) };
        assert!(chdir(&st, &cfg, &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_err());
        unsafe { std::env::remove_var("ACA_SESSION_ID") };
        assert_eq!(st.get(&s.id).unwrap().dir, old.to_string_lossy());
    }

    #[test]
    fn chdir_gate_rewrites_session_relative_settings_from_old_dir() {
        if isolated("g14") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        let sf = old.join("mine.json");
        write_f(&sf, r#"{"model":"opus"}"#);
        let st = Store::open().unwrap();
        let mut s = insert_session(&st, "g014", "claude", &old, "c1", "team");
        s.args = vec!["--settings".into(), "mine.json".into(), "--settings=mine.json".into()];
        st.set_args(&s.id, &s.args).unwrap();
        let res = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!(res.dir, new_d.to_string_lossy());
        let saved = st.get(&s.id).unwrap();
        assert_eq!(
            saved.args,
            vec!["--settings", sf.to_str().unwrap(), &format!("--settings={}", sf.display())]
        );
    }

    #[test]
    fn chdir_gate_keeps_session_relative_settings_found_in_new_dir_with_note() {
        if isolated("g15") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        write_f(&new_d.join("only-new.json"), r#"{"model":"opus"}"#);
        let st = Store::open().unwrap();
        let s = insert_session(&st, "g015", "claude", &old, "c1", "team");
        st.set_args(&s.id, &["--settings".into(), "only-new.json".into()]).unwrap();
        let res = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!(st.get(&s.id).unwrap().args, vec!["--settings", "only-new.json"]);
        assert!(res.notes.iter().any(|n| n.contains("only-new.json")), "{:?}", res.notes);
    }

    #[test]
    fn chdir_gate_rejects_bad_missing_or_non_object_settings() {
        if isolated("g16") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        write_f(&new_d.join("arr.json"), "[1, 2]");
        write_f(&new_d.join("bad.json"), "{broken");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "g016", "claude", &old, "c1", "team");
        for args in [
            vec!["--settings".to_string()],
            vec!["--settings=".to_string()],
            vec!["--settings".to_string(), "absent.json".to_string()],
            vec!["--settings".to_string(), "arr.json".to_string()],
            vec!["--settings".to_string(), "bad.json".to_string()],
            vec!["--settings=[1]".to_string()],
        ] {
            st.set_args(&s.id, &args).unwrap();
            let err = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap_err();
            assert!(err.contains("--settings"), "args={args:?} err={err}");
            assert_eq!(st.get(&s.id).unwrap().dir, old.to_string_lossy());
        }
    }

    #[test]
    fn chdir_gate_validates_tool_and_account_relative_settings_without_rewriting() {
        if isolated("g17") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        write_f(&old.join("layer.json"), r#"{"x":1}"#);
        let cfg = crate::config::parse("[tools.claude]\nargs = [\"--settings\", \"layer.json\"]\n");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "g017", "claude", &old, "c1", "team");
        // Missing in new_dir -> rejected even though present in old_dir (tool/account args are never rewritten).
        let err = chdir(&st, &cfg, &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap_err();
        assert!(err.contains("--settings"), "{err}");
        // Present and valid in new_dir -> allowed without rewriting session args.
        write_f(&new_d.join("layer.json"), r#"{"x":2}"#);
        let res = chdir(&st, &cfg, &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert!(st.get(&s.id).unwrap().args.is_empty());
        assert!(res.notes.iter().any(|n| n.contains("layer.json")), "{:?}", res.notes);
    }

    #[test]
    fn chdir_gate_rejects_codex_cd_flags_pointing_to_old_dir() {
        if isolated("g18") {
            return;
        }
        let (old, new_d, third) = (mk_dir("old"), mk_dir("new"), mk_dir("third"));
        let st = Store::open().unwrap();
        let s = insert_session(&st, "g018", "codex", &old, "", "team");
        let old_s = old.to_string_lossy().into_owned();
        for bad in [
            vec!["-C".into(), old_s.clone()],
            vec![format!("-C{old_s}")],
            vec!["--cd".into(), old_s.clone()],
            vec![format!("--cd={old_s}")],
            vec!["-C".into(), ".".into()],
        ] {
            st.set_args(&s.id, &bad).unwrap();
            let err = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap_err();
            assert!(err.contains("-C") || err.contains("--cd"), "bad={bad:?} err={err}");
        }
        // Tool-layer `-C` pointing to old_dir is also rejected.
        st.set_args(&s.id, &[]).unwrap();
        let cfg = crate::config::parse(&format!("[tools.codex]\nargs = [\"--cd={old_s}\"]\n"));
        assert!(chdir(&st, &cfg, &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_err());
        // Unrelated directory `-C` is allowed.
        st.set_args(&s.id, &["-C".into(), third.to_string_lossy().into_owned()]).unwrap();
        assert!(chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_ok());
    }

    #[test]
    fn chdir_gate_warns_other_suspected_relative_path_args() {
        if isolated("g19") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        let st = Store::open().unwrap();
        let s = insert_session(&st, "g019", "claude", &old, "c1", "team");
        st.set_args(&s.id, &["--add-dir".into(), "./extra".into()]).unwrap();
        let res = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert!(res.notes.iter().any(|n| n.contains("./extra")), "{:?}", res.notes);
    }

    #[test]
    fn chdir_gate_rejects_unknown_agent_with_conversation_unless_fresh() {
        if isolated("g20") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        let st = Store::open().unwrap();
        let cfg = crate::config::parse("[tools.custom]\ncmd = [\"custom\"]\n");

        // Never spoken -> allowed even for Unknown agents.
        let pi_empty = insert_session(&st, "pi20", "pi", &old, "p-empty", "team");
        assert!(chdir(&st, &cfg, &pi_empty.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_ok());

        // With existing conversation -> rejected with --fresh hint.
        let pi_used = insert_session(&st, "pi21", "pi", &old, "p-used", "team");
        let pi_log = paths::home().join(".pi/agent/sessions/--old--/2026-12-28T00-00-00Z_p-used.jsonl");
        write_f(&pi_log, "{}\n");
        runtime::try_update(&pi_used.id, |r| {
            r.conv = "p-used".into();
            r.transcript = pi_log.display().to_string();
        })
        .unwrap();
        let err = chdir(&st, &cfg, &pi_used.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap_err();
        assert!(err.contains("--fresh"), "{err}");

        // Declared custom tool with transcript -> also rejected.
        let custom = insert_session(&st, "cu20", "custom", &old, "cu-1", "team");
        let clog = paths::home().join("custom.jsonl");
        write_f(&clog, "{}\n");
        runtime::try_update(&custom.id, |r| r.transcript = clog.display().to_string()).unwrap();
        let err = chdir(&st, &cfg, &custom.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap_err();
        assert!(err.contains("--fresh"), "{err}");
    }

    #[test]
    fn chdir_gate_rejects_claude_key_over_200_and_unwritable_dest_without_probe_leftover() {
        if isolated("g21") {
            return;
        }
        let old = mk_dir("old");
        let long_rel = format!("{}/{}/{}", "a".repeat(80), "b".repeat(80), "c".repeat(60));
        let long_dir = mk_dir(&long_rel);
        assert!(agent::claude_project_key(&long_dir.to_string_lossy()).len() > 200);
        let new_d = mk_dir("new-ro");
        let log = claude_log(&old, "c21", "{\"type\":\"user\"}\n");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "g021", "claude", &old, "c21", "team");
        runtime::try_update(&s.id, |r| {
            r.conv = "c21".into();
            r.transcript = log.display().to_string();
        })
        .unwrap();

        // Key > 200 rejected.
        assert!(chdir(&st, &Config::default(), &s.id, &long_dir.to_string_lossy(), ChdirOpts::default()).is_err());

        // Unwritable projects parent rejected, leaving zero probe files or newly created directories.
        let projects = paths::home().join(".claude/projects");
        let dst_folder = projects.join(agent::claude_project_key(&new_d.to_string_lossy()));
        fs::set_permissions(&projects, fs::Permissions::from_mode(0o555)).unwrap();
        let res = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default());
        fs::set_permissions(&projects, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(res.is_err());
        assert!(!dst_folder.exists());
        let probes: Vec<_> = fs::read_dir(&projects)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("probe"))
            .collect();
        assert!(probes.is_empty(), "{probes:?}");
    }

    #[test]
    fn chdir_gate_claude_clear_allowed_and_spoken_missing_file_rejected() {
        if isolated("g22") {
            return;
        }
        let (old, new_d) = (mk_dir("old"), mk_dir("new"));
        let st = Store::open().unwrap();

        // Spoken event but transcript missing -> rejected for all 5 spoken events.
        for (idx, ev) in SPOKEN_EVENTS.iter().enumerate() {
            let s = insert_session(&st, &format!("sp{idx}"), "claude", &old, "missing-conv", "team");
            runtime::try_update(&s.id, |r| {
                r.conv = "missing-conv".into();
                r.event = (*ev).into();
            })
            .unwrap();
            let before = (st.get(&s.id).unwrap(), snapshot_files(&s.id, &[]));
            assert!(chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_err(), "{ev}");
            assert_eq!((st.get(&s.id).unwrap(), snapshot_files(&s.id, &[])), before);
        }

        // After /clear (SessionStart, no transcript file yet) -> allowed with new-conversation note.
        let cleared = insert_session(&st, "clr22", "claude", &old, "c-after-clear", "team");
        runtime::try_update(&cleared.id, |r| {
            r.conv = "c-after-clear".into();
            r.event = "SessionStart".into();
        })
        .unwrap();
        let res = chdir(&st, &Config::default(), &cleared.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!((res.dir.as_str(), res.copied), (new_d.to_string_lossy().as_ref(), 0));
        assert!(!res.notes.is_empty());

        // How::Fresh (empty r.transcript) but conv_files_near finds the file -> treated as resumable and copied.
        let recovered = insert_session(&st, "rec22", "claude", &old, "c-near", "team");
        let _log = claude_log(&old, "c-near", "{\"type\":\"user\"}\n");
        runtime::try_update(&recovered.id, |r| {
            r.conv = "c-near".into();
            r.event = "Stop".into();
        })
        .unwrap();
        let res = chdir(&st, &Config::default(), &recovered.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!(res.copied, 1);
    }

    #[test]
    fn chdir_stopped_claude_copies_updates_former_dirs_transcript_and_emits_event() {
        if isolated("s1") {
            return;
        }
        let (old, new_d) = (mk_dir("old-s1"), mk_dir("new-s1"));
        let log = claude_log(&old, "c-s1", "{\"type\":\"user\",\"sessionId\":\"c-s1\"}\n");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "st01", "claude", &old, "c-s1", "team");
        runtime::try_update(&s.id, |r| {
            r.conv = "c-s1".into();
            r.transcript = log.display().to_string();
        })
        .unwrap();

        let res = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!((res.id.as_str(), res.dir.as_str(), res.from.as_str(), res.copied, res.restarted), ("st01", new_d.to_string_lossy().as_ref(), old.to_string_lossy().as_ref(), 1, false));
        let new_log = paths::home()
            .join(".claude/projects")
            .join(agent::claude_project_key(&new_d.to_string_lossy()))
            .join("c-s1.jsonl");
        assert!(log.is_file() && new_log.is_file());
        let r = runtime::load(&s.id);
        assert_eq!(r.former_dirs, vec![old.to_string_lossy().into_owned()]);
        assert_eq!(r.transcript, new_log.to_string_lossy());
        assert!(r.moves.is_empty());
        let events = fs::read_to_string(paths::events_log()).unwrap();
        let ev: Value = events.lines().rev().find_map(|l| serde_json::from_str::<Value>(l).ok().filter(|v| v["event"] == "session.redirected")).unwrap();
        assert_eq!((ev["session"].as_str(), ev["dir"].as_str(), ev["from"].as_str()), (Some("st01"), Some(new_d.to_string_lossy().as_ref()), Some(old.to_string_lossy().as_ref())));
    }

    #[test]
    fn chdir_stopped_rescues_deleted_old_dir_and_remains_resumable() {
        if isolated("s2") {
            return;
        }
        let (old, new_d) = (mk_dir("old-gone"), mk_dir("new-home"));
        let log = claude_log(&old, "c-orphan", "{\"type\":\"user\"}\n");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "st02", "claude", &old, "c-orphan", "team");
        runtime::try_update(&s.id, |r| {
            r.conv = "c-orphan".into();
            r.transcript = log.display().to_string();
        })
        .unwrap();
        fs::remove_dir_all(&old).unwrap();

        let res = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!(res.copied, 1);
        let updated = st.get(&s.id).unwrap();
        let r = runtime::load(&s.id);
        assert_eq!(how_to_resume(&Config::default(), &updated, &r).0, How::Resume("c-orphan".into()));
        assert_eq!(r.former_dirs, vec![old.to_string_lossy().into_owned()]);
    }

    #[test]
    fn chdir_stopped_codex_global_updates_dir_and_former_dirs_without_copying() {
        if isolated("s3") {
            return;
        }
        let (old, new_d) = (mk_dir("cx-old"), mk_dir("cx-new"));
        let st = Store::open().unwrap();
        let s = insert_session(&st, "st03", "codex", &old, "th-3", "team");
        runtime::try_update(&s.id, |r| r.conv = "th-3".into()).unwrap();
        let res = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!((res.copied, res.restarted), (0, false));
        assert_eq!(st.get(&s.id).unwrap().dir, new_d.to_string_lossy());
        assert_eq!(runtime::load(&s.id).former_dirs, vec![old.to_string_lossy().into_owned()]);
    }

    #[test]
    fn chdir_stopped_agy_and_shell_succeed_without_copying() {
        if isolated("s4") {
            return;
        }
        let (old, new_d) = (mk_dir("ag-old"), mk_dir("ag-new"));
        let st = Store::open().unwrap();
        for (id, tool, conv) in [("st4a", "agy", "ag-1"), ("st4s", "shell", "")] {
            let s = insert_session(&st, id, tool, &old, conv, "team");
            let res = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
            assert_eq!((res.dir.as_str(), res.copied, res.restarted), (new_d.to_string_lossy().as_ref(), 0, false));
        }
    }

    #[test]
    fn chdir_stopped_unspoken_fork_copies_fork_from_and_keeps_transcript_empty() {
        if isolated("s5") {
            return;
        }
        let (old, new_d) = (mk_dir("fk-old"), mk_dir("fk-new"));
        let _orig_log = claude_log(&old, "orig-5", "{\"type\":\"user\"}\n");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "st05", "claude", &old, "child-5", "team");
        runtime::try_update(&s.id, |r| r.fork_from = "orig-5".into()).unwrap();
        let res = chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!(res.copied, 1);
        let new_orig = paths::home()
            .join(".claude/projects")
            .join(agent::claude_project_key(&new_d.to_string_lossy()))
            .join("orig-5.jsonl");
        assert!(new_orig.is_file());
        let r = runtime::load(&s.id);
        assert!(r.transcript.is_empty());
        assert_eq!(how_to_resume(&Config::default(), &st.get(&s.id).unwrap(), &r).0, How::Fork("orig-5".into()));
    }

    #[test]
    fn chdir_stopped_preserves_title_group_and_schema_version_8() {
        if isolated("s6") {
            return;
        }
        let (old, new_d) = (mk_dir("pr-old"), mk_dir("pr-new"));
        let st = Store::open().unwrap();
        let s = insert_session(&st, "st06", "shell", &old, "", "work/app");
        st.set_title(&s.id, "kept-title", true).unwrap();
        chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        let got = st.get(&s.id).unwrap();
        assert_eq!((got.title.as_str(), got.title_locked, got.group.as_str()), ("kept-title", true, "work/app"));
        let db = rusqlite::Connection::open(paths::db()).unwrap();
        let ver: i64 = db.query_row("pragma user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(ver, 8);
    }

    #[test]
    fn chdir_stopped_concurrent_store_connections_serialize_cleanly() {
        if isolated("s7") {
            return;
        }
        let (d0, d1, d2) = (mk_dir("c-d0"), mk_dir("c-d1"), mk_dir("c-d2"));
        let st = Store::open().unwrap();
        let s = insert_session(&st, "st07", "shell", &d0, "", "team");
        let id1 = s.id.clone();
        let id2 = s.id.clone();
        let p1 = d1.to_string_lossy().into_owned();
        let p2 = d2.to_string_lossy().into_owned();
        let t1 = std::thread::spawn(move || {
            let s1 = Store::open().unwrap();
            s1.set_dir(&id1, &p1, &["--a".into()])
        });
        let t2 = std::thread::spawn(move || {
            let s2 = Store::open().unwrap();
            s2.set_dir(&id2, &p2, &["--b".into()])
        });
        t1.join().unwrap().unwrap();
        t2.join().unwrap().unwrap();
        let final_s = st.get(&s.id).unwrap();
        assert!(
            (final_s.dir == d1.to_string_lossy() && final_s.args == ["--a"])
                || (final_s.dir == d2.to_string_lossy() && final_s.args == ["--b"]),
            "{final_s:?}"
        );
    }

    #[test]
    fn chdir_stopped_same_project_key_copies_zero_files_and_updates_dir() {
        if isolated("s8") {
            return;
        }
        let (d1, d2) = (mk_dir("a.b"), mk_dir("a_b"));
        let log = claude_log(&d1, "c-same", "{\"type\":\"user\"}\n");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "st08", "claude", &d1, "c-same", "team");
        runtime::try_update(&s.id, |r| {
            r.conv = "c-same".into();
            r.transcript = log.display().to_string();
        })
        .unwrap();
        let res = chdir(&st, &Config::default(), &s.id, &d2.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!((res.dir.as_str(), res.copied), (d2.to_string_lossy().as_ref(), 0));
        assert_eq!(st.get(&s.id).unwrap().dir, d2.to_string_lossy());
    }

    #[test]
    fn chdir_stopped_archived_session_is_rejected() {
        if isolated("s9") {
            return;
        }
        let (old, new_d) = (mk_dir("ar-old"), mk_dir("ar-new"));
        let st = Store::open().unwrap();
        let s = insert_session(&st, "st09", "shell", &old, "", "team");
        st.set_archived(&s.id, 123).unwrap();
        assert!(chdir(&st, &Config::default(), &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).is_err());
    }

    fn fake_claude_cfg(tag: &str) -> (Config, PathBuf) {
        let marker = paths::home().join(format!("argv-{tag}.txt"));
        let script = paths::home().join(format!("agent-{tag}.sh"));
        write_f(
            &script,
            &format!(
                "#!/bin/sh\npwd > '{}.cwd'\nprintf '%s\\n' \"$@\" > '{}'\nexec sleep 20\n",
                marker.display(),
                marker.display()
            ),
        );
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = crate::config::parse(&format!(
            "[tools.fake]\nkind = \"claude\"\nprogram_status = false\ncmd = [\"/bin/sh\", \"{}\"]\n",
            script.display()
        ));
        (cfg, marker)
    }

    fn wait_marker(marker: &Path) -> (String, String) {
        for _ in 0..60 {
            if marker.is_file() && Path::new(&format!("{}.cwd", marker.display())).is_file() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let argv = fs::read_to_string(marker).unwrap();
        let cwd = fs::read_to_string(format!("{}.cwd", marker.display())).unwrap();
        (cwd.trim().to_string(), argv)
    }

    #[test]
    fn chdir_stopped_fresh_with_existing_file_always_start_resumes() {
        if isolated("s10") {
            return;
        }
        let (old, new_d) = (mk_dir("s10-old"), mk_dir("s10-new"));
        let _log = claude_log(&old, "c-empty-tr", "{\"type\":\"user\"}\n");
        let (cfg, marker) = fake_claude_cfg("s10");
        let st = Store::open().unwrap();
        // `r.transcript` is empty, so `how_to_resume` returns `How::Fresh` before chdir,
        // yet `projects/<old_key>/c-empty-tr.jsonl` exists on disk.
        let s = insert_session(&st, "st10", "fake", &old, "c-empty-tr", "team");
        let res = chdir(&st, &cfg, &s.id, &new_d.to_string_lossy(), ChdirOpts { fresh: false, start: ChdirStart::Always }).unwrap();
        assert_eq!((res.copied, res.restarted), (1, true));
        let (cwd, argv) = wait_marker(&marker);
        assert_eq!(cwd, new_d.to_string_lossy());
        assert!(argv.contains("--resume") && argv.contains("c-empty-tr") && !argv.contains("--session-id"), "{argv}");
        let new_log = paths::home()
            .join(".claude/projects")
            .join(agent::claude_project_key(&new_d.to_string_lossy()))
            .join("c-empty-tr.jsonl");
        assert_eq!(runtime::load(&s.id).transcript, new_log.to_string_lossy());
    }

    #[test]
    fn chdir_stopped_fresh_with_existing_file_no_restart_then_start_resumes() {
        if isolated("s11") {
            return;
        }
        let (old, new_d) = (mk_dir("s11-old"), mk_dir("s11-new"));
        let _log = claude_log(&old, "c-nr", "{\"type\":\"user\"}\n");
        let (cfg, marker) = fake_claude_cfg("s11");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "st11", "fake", &old, "c-nr", "team");
        let res = chdir(&st, &cfg, &s.id, &new_d.to_string_lossy(), ChdirOpts { fresh: false, start: ChdirStart::Never }).unwrap();
        assert_eq!((res.copied, res.restarted), (1, false));
        let msg = start(&st, &cfg, &s.id).unwrap();
        assert!(msg.contains("resuming") || msg.contains("继续"), "{msg}");
        let (cwd, argv) = wait_marker(&marker);
        assert_eq!(cwd, new_d.to_string_lossy());
        assert!(argv.contains("--resume") && argv.contains("c-nr") && !argv.contains("--session-id"), "{argv}");
    }

    #[test]
    fn chdir_stopped_fresh_with_existing_file_same_project_key_resumes() {
        if isolated("s12") {
            return;
        }
        let (old, new_d) = (mk_dir("k.same"), mk_dir("k_same"));
        let log = claude_log(&old, "c-same-key", "{\"type\":\"user\"}\n");
        let (cfg, marker) = fake_claude_cfg("s12");
        let st = Store::open().unwrap();
        // `r.transcript` empty + same Claude project key (`copied == 0`, `copied_path == None`).
        let s = insert_session(&st, "st12", "fake", &old, "c-same-key", "team");
        let res = chdir(&st, &cfg, &s.id, &new_d.to_string_lossy(), ChdirOpts { fresh: false, start: ChdirStart::Always }).unwrap();
        assert_eq!((res.copied, res.restarted), (0, true));
        assert_eq!(runtime::load(&s.id).transcript, log.to_string_lossy());
        let (cwd, argv) = wait_marker(&marker);
        assert_eq!(cwd, new_d.to_string_lossy());
        assert!(argv.contains("--resume") && argv.contains("c-same-key") && !argv.contains("--session-id"), "{argv}");
    }

    #[test]
    fn chdir_stopped_post_commit_state_failure_emits_event_and_recovery_hint() {
        if isolated("s13") {
            return;
        }
        let (old, new_d) = (mk_dir("s13-old"), mk_dir("s13-new"));
        let st = Store::open().unwrap();
        let s1 = insert_session(&st, "st13", "claude", &old, "c-13", "team");
        let s2 = insert_session(&st, "st14", "claude", &old, "c-14", "team");
        // Ensure run directory exists, then make it read-only so `runtime::try_update` fails after `set_dir`.
        runtime::try_update(&s1.id, |r| r.conv = "c-13".into()).unwrap();
        runtime::try_update(&s2.id, |r| r.conv = "c-14".into()).unwrap();
        let runs_dir = paths::run_file(&s1.id).parent().unwrap().to_path_buf();
        fs::set_permissions(&runs_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let tu = TranscriptUpdate {
            carry: "c-13".into(),
            target_path: new_d.join("c-13.jsonl"),
            attach_if_empty: true,
        };
        let err1 = finish_commit(&st, &s1.id, &s1.group, &old.to_string_lossy(), &new_d.to_string_lossy(), None, Some(&tu))
            .unwrap_err();
        let err2 = finish_commit(&st, &s2.id, &s2.group, &old.to_string_lossy(), &new_d.to_string_lossy(), Some("new-uuid"), None)
            .unwrap_err();

        fs::set_permissions(&runs_dir, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(err1.contains(&new_d.to_string_lossy().into_owned()) && err1.contains("aca start st13"), "{err1}");
        assert!(
            err2.contains(&new_d.to_string_lossy().into_owned())
                && err2.contains("aca restart st14 --fresh")
                && !err2.contains("aca start st14"),
            "{err2}"
        );
        let events = fs::read_to_string(paths::events_log()).unwrap();
        for sid in ["st13", "st14"] {
            assert!(
                events.lines().any(|l| serde_json::from_str::<Value>(l)
                    .ok()
                    .is_some_and(|v| v["event"] == "session.redirected" && v["session"] == sid)),
                "missing session.redirected for {sid}"
            );
        }
    }

    // ---- --fresh tests (chdir_fresh_) ----

    #[test]
    fn chdir_fresh_no_restart_clears_run_fields_and_sets_new_conv() {
        if isolated("f1") {
            return;
        }
        let (old, new_d) = (mk_dir("f1-old"), mk_dir("f1-new"));
        let log = claude_log(&old, "c-old", "{\"type\":\"user\"}\n");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "fr01", "claude", &old, "c-old", "team");
        runtime::try_update(&s.id, |r| {
            r.conv = "c-old".into();
            r.transcript = log.display().to_string();
            r.fork_from = "orig-fork".into();
            r.user_words = Some(runtime::UserWords {
                text: "hello".into(),
                chars: 5,
                via: "cli".into(),
                ts: 1,
                sent_to: vec![],
            });
        })
        .unwrap();
        let res = chdir(
            &st,
            &Config::default(),
            &s.id,
            &new_d.to_string_lossy(),
            ChdirOpts { fresh: true, start: ChdirStart::Never },
        )
        .unwrap();
        assert_eq!((res.copied, res.restarted), (0, false));
        let updated = st.get(&s.id).unwrap();
        assert_eq!(updated.dir, new_d.to_string_lossy());
        assert!(!updated.conv.is_empty() && updated.conv != "c-old");
        let r = runtime::load(&s.id);
        assert!(r.conv.is_empty() && r.transcript.is_empty() && r.fork_from.is_empty() && r.user_words.is_none());
        assert_eq!(how_to_resume(&Config::default(), &updated, &r), (How::Fresh, updated.conv.clone()));
        let new_log = paths::home()
            .join(".claude/projects")
            .join(agent::claude_project_key(&new_d.to_string_lossy()))
            .join("c-old.jsonl");
        assert!(!new_log.exists());
    }

    #[test]
    fn chdir_fresh_allows_unknown_agent_with_conversation() {
        if isolated("f2") {
            return;
        }
        let (old, new_d) = (mk_dir("f2-old"), mk_dir("f2-new"));
        let st = Store::open().unwrap();
        let s = insert_session(&st, "fr02", "pi", &old, "pi-old", "team");
        let pi_log = paths::home().join(".pi/agent/sessions/--old--/2026-12-28T00-00-00Z_pi-old.jsonl");
        write_f(&pi_log, "{}\n");
        runtime::try_update(&s.id, |r| {
            r.conv = "pi-old".into();
            r.transcript = pi_log.display().to_string();
        })
        .unwrap();
        let res = chdir(
            &st,
            &Config::default(),
            &s.id,
            &new_d.to_string_lossy(),
            ChdirOpts { fresh: true, start: ChdirStart::IfRunning },
        )
        .unwrap();
        assert_eq!((res.dir.as_str(), res.copied, res.restarted), (new_d.to_string_lossy().as_ref(), 0, false));
        assert_ne!(st.get(&s.id).unwrap().conv, "pi-old");
        let r = runtime::load(&s.id);
        assert!(r.conv.is_empty() && r.transcript.is_empty());
    }

    #[test]
    fn chdir_fresh_stage_run_clears_user_words_and_fork_from() {
        let mut r = Run {
            conv: "old-c".into(),
            transcript: "/old.jsonl".into(),
            fork_from: "orig-c".into(),
            user_words: Some(runtime::UserWords {
                text: "opening".into(),
                chars: 7,
                via: "cli".into(),
                ts: 42,
                sent_to: vec![],
            }),
            ..Default::default()
        };
        let s = Session { id: "fr03".into(), conv: "new-c".into(), ..Default::default() };
        let rendered = crate::launch::Rendered {
            launch: agent::Launch::default(),
            receipt: runtime::MountReceipt::default(),
            signature: String::new(),
            mail: vec![],
        };
        stage_run(&mut r, &s, &rendered, true, 3);
        assert!(r.conv.is_empty() && r.transcript.is_empty() && r.fork_from.is_empty() && r.user_words.is_none());
    }

    #[test]
    fn chdir_fresh_pre_start_snapshot_restores_fork_from_on_rollback() {
        let old = Run { conv: "c1".into(), fork_from: "orig-fork".into(), ..Default::default() };
        let mut staged = old.clone();
        reset_fresh_run(&mut staged);
        assert!(staged.fork_from.is_empty());
        let snap = runtime::PreStartSnapshot::capture(&old, &staged, Some(("c1".into(), "c2".into())));
        let mut current = staged.clone();
        snap.restore(&mut current);
        assert_eq!(current.fork_from, "orig-fork");
        assert_eq!(current.conv, "c1");
    }

    #[test]
    fn chdir_fresh_pre_start_snapshot_deserializes_legacy_without_fork_from() {
        let snap = runtime::PreStartSnapshot::default();
        let mut v = serde_json::to_value(&snap).unwrap();
        v.as_object_mut().unwrap().remove("fork_from");
        assert!(v.get("fork_from").is_none());
        let decoded: runtime::PreStartSnapshot = serde_json::from_value(v).unwrap();
        assert_eq!(decoded.fork_from, (String::new(), String::new()));
    }

    #[test]
    fn chdir_fresh_always_start_launches_fresh_conversation_in_new_dir() {
        if isolated("f6") {
            return;
        }
        let (old, new_d) = (mk_dir("f6-old"), mk_dir("f6-new"));
        let log = claude_log(&old, "c-old", "{\"type\":\"user\"}\n");
        let marker = paths::home().join("argv-f6.txt");
        let script = paths::home().join("agent-f6.sh");
        write_f(
            &script,
            &format!("#!/bin/sh\npwd > '{}.cwd'\nprintf '%s\\n' \"$@\" > '{}'\nexec sleep 20\n", marker.display(), marker.display()),
        );
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = crate::config::parse(&format!(
            "[tools.fake]\nkind = \"claude\"\nprogram_status = false\ncmd = [\"/bin/sh\", \"{}\"]\n",
            script.display()
        ));
        let st = Store::open().unwrap();
        let s = insert_session(&st, "fr06", "fake", &old, "c-old", "team");
        runtime::try_update(&s.id, |r| {
            r.conv = "c-old".into();
            r.transcript = log.display().to_string();
            r.fork_from = "orig-f6".into();
        })
        .unwrap();
        let res = chdir(
            &st,
            &cfg,
            &s.id,
            &new_d.to_string_lossy(),
            ChdirOpts { fresh: true, start: ChdirStart::Always },
        )
        .unwrap();
        assert_eq!((res.copied, res.restarted), (0, true));
        for _ in 0..40 {
            if marker.is_file() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let argv = fs::read_to_string(&marker).unwrap();
        let cwd = fs::read_to_string(format!("{}.cwd", marker.display())).unwrap();
        assert_eq!(cwd.trim(), new_d.to_string_lossy());
        assert!(argv.contains("--session-id") && !argv.contains("--resume") && !argv.contains("c-old"), "{argv}");
        assert!(runtime::load(&s.id).fork_from.is_empty());
    }

    #[test]
    fn chdir_fresh_ignores_missing_transcript_and_long_key() {
        if isolated("f7") {
            return;
        }
        let old = mk_dir("f7-old");
        let long_rel = format!("{}/{}/{}", "a".repeat(80), "b".repeat(80), "c".repeat(60));
        let long_dir = mk_dir(&long_rel);
        let st = Store::open().unwrap();
        let s = insert_session(&st, "fr07", "claude", &old, "c-gone", "team");
        runtime::try_update(&s.id, |r| {
            r.conv = "c-gone".into();
            r.event = "Stop".into();
        })
        .unwrap();
        let res = chdir(
            &st,
            &Config::default(),
            &s.id,
            &long_dir.to_string_lossy(),
            ChdirOpts { fresh: true, start: ChdirStart::Never },
        )
        .unwrap();
        assert_eq!((res.dir.as_str(), res.copied), (long_dir.to_string_lossy().as_ref(), 0));
    }

    #[test]
    fn chdir_fresh_stopped_launch_failure_then_start_uses_fresh_conv() {
        if isolated("f8") {
            return;
        }
        let (old, new_d) = (mk_dir("f8-old"), mk_dir("f8-new"));
        let log = claude_log(&old, "c-old-f8", "{\"type\":\"user\"}\n");
        let cfg_broken = crate::config::parse(
            "[tools.fake]\nkind = \"claude\"\nprogram_status = false\ncmd = [\"aca-missing-tool-f8\"]\n",
        );
        let (cfg_ok, marker) = fake_claude_cfg("f8");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "fr08", "fake", &old, "c-old-f8", "team");
        runtime::try_update(&s.id, |r| {
            r.conv = "c-old-f8".into();
            r.transcript = log.display().to_string();
            r.fork_from = "orig-f8".into();
        })
        .unwrap();

        let err = chdir(
            &st,
            &cfg_broken,
            &s.id,
            &new_d.to_string_lossy(),
            ChdirOpts { fresh: true, start: ChdirStart::Always },
        )
        .unwrap_err();
        assert!(err.contains(&new_d.to_string_lossy().into_owned()) && err.contains("aca start fr08"), "{err}");

        let after_fail = st.get(&s.id).unwrap();
        assert_eq!(after_fail.dir, new_d.to_string_lossy());
        assert!(!after_fail.conv.is_empty() && after_fail.conv != "c-old-f8");
        let r = runtime::load(&s.id);
        assert!(r.conv.is_empty() && r.transcript.is_empty() && r.fork_from.is_empty());

        let msg = start(&st, &cfg_ok, &s.id).unwrap();
        assert!(msg.contains("new conversation") || msg.contains("新对话"), "{msg}");
        let (cwd, argv) = wait_marker(&marker);
        assert_eq!(cwd, new_d.to_string_lossy());
        assert!(
            argv.contains("--session-id")
                && argv.contains(&after_fail.conv)
                && !argv.contains("--resume")
                && !argv.contains("c-old-f8"),
            "{argv}"
        );
    }

    #[test]
    fn chdir_fresh_live_launch_failure_then_start_uses_fresh_conv() {
        if isolated("f9") {
            return;
        }
        let (old, new_d) = (mk_dir("f9-old"), mk_dir("f9-new"));
        let log = claude_log(&old, "c-old-f9", "{\"type\":\"user\"}\n");
        let (cfg_ok, marker) = fake_claude_cfg("f9");
        let cfg_broken = crate::config::parse(
            "[tools.fake]\nkind = \"claude\"\nprogram_status = false\ncmd = [\"aca-missing-tool-f9\"]\n",
        );
        let st = Store::open().unwrap();
        let s = insert_session(&st, "fr09", "fake", &old, "c-old-f9", "team");
        runtime::try_update(&s.id, |r| {
            r.conv = "c-old-f9".into();
            r.transcript = log.display().to_string();
        })
        .unwrap();
        start(&st, &cfg_ok, &s.id).unwrap();
        let _ = wait_marker(&marker);
        let _ = fs::remove_file(&marker);
        let _ = fs::remove_file(format!("{}.cwd", marker.display()));

        let err = chdir(
            &st,
            &cfg_broken,
            &s.id,
            &new_d.to_string_lossy(),
            ChdirOpts { fresh: true, start: ChdirStart::IfRunning },
        )
        .unwrap_err();
        assert!(err.contains(&new_d.to_string_lossy().into_owned()) && err.contains("aca start fr09"), "{err}");

        let after_fail = st.get(&s.id).unwrap();
        assert_eq!(after_fail.dir, new_d.to_string_lossy());
        assert!(!after_fail.conv.is_empty() && after_fail.conv != "c-old-f9");
        let r = runtime::load(&s.id);
        assert!(r.conv.is_empty() && r.transcript.is_empty() && r.fork_from.is_empty());

        let msg = start(&st, &cfg_ok, &s.id).unwrap();
        assert!(msg.contains("new conversation") || msg.contains("新对话"), "{msg}");
        let (cwd, argv) = wait_marker(&marker);
        assert_eq!(cwd, new_d.to_string_lossy());
        assert!(
            argv.contains("--session-id")
                && argv.contains(&after_fail.conv)
                && !argv.contains("--resume")
                && !argv.contains("c-old-f9"),
            "{argv}"
        );
    }

    // ---- halt & waiting-runner tests (chdir_halt_) ----

    #[test]
    fn chdir_halt_plan_selects_pause_when_old_exists_and_halt_when_gone() {
        use backend::Kind;
        for kind in [Kind::Tmux, Kind::Rex, Kind::Tern] {
            assert_eq!(plan_halt(kind, true), HaltPlan::PauseOrHaltKeepPane, "{kind:?} old exists");
        }
        assert_eq!(plan_halt(Kind::Tmux, false), HaltPlan::HaltAndReleaseNative { release_native: false });
        assert_eq!(plan_halt(Kind::Rex, false), HaltPlan::HaltAndReleaseNative { release_native: true });
        assert_eq!(plan_halt(Kind::Tern, false), HaltPlan::HaltAndReleaseNative { release_native: true });
    }

    #[test]
    fn chdir_halt_rollback_old_dir_gone_records_stop() {
        if isolated("h2") {
            return;
        }
        let old = mk_dir("h2-gone");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "hl02", "shell", &old, "", "team");
        fs::remove_dir_all(&old).unwrap();
        let pane = Pane { id: s.id.clone(), sid: "$1".into(), pane: "%1".into(), agent: true, ..Default::default() };
        let msg = rollback_after_halt(&st, &Config::default(), &s, backend::Kind::Tmux, &pane, false, false, "copy failed");
        assert!(msg.contains("copy failed"), "{msg}");
        let r = runtime::load(&s.id);
        assert_eq!(r.status, "ended");
        assert!(r.stopped_at > 0);
        assert_eq!(st.get(&s.id).unwrap().dir, old.to_string_lossy());
    }

    #[test]
    fn chdir_halt_rollback_paused_runner_mentions_120s_and_aca_start() {
        let msg = format_paused_rollback_error("ab12", "copy failed", "spawn failed");
        assert!(msg.contains("120") && msg.contains("aca start ab12"), "{msg}");
    }

    #[test]
    fn chdir_halt_waiting_runner_is_reclaimed_by_next_start() {
        if isolated("h4") {
            return;
        }
        use std::sync::atomic::{AtomicBool, Ordering};
        use crate::backend::{Spawn, again};

        static LEFT: AtomicBool = AtomicBool::new(false);
        fn marks() -> Vec<(String, runtime::BackendState)> {
            vec![]
        }
        fn left(_: &str) -> bool {
            LEFT.load(Ordering::SeqCst)
        }
        fn leave(_: &str, _: &Spawn) -> Res<()> {
            LEFT.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn take(_: &str) {
            LEFT.store(false, Ordering::SeqCst);
        }
        fn wait_up(_: &str, _: &str, _: &Spawn) -> Res<()> {
            Ok(())
        }
        fn alive(_: u32) -> bool {
            true
        }
        fn knows(_: &str, _: u32) -> bool {
            true
        }
        static SEAT: again::Seat = again::Seat { kind: "rex", marks, left, leave, take, wait_up, alive, knows };

        LEFT.store(false, Ordering::SeqCst);
        let id = "hl04";
        let pane = "block:42";
        let runner_pid = std::process::id();
        runtime::try_update(id, |r| {
            r.backend = Some(runtime::BackendState {
                kind: "rex".into(),
                pane: pane.into(),
                runner_pid: Some(runner_pid),
                agent_pid: None,
                server: None,
            });
        })
        .unwrap();
        again::write(&SEAT, id, &again::Hold { until: paths::now() + again::WAIT_AT_MOST, paused: false, runner: runner_pid }).unwrap();

        let waiter = std::thread::spawn(move || again::wait_here(&SEAT, id, pane, runner_pid));
        let mut saw_waiting = false;
        for _ in 0..40 {
            if again::waiting(&SEAT, id, pane) == Some(runner_pid) {
                saw_waiting = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(saw_waiting, "runner should enter paused waiting state");
        // While paused, runner_pid is cleared so location::View sees it as stopped/reusable.
        assert_eq!(runtime::load(id).backend.unwrap().runner_pid, None);

        // Next `aca start` hands a new Spawn command to the waiting runner.
        let spawn = Spawn { dir: "/tmp", env: &[], argv: &[] };
        again::resume(&SEAT, id, pane, &spawn).unwrap();
        assert!(waiter.join().unwrap(), "waiting runner must resume with new command");
        // Runner reclaimed the pane and dropped the hold file.
        assert_eq!(runtime::load(id).backend.unwrap().runner_pid, Some(runner_pid));
        assert!(again::held(&SEAT, id).is_none());
    }

    #[test]
    fn chdir_halt_rollback_paused_runner_records_stop_and_keeps_hold_file() {
        if isolated("h5") {
            return;
        }
        use crate::backend::{Spawn, again};

        fn marks() -> Vec<(String, runtime::BackendState)> {
            vec![]
        }
        fn left(_: &str) -> bool {
            false
        }
        fn leave(_: &str, _: &Spawn) -> Res<()> {
            Ok(())
        }
        fn take(_: &str) {}
        fn wait_up(_: &str, _: &str, _: &Spawn) -> Res<()> {
            Ok(())
        }
        fn alive(_: u32) -> bool {
            true
        }
        fn knows(_: &str, _: u32) -> bool {
            true
        }
        static SEAT: again::Seat = again::Seat { kind: "rex", marks, left, leave, take, wait_up, alive, knows };

        let old = mk_dir("h5-old");
        let cfg_broken = crate::config::parse(
            "[tools.fake]\nkind = \"claude\"\nprogram_status = false\ncmd = [\"/nonexistent/aca-broken-h5\"]\n",
        );
        let st = Store::open().unwrap();
        let s = insert_session(&st, "hl05", "fake", &old, "c-h5", "team");
        let pane = Pane { id: s.id.clone(), sid: "$1".into(), pane: "%1".into(), agent: true, ..Default::default() };
        again::write(
            &SEAT,
            &s.id,
            &again::Hold { until: paths::now() + again::WAIT_AT_MOST, paused: true, runner: std::process::id() },
        )
        .unwrap();

        let msg_paused =
            rollback_after_halt(&st, &cfg_broken, &s, backend::Kind::Tmux, &pane, true, true, "copy failed");
        assert!(msg_paused.contains("copy failed") && msg_paused.contains("120") && msg_paused.contains("aca start hl05"), "{msg_paused}");
        let r = runtime::load(&s.id);
        assert_eq!(r.status, "ended");
        assert!(r.stopped_at > 0);
        assert_eq!(st.get(&s.id).unwrap().dir, old.to_string_lossy());
        assert!(again::held(&SEAT, &s.id).is_some(), "paused runner hold file must remain intact");

        let msg_unpaused =
            rollback_after_halt(&st, &cfg_broken, &s, backend::Kind::Tmux, &pane, true, false, "copy failed");
        assert!(msg_unpaused.contains("copy failed") && !msg_unpaused.contains("120"), "{msg_unpaused}");
    }

    #[test]
    fn chdir_halt_live_fresh_with_existing_file_resumes() {
        if isolated("h6") {
            return;
        }
        let (old, new_d) = (mk_dir("h6-old"), mk_dir("h6-new"));
        let (cfg, marker) = fake_claude_cfg("h6");
        let st = Store::open().unwrap();
        let s = insert_session(&st, "hl06", "fake", &old, "c-live-near", "team");
        // Start running with empty `r.transcript`, then create the conversation file on disk
        // (simulating Claude writing `<conv>.jsonl` without a hook updating `r.transcript`).
        start(&st, &cfg, &s.id).unwrap();
        let _ = wait_marker(&marker);
        let _ = fs::remove_file(&marker);
        let _ = fs::remove_file(format!("{}.cwd", marker.display()));
        let _log = claude_log(&old, "c-live-near", "{\"type\":\"user\"}\n");
        assert!(runtime::load(&s.id).transcript.is_empty());

        let res = chdir(&st, &cfg, &s.id, &new_d.to_string_lossy(), ChdirOpts::default()).unwrap();
        assert_eq!((res.copied, res.restarted), (1, true));
        let (cwd, argv) = wait_marker(&marker);
        assert_eq!(cwd, new_d.to_string_lossy());
        assert!(argv.contains("--resume") && argv.contains("c-live-near") && !argv.contains("--session-id"), "{argv}");
        let new_log = paths::home()
            .join(".claude/projects")
            .join(agent::claude_project_key(&new_d.to_string_lossy()))
            .join("c-live-near.jsonl");
        assert_eq!(runtime::load(&s.id).transcript, new_log.to_string_lossy());
    }
}
