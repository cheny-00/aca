//! `aca statusline`: Claude's status bar; one process records the quota (see limits) and draws two lines.
//!
//! It runs once per message in every session (and every few seconds with refreshInterval set), which adds up across dozens of
//! sessions, so no bash / jq, and as few git runs as possible:
//! - the branch reads the HEAD file directly every time, no git, no cache: right on the next refresh after a branch switch, and
//!   never another directory's
//! - files changed, lines, ahead / behind need git (two gits cost 100+ ms of CPU in a big repo), cached per working-tree root:
//!   sessions open in the same working tree, at whatever directory level, share one copy. While this session is talking (its
//!   conversation record just changed) the cache lasts 5 s; idle, it's only the timer calling, so it's relaxed to 60 s:
//!   if a session nearby is working, what it reads was still computed there within 5 s. When HEAD or index changes (commit,
//!   stage, branch switch) it recomputes at once without waiting for expiry.
//!   Measured 2026-10-14: 35 sessions (28 idle) spent 15% of a core on these two gits alone; ones idle for 20 hours were still
//!   recomputing every 10 s
//! - the Python version is read from .venv/pyvenv.cfg; the node version is remembered by the node binary's path and mtime, and
//!   asked again only when those change
//!
//! The quota segment shows the latest figures across all of this account's sessions, not what this session holds itself (an
//! idle session holds old numbers).
//! An idle session nobody is attached to isn't recomputed and prints exactly what it drew last time (see `still`): otherwise
//! they all redraw along with other sessions, and auto-stop never sees them go idle.
//! Whatever goes wrong only drops a segment: if the status line command errors, Claude Code draws the whole bar empty.
//! The theme is Catppuccin Latte; icons need a Nerd Font.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::usage::{Quota, Win};

type Rgb = (u8, u8, u8);
const MAUVE: Rgb = (136, 57, 239);
const RED: Rgb = (210, 15, 57);
const PEACH: Rgb = (254, 100, 11);
const YELLOW: Rgb = (223, 142, 29);
const GREEN: Rgb = (64, 160, 43);
const TEAL: Rgb = (23, 146, 153);
const LAVENDER: Rgb = (114, 135, 253);
const SUBTEXT: Rgb = (92, 95, 119);
const OVERLAY: Rgb = (156, 160, 176);

const I_MODEL: char = '\u{F0626}';
const I_GIT: char = '\u{E725}';
const I_STAGED: char = '\u{F0417}';
const I_MODIFIED: char = '\u{F06FF}';
const I_UNTRACKED: char = '\u{F02D7}';
const I_DIR: char = '\u{F024B}';
const I_PY: char = '\u{F0320}';
const I_NODE: char = '\u{F0399}';

/// How often git numbers are recomputed (seconds): while this session is talking
const GIT_TTL: u64 = 5;
/// While this session is idle (what other sessions computed is still used, see `git_ttl`)
const GIT_IDLE_TTL: u64 = 60;
/// Conversation record unchanged this long = idle. A few beats longer than refreshInterval (10 s): right after a turn, wrap-up
/// changes like formatting still make it in
const ACTIVE: u64 = 30;

/// Working-tree numbers: how many files are staged, modified but unstaged, untracked; lines added / removed in unstaged changes;
/// commits ahead of / behind upstream
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Counts {
    staged: u32,
    modified: u32,
    untracked: u32,
    added: u64,
    removed: u64,
    ahead: u32,
    behind: u32,
}

/// What's looked up before drawing: the drawing step doesn't touch the disk
#[derive(Default)]
struct Facts {
    /// Not in a repo = None, no git segment
    branch: Option<String>,
    git: Counts,
    /// (name, version)
    venv: Option<(String, String)>,
    node: Option<String>,
    quota: Option<Quota>,
    home: String,
    now: i64,
}

pub fn run() -> i32 {
    let mut payload = vec![];
    let _ = std::io::stdin().read_to_end(&mut payload);
    let now = crate::limits::now();
    let limits = crate::limits::dir();
    if let Some(d) = &limits {
        crate::limits::record(&payload, d, now);
    }
    let v: Value = serde_json::from_slice(&payload).unwrap_or(Value::Null);
    let path = |p: &str| v.pointer(p).and_then(Value::as_str).filter(|x| !x.is_empty()).map(PathBuf::from);
    let (dir, project) = (path("/workspace/current_dir"), path("/workspace/project_dir"));
    let home = std::env::var("HOME").unwrap_or_default();
    let cache = std::env::temp_dir().join("aca-statusline");
    let transcript = path("/transcript_path");
    // Idle and nobody watching: print exactly what was drawn last time (see `still`)
    let last = v.pointer("/session_id").and_then(Value::as_str).filter(|id| plain(id)).map(|id| cache.join(format!("last-{id}")));
    if let Some(last) = &last
        && still(transcript.as_deref().and_then(idle_secs), watched)
        && let Ok(text) = std::fs::read_to_string(last)
    {
        let _ = std::io::stdout().write_all(text.as_bytes());
        return 0;
    }
    let found = dir.as_deref().and_then(repo);
    let branch = found.as_ref().and_then(|(_, head)| branch(head));
    let git = match (&found, &branch) {
        (Some((root, head)), Some(_)) => {
            let ttl = git_ttl(transcript.as_deref().and_then(idle_secs));
            cached(&cache, "git", &root.to_string_lossy(), &stamp(head), ttl, || count(root))
        }
        _ => Counts::default(),
    };
    let quota = limits.and_then(|d| {
        let srcs = crate::usage::sources(&crate::agent::accounts(&aca_core::config::load()), &home);
        crate::limits::quota_for(&d, &srcs, transcript.as_deref(), now)
    });
    let active = std::env::var_os("VIRTUAL_ENV").filter(|x| !x.is_empty()).map(PathBuf::from);
    let facts = Facts {
        branch,
        git,
        venv: venv(active, std::env::var("CONDA_DEFAULT_ENV").ok(), dir.as_deref(), project.as_deref()),
        node: dir
            .as_deref()
            .filter(|d| ["package.json", "package-lock.json", "yarn.lock"].iter().any(|f| d.join(f).is_file()))
            .and_then(|_| node(&cache)),
        quota,
        home,
        now,
    };
    let out = render(&v, &facts);
    if let Some(last) = &last {
        let _ = crate::paths::write_atomic(last, &out);
    }
    // Claude Code closes the pipe when it can't wait: a failed write isn't an error
    let _ = std::io::stdout().write_all(out.as_bytes());
    0
}

/// Print exactly what was drawn last time, without recomputing: the conversation record hasn't changed for ACTIVE seconds
/// (idle) and nobody is watching (`watched`).
/// Some parts of the status bar change even while idle: the total duration ticks by the minute, the quota follows other
/// sessions on the same account, git numbers follow other sessions in the same directory. Any change makes Claude redraw,
/// the screen gets output, and auto-stop (`[idle] stop_after`) keeps seeing it as not idle; dozens of idle sessions redraw
/// along with it too, wasting power.
/// Printed unchanged, Claude doesn't redraw. When someone attaches to watch, the next refresh (within refreshInterval's 10 s)
/// is fresh; a talking session recomputes every time as usual
fn still(idle: Option<u64>, watched: impl FnOnce() -> bool) -> bool {
    idle.is_some_and(|s| s >= ACTIVE) && !watched()
}

/// Whether anyone is watching this session: its tmux session has a client attached (an aca popup open over it counts too).
/// Not in tmux, or unable to ask: treated as watched, drawn as usual
fn watched() -> bool {
    let b = aca_core::backend::get();
    let Some(pane) = b.self_pane() else { return true };
    !b.pane(&pane).is_ok_and(|p| p.seen.attached == 0)
}

/// The session id goes into a file name: only letters, digits and - are accepted
fn plain(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A run of colored text; `attr` is the attributes before the color (`1;` bold, `2;` dim, `3;` italic)
fn paint(c: Rgb, attr: &str, text: impl std::fmt::Display) -> String {
    format!("\x1b[{attr}38;2;{};{};{}m{text}\x1b[0m", c.0, c.1, c.2)
}

/// Which color for what percent used: the same scale for context and quota
fn level(pct: f64) -> Rgb {
    if pct >= 85.0 {
        RED
    } else if pct >= 60.0 {
        YELLOW
    } else {
        GREEN
    }
}

/// Line one: context │ model │ git │ directory; line two: quota │ cost and duration │ Python │ node. Missing segments aren't
/// drawn; a line with nothing in it takes no space
fn render(v: &Value, f: &Facts) -> String {
    let s = |p: &str| v.pointer(p).and_then(Value::as_str).filter(|x| !x.is_empty());
    let n = |p: &str| v.pointer(p).and_then(Value::as_f64);
    let mut l1: Vec<String> = vec![];
    // Since Claude Code 2.1.336 the percentage is of the auto-compact window (about 400K on 1M models), not of the full
    // window, so the token count goes next to it: the percentage says how close compaction is, the count what's really used
    if let Some(used) = n("/context_window/used_percentage") {
        const W: usize = 15;
        let u = used.max(0.0) as usize;
        let filled = (u * W / 100).min(W);
        let bar = format!("{}{}", "━".repeat(filled), "╌".repeat(W - filled));
        let mut seg = format!("{} {}", paint(level(u as f64), "", bar), paint(SUBTEXT, "", format!("{u}%")));
        if let Some(t) = n("/context_window/total_input_tokens").filter(|t| *t > 0.0) {
            seg.push_str(&paint(SUBTEXT, "2;", format!(" · {}", tokens(t as u64))));
        }
        l1.push(seg);
    }
    if let Some(m) = s("/model/display_name") {
        l1.push(paint(MAUVE, "1;", format!("{I_MODEL} {m}")));
    }
    if let Some(b) = &f.branch {
        l1.push(git(b, &f.git));
    }
    if let Some(d) = s("/workspace/current_dir") {
        l1.push(paint(LAVENDER, "", format!("{I_DIR} {}", place(d, s("/workspace/project_dir"), &f.home))));
    }
    let mut l2: Vec<String> = vec![];
    if let Some(q) = f.quota.as_ref().and_then(|q| quota(q, f.now)) {
        l2.push(q);
    }
    let cost = n("/cost/total_cost_usd").unwrap_or(0.0);
    if cost != 0.0 {
        let took = span(n("/cost/total_duration_ms").unwrap_or(0.0).max(0.0) as u64 / 1000);
        l2.push(format!("{}{}", paint(SUBTEXT, "", format!("${cost:.2} ")), paint(SUBTEXT, "2;", took)));
    }
    if let Some((name, ver)) = &f.venv {
        let ver = if ver.is_empty() { String::new() } else { paint(YELLOW, "2;", format!("({ver})")) };
        l2.push(format!("{}{ver}", paint(YELLOW, "", format!("{I_PY} {name}"))));
    }
    if let Some(ver) = &f.node {
        l2.push(paint(GREEN, "", format!("{I_NODE} {ver}")));
    }
    let sep = format!(" {} ", paint(OVERLAY, "", "│"));
    [l1, l2].iter().filter(|l| !l.is_empty()).map(|l| l.join(&sep)).collect::<Vec<_>>().join("\n")
}

/// A token count the way the context segment shows it: 850, 46k, 131k, 1.2M
fn tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        // 999_500 and up would round to "1000k"
        1000..=999_499 => format!("{}k", (n + 500) / 1000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// The sample shown on the settings page: made-up numbers, drawn the same way as the real thing
pub fn sample(who: &str) -> String {
    let v = serde_json::json!({
        "context_window": {"used_percentage": 42, "total_input_tokens": 168_000},
        "model": {"display_name": "Opus"},
        "workspace": {"current_dir": "/home/me/app", "project_dir": "/home/me/app"},
        "cost": {"total_cost_usd": 1.2, "total_duration_ms": 754_000},
    });
    let wins = [("5h", 23.0, 7200), ("7d", 41.0, 259_200)];
    let quota = Quota {
        agent: crate::agent::Agent::Claude,
        who: who.to_string(),
        plan: String::new(),
        wins: wins.into_iter().map(|(label, used, resets)| Win { label: label.into(), used, resets: Some(resets) }).collect(),
        updated: 0,
        note: String::new(),
    };
    let git = Counts { modified: 2, added: 12, removed: 3, ..Default::default() };
    render(&v, &Facts { branch: Some("main".into()), git, quota: Some(quota), home: "/home/me".into(), ..Default::default() })
}

fn git(branch: &str, c: &Counts) -> String {
    let mut out = paint(TEAL, "3;", format!("{I_GIT} {branch}"));
    let mut add = |on: bool, text: String| {
        if on {
            out.push(' ');
            out.push_str(&text);
        }
    };
    add(c.staged > 0, paint(GREEN, "", format!("{I_STAGED} {}", c.staged)));
    add(c.modified > 0, paint(PEACH, "", format!("{I_MODIFIED} {}", c.modified)));
    add(c.untracked > 0, paint(OVERLAY, "", format!("{I_UNTRACKED} {}", c.untracked)));
    add(
        c.added > 0 || c.removed > 0,
        format!("{}{}", paint(GREEN, "", format!("+{}", c.added)), paint(RED, "", format!("-{}", c.removed))),
    );
    add(c.ahead > 0, paint(GREEN, "", format!("⇡{}", c.ahead)));
    add(c.behind > 0, paint(RED, "", format!("⇣{}", c.behind)));
    out
}

/// How the directory is written: project name plus the path inside the project; outside a project in full, home as ~
fn place(dir: &str, project: Option<&str>, home: &str) -> String {
    let under = |base: &str| dir.strip_prefix(base).filter(|rest| !base.is_empty() && (rest.is_empty() || rest.starts_with('/')));
    if let Some(p) = project.map(|p| p.trim_end_matches('/'))
        && let Some(rel) = under(p)
    {
        return format!("{}{rel}", p.rsplit('/').next().unwrap_or(p));
    }
    under(home.trim_end_matches('/')).map_or_else(|| dir.to_string(), |rest| format!("~{rest}"))
}

/// The account name and its windows not yet past their reset time (numbers past the reset are the previous window's, left out),
/// a dot between windows; one at 80% or more also shows the time until reset
fn quota(q: &Quota, now: i64) -> Option<String> {
    let live: Vec<&Win> = q.wins.iter().filter(|w| w.resets.is_none_or(|r| r > now)).collect();
    if live.is_empty() {
        return None;
    }
    let mut out = paint(SUBTEXT, "", &q.who);
    for (i, w) in live.into_iter().enumerate() {
        if i > 0 {
            out.push_str(&paint(OVERLAY, "", " ·"));
        }
        out.push_str(&format!(" {} {}", paint(OVERLAY, "", &w.label), paint(level(w.used), "", format!("{:.0}%", w.used))));
        if w.used >= 80.0
            && let Some(r) = w.resets
        {
            out.push_str(&paint(OVERLAY, "", format!(" {}", left(r - now))));
        }
    }
    Some(out)
}

/// A length of time, only the two largest units: 3d4h / 2h10m / 4m5s / 45s
fn span(secs: u64) -> String {
    match (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60, secs % 60) {
        (0, 0, 0, s) => format!("{s}s"),
        (0, 0, m, s) => format!("{m}m{s}s"),
        (0, h, m, _) => format!("{h}h{m}m"),
        (d, h, _, _) => format!("{d}d{h}h"),
    }
}

/// Time until reset: as above, but under an hour without seconds (45m)
fn left(secs: i64) -> String {
    let s = secs.max(0) as u64;
    if s < 3600 { format!("{}m", s / 60) } else { span(s) }
}

/// Look up from this directory for `.git`, returning (working-tree root, its HEAD file). A `.git` that is a file (worktree,
/// submodule) says where the real one is
fn repo(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    for d in dir.ancestors() {
        let g = d.join(".git");
        let Ok(meta) = std::fs::metadata(&g) else { continue };
        if meta.is_dir() {
            return Some((d.to_path_buf(), g.join("HEAD")));
        }
        let text = std::fs::read_to_string(&g).ok()?;
        let real = Path::new(text.trim().strip_prefix("gitdir:")?.trim());
        return Some((d.to_path_buf(), if real.is_absolute() { real.to_path_buf() } else { d.join(real) }.join("HEAD")));
    }
    None
}

/// How many seconds this file has been unchanged; no such file or unreadable = None
fn idle_secs(p: &Path) -> Option<u64> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs())
}

/// How old a git count this run accepts, by how long the conversation record has been unchanged (`idle`). An idle session
/// doesn't recompute for itself: if a session in the same working tree is working, the cache is what it wrote within 5 s; if
/// all are idle, once a minute makes no visible difference.
/// With no conversation record in the input (a just-opened session), the usual 5 s
fn git_ttl(idle: Option<u64>) -> u64 {
    if idle.is_some_and(|s| s >= ACTIVE) { GIT_IDLE_TTL } else { GIT_TTL }
}

/// The mtimes of HEAD and of the index next to it: commit, stage, branch switch, rebase each touch one of them, and a mismatch
/// doesn't wait for expiry. Just editing files in the working tree touches neither; that relies on expiry. The git we run
/// passes `--no-optional-locks`, so it never writes the index
fn stamp(head: &Path) -> String {
    let at = |p: &Path| {
        let t = std::fs::metadata(p).and_then(|m| m.modified()).ok();
        t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos())
    };
    format!("{}:{}", at(head), at(&head.with_file_name("index")))
}

/// The branch of the repository (or worktree) this directory is in, read from HEAD without running git
pub fn branch_at(dir: &Path) -> Option<String> {
    branch(&repo(dir)?.1)
}

/// What HEAD says: the branch name; when not on a branch (mid-rebase, a commit checked out), `@` plus the short hash
fn branch(head: &Path) -> Option<String> {
    let text = std::fs::read_to_string(head).ok()?;
    let text = text.trim();
    match text.strip_prefix("ref:").map(str::trim) {
        Some(r) => Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_string()),
        None => (text.len() >= 7 && text.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("@{}", &text[..7])),
    }
}

/// Two gits run together: status (which files, ahead / behind) and the line counts of unstaged changes
fn count(dir: &Path) -> Counts {
    // Inside the sandbox `dir` is mounted into, if any (see aca_core::sandbox)
    let git = |args: &[&str]| {
        let args: Vec<&str> = std::iter::once("--no-optional-locks").chain(args.iter().copied()).collect();
        let mut c = aca_core::sandbox::git(dir, &args, &[]);
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()
    };
    let (status, numstat) = (git(&["status", "--porcelain=v2", "--branch"]), git(&["diff", "--numstat"]));
    let text = |c: Option<Child>| c.and_then(|c| c.wait_with_output().ok()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let mut c = Counts::default();
    parse_status(&text(status).unwrap_or_default(), &mut c);
    parse_numstat(&text(numstat).unwrap_or_default(), &mut c);
    c
}

/// `git status --porcelain=v2 --branch`: `# branch.ab +ahead -behind`; lines starting with `1` / `2` / `u` are tracked files,
/// the next two characters being the index and working-tree states (`.` = unchanged); lines starting with `?` are untracked
fn parse_status(text: &str, c: &mut Counts) {
    for l in text.lines() {
        if let Some(ab) = l.strip_prefix("# branch.ab ") {
            let mut it = ab.split(' ').map(|x| x.get(1..).and_then(|n| n.parse().ok()).unwrap_or(0));
            (c.ahead, c.behind) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
        } else if l.starts_with("? ") {
            c.untracked += 1;
        } else if matches!(l.as_bytes(), [b'1' | b'2' | b'u', b' ', ..])
            && let [x, y] = l.as_bytes()[2..].get(..2).unwrap_or_default()
        {
            c.staged += u32::from(*x != b'.');
            c.modified += u32::from(*y != b'.');
        }
    }
}

/// `git diff --numstat`: each line is "added removed file"; binary files have `-`, not counted
fn parse_numstat(text: &str, c: &mut Counts) {
    for l in text.lines() {
        let mut it = l.split('\t').map(|x| x.parse::<u64>().unwrap_or(0));
        c.added += it.next().unwrap_or(0);
        c.removed += it.next().unwrap_or(0);
    }
}

/// Which Python environment is in use: (name, version). An active one (VIRTUAL_ENV, conda) first, then `.venv` in this
/// directory, then in the project directory
fn venv(active: Option<PathBuf>, conda: Option<String>, dir: Option<&Path>, project: Option<&Path>) -> Option<(String, String)> {
    if let Some(v) = active {
        return Some((v.file_name()?.to_string_lossy().into_owned(), py_version(&v)));
    }
    if let Some(c) = conda.filter(|c| !c.is_empty() && c != "base") {
        return Some((c, String::new()));
    }
    let v = [dir, project].into_iter().flatten().map(|d| d.join(".venv")).find(|v| v.join("bin/python").is_file())?;
    Some((".venv".into(), py_version(&v)))
}

/// Which Python version the environment was built with: `version = 3.11.4` in `pyvenv.cfg` (venv and uv write `version_info`,
/// virtualenv writes `3.11.4.final.0`)
fn py_version(venv: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(venv.join("pyvenv.cfg")) else { return String::new() };
    text.lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| matches!(k.trim(), "version" | "version_info"))
        .map(|(_, v)| {
            v.trim().split('.').take_while(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).take(3).collect::<Vec<_>>().join(".")
        })
        .unwrap_or_default()
}

/// The version of the node on PATH. Asking means starting a node, so it's remembered by the binary's real path and mtime, and
/// asked again only when the version changes (path or file changed)
fn node(cache: &Path) -> Option<String> {
    let bin = std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join("node")).find(|p| p.is_file())?;
    let real = std::fs::canonicalize(&bin).ok()?;
    let mtime =
        std::fs::metadata(&real).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())?.as_secs();
    let ver = cached(cache, "node", &format!("{}:{mtime}", real.display()), "", u64::MAX, || {
        let out = Command::new(&bin).arg("--version").stdin(Stdio::null()).stderr(Stdio::null()).output().ok();
        out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
    });
    Some(ver).filter(|v| !v.is_empty())
}

/// One stored entry: `key` is written in too and checked on read (the file name is only its hash); `stamp` is the state of what
/// it was computed from, at the time
#[derive(Serialize, Deserialize)]
struct Entry<T> {
    key: String,
    #[serde(default)]
    stamp: String,
    value: T,
}

/// If this `key` was computed within `ttl` seconds and `stamp` is still what it was then, use that; otherwise compute once and
/// store it. Take `stamp` before computing: if it changes mid-computation, next time it won't match and is computed again.
/// One file per key, in the system temp directory: losing it only means recomputing
fn cached<T: Serialize + DeserializeOwned>(dir: &Path, kind: &str, key: &str, stamp: &str, ttl: u64, compute: impl FnOnce() -> T) -> T {
    // FNV-1a: only used for the file name
    let hash = key.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3));
    let path = dir.join(format!("{kind}-{hash:016x}.json"));
    let fresh =
        std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() < ttl);
    if fresh
        && let Some(e) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Entry<T>>(&b).ok())
        && e.key == key
        && e.stamp == stamp
    {
        return e.value;
    }
    let e = Entry { key: key.to_string(), stamp: stamp.to_string(), value: compute() };
    if let Ok(text) = serde_json::to_string(&e) {
        let _ = crate::paths::write_atomic(&path, &text);
    }
    e.value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Agent;

    /// The text without its colors (the status line writes only SGR sequences)
    fn strip(s: &str) -> String {
        regex::Regex::new("\x1b\\[[0-9;]*m").unwrap().replace_all(s, "").into_owned()
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aca-statusline-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn quota_of(wins: &[(&str, f64, i64)]) -> Quota {
        let wins = wins.iter().map(|(l, u, r)| Win { label: l.to_string(), used: *u, resets: Some(*r) }).collect();
        Quota { agent: Agent::Claude, who: "sub".into(), plan: String::new(), wins, updated: 0, note: String::new() }
    }

    #[test]
    fn both_lines_carry_every_segment_in_order() {
        let v = serde_json::json!({
            "model": {"display_name": "Opus"},
            "workspace": {"current_dir": "/w/app/src", "project_dir": "/w/app"},
            "context_window": {"used_percentage": 42.7, "total_input_tokens": 170_812},
            "cost": {"total_cost_usd": 1.5, "total_duration_ms": 65000}
        });
        let f = Facts {
            branch: Some("dev_ye".into()),
            git: Counts { staged: 2, modified: 11, untracked: 12, added: 3845, removed: 1816, ahead: 10, behind: 1 },
            venv: Some((".venv".into(), "3.11.4".into())),
            node: Some("v22.1.0".into()),
            quota: Some(quota_of(&[("5h", 9.0, 5000), ("7d", 87.0, 1000 + 2 * 3600 + 600)])),
            home: "/home/me".into(),
            now: 1000,
        };
        let out = render(&v, &f);
        assert_eq!(
            out.lines().map(strip).collect::<Vec<_>>(),
            [
                format!(
                    "━━━━━━╌╌╌╌╌╌╌╌╌ 42% · 171k │ {I_MODEL} Opus │ {I_GIT} dev_ye {I_STAGED} 2 {I_MODIFIED} 11 {I_UNTRACKED} 12 +3845-1816 ⇡10 ⇣1 │ {I_DIR} app/src"
                ),
                format!("sub 5h 9% · 7d 87% 2h10m │ $1.50 1m5s │ {I_PY} .venv(3.11.4) │ {I_NODE} v22.1.0"),
            ]
        );
        // The branch is italic teal, the model bold purple
        assert!(out.contains(&format!("\x1b[3;38;2;23;146;153m{I_GIT} dev_ye\x1b[0m")), "{out:?}");
        assert!(out.contains(&format!("\x1b[1;38;2;136;57;239m{I_MODEL} Opus\x1b[0m")), "{out:?}");
    }

    #[test]
    fn what_is_missing_is_left_out_and_nothing_at_all_prints_nothing() {
        assert_eq!(render(&Value::Null, &Facts::default()), "");
        // Input unreadable but the account has quota: only the quota line, with no blank line before it
        let only_quota = Facts { quota: Some(quota_of(&[("5h", 9.0, 5000)])), now: 1000, ..Facts::default() };
        assert_eq!(strip(&render(&Value::Null, &only_quota)), "sub 5h 9%");
        // No cost, no quota, no environment: a single line; a clean repo shows only the branch
        let v = serde_json::json!({"workspace": {"current_dir": "/home/me/x"}, "cost": {"total_cost_usd": 0}});
        let f = Facts { branch: Some("main".into()), home: "/home/me".into(), ..Facts::default() };
        assert_eq!(strip(&render(&v, &f)), format!("{I_GIT} main │ {I_DIR} ~/x"));
        // Context over 100 is drawn just full
        let full = strip(&render(&serde_json::json!({"context_window": {"used_percentage": 130}}), &Facts::default()));
        assert_eq!(full, format!("{} 130%", "━".repeat(15)));
    }

    #[test]
    fn the_context_shows_tokens_in_use_beside_the_percentage() {
        assert_eq!([0, 850, 999, 1000, 45_829, 131_462, 999_499].map(tokens), ["0", "850", "999", "1k", "46k", "131k", "999k"]);
        assert_eq!([999_500, 1_000_000, 1_234_567].map(tokens), ["1.0M", "1.0M", "1.2M"]);
        // The percentage is Claude Code's own (of the auto-compact window); the count is what the window really holds
        let v = serde_json::json!({"context_window": {"used_percentage": 33, "total_input_tokens": 131_462}});
        assert_eq!(strip(&render(&v, &Facts::default())), "━━━━╌╌╌╌╌╌╌╌╌╌╌ 33% · 131k");
        // No count, or a zero one (before the first reply): just the percentage, as before
        for ctx in [serde_json::json!({"used_percentage": 0}), serde_json::json!({"used_percentage": 0, "total_input_tokens": 0})] {
            assert_eq!(strip(&render(&serde_json::json!({"context_window": ctx}), &Facts::default())), format!("{} 0%", "╌".repeat(15)));
        }
    }

    #[test]
    fn a_long_session_reads_in_days_and_hours_not_thousands_of_minutes() {
        assert_eq!([0, 45, 65, 3600, 3725, 86400, 875655].map(span), ["0s", "45s", "1m5s", "1h0m", "1h2m", "1d0h", "10d3h"]);
        let v = serde_json::json!({"cost": {"total_cost_usd": 106.107, "total_duration_ms": 875655000u64}});
        assert_eq!(strip(&render(&v, &Facts::default())), "$106.11 10d3h");
    }

    #[test]
    fn the_directory_reads_from_the_project_down() {
        assert_eq!(place("/w/app", Some("/w/app"), "/home/me"), "app");
        assert_eq!(place("/w/app/src/x", Some("/w/app/"), "/home/me"), "app/src/x");
        // A name that only shares the prefix isn't inside the project
        assert_eq!(place("/w/app-two", Some("/w/app"), "/w"), "~/app-two");
        assert_eq!(place("/elsewhere/x", Some("/w/app"), "/home/me"), "/elsewhere/x");
        assert_eq!(place("/home/me", None, "/home/me"), "~");
    }

    #[test]
    fn a_window_past_its_reset_is_dropped_and_a_nearly_full_one_shows_the_time_left() {
        let q = |wins: &[(&str, f64, i64)]| quota(&quota_of(wins), 1000).map(|s| strip(&s));
        assert_eq!(q(&[("5h", 9.0, 999), ("7d", 11.4, 5000)]).as_deref(), Some("sub 7d 11%"));
        assert_eq!(
            q(&[("5h", 80.0, 1000 + 45 * 60), ("7d", 99.0, 1000 + 3 * 86400 + 4 * 3600)]).as_deref(),
            Some("sub 5h 80% 45m · 7d 99% 3d4h")
        );
        assert_eq!(q(&[("5h", 9.0, 1000)]), None);
        // 85% and up red, 60% and up yellow
        let colored = quota(&quota_of(&[("5h", 85.0, 5000), ("7d", 60.0, 5000)]), 1000).unwrap();
        assert!(colored.contains("\x1b[38;2;210;15;57m85%") && colored.contains("\x1b[38;2;223;142;29m60%"), "{colored:?}");
    }

    #[test]
    fn the_branch_comes_straight_from_head_in_repos_worktrees_and_detached() {
        let root = tmp("head");
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        let at = |d: &Path| super::repo(d).and_then(|(_, h)| branch(&h));
        let root_of = |d: &Path| super::repo(d).map(|(r, _)| r);
        assert_eq!(at(&repo.join("src/deep")).as_deref(), Some("feature/x"));
        // At any directory level the working-tree root is the same (git numbers are cached by it);
        // a worktree's root is itself, not the main repo
        assert_eq!(root_of(&repo.join("src/deep")), Some(repo.clone()));
        assert_eq!(root_of(&repo), Some(repo.clone()));
        // worktree: .git is a file pointing to its own HEAD inside the main repo (absolute and relative both)
        let wt = root.join("wt");
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        std::fs::write(repo.join(".git/worktrees/wt/HEAD"), "ref: refs/heads/comms\n").unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", repo.join(".git/worktrees/wt").display())).unwrap();
        assert_eq!(at(&wt.join("sub")).as_deref(), Some("comms"));
        assert_eq!(root_of(&wt.join("sub")), Some(wt.clone()));
        std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
        assert_eq!(at(&wt).as_deref(), Some("comms"));
        std::fs::write(repo.join(".git/HEAD"), "8ebb433c0ffee0000000000000000000000000aa\n").unwrap();
        assert_eq!(at(&repo).as_deref(), Some("@8ebb433"));
        let bare = root.join("plain");
        std::fs::create_dir_all(&bare).unwrap();
        // If a parent of the temp directory is a repo, this can't be tested
        if !root.ancestors().any(|d| d.join(".git").exists()) {
            assert_eq!(at(&bare), None);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn git_output_is_counted_the_way_the_bar_shows_it() {
        let mut c = Counts::default();
        let status = "# branch.oid 8ebb433\n# branch.head main\n# branch.upstream origin/main\n# branch.ab +10 -3\n\
                      1 .M N... 100644 100644 100644 aaa bbb src/a.rs\n\
                      1 M. N... 100644 100644 100644 aaa bbb src/b.rs\n\
                      1 MM N... 100644 100644 100644 aaa bbb src/c.rs\n\
                      2 R. N... 100644 100644 100644 aaa bbb R100 new.rs\told.rs\n\
                      u UU N... 100644 100644 100644 100644 aaa bbb ccc both.rs\n\
                      ? notes.md\n? tmp/\n! ignored.log\n";
        parse_status(status, &mut c);
        parse_numstat("12\t3\tsrc/a.rs\n-\t-\tlogo.png\n5\t0\tsrc/c.rs\n", &mut c);
        assert_eq!(c, Counts { staged: 4, modified: 3, untracked: 2, added: 17, removed: 3, ahead: 10, behind: 3 });
        // A branch with no upstream has no branch.ab line
        let mut none = Counts::default();
        parse_status("# branch.oid 8ebb433\n# branch.head main\n", &mut none);
        assert_eq!(none, Counts::default());
    }

    #[test]
    fn two_directories_inside_the_ttl_each_keep_their_own_numbers() {
        let dir = tmp("cache");
        let of = |n: u32| Counts { modified: n, ..Counts::default() };
        assert_eq!(cached(&dir, "git", "/w/a", "1:1", 5, || of(1)), of(1));
        assert_eq!(cached(&dir, "git", "/w/b", "1:1", 5, || of(2)), of(2));
        // Not expired yet: not recomputed, and not the other directory's
        assert_eq!(cached(&dir, "git", "/w/a", "1:1", 5, || -> Counts { panic!("重算了") }), of(1));
        assert_eq!(cached(&dir, "git", "/w/b", "1:1", 5, || -> Counts { panic!("重算了") }), of(2));
        // Expired (ttl 0): recomputed; an entry whose stored key doesn't match (a hash collision) is rejected
        assert_eq!(cached(&dir, "git", "/w/a", "1:1", 0, || of(3)), of(3));
        let file = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| std::fs::read_to_string(p).unwrap().contains("/w/b"))
            .unwrap();
        std::fs::write(&file, std::fs::read_to_string(&file).unwrap().replace("/w/b", "/w/z")).unwrap();
        assert_eq!(cached(&dir, "git", "/w/b", "1:1", 5, || of(4)), of(4));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_commit_or_a_checkout_recomputes_at_once_and_an_idle_session_waits_longer() {
        let dir = tmp("stamp");
        let of = |n: u32| Counts { modified: n, ..Counts::default() };
        // Not expired, but HEAD / index changed (stamp mismatch): recomputed, the new stamp stored, same file (not one more per change)
        assert_eq!(cached(&dir, "git", "/w/a", "1:1", 60, || of(1)), of(1));
        assert_eq!(cached(&dir, "git", "/w/a", "1:2", 60, || of(2)), of(2));
        assert_eq!(cached(&dir, "git", "/w/a", "1:2", 60, || -> Counts { panic!("重算了") }), of(2));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // Old entries without the stamp field: still readable, as an empty stamp (the node version is always stored like that)
        let file = std::fs::read_dir(&dir).unwrap().flatten().next().unwrap().path();
        std::fs::write(
            &file,
            r#"{"key":"/w/a","value":{"staged":0,"modified":7,"untracked":0,"added":0,"removed":0,"ahead":0,"behind":0}}"#,
        )
        .unwrap();
        assert_eq!(cached(&dir, "git", "/w/a", "", 60, || -> Counts { panic!("重算了") }), of(7));
        assert_eq!(cached(&dir, "git", "/w/a", "1:2", 60, || of(8)), of(8));

        // Conversation record changed within 30 s = talking, 5 s; longer = idle, 60 s; none in the input, 5 s
        assert_eq!([None, Some(0), Some(29), Some(30), Some(72000)].map(git_ttl), [5, 5, 5, 60, 60]);
        let log = dir.join("t.jsonl");
        assert_eq!(idle_secs(&log), None);
        std::fs::write(&log, "{}\n").unwrap();
        assert!(idle_secs(&log).is_some_and(|s| s < 5));
        let ago = |p: &Path, secs: u64| {
            let f = std::fs::File::options().write(true).open(p).unwrap();
            f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs)).unwrap();
        };
        ago(&log, 100);
        assert!(idle_secs(&log).is_some_and(|s| (100..110).contains(&s)));

        // Stamp = mtimes of HEAD and the index next to it: changes when either does; a new repo with no index yet still has a stamp
        let git = dir.join("repo/.git");
        std::fs::create_dir_all(&git).unwrap();
        let (head, index) = (git.join("HEAD"), git.join("index"));
        std::fs::write(&head, "ref: refs/heads/main\n").unwrap();
        let new = stamp(&head);
        assert!(new.ends_with(":0"), "{new}");
        std::fs::write(&index, "").unwrap();
        let a = stamp(&head);
        ago(&index, 50);
        let b = stamp(&head);
        ago(&head, 50);
        let c = stamp(&head);
        assert!(new != a && a != b && b != c, "{new} {a} {b} {c}");
        assert_eq!(c, stamp(&head));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_python_version_is_read_from_the_environment_itself() {
        let root = tmp("venv");
        let mk = |name: &str, cfg: &str| {
            let v = root.join(name);
            std::fs::create_dir_all(v.join("bin")).unwrap();
            std::fs::write(v.join("bin/python"), "").unwrap();
            std::fs::write(v.join("pyvenv.cfg"), cfg).unwrap();
            v
        };
        assert_eq!(py_version(&mk("a", "home = /usr/bin\nversion = 3.11.4\n")), "3.11.4");
        assert_eq!(py_version(&mk("b", "home = /usr/bin\nversion_info = 3.12.3.final.0\nuv = 0.4\n")), "3.12.3");
        assert_eq!(py_version(&root.join("none")), "");
        // An active environment first; conda's base doesn't count; then .venv in the directory, and only without it the project's
        let (proj, sub) = (root.join("proj"), root.join("proj/sub"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(proj.join(".venv/bin")).unwrap();
        std::fs::write(proj.join(".venv/bin/python"), "").unwrap();
        std::fs::write(proj.join(".venv/pyvenv.cfg"), "version_info = 3.13.0\n").unwrap();
        assert_eq!(venv(Some(root.join("a")), Some("ml".into()), Some(&sub), Some(&proj)), Some(("a".into(), "3.11.4".into())));
        assert_eq!(venv(None, Some("ml".into()), Some(&sub), Some(&proj)), Some(("ml".into(), String::new())));
        assert_eq!(venv(None, Some("base".into()), Some(&sub), Some(&proj)), Some((".venv".into(), "3.13.0".into())));
        assert_eq!(venv(None, None, Some(&sub), None), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_idle_session_nobody_watches_keeps_its_last_bar() {
        // Talking: recomputed as usual, without asking whether anyone is watching
        assert!(!still(Some(ACTIVE - 1), || panic!("不该问")));
        assert!(!still(None, || panic!("不该问")));
        // Idle: printed unchanged only when nobody is watching
        assert!(still(Some(ACTIVE), || false));
        assert!(!still(Some(3600), || true));
        assert!(plain("78c6b838-1895-4f3b-b41f-d9308d892247"));
        assert!(!plain("") && !plain("../x") && !plain("a/b"));
    }
}
