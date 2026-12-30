//! The inbox: passing messages between sessions. Each session has an `inbox/<id>.jsonl`, one message per line, append
//! only; SQLite inbox_heads commits receipts. `<id>.state` guards against rollback.
//!
//! Who puts things in: `aca msg` (people, agents, scripts), and a worker's own hooks — when it finishes a turn, errors,
//! exits or waits for a confirmation, it leaves a notice for the session that delegated it (`parent`) ([`notify`]).
//! Notices only go up: delegation forms a tree, so two agents can't keep waking each other up forever.
//!
//! How it's delivered depends on the receiving tool ([`Delivery`]):
//! - **Doorbell** (Claude): when Claude is idle, its input box is empty and you aren't typing, paste your messages and
//!   router messages quoting you into the input box. Other messages in that batch wait for the end of the turn.
//!   Otherwise touch `inbox/<id>.bell`. When Claude starts, `aca inbox watch` has it watch this file; on a
//!   change it runs `aca inbox take` in the background, which takes the undelivered messages, writes them to stderr and
//!   exits 2, and Claude hands that to the model as a system message (idle: starts a turn; running: added to this turn;
//!   needs you: waits until you've answered). If nobody takes it 10 seconds after ringing, this one didn't connect, so
//!   fall back to typing
//! - **Queue** (Codex): `codex queue --thread <conversation> --message <text>`; the Codex window checks its queue every
//!   10 seconds and starts a turn when idle. While it's running, waiting for your confirmation, or just interrupted with
//!   Esc, don't queue yet: wait until its own turn finishes (Stop hook) and queue then
//! - **Typing**: when the first two can't be used (a Claude with no doorbell connected, other agents). Only paste and press Enter when the other side is idle, you aren't typing in that pane, and
//!   the input box has no unsent text of yours; otherwise look again after 20 seconds, and if it still can't, wait for
//!   its next hook
//!
//! There's no resident process: delivery is tried once at the moment of sending ([`deliver`]); what can't be delivered
//! waits for the other side's own hook to run next (a turn finishes, it restarts). If the screen looks like it's running
//! but no hook said a turn is running (just started and loading), look again after 20 seconds by itself; after
//! `aca start` it also tries once a few seconds later (Codex's SessionStart is only reported after the first prompt).
//! Every message put in and every one delivered is a line in the event stream (`message.sent` / `message.delivered`).
//!
//! Nothing is added to an agent unless someone speaks: when nobody sends anything, the receiving side's context holds not
//! a word from aca; whether a worker wakes the session that delegated it when it finishes is said at delegation time
//! (`aca new --notify`), and without it, it doesn't.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent::{self, Agent, ComposerCheck, Delivery, QueueMode, QueuePreflight};
use crate::config::Config;
use crate::i18n::Tr;
use crate::paths::{self, Res};
use crate::runtime::{self, Run, UserWords, clip};
use crate::schedule::Due;
pub use crate::screen::draft;
use crate::session::location::LiveLoc;
use crate::status::{self, State};
use crate::store::{Session, Store};
use crate::backend;
use crate::{event, t, tr};

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Msg {
    pub id: String,
    pub ts: u64,
    /// Who sent it: a session id; `you` when not sent from inside a session
    pub from: String,
    /// How the sender is shown to people: `ab12「修登录」claude:sub`
    pub who: String,
    pub to: String,
    /// msg = something someone said; notice = a notice sent automatically by a worker's hook
    pub kind: String,
    /// What the notice is about: turn.done / turn.failed / agent.exited / agent.waiting
    pub what: String,
    /// Whether to wake the other side for it; if not, it's carried along next time something else is delivered
    pub wake: bool,
    pub text: String,
    /// Scheduled (`aca msg --in`): delivered only at this moment; 0 = right away
    pub at: u64,
    /// How it came: empty = through aca; `claude` = Claude passed it straight from another Claude session (SendMessage), taken
    /// in from the receiver's conversation record afterwards ([`native`]); any other name = a channel outside aca your words
    /// came in through, as whatever relays them calls it (`aca msg --via`)
    #[serde(skip_serializing_if = "String::is_empty")]
    pub via: String,
    /// The router prefixed this message with the user's words for this recipient.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quoted: bool,
    /// Never retarget pending mail after a Codex thread change.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub target_thread: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub target_launch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_target: Option<TypeTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer: Option<PeerBell>,
}

/// Structured payload for an automatic peer doorbell message.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct PeerBell {
    pub request_id: String,
    pub round: u64,
    pub state: String,
    pub binding_id: String,
}

pub(crate) const PEER_KIND: &str = "peer";
pub(crate) const PEER_WHO: &str = "aca.peer";

fn is_peer_msg(m: &Msg) -> bool {
    m.kind == PEER_KIND || m.peer.is_some()
}

fn is_lower_hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn valid_peer_bell(m: &Msg) -> Option<&PeerBell> {
    if m.kind != PEER_KIND || m.who != PEER_WHO || m.from.is_empty() || m.from == "you" || m.from == m.to {
        return None;
    }
    let p = m.peer.as_ref()?;
    if !is_lower_hex32(&p.request_id)
        || p.round < 1
        || !matches!(p.state.as_str(), "SUBMITTED" | "REPLIED")
        || p.binding_id.is_empty()
        || !p.binding_id.bytes().all(|b| b.is_ascii_graphic())
    {
        return None;
    }
    Some(p)
}

pub(crate) fn format_peer_bell(p: &PeerBell) -> String {
    format!(
        "[aca.peer] origin_kind=peer_agent request_id={} round={} state={} action=peer_read",
        p.request_id, p.round, p.state
    )
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub enum TypeTarget {
    Conversation(String),
    // Ordinary mail before the first conversation may only reach that same blank pane.
    BlankPane(String, u32),
    Unbound,
}

impl Msg {
    fn carries_user_words(&self) -> bool {
        (self.from == "you" || self.quoted) && self.kind == "msg" && self.at == 0 && self.what.is_empty() && self.via != NATIVE
    }

    fn prepend_quote(&mut self, prefix: &str) {
        self.quoted = !prefix.is_empty();
        self.text.insert_str(0, prefix);
    }
}

/// What `via` says of a message Claude passed along by itself: not a name a channel can take
pub const NATIVE: &str = crate::plugin::Channel::NATIVE;

/// Which ones were delivered: `got` reached the other side; `queued` went into Codex's queue, but it hasn't been seen
/// starting a turn for them yet
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Ledger {
    got: Vec<String>,
    queued: Vec<String>,
    // Persist before pasting. A crash or failed Enter leaves these for manual inspection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unconfirmed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    batches: Vec<QueueBatch>,
    // Pre-emit reservation written before external side effects; always treated as Pending
    // until atomically promoted into `unconfirmed` (or cleared by the next locked writer).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    preparing_ids: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct QueueBatch {
    thread: String,
    ids: Vec<String>,
    tag: String,
    digest: [u8; 32],
}

/// How far a message has got
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Scheduled, not due yet
    Scheduled,
    Pending,
    Unconfirmed,
    Queued,
    Got,
}

impl Stage {
    pub fn said(self) -> &'static str {
        match self {
            Stage::Scheduled => t!("定时", "scheduled"),
            Stage::Pending => t!("未送达", "not delivered"),
            Stage::Unconfirmed => t!("未确认", "unconfirmed"),
            Stage::Queued => t!("排队中", "queued"),
            Stage::Got => t!("已送达", "delivered"),
        }
    }
}

/// One sanitized delivery lifecycle event linked by `msg_id` and `attempt_id`.
/// Never persists message text, raw stderr, screen contents, paths, or credentials.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DeliveryDiag {
    pub ts: u64,
    pub msg_id: String,
    pub attempt_id: String,
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub phase: String,
    pub outcome: String,
    pub effect: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<usize>,
}

/// Read-only per-message diagnostic timeline (never includes message body text).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct MessageDiag {
    pub message_id: String,
    pub session: String,
    pub stage: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_thread: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<DeliveryDiag>,
    pub events: Vec<DeliveryDiag>,
}

/// The result of one delivery attempt
#[derive(Clone, Debug, PartialEq)]
pub enum Sent {
    /// Nothing to wake it for
    Nothing,
    Starting,
    Bell,
    Queued,
    Typed,
    Unconfirmed,
    /// Already delivered along with another sender's (see [`taken_along`])
    Delivered,
    /// Scheduled: delivered at this moment
    Scheduled(u64),
    /// Held for now, and why
    Held(String),
}

impl Sent {
    pub fn said(&self) -> String {
        match self {
            Sent::Nothing => t!("无需唤醒", "no need to wake it").into(),
            Sent::Starting => t!("已启动新一班", "started a new shift").into(),
            Sent::Bell => t!("已按门铃", "rang the doorbell").into(),
            Sent::Queued => t!("已排入它的队列,空闲后会自动开始一轮", "queued; it starts a turn on its own once idle").into(),
            Sent::Unconfirmed => t!("未确认,请检查目标窗格,不会自动重发", "unconfirmed, check the target pane, no automatic retry").into(),
            Sent::Typed => t!("已按回车,收件未确认", "Enter pressed, receipt unconfirmed").into(),
            Sent::Delivered => t!("已送达", "delivered").into(),
            Sent::Scheduled(at) => tr!("{} 送达", "delivered at {}", crate::schedule::clock(*at, paths::now())),
            Sent::Held(why) => tr!("暂存:{why}", "kept: {why}"),
        }
    }
}

/// Once this many arrive between the same pair of sessions within 10 minutes, the rest are stored without waking
const BRAKE: usize = 20;
const BRAKE_SECS: u64 = 600;
/// At this many messages the file is tidied: undelivered ones are all kept, delivered ones only the most recent this many
const TIDY_AT: usize = 500;
const KEEP_DONE: usize = 100;
/// If your last key press in that pane was within this many seconds, you count as typing
pub(crate) const TYPING_SECS: u64 = 15;
/// Rang the doorbell this long ago and nobody took it: this run of Claude didn't connect the doorbell
const BELL_CHECK_SECS: u64 = 10;
/// When typing can't deliver (you're typing, there's a draft), look again after this long
const RETRY_SECS: u64 = 20;
/// Bounded guard window after a typed `Key::Enter` while waiting for the agent TUI to redraw or emit its first hook.
const TYPE_INFLIGHT_GUARD_MS: u64 = 5_000;

fn file(id: &str) -> PathBuf {
    paths::inbox_dir().join(format!("{id}.jsonl"))
}

fn ledger_file(id: &str) -> PathBuf {
    paths::inbox_dir().join(format!("{id}.state"))
}

/// Sentinel `msg_id` for session-level diagnostics (e.g. `bell/take_failed` when inbox storage cannot be read).
pub const SESSION_DIAG_ID: &str = "__session__";

fn diag_file(id: &str) -> PathBuf {
    paths::inbox_dir().join(format!("{id}.diag.jsonl"))
}

fn diag_lock_file(id: &str) -> PathBuf {
    paths::inbox_dir().join(format!("{id}.diag.lock"))
}

const DIAG_LOCK_TIMEOUT: Duration = Duration::from_millis(40);
const REMOVE_LOCK_TIMEOUT: Duration = Duration::from_millis(100);
const DIAG_LOCK_RETRY_STEP: Duration = Duration::from_millis(5);

#[cfg(unix)]
fn open_regular_write_nonblocking(path: &std::path::Path, create: bool, append: bool) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(create)
        .append(append)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "target is not a regular file"));
    }
    Ok(f)
}

#[cfg(not(unix))]
fn open_regular_write_nonblocking(path: &std::path::Path, create: bool, append: bool) -> std::io::Result<std::fs::File> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_file()) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "target is not a regular file"));
    }
    let f = std::fs::OpenOptions::new().write(true).create(create).append(append).open(path)?;
    if !f.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "target is not a regular file"));
    }
    Ok(f)
}

#[cfg(unix)]
fn read_regular_nonblocking(path: &std::path::Path) -> Res<Option<String>> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(mail_error(e)),
    };
    let meta = f.metadata().map_err(mail_error)?;
    if !meta.file_type().is_file() {
        return Err(mail_error("target is not a regular file"));
    }
    let mut text = String::new();
    f.read_to_string(&mut text).map_err(mail_error)?;
    Ok(Some(text))
}

#[cfg(not(unix))]
fn read_regular_nonblocking(path: &std::path::Path) -> Res<Option<String>> {
    read(path.to_path_buf())
}

fn try_lock_path_bounded(path: &std::path::Path, timeout: Duration) -> Res<Option<std::fs::File>> {
    std::fs::create_dir_all(paths::inbox_dir()).map_err(mail_error)?;
    let deadline = Instant::now() + timeout;
    loop {
        let f = open_regular_write_nonblocking(path, true, true).map_err(mail_error)?;
        match f.try_lock() {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let fd_meta = f.metadata().map_err(mail_error)?;
                    match std::fs::symlink_metadata(path) {
                        Ok(cur) if cur.file_type().is_file() && cur.dev() == fd_meta.dev() && cur.ino() == fd_meta.ino() => {
                            return Ok(Some(f));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                        Ok(_) | Err(_) => {
                            drop(f);
                            if Instant::now() >= deadline {
                                return Ok(None);
                            }
                            continue;
                        }
                    }
                }
                #[cfg(not(unix))]
                return Ok(Some(f));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                drop(f);
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Ok(None);
                };
                if rem.is_zero() {
                    return Ok(None);
                }
                std::thread::sleep(DIAG_LOCK_RETRY_STEP.min(rem));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(mail_error(e)),
        }
    }
}

/// Independent bounded non-blocking leaf lock for `<id>.diag.jsonl` (`<id>.diag.lock`), serializing `record_diag`
/// and `prune_diag` without ever blocking the data plane beyond [`DIAG_LOCK_TIMEOUT`] (<= 40ms) or deadlocking
/// against the mailbox lock `<id>.lock`.
/// Lock ordering: `shift_lock` -> `lock(id)` -> `try_diag_lock(id)`. Readers (`read_diag`, `diagnostics`) remain lock-free.
fn try_diag_lock(id: &str) -> Res<Option<std::fs::File>> {
    try_lock_path_bounded(&diag_lock_file(id), DIAG_LOCK_TIMEOUT)
}

fn session_or_inbox_alive(id: &str) -> bool {
    if file(id).exists() || ledger_file(id).exists() || paths::run_file(id).exists() {
        return true;
    }
    if !paths::db().exists() {
        return true;
    }
    Store::open().ok().and_then(|st| st.raw_get_exact(id).ok().flatten()).is_some()
}

pub fn bell(id: &str) -> PathBuf {
    paths::inbox_dir().join(format!("{id}.bell"))
}

/// This inbox's lock: putting, taking and marking delivered all happen under it, so of two processes taking at once only
/// one gets the messages
fn lock(id: &str) -> Res<std::fs::File> {
    std::fs::create_dir_all(paths::inbox_dir()).map_err(mail_error)?;
    let f =
        std::fs::OpenOptions::new().create(true).append(true).open(paths::inbox_dir().join(format!("{id}.lock"))).map_err(mail_error)?;
    f.lock().map_err(mail_error)?;
    Ok(f)
}

fn mail_error(e: impl std::fmt::Display) -> String {
    tr!("收件箱读写失败: {e}", "inbox storage error: {e}")
}

// Only a missing file represents a new inbox. Never replay delivered mail on a read or decode error.
fn read(path: PathBuf) -> Res<Option<String>> {
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => Ok(None),
        Err(e) => Err(mail_error(e)),
    }
}

pub fn all(id: &str) -> Res<Vec<Msg>> {
    read(file(id))?.unwrap_or_default().lines().map(|line| serde_json::from_str(line).map_err(mail_error)).collect()
}

fn try_record_diag(id: &str, entries: &[DeliveryDiag]) -> Res<()> {
    if entries.is_empty() {
        return Ok(());
    }
    if !session_or_inbox_alive(id) {
        return Err(t!("会话或收件箱已移除,跳过诊断写入", "session or inbox removed; diagnostic write skipped").into());
    }
    let Some(_dl) = try_diag_lock(id)? else {
        return Err(t!("诊断锁繁忙,跳过写入", "diagnostic lock busy; skipped").into());
    };
    if !session_or_inbox_alive(id) {
        let _ = std::fs::remove_file(diag_file(id));
        let _ = std::fs::remove_file(diag_lock_file(id));
        return Err(t!("会话或收件箱已移除,跳过诊断写入", "session or inbox removed; diagnostic write skipped").into());
    }
    let mut buf = Vec::new();
    for entry in entries {
        serde_json::to_writer(&mut buf, entry).map_err(mail_error)?;
        buf.push(b'\n');
    }
    if buf.is_empty() {
        return Ok(());
    }
    use std::io::Write;
    let mut f = open_regular_write_nonblocking(&diag_file(id), true, true).map_err(mail_error)?;
    f.write_all(&buf).map_err(mail_error)?;
    Ok(())
}

fn record_diag(id: &str, entries: &[DeliveryDiag]) {
    let _ = try_record_diag(id, entries);
}

#[allow(clippy::too_many_arguments)]
fn try_record_batch_diag(
    session_id: &str,
    msg_ids: &[String],
    attempt_id: &str,
    channel: &str,
    mode: Option<&str>,
    phase: &str,
    outcome: &str,
    effect: &str,
    error_class: Option<&str>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    thread: Option<&str>,
) -> Res<()> {
    if msg_ids.is_empty() {
        return Ok(());
    }
    let ts = paths::now_ms();
    let batch_size = Some(msg_ids.len());
    let entries: Vec<DeliveryDiag> = msg_ids
        .iter()
        .map(|msg_id| DeliveryDiag {
            ts,
            msg_id: msg_id.clone(),
            attempt_id: attempt_id.to_string(),
            channel: channel.to_string(),
            mode: mode.map(str::to_string),
            phase: phase.to_string(),
            outcome: outcome.to_string(),
            effect: effect.to_string(),
            error_class: error_class.map(str::to_string),
            exit_code,
            signal,
            thread: thread.filter(|t| !t.is_empty()).map(str::to_string),
            batch_size,
        })
        .collect();
    try_record_diag(session_id, &entries)
}

#[allow(clippy::too_many_arguments)]
fn record_batch_diag(
    session_id: &str,
    msg_ids: &[String],
    attempt_id: &str,
    channel: &str,
    mode: Option<&str>,
    phase: &str,
    outcome: &str,
    effect: &str,
    error_class: Option<&str>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    thread: Option<&str>,
) {
    let _ = try_record_batch_diag(
        session_id,
        msg_ids,
        attempt_id,
        channel,
        mode,
        phase,
        outcome,
        effect,
        error_class,
        exit_code,
        signal,
        thread,
    );
}

fn try_record_session_diag(
    session_id: &str,
    attempt_id: &str,
    channel: &str,
    phase: &str,
    outcome: &str,
    effect: &str,
    error_class: Option<&str>,
) -> Res<()> {
    let entry = DeliveryDiag {
        ts: paths::now_ms(),
        msg_id: SESSION_DIAG_ID.to_string(),
        attempt_id: attempt_id.to_string(),
        channel: channel.to_string(),
        mode: None,
        phase: phase.to_string(),
        outcome: outcome.to_string(),
        effect: effect.to_string(),
        error_class: error_class.map(str::to_string),
        exit_code: None,
        signal: None,
        thread: None,
        batch_size: None,
    };
    try_record_diag(session_id, &[entry])
}

/// Record a sanitized session-level peer wake diagnostic without emitting any plugin events.
pub(crate) fn record_peer_wake_diag(session_id: &str, effect: &str, error_class: &str) -> Res<()> {
    let attempt_id = format!("p{}", paths::short_id());
    try_record_session_diag(session_id, &attempt_id, "peer", "wake", "failed", effect, Some(error_class))
}

/// Strictly read-only non-blocking diagnostic log reader (skips empty or truncated lines).
pub fn read_diag(id: &str) -> Res<Vec<DeliveryDiag>> {
    let Some(text) = read_regular_nonblocking(&diag_file(id))? else { return Ok(vec![]) };
    Ok(text.lines().filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str::<DeliveryDiag>(l).ok()).collect())
}

/// Latest sanitized delivery record per message id (strictly read-only).
pub fn latest_diag_map(id: &str) -> std::collections::HashMap<String, DeliveryDiag> {
    let mut map = std::collections::HashMap::new();
    if let Ok(entries) = read_diag(id) {
        for e in entries {
            map.insert(e.msg_id.clone(), e);
        }
    }
    map
}

fn stage_str(st: Stage) -> &'static str {
    match st {
        Stage::Scheduled => "scheduled",
        Stage::Pending => "pending",
        Stage::Unconfirmed => "unconfirmed",
        Stage::Queued => "queued",
        Stage::Got => "got",
    }
}

/// Read-only per-message diagnostic timeline. Never triggers delivery, retries, locks, or read receipts.
pub fn diagnostics(id: &str, msg_id: Option<&str>) -> Res<Vec<MessageDiag>> {
    let events = read_diag(id)?;
    let mut storage_error = false;
    let items = match list(id) {
        Ok(items) => items,
        Err(e) => {
            if events.is_empty() {
                return Err(e);
            }
            storage_error = true;
            Vec::new()
        }
    };
    let mut order: Vec<String> = Vec::new();
    let mut grouped: std::collections::HashMap<String, Vec<DeliveryDiag>> = std::collections::HashMap::new();
    for ev in events {
        if msg_id.is_some_and(|want| want != ev.msg_id) {
            continue;
        }
        grouped
            .entry(ev.msg_id.clone())
            .or_insert_with(|| {
                order.push(ev.msg_id.clone());
                Vec::new()
            })
            .push(ev);
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (m, st) in items {
        if msg_id.is_some_and(|want| want != m.id) {
            continue;
        }
        seen.insert(m.id.clone());
        let evs = grouped.remove(&m.id).unwrap_or_default();
        let latest = evs.last().cloned();
        out.push(MessageDiag {
            message_id: m.id,
            session: id.to_string(),
            stage: stage_str(st).to_string(),
            target_thread: m.target_thread,
            latest,
            events: evs,
        });
    }
    if msg_id.is_none_or(|want| want == SESSION_DIAG_ID)
        && let Some(evs) = grouped.remove(SESSION_DIAG_ID)
    {
        seen.insert(SESSION_DIAG_ID.to_string());
        let latest = evs.last().cloned();
        out.push(MessageDiag {
            message_id: SESSION_DIAG_ID.to_string(),
            session: id.to_string(),
            stage: "session".to_string(),
            target_thread: String::new(),
            latest,
            events: evs,
        });
    }
    let missing_stage = if storage_error { "storage_error" } else { "pruned" };
    if let Some(want) = msg_id {
        if !seen.contains(want)
            && let Some(evs) = grouped.remove(want)
        {
            let latest = evs.last().cloned();
            let thread = evs.iter().rev().find_map(|e| e.thread.clone()).unwrap_or_default();
            out.push(MessageDiag {
                message_id: want.to_string(),
                session: id.to_string(),
                stage: missing_stage.to_string(),
                target_thread: thread,
                latest,
                events: evs,
            });
        }
    } else if storage_error {
        for mid in order {
            if !seen.contains(&mid)
                && let Some(evs) = grouped.remove(&mid)
            {
                seen.insert(mid.clone());
                let latest = evs.last().cloned();
                let thread = evs.iter().rev().find_map(|e| e.thread.clone()).unwrap_or_default();
                out.push(MessageDiag {
                    message_id: mid,
                    session: id.to_string(),
                    stage: "storage_error".to_string(),
                    target_thread: thread,
                    latest,
                    events: evs,
                });
            }
        }
    }
    Ok(out)
}

/// Group-ACL-scoped read-only diagnostic timeline for `target`.
pub fn diagnostics_for(store: &Store, target: &Session, msg_id: Option<&str>) -> Res<Vec<MessageDiag>> {
    if store.is_owner() {
        return diagnostics(&target.id, msg_id);
    }
    let items = list_for(store, target)?;
    let events = read_diag(&target.id).unwrap_or_default();
    let mut grouped: std::collections::HashMap<String, Vec<DeliveryDiag>> = std::collections::HashMap::new();
    for ev in events {
        if msg_id.is_some_and(|want| want != ev.msg_id) {
            continue;
        }
        grouped.entry(ev.msg_id.clone()).or_default().push(ev);
    }
    let mut out = Vec::new();
    for (m, st) in items {
        if msg_id.is_some_and(|want| want != m.id) {
            continue;
        }
        let evs = grouped.remove(&m.id).unwrap_or_default();
        let latest = evs.last().cloned();
        out.push(MessageDiag {
            message_id: m.id,
            session: target.id.clone(),
            stage: stage_str(st).to_string(),
            target_thread: m.target_thread,
            latest,
            events: evs,
        });
    }
    Ok(out)
}

/// Strictly read-only, zero-`flock` warning when a background fallback retry hit the 30m TTL
/// and at least one wake-eligible deliverable pending message predates that expiry.
pub fn retry_ttl_expired_warning(store: &Store, target: &Session, items: &[(Msg, Stage)]) -> Option<String> {
    if !store.is_owner() || target.history != 0 || target.archived != 0 {
        return None;
    }
    let r = runtime::load(&target.id);
    if r.status == "ended" || r.idle_stopped != 0 {
        return None;
    }
    let events = read_diag(&target.id).ok()?;
    let expired_ms = events
        .iter()
        .rev()
        .find(|ev| ev.msg_id == SESSION_DIAG_ID && ev.channel == "retry" && ev.phase == "retry_ttl_expired")?
        .ts;
    let expired_secs = expired_ms / 1000;
    if r.started >= expired_secs {
        return None;
    }
    let policy = store.visibility_policy().ok()?;
    let has_stale_pending = items.iter().any(|(m, st)| {
        *st == Stage::Pending && m.wake && m.at.max(m.ts) < expired_secs && is_deliverable(store, &policy, target, m)
    });
    if !has_stale_pending {
        return None;
    }
    Some(tr!(
        "⚠ 曾有后台保底重试达 30 分钟上限停止,仍有未送达消息待处理(用 aca inbox {} --diag 查看诊断)",
        "! a background fallback retry stopped at the 30m limit with undelivered mail still pending (run: aca inbox {} --diag)",
        target.id
    ))
}

// While replacing a mirror, name the only two SQLite snapshots it may
// correspond to. Never infer delivery from the candidate or from file order.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preparing {
    before: [u8; 32],
    after: [u8; 32],
}

fn receipt_snapshot(store: &Store, id: &str) -> Res<(Option<String>, bool)> {
    let file = ledger_file(id);
    for _ in 0..4 {
        let head = store.receipt_head(id)?;
        let state = read(file.clone())?;
        let marker = read(file.with_extension("receipts"))?;
        match (head.as_deref(), marker.as_deref(), state.as_deref()) {
            (Some(body), Some("2"), Some(mirror)) => {
                if body == mirror
                    || serde_json::from_str::<Preparing>(mirror).is_ok_and(|p| {
                        let digest = digest_bytes(body);
                        digest == p.before || digest == p.after
                    })
                {
                    return Ok((head, true));
                }
            }
            (old, Some("importing"), Some(original)) if old.is_none_or(|body| body == original) => return Ok((state, false)),
            (None, None, _) | (None, Some("1"), Some(_)) => return Ok((state, false)),
            _ => {}
        }
        if store.receipt_head(id)? == head && state == read(file.clone())? && marker == read(file.with_extension("receipts"))? {
            return Err(mail_error("delivery ledger missing or stale, restore the committed snapshot"));
        }
    }
    Err(mail_error("delivery ledger busy"))
}

fn ledger(id: &str) -> Res<Ledger> {
    let Some(text) = receipt_snapshot(&Store::open()?, id)?.0 else { return Ok(Ledger::default()) };
    let ledger: Ledger = serde_json::from_str(&text).map_err(mail_error)?;
    let mut seen = std::collections::HashSet::new();
    if ledger
        .got
        .iter()
        .chain(&ledger.queued)
        .chain(&ledger.unconfirmed)
        .chain(&ledger.preparing_ids)
        .any(|id| id.is_empty() || !seen.insert(id))
        || ledger.batches.iter().any(|batch| {
            batch.thread.is_empty()
                || batch.ids.is_empty()
                || batch.ids.iter().any(|x| !ledger.queued.contains(x) && !ledger.unconfirmed.contains(x))
        })
    {
        return Err(mail_error("inconsistent receipt ledger"));
    }
    Ok(ledger)
}

fn clear_preparing(id: &str) -> Res<()> {
    let mut l = ledger(id)?;
    if l.preparing_ids.is_empty() {
        return Ok(());
    }
    l.preparing_ids.clear();
    save(id, &l)
}

const ACL_REVOKED_ERR: &str = "delivery acl revoked";
const TARGET_CHANGED_ERR: &str = "delivery target changed";

fn is_acl_revoked(err: &str) -> bool {
    err == ACL_REVOKED_ERR
}

fn is_target_changed(err: &str) -> bool {
    err == TARGET_CHANGED_ERR
}

fn verify_batch_acl(store: &Store, expected_target: &Session, expected_parent: Option<&str>, msgs: &[Msg]) -> Res<()> {
    let Some(latest) = store.raw_get_exact(&expected_target.id)? else {
        return Err(ACL_REVOKED_ERR.into());
    };
    if latest.id != expected_target.id
        || latest.created != expected_target.created
        || latest.tool != expected_target.tool
        || latest.history != 0
        || latest.archived != 0
    {
        return Err(ACL_REVOKED_ERR.into());
    }
    let policy = store.visibility_policy()?;
    if !msgs.iter().all(|m| is_deliverable(store, &policy, &latest, m)) {
        return Err(ACL_REVOKED_ERR.into());
    }
    if let Some(parent) = expected_parent
        && visible_parent(store, &latest) != parent
    {
        return Err(ACL_REVOKED_ERR.into());
    }
    Ok(())
}

fn verify_batch_acl_fresh(expected_target: &Session, expected_parent: Option<&str>, msgs: &[Msg]) -> Res<()> {
    let store = Store::open()?;
    verify_batch_acl(&store, expected_target, expected_parent, msgs)
}

// Under the mailbox lock, reserve the transition before committing. A reader
// (even one racing the writer) uses only SQLite while this reservation exists.
// On either side of a crash the next save can replace it directly.
fn save(id: &str, l: &Ledger) -> Res<()> {
    save_checked(id, l, |_| Ok(()))
}

fn save_checked<F>(id: &str, l: &Ledger, check: F) -> Res<()>
where
    F: FnOnce(&Store) -> Res<()>,
{
    let state = ledger_file(id);
    let store = Store::open()?;
    let (snapshot, installed) = receipt_snapshot(&store, id)?;
    let original = snapshot.unwrap_or_else(|| r#"{"got":[],"queued":[]}"#.to_string());
    if !installed {
        let marker = state.with_extension("receipts");
        if !state.exists() {
            paths::write_atomic(&state, &original).map_err(mail_error)?;
        }
        paths::write_atomic(&marker, "importing").map_err(mail_error)?;
        if store.receipt_head(id)?.is_none() {
            store.save_receipt_head(id, None, &original)?;
        }
        paths::write_atomic(&marker, "2").map_err(mail_error)?;
    }
    let body = serde_json::to_string(l).map_err(mail_error)?;
    let intent = Preparing { before: digest_bytes(&original), after: digest_bytes(&body) };
    paths::write_atomic(&state, &serde_json::to_string(&intent).map_err(mail_error)?).map_err(mail_error)?;
    let committed = store.save_receipt_head_checked(id, Some(&original), &body, check);
    if let Ok(Some(current)) = store.receipt_head(id)
        && (current == original || current == body)
    {
        let _ = paths::write_atomic(&state, &current);
    }
    committed
}

fn stage(l: &Ledger, m: &Msg) -> Stage {
    if l.got.contains(&m.id) {
        Stage::Got
    } else if l.unconfirmed.contains(&m.id) {
        Stage::Unconfirmed
    } else if l.queued.contains(&m.id) {
        Stage::Queued
    } else {
        Stage::Pending
    }
}

/// All messages, with how far each has got (`aca inbox`). Not delivered and not due yet = scheduled
pub fn list(id: &str) -> Res<Vec<(Msg, Stage)>> {
    let (l, now) = (ledger(id)?, paths::now());
    Ok(all(id)?
        .into_iter()
        .map(|m| {
            let st = match stage(&l, &m) {
                Stage::Pending if m.at > now => Stage::Scheduled,
                st => st,
            };
            (m, st)
        })
        .collect())
}

/// All messages visible for `target`, hiding blocked pending mail and blocked notices under live group visibility.
pub fn list_for(store: &Store, target: &Session) -> Res<Vec<(Msg, Stage)>> {
    let policy = store.visibility_policy()?;
    let mut items = list(&target.id)?;
    if !store.is_owner() {
        items.retain(|(m, st)| {
            if *st != Stage::Got || m.kind == "notice" || m.what == "task.done" {
                is_deliverable(store, &policy, target, m)
            } else {
                true
            }
        });
    }
    Ok(items)
}

fn peer_bell_deliverable(store: &Store, target: &Session, m: &Msg) -> bool {
    let Some(bell) = valid_peer_bell(m) else {
        return false;
    };
    if m.to != target.id || m.from == target.id {
        return false;
    }
    let Ok(Some(pair)) = store.pair_for(&target.id) else {
        return false;
    };
    let matches_pair =
        (pair.session_a == m.from && pair.session_b == target.id) || (pair.session_a == target.id && pair.session_b == m.from);
    matches_pair && !pair.binding_id.is_empty() && pair.binding_id == bell.binding_id
}

pub(crate) fn is_deliverable(store: &Store, policy: &crate::acl::GroupPolicy, target: &Session, m: &Msg) -> bool {
    if is_peer_msg(m) {
        return peer_bell_deliverable(store, target, m);
    }
    if m.from == "you" || m.from == target.id {
        return true;
    }
    let src = store.raw_get_exact(&m.from).ok().flatten();
    if m.kind == "notice" || m.what == "task.done" {
        return src.is_some_and(|s| policy.can_deliver_notice(&target.group, &s.group));
    }
    match src {
        Some(s) => policy.can_deliver_message(Some(&s.group), &target.group),
        None => policy.effective_visibility(&target.group) == crate::acl::Visibility::Share,
    }
}

fn filter_deliverable(store: &Store, target: &Session, msgs: &mut Vec<Msg>) -> Res<()> {
    let policy = store.visibility_policy()?;
    msgs.retain(|m| is_deliverable(store, &policy, target, m));
    Ok(())
}

pub(crate) fn pending_deliverable(store: &Store, target: &Session) -> Res<Vec<Msg>> {
    let mut mail = try_pending(&target.id)?;
    filter_deliverable(store, target, &mut mail)?;
    Ok(mail)
}

fn visible_parent(store: &Store, s: &Session) -> String {
    if s.parent.is_empty() {
        return String::new();
    }
    let Ok(policy) = store.visibility_policy() else { return String::new() };
    let actor = crate::acl::Actor::session(&s.id, &s.group);
    match store.raw_get_exact(&s.parent).ok().flatten() {
        Some(p) if policy.can_see_session(&actor, &p.group) => s.parent.clone(),
        _ => String::new(),
    }
}

/// Not delivered yet: hasn't reached the other side and isn't queued; a scheduled one counts only once it's due.
/// Excludes peer bells so router handoff never mixes bells into ordinary opening mail.
pub fn pending(id: &str) -> Vec<Msg> {
    local_pending(id).unwrap_or_default().into_iter().filter(|m| !is_peer_msg(m)).collect()
}

/// Queue mail is never released via bell, handoff or typing. Only wait may acknowledge a matching pending notice.
/// Empty legacy targets cannot be retroactively associated with a Queue launch.
fn local_pending(id: &str) -> Res<Vec<Msg>> {
    let store = Store::open()?;
    let Some(s) = store.raw_get_exact(id)? else {
        return Err(tr!("没有会话 {id}", "no session {id}"));
    };
    if !matches!(agent::of(&crate::config::load(), &s)?.0.delivery(), Delivery::Bell | Delivery::Keep) {
        return Ok(vec![]);
    }
    eligible_unisolated_with(&store, &s, Target::Local)
}

fn current_conversation(s: &Session) -> String {
    let r = runtime::load(&s.id);
    if r.conv.is_empty() { s.conv.clone() } else { r.conv }
}

fn type_matches(m: &Msg, conv: &str, pane: &backend::Pane, first_conv: Option<&(String, u32, String)>) -> bool {
    match &m.type_target {
        Some(TypeTarget::Conversation(expected)) => !expected.is_empty() && expected == conv,
        Some(TypeTarget::BlankPane(handle, pid)) => {
            handle == &pane.pane
                && *pid == pane.pid
                && (conv.is_empty()
                    || first_conv.is_some_and(|(fp, fpid, fc)| fp == handle && *fpid == *pid && !fc.is_empty() && fc == conv))
        }
        _ => false,
    }
}

fn type_batch_current_in_store(store: &Store, s: &Session, pane: &backend::Pane, msgs: &[Msg]) -> bool {
    let Ok(Some(latest)) = store.raw_get_exact(&s.id) else { return false };
    let r = runtime::load(&latest.id);
    let conv = if r.conv.is_empty() { latest.conv.as_str() } else { r.conv.as_str() };
    latest.id == s.id
        && latest.created == s.created
        && latest.tool == s.tool
        && latest.history == 0
        && latest.archived == 0
        && msgs.iter().all(|m| type_matches(m, conv, pane, r.type_first_conv.as_ref()))
}

enum Target<'a> {
    Local,
    Queue(&'a Run),
    Agy(&'a backend::Pane, String, Option<(String, u32, String)>),
}

fn eligible_unisolated_with(store: &Store, s: &Session, target: Target<'_>) -> Res<Vec<Msg>> {
    let mut mail = pending_deliverable(store, s)?;
    mail.retain(|m| {
        let local = m.target_thread.is_empty() && m.target_launch.is_empty();
        m.to == s.id
            && match &target {
                Target::Local => local && m.type_target.is_none(),
                Target::Agy(pane, conv, first_conv) => local && type_matches(m, conv, pane, first_conv.as_ref()),
                Target::Queue(r) => {
                    m.type_target.is_none()
                        && if !m.target_thread.is_empty() {
                            m.target_thread == r.conv
                        } else {
                            !m.target_launch.is_empty() && m.target_launch == r.queue_launch && r.queue_first_thread == r.conv
                        }
                }
            }
    });
    Ok(mail)
}

fn eligible_with(store: &Store, s: &Session, target: Target<'_>) -> Res<Vec<Msg>> {
    let mut mail = eligible_unisolated_with(store, s, target)?;
    match mail.iter().position(|m| m.wake) {
        Some(idx) if is_peer_msg(&mail[idx]) => Ok(vec![mail.remove(idx)]),
        _ => {
            mail.retain(|m| !is_peer_msg(m));
            Ok(mail)
        }
    }
}

fn try_pending(id: &str) -> Res<Vec<Msg>> {
    Ok(list(id)?.into_iter().filter(|(_, s)| *s == Stage::Pending).map(|(m, _)| m).collect())
}

/// Scheduled and not due yet, the earliest first (marked ◷ in the list; a session that has any isn't stopped while idle)
pub fn scheduled(id: &str) -> Vec<Msg> {
    let mut v: Vec<Msg> = list(id).unwrap_or_default().into_iter().filter(|(_, s)| *s == Stage::Scheduled).map(|(m, _)| m).collect();
    if !v.is_empty() {
        let Ok(store) = Store::open() else { return vec![] };
        let Ok(policy) = store.visibility_policy() else { return vec![] };
        match store.raw_get_exact(id).ok().flatten() {
            Some(target) => v.retain(|m| is_deliverable(&store, &policy, &target, m)),
            None => return vec![],
        }
    }
    v.sort_by_key(|m| m.at);
    v
}

/// Scheduled messages in the inbox that aren't due yet (see [`scheduled`]), listed like the ones it scheduled itself
pub fn scheduled_as_due(id: &str) -> Vec<Due> {
    scheduled(id)
        .into_iter()
        .map(|m| Due { cron: String::new(), recurring: false, prompt: m.text, next: Some(m.at), inbox: true })
        .collect()
}

/// Whether there's anything to wake it for
pub fn wants_wake(id: &str) -> bool {
    let Ok(store) = Store::open() else { return false };
    let Ok(Some(s)) = store.raw_get_exact(id) else { return false };
    pending_deliverable(&store, &s).is_ok_and(|mail| mail.iter().any(|m| m.wake))
}

/// Puts a message into `m.to`'s inbox, filling in the id and time; if the same sender said too much within 10 minutes,
/// it's stored without waking. Returns the message put in
pub fn post(mut m: Msg) -> Res<Msg> {
    if m.id.is_empty() {
        m.id = format!("m{}", paths::short_id());
    }
    m.ts = paths::now();
    let is_peer = is_peer_msg(&m);
    let braked = {
        let _l = lock(&m.to)?;
        let msgs = all(&m.to)?;
        if is_peer
            && let Some(p) = m.peer.as_ref()
            && !p.request_id.is_empty()
            && !p.state.is_empty()
            && let Some(existing) = msgs.iter().find(|x| {
                is_peer_msg(x) && x.peer.as_ref().is_some_and(|ep| ep.request_id == p.request_id && ep.state == p.state)
            })
        {
            return Ok(existing.clone());
        }
        while msgs.iter().any(|existing| existing.id == m.id) {
            m.id = format!("m{}", paths::short_id());
        }
        if is_peer {
            append_locked(&m.to, msgs, std::slice::from_ref(&m))?;
            false
        } else {
            let recent = msgs
                .iter()
                .filter(|x| !is_peer_msg(x) && x.from == m.from && m.ts.saturating_sub(x.ts) < BRAKE_SECS)
                .count();
            let braked = m.wake && recent >= BRAKE;
            m.wake &= !braked;
            append_locked(&m.to, msgs, std::slice::from_ref(&m))?;
            braked && recent == BRAKE
        }
    };
    sent(&m);
    // The message that just hit the brake: tell you once (not again for the ones after)
    if braked {
        event::emit("message.throttled", &m.to, json!({ "from": m.from, "count": BRAKE, "secs": BRAKE_SECS }));
    }
    Ok(m)
}

/// Adds `new` to the end of `to`'s inbox, tidying it once it's grown big (call under the lock; `msgs` is what's in it now)
fn append_locked(to: &str, mut msgs: Vec<Msg>, new: &[Msg]) -> Res<()> {
    msgs.extend_from_slice(new);
    if msgs.len() >= TIDY_AT {
        return tidy(to, msgs);
    }
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(file(to)).map_err(mail_error)?;
    let mut text = Vec::new();
    for m in new {
        serde_json::to_writer(&mut text, m).map_err(mail_error)?;
        text.push(b'\n');
    }
    f.write_all(&text).map_err(mail_error)
}

/// The `message.sent` line in the event stream
fn sent(m: &Msg) {
    let or_null = |s: &str| if s.is_empty() { Value::Null } else { json!(s) };
    let at = if m.at == 0 { Value::Null } else { json!(m.at) };
    let text = valid_peer_bell(m).map(format_peer_bell).unwrap_or_else(|| clip(&m.text, 200));
    let data = json!({
        "id": m.id, "from": m.from, "kind": m.kind, "what": or_null(&m.what), "wake": m.wake, "text": text, "at": at,
        "via": or_null(&m.via),
    });
    event::emit("message.sent", &m.to, data);
}

/// What Claude passed `to` straight from other Claude sessions (SendMessage), read from its record when a turn ends
/// ([`Agent::turn_record`]): put in its inbox as already delivered, so `aca inbox` and plugins see them alongside aca's own
/// (`message.sent` with `via`, then `message.delivered` with `how` = native). Taken once each, by Claude's own id for it.
/// The sender is the session whose Claude inbox socket ([`Run::peer`]) belongs to the process Claude checked; when aca
/// doesn't know it (started outside aca, or before aca recorded sockets), `who` keeps the name Claude has for it
pub fn native(to: &str, got: Vec<agent::Native>) {
    if got.is_empty() {
        return;
    }
    let senders = with_socket(to);
    let Ok(_l) = lock(to) else { return };
    let Ok(msgs) = all(to) else { return };
    let mut new: Vec<Msg> = vec![];
    for n in got {
        let id = format!("c{}", n.id.chars().filter(char::is_ascii_hexdigit).take(8).collect::<String>());
        if msgs.iter().chain(&new).any(|m| m.id == id) {
            continue;
        }
        let from = senders.iter().find(|(_, r)| sent_by(r, &n));
        new.push(Msg {
            id,
            ts: n.ts,
            from: from.map(|(s, _)| s.id.clone()).unwrap_or_default(),
            who: from.map_or_else(|| format!("「{}」claude", n.name), |(s, r)| who(s, r)),
            to: to.to_string(),
            kind: "msg".into(),
            via: NATIVE.into(),
            text: n.text,
            ..Default::default()
        });
    }
    if new.is_empty() {
        return;
    }
    if let Err(e) = append_locked(to, msgs, &new) {
        eprintln!("{e}");
        return;
    }
    new.iter().for_each(sent);
    if let Err(e) = mark_locked(to, &new.iter().map(|m| m.id.clone()).collect::<Vec<_>>(), "native") {
        eprintln!("{e}");
    }
}

/// The sessions whose Claude has told aca its inbox socket, the most recently active first (a socket's name is a process id,
/// and one can be reused by a later process)
fn with_socket(to: &str) -> Vec<(Session, Run)> {
    let Ok(store) = Store::open() else { return vec![] };
    let Ok(policy) = store.visibility_policy() else { return vec![] };
    let target = store.raw_get_exact(to).ok().flatten();
    let mut v: Vec<(Session, Run)> = store
        .raw_sessions(false)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| {
            target
                .as_ref()
                .is_some_and(|t| policy.can_see_session(&crate::acl::Actor::session(&t.id, &t.group), &s.group))
        })
        .map(|s| {
            let r = runtime::load(&s.id);
            (s, r)
        })
        .filter(|(_, r)| !r.peer.is_empty())
        .collect();
    v.sort_by_key(|(_, r)| std::cmp::Reverse(r.ts));
    v
}

/// Whether `n` came from the Claude whose socket this is: by the process Claude checked, else by the address it gives
fn sent_by(r: &Run, n: &agent::Native) -> bool {
    match n.pid {
        0 => !n.addr.is_empty() && r.peer == n.addr,
        pid => std::path::Path::new(&r.peer).file_stem().is_some_and(|f| *f == *pid.to_string()),
    }
}

/// Tidy: keep every undelivered one and only the latest few delivered; the delivered ids on record are trimmed to the
/// ones still there too (call under the lock)
fn tidy(id: &str, msgs: Vec<Msg>) -> Res<()> {
    let mut l = ledger(id)?;
    let done: Vec<usize> = msgs.iter().enumerate().filter(|(_, m)| stage(&l, m) == Stage::Got).map(|(i, _)| i).collect();
    let drop: std::collections::HashSet<usize> = done[..done.len().saturating_sub(KEEP_DONE)].iter().copied().collect();
    let kept: Vec<Msg> = msgs.into_iter().enumerate().filter(|(i, _)| !drop.contains(i)).map(|(_, m)| m).collect();
    let mut text = String::new();
    for m in &kept {
        text.push_str(&serde_json::to_string(m).map_err(mail_error)?);
        text.push('\n');
    }
    paths::write_atomic(&file(id), &text).map_err(mail_error)?;
    l.got.retain(|x| kept.iter().any(|m| &m.id == x));
    l.queued.retain(|x| kept.iter().any(|m| &m.id == x));
    l.preparing_ids.clear();
    // The message file is committed. A failed prune only leaves stale ids. Reporting a failed
    // post here would cause the sender to retry a message already in the inbox.
    if let Err(e) = save(id, &l) {
        eprintln!("{e}");
    }
    prune_diag(id, &kept);
    Ok(())
}

fn prune_diag(id: &str, kept: &[Msg]) {
    let Ok(Some(_dl)) = try_diag_lock(id) else { return };
    let Ok(entries) = read_diag(id) else { return };
    if entries.len() <= 2000 {
        return;
    }
    let kept_ids: std::collections::HashSet<&str> = kept.iter().map(|m| m.id.as_str()).collect();
    let keep_tail_from = entries.len().saturating_sub(500);
    let mut text = String::new();
    for (i, e) in entries.iter().enumerate() {
        if (i >= keep_tail_from || kept_ids.contains(e.msg_id.as_str()))
            && let Ok(line) = serde_json::to_string(e)
        {
            text.push_str(&line);
            text.push('\n');
        }
    }
    let _ = paths::write_atomic(&diag_file(id), &text);
}

fn record_receipt_diag(
    id: &str,
    fresh: &[String],
    was_unconfirmed: &std::collections::HashSet<String>,
    threads: &std::collections::HashMap<String, String>,
    how: &str,
) {
    if fresh.is_empty() || !matches!(how, "queue" | "bell" | "handoff") {
        return;
    }
    let ts = paths::now_ms();
    let attempt_id = format!("r{}", paths::short_id());
    let batch_size = Some(fresh.len());
    let entries: Vec<DeliveryDiag> = fresh
        .iter()
        .map(|mid| DeliveryDiag {
            ts,
            msg_id: mid.clone(),
            attempt_id: attempt_id.clone(),
            channel: how.into(),
            mode: None,
            phase: if was_unconfirmed.contains(mid) { "late_receipt".into() } else { "receipt".into() },
            outcome: "ok".into(),
            effect: "received".into(),
            error_class: None,
            exit_code: None,
            signal: None,
            thread: threads.get(mid).cloned(),
            batch_size,
        })
        .collect();
    record_diag(id, &entries);
}

/// Marks as delivered (call under the lock), emitting a `message.delivered` for each; already marked ones aren't emitted
/// again
fn mark_locked(id: &str, ids: &[String], how: &str) -> Res<()> {
    mark_locked_commit(id, ids, how, |_| Ok(()))
}

fn mark_locked_checked(target: &Session, expected_parent: Option<&str>, msgs: &[Msg], how: &str) -> Res<()> {
    let ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
    mark_locked_commit(&target.id, &ids, how, |tx_store| verify_batch_acl(tx_store, target, expected_parent, msgs))
}

fn mark_locked_commit<F>(id: &str, ids: &[String], how: &str, check: F) -> Res<()>
where
    F: FnOnce(&Store) -> Res<()>,
{
    let mut l = ledger(id)?;
    let fresh: Vec<String> = ids.iter().filter(|x| !l.got.contains(x)).cloned().collect();
    if fresh.is_empty() {
        return Ok(());
    }
    let was_unconfirmed: std::collections::HashSet<String> =
        fresh.iter().filter(|x| l.unconfirmed.contains(x)).cloned().collect();
    let threads: std::collections::HashMap<String, String> =
        l.batches.iter().flat_map(|b| b.ids.iter().map(|mid| (mid.clone(), b.thread.clone()))).collect();
    l.got.extend(fresh.iter().cloned());
    l.unconfirmed.retain(|x| !ids.contains(x));
    l.queued.retain(|x| !ids.contains(x));
    l.preparing_ids.clear();
    l.batches.retain(|b| !b.ids.iter().any(|x| ids.contains(x)));
    save_checked(id, &l, check)?;
    record_receipt_diag(id, &fresh, &was_unconfirmed, &threads, how);
    for x in &fresh {
        event::emit("message.delivered", id, json!({ "id": x, "how": how }));
    }
    Ok(())
}

pub fn mark(id: &str, ids: &[String], how: &str) -> Res<()> {
    let _l = lock(id)?;
    for attempt in 0..2 {
        let store = Store::open()?;
        let Some(me) = store.raw_get_exact(id)? else {
            return Err(tr!("没有会话 {id}", "no session {id}"));
        };
        if me.history != 0 || me.archived != 0 {
            return Ok(());
        }
        if !matches!(agent::of(&crate::config::load(), &me)?.0.delivery(), Delivery::Bell | Delivery::Keep) {
            return Ok(());
        }
        let matching: Vec<_> =
            eligible_unisolated_with(&store, &me, Target::Local)?.into_iter().filter(|m| ids.contains(&m.id)).collect();
        if matching.is_empty() {
            return Ok(());
        }
        match mark_locked_checked(&me, None, &matching, how) {
            Ok(()) => return Ok(()),
            Err(e) if is_acl_revoked(&e) && attempt == 0 => continue,
            Err(e) if is_acl_revoked(&e) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The doorbell rang: take every undelivered one out and mark them delivered in a single phase (no post-got rollback).
/// Only taken if there's one to wake for; if there are only non-waking ones, leave them to be carried along next time
pub fn take(id: &str) -> Res<Vec<Msg>> {
    let _l = lock(id)?;
    for attempt in 0..2 {
        if runtime::load(id).opening_mail.is_some() {
            return Ok(vec![]);
        }
        let store = Store::open()?;
        let Some(me) = store.raw_get_exact(id)? else {
            return Err(tr!("没有会话 {id}", "no session {id}"));
        };
        if me.history != 0 || me.archived != 0 {
            return Ok(vec![]);
        }
        if !matches!(agent::of(&crate::config::load(), &me)?.0.delivery(), Delivery::Bell | Delivery::Keep) {
            return Ok(vec![]);
        }
        let p = eligible_with(&store, &me, Target::Local)?;
        if !p.iter().any(|m| m.wake) {
            return Ok(vec![]);
        }
        let parent = visible_parent(&store, &me);
        let ids: Vec<String> = p.iter().map(|m| m.id.clone()).collect();
        match mark_locked_commit(&me.id, &ids, "bell", |tx_store| {
            verify_batch_acl(tx_store, &me, Some(&parent), &p)
        }) {
            Ok(()) => return Ok(p),
            Err(e) if is_acl_revoked(&e) => {
                let attempt_id = format!("r{}", paths::short_id());
                record_batch_diag(
                    &me.id,
                    &ids,
                    &attempt_id,
                    "bell",
                    None,
                    "rolled_back",
                    "held",
                    "none",
                    Some("acl_revoked"),
                    None,
                    None,
                    None,
                );
                if attempt == 0 {
                    continue;
                }
                return Ok(vec![]);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(vec![])
}

fn digest_bytes(input: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(input.as_bytes()).into()
}

/// Record a recoverable pre-emit reservation (`preparing_ids`, treated as `Pending`) while verifying target session,
/// batch ACL, and `visible_parent` inside SQLite's write tx.
fn reserve_queue_prepare(target: &Session, expected_parent: &str, msgs: &[Msg]) -> Res<Vec<String>> {
    let mut l = ledger(&target.id)?;
    let ids: Vec<_> = msgs.iter().map(|m| m.id.clone()).collect();
    l.preparing_ids = ids.clone();
    save_checked(&target.id, &l, |tx_store| verify_batch_acl(tx_store, target, Some(expected_parent), msgs))?;
    Ok(ids)
}

/// Atomically promote a prepared queue batch into `unconfirmed` + `batches` right at the output boundary
/// (immediately before releasing `_mail` and spawning `enqueue`), verifying target session, batch ACL, and
/// `visible_parent` inside SQLite's `BEGIN IMMEDIATE` write tx.
fn promote_queue_checked(
    target: &Session,
    expected_parent: &str,
    thread: &str,
    msgs: &[Msg],
    input: &str,
) -> Res<(Vec<String>, String)> {
    let mut l = ledger(&target.id)?;
    let ids: Vec<_> = msgs.iter().map(|m| m.id.clone()).collect();
    let tag = format!("[aca queue {} {}]", paths::uuid4(), ids.join(","));
    let wire = if msgs.len() == 1 && is_peer_msg(&msgs[0]) {
        format!("{input} {tag}")
    } else {
        format!("{input}\n{tag}")
    };
    l.preparing_ids.clear();
    for id in &ids {
        if !l.unconfirmed.contains(id) {
            l.unconfirmed.push(id.clone());
        }
    }
    l.batches.push(QueueBatch { thread: thread.into(), ids: ids.clone(), tag, digest: digest_bytes(&wire) });
    save_checked(&target.id, &l, |tx_store| verify_batch_acl(tx_store, target, Some(expected_parent), msgs))?;
    Ok((ids, wire))
}

fn queued(id: &str, ids: &[String]) -> Res<Sent> {
    if !session_or_inbox_alive(id) {
        return Ok(Sent::Unconfirmed);
    }
    let _mail = lock(id)?;
    if !session_or_inbox_alive(id) {
        return Ok(Sent::Unconfirmed);
    }
    let mut l = ledger(id)?;
    if ids.iter().all(|x| l.got.contains(x)) {
        return Ok(Sent::Delivered);
    }
    if !l.batches.iter().any(|b| b.ids == ids) {
        return Ok(Sent::Unconfirmed);
    }
    l.preparing_ids.clear();
    l.unconfirmed.retain(|x| !ids.contains(x));
    l.queued.extend(ids.iter().filter(|x| !l.got.contains(x)).cloned());
    save(id, &l)?;
    Ok(Sent::Queued)
}

pub fn remove(id: &str) {
    if let Ok(store) = Store::open() {
        let _ = store.forget_receipts(id);
    }
    // Bounded serialization with mailbox and diagnostic locks before unlinking data files,
    // then unlink the lock files while still holding them (combined with inode check in `try_lock_path_bounded`
    // and liveness check in `session_or_inbox_alive`) so concurrent or late writers never resurrect orphaned files.
    // Never recursively delete unexpected non-empty directories (`remove_dir_all` is forbidden).
    let remove_entry = |p: PathBuf| {
        let Ok(meta) = std::fs::symlink_metadata(&p) else { return };
        if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
            if let Err(e) = std::fs::remove_dir(&p) {
                eprintln!("aca: preserving unexpected non-empty inbox directory {}: {e}", p.display());
            }
        } else {
            let _ = std::fs::remove_file(&p);
        }
    };
    let mail_lock_path = paths::inbox_dir().join(format!("{id}.lock"));
    let _mail = try_lock_path_bounded(&mail_lock_path, REMOVE_LOCK_TIMEOUT).ok().flatten();
    let _diag = try_lock_path_bounded(&diag_lock_file(id), REMOVE_LOCK_TIMEOUT).ok().flatten();
    for ext in ["jsonl", "state", "receipts", "bell", "shift", "diag.jsonl"] {
        remove_entry(paths::inbox_dir().join(format!("{id}.{ext}")));
    }
    remove_entry(kick_file(id));
    remove_notice_artifacts(id);
    remove_retry_lock(id);
    for ext in ["diag.lock", "lock"] {
        remove_entry(paths::inbox_dir().join(format!("{id}.{ext}")));
    }
}

const RETRY_BACKOFF_SECS: &[u64] = &[5, 10, 20, 40, 60];
pub(crate) const MAX_RETRY_TTL_SECS: u64 = 1800;
pub(crate) const STOP_RETRY_WAIT_MS: u64 = 2000;
const STOP_RETRY_POLL_MS: u64 = 50;

static HELD_RETRY_LOCKS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

std::thread_local! {
    static RETRY_RESCHEDULE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RetryLockInfo {
    pid: u32,
    run_gen: u64,
    started_at: u64,
}

fn retry_backoff_secs(attempt: u32) -> u64 {
    let idx = attempt.saturating_sub(1) as usize;
    *RETRY_BACKOFF_SECS.get(idx).unwrap_or(&60)
}

pub(crate) fn self_holds_retry_lock(id: &str) -> bool {
    HELD_RETRY_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).contains(id)
}

enum RetryLockOutcome {
    Acquired(RetryLockGuard),
    AlreadyLocked,
    Error,
}

struct RetryLockGuard {
    id: String,
    _file: std::fs::File,
}

impl RetryLockGuard {
    #[cfg(test)]
    fn acquire(id: &str, run_gen: u64, started_at: u64) -> Option<Self> {
        match Self::acquire_outcome(id, run_gen, started_at) {
            RetryLockOutcome::Acquired(g) => Some(g),
            RetryLockOutcome::AlreadyLocked | RetryLockOutcome::Error => None,
        }
    }

    fn acquire_outcome(id: &str, run_gen: u64, started_at: u64) -> RetryLockOutcome {
        use std::io::Write;
        if runtime::check_id(id).is_err() {
            return RetryLockOutcome::Error;
        }
        if ensure_safe_subdir(&paths::inbox_dir(), &["retry"]).is_err() {
            return RetryLockOutcome::Error;
        }
        let path = paths::retry_lock_file(id);
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && (meta.file_type().is_symlink() || !meta.file_type().is_file())
        {
            return RetryLockOutcome::Error;
        }
        #[cfg(unix)]
        let mut f = {
            use std::os::unix::fs::OpenOptionsExt;
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
            {
                Ok(f) => f,
                Err(_) => return RetryLockOutcome::Error,
            }
        };
        #[cfg(not(unix))]
        let mut f = match std::fs::OpenOptions::new().read(true).write(true).create(true).open(&path) {
            Ok(f) => f,
            Err(_) => return RetryLockOutcome::Error,
        };
        match f.metadata() {
            Ok(m) if m.file_type().is_file() => {}
            _ => return RetryLockOutcome::Error,
        }
        match f.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return RetryLockOutcome::AlreadyLocked,
            Err(std::fs::TryLockError::Error(_)) => return RetryLockOutcome::Error,
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(fd_meta) = f.metadata() else {
                return RetryLockOutcome::Error;
            };
            let Ok(cur_meta) = std::fs::symlink_metadata(&path) else {
                return RetryLockOutcome::Error;
            };
            if !cur_meta.file_type().is_file() || cur_meta.dev() != fd_meta.dev() || cur_meta.ino() != fd_meta.ino() {
                return RetryLockOutcome::Error;
            }
        }
        let info = RetryLockInfo { pid: std::process::id(), run_gen, started_at };
        if let Ok(encoded) = serde_json::to_string(&info) {
            use std::io::Seek;
            let _ = f.seek(std::io::SeekFrom::Start(0));
            let _ = f.set_len(0);
            let _ = f.write_all(encoded.as_bytes());
            let _ = f.flush();
        }
        HELD_RETRY_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_string());
        RetryLockOutcome::Acquired(Self { id: id.to_string(), _file: f })
    }
}

impl Drop for RetryLockGuard {
    fn drop(&mut self) {
        HELD_RETRY_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
    }
}

fn is_deliver_process_for(pid: u32, id: &str) -> bool {
    let Some(img) = crate::proc::image(pid) else { return false };
    let self_exe = crate::agent::self_exe();
    let exe_ok = img.argv.first().is_some_and(|a0| {
        let base = std::path::Path::new(a0).file_name().and_then(|n| n.to_str()).unwrap_or("");
        base == "aca" || a0 == &self_exe
    });
    exe_ok && img.argv.windows(3).any(|w| w[0] == "inbox" && w[1] == "deliver" && w[2] == id)
}

fn record_retry_diag(id: &str, error_class: &str) {
    let attempt_id = format!("r{}", paths::short_id());
    let _ = try_record_session_diag(id, &attempt_id, "retry", error_class, "held", "none", Some(error_class));
}

pub fn remove_retry_lock(id: &str) {
    if runtime::check_id(id).is_err() {
        return;
    }
    let path = paths::retry_lock_file(id);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && !meta.file_type().is_symlink()
        && meta.file_type().is_file()
    {
        let _ = std::fs::remove_file(&path);
    }
}

/// Actively stops an external retry chain holding `retry/<id>.lock`.
/// Re-entrant when called from the lock-holding chain itself (`self_holds_retry_lock` or `pid == self`).
pub fn stop_retry_chain(id: &str) -> Res<()> {
    if runtime::check_id(id).is_err() || self_holds_retry_lock(id) {
        return Ok(());
    }
    let path = paths::retry_lock_file(id);
    let Ok(meta) = std::fs::symlink_metadata(&path) else { return Ok(()) };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Ok(());
    }
    #[cfg(unix)]
    let open_lock = || {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
    };
    #[cfg(not(unix))]
    let open_lock = || std::fs::OpenOptions::new().read(true).write(true).open(&path);

    let f = match open_lock() {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Ok(()),
    };
    match f.try_lock() {
        Ok(()) => return Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => {}
        Err(std::fs::TryLockError::Error(_)) => return Ok(()),
    }
    let info: Option<RetryLockInfo> = read_regular_nonblocking(&path)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok());
    if let Some(ref i) = info {
        if i.pid == std::process::id() {
            return Ok(());
        }
        #[cfg(unix)]
        if i.pid > 1 && is_deliver_process_for(i.pid, id) {
            unsafe {
                libc::kill(i.pid as i32, libc::SIGTERM);
            }
        }
    }
    let deadline = Instant::now() + Duration::from_millis(STOP_RETRY_WAIT_MS);
    loop {
        if !path.exists() {
            return Ok(());
        }
        match f.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    record_retry_diag(id, "stop_retry_timeout");
                    return Ok(());
                };
                if rem.is_zero() {
                    record_retry_diag(id, "stop_retry_timeout");
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(STOP_RETRY_POLL_MS).min(rem));
            }
            Err(std::fs::TryLockError::Error(_)) => return Ok(()),
        }
    }
}

fn retry_lock_held_externally(id: &str) -> bool {
    if runtime::check_id(id).is_err() || self_holds_retry_lock(id) {
        return false;
    }
    let path = paths::retry_lock_file(id);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    #[cfg(unix)]
    let open = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
    };
    #[cfg(not(unix))]
    let open = std::fs::OpenOptions::new().read(true).write(true).open(&path);
    match open {
        Ok(f) => matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        Err(_) => false,
    }
}

fn schedule_hold_retry(id: &str, sandbox_ro: bool) {
    schedule_hold_retry_after(id, None, sandbox_ro);
}

fn schedule_hold_retry_after(id: &str, initial_after: Option<u64>, sandbox_ro: bool) {
    if self_holds_retry_lock(id) {
        RETRY_RESCHEDULE.with(|c| c.set(true));
        return;
    }
    let expect_gen = runtime::load(id).run_gen.to_string();
    let args = ["--attempt", "1", "--expect-gen", expect_gen.as_str()];
    let after = initial_after.unwrap_or(0);
    if sandbox_ro {
        let _ = later_via_host_tmux(id, after, &args);
    } else {
        later(id, after, &args);
    }
}

const NOTICE_INLINE_MAX_BYTES: usize = 4 * 1024;
const NOTICE_SNAPSHOT_MAX_BYTES: usize = 1024 * 1024;
const NOTICE_TRUNCATE_MARKER: &str = "\n[truncated at 1 MiB]";
const NOTICE_ROTATE_MAX_FILES: usize = 64;

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PendingNotice {
    run_gen: u64,
    turn: u64,
    prompt_id: String,
    text: String,
}

/// Ensures `root` exists as a directory (allowing symlinks on ancestor paths such as GNU Stow `HOME`,
/// symlinked `ACA_HOME`, or macOS `/var -> /private/var`), then walks only `aca`-owned `rel_segments`
/// below `root` refusing any symlink or non-directory component.
fn ensure_safe_subdir(root: &std::path::Path, rel_segments: &[&str]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(root)?;
    if !std::fs::metadata(root)?.is_dir() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "root path is not a directory"));
    }
    let mut cur = root.to_path_buf();
    for seg in rel_segments {
        if seg.is_empty() || *seg == "." || *seg == ".." || seg.contains(['/', '\\']) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid relative segment"));
        }
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "refusing symlink or non-directory"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    std::fs::DirBuilder::new().mode(0o700).create(&cur)?;
                }
                #[cfg(not(unix))]
                {
                    std::fs::create_dir(&cur)?;
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(cur)
}

fn ensure_notice_parent_dir(parent_sid: &str) -> std::io::Result<PathBuf> {
    if runtime::check_id(parent_sid).is_err() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid parent session id"));
    }
    ensure_safe_subdir(&paths::inbox_dir(), &["notices", parent_sid])
}

fn write_private_nofollow_in(
    root: &std::path::Path,
    rel_segments: &[&str],
    file_name: &str,
    bytes: &[u8],
) -> std::io::Result<PathBuf> {
    use std::io::Write;
    let dir = ensure_safe_subdir(root, rel_segments)?;
    let path = dir.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "refusing symlink or non-regular target"));
    }
    let tmp = dir.join(format!(".tmp-{}-{}", std::process::id(), paths::short_id()));
    #[cfg(unix)]
    let mut f = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?
    };
    #[cfg(not(unix))]
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(f);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "refusing symlink or non-regular target"));
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(path)
}

fn cap_notice_snapshot(text: &str) -> String {
    if text.len() <= NOTICE_SNAPSHOT_MAX_BYTES {
        return text.to_string();
    }
    let limit = NOTICE_SNAPSHOT_MAX_BYTES.saturating_sub(NOTICE_TRUNCATE_MARKER.len());
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + NOTICE_TRUNCATE_MARKER.len());
    out.push_str(&text[..end]);
    out.push_str(NOTICE_TRUNCATE_MARKER);
    out
}

fn protected_snapshot_names(parent_sid: &str, keep_name: &str) -> std::collections::HashSet<String> {
    let mut keep = std::collections::HashSet::new();
    keep.insert(keep_name.to_string());
    let Ok(msgs) = all(parent_sid) else { return keep };
    let l = ledger(parent_sid).unwrap_or_default();
    let dir_prefix = paths::notice_dir(parent_sid).to_string_lossy().into_owned();
    for m in msgs {
        if m.kind != "notice" {
            continue;
        }
        let st = stage(&l, &m);
        if matches!(st, Stage::Pending | Stage::Unconfirmed) {
            keep.insert(format!("{}.txt", m.id));
            if let Some(idx) = m.text.find(&dir_prefix) {
                let tail = &m.text[idx + dir_prefix.len()..];
                if let Some(rest) = tail.strip_prefix('/') {
                    let fname: String = rest.chars().take_while(|c| !c.is_whitespace() && *c != '(' && *c != ')').collect();
                    if fname.ends_with(".txt") && !fname.contains('/') {
                        keep.insert(fname);
                    }
                }
            }
        }
    }
    keep
}

fn rotate_notice_snapshots(parent_sid: &str, dir: &std::path::Path, keep_name: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(std::time::SystemTime, String, PathBuf)> = vec![];
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.file_type().is_file() || meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(String::from) else { continue };
        if !name.ends_with(".txt") {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        files.push((mtime, name, path));
    }
    if files.len() <= NOTICE_ROTATE_MAX_FILES {
        return;
    }
    let protected = protected_snapshot_names(parent_sid, keep_name);
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut remaining = files.len();
    for (_, name, path) in files {
        if remaining <= NOTICE_ROTATE_MAX_FILES {
            break;
        }
        if protected.contains(&name) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            remaining -= 1;
        }
    }
}

fn write_notice_snapshot(parent_sid: &str, msg_id: &str, full_text: &str) -> Option<(PathBuf, String)> {
    use sha2::{Digest, Sha256};
    let dir = ensure_notice_parent_dir(parent_sid).ok()?;
    let file_name = format!("{msg_id}.txt");
    let body = cap_notice_snapshot(full_text);
    let path = write_private_nofollow_in(&paths::inbox_dir(), &["notices", parent_sid], &file_name, body.as_bytes()).ok()?;
    let sha256 = format!("{:x}", Sha256::digest(body.as_bytes()));
    rotate_notice_snapshots(parent_sid, &dir, &file_name);
    Some((path, sha256))
}

pub(crate) fn save_pending_notice(sid: &str, run_gen: u64, turn: u64, prompt_id: &str, text: &str) {
    if runtime::check_id(sid).is_err() || text.trim().is_empty() || prompt_id.is_empty() {
        return;
    }
    let payload = PendingNotice { run_gen, turn, prompt_id: prompt_id.to_string(), text: text.to_string() };
    let Ok(encoded) = serde_json::to_string(&payload) else { return };
    let file_name = format!(".pending-{sid}.json");
    let _ = write_private_nofollow_in(&paths::inbox_dir(), &["notices"], &file_name, encoded.as_bytes());
}

pub(crate) fn take_pending_notice(sid: &str, run_gen: u64, turn: u64, prompt_id: &str) -> Option<String> {
    if runtime::check_id(sid).is_err() {
        return None;
    }
    let path = paths::notice_pending_file(sid);
    let raw = read_regular_nonblocking(&path).ok().flatten();
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && !meta.file_type().is_symlink()
        && meta.file_type().is_file()
    {
        let _ = std::fs::remove_file(&path);
    }
    let pending: PendingNotice = serde_json::from_str(&raw?).ok()?;
    if pending.run_gen != run_gen || pending.turn != turn || pending.prompt_id.is_empty() || pending.prompt_id != prompt_id {
        return None;
    }
    (!pending.text.trim().is_empty()).then_some(pending.text)
}

pub(crate) fn clear_pending_notice(sid: &str) {
    if runtime::check_id(sid).is_err() {
        return;
    }
    let path = paths::notice_pending_file(sid);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && !meta.file_type().is_symlink()
        && meta.file_type().is_file()
    {
        let _ = std::fs::remove_file(&path);
    }
}

/// Safely removes notice snapshot artifacts and pending notice file for `id` without `remove_dir_all`
/// and without following symlinks.
pub fn remove_notice_artifacts(id: &str) {
    if runtime::check_id(id).is_err() {
        return;
    }
    clear_pending_notice(id);
    let dir = paths::notice_dir(id);
    let Ok(meta) = std::fs::symlink_metadata(&dir) else { return };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(emeta) = std::fs::symlink_metadata(&path) else { continue };
            let is_txt = path.extension().and_then(|e| e.to_str()) == Some("txt");
            if is_txt && emeta.file_type().is_file() && !emeta.file_type().is_symlink() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    let _ = std::fs::remove_dir(&dir);
}

fn extract_turn_bounded_fulltext(ev: &str, v: &Value, r: &Run) -> Option<String> {
    let non_empty = |s: Option<&str>| s.filter(|x| !x.trim().is_empty()).map(String::from);
    match ev {
        "turn.done" => non_empty(v["last_assistant_message"].as_str()),
        "turn.failed" => non_empty(v["last_assistant_message"].as_str())
            .or_else(|| non_empty(v["error"].as_str()))
            .or_else(|| non_empty(v["message"].as_str()))
            .or_else(|| non_empty(Some(r.error.as_str()))),
        "agent.waiting" => non_empty(v["message"].as_str()).or_else(|| non_empty(Some(r.ask.as_str()))),
        _ => None,
    }
}

fn ago(secs: u64) -> String {
    match secs {
        0..60 => "刚刚".into(),
        60..3600 => format!("{} 分钟前", secs / 60),
        3600..86400 => format!("{} 小时前", secs / 3600),
        _ => format!("{} 天前", secs / 86400),
    }
}

fn what_said(what: &str) -> &'static str {
    match what.strip_prefix("task.").unwrap_or(what) {
        "turn.done" => "跑完一轮",
        "turn.failed" => "出错了",
        "agent.exited" => "退出了",
        "agent.waiting" => "在等确认",
        _ => "有动静",
    }
}

/// The text the doorbell (Claude) takes, which it sees as a system message: lists the messages together, with who sent
/// each, how long ago, and how to reply. Notices only say what happened and where to look, never "go do X": phrased as a
/// command, the model may take it as a suspicious instruction. Messages from the session that delegated it (`parent`)
/// are marked as assigned work: unmarked, Claude takes a request to run a command as an outsider's instruction and won't
/// (tested on 2.1.295). `hears_done` = the parent gets a notice when this turn finishes: answering in place sends it
/// back, no need for another `aca msg`
pub fn render(msgs: &[Msg], now: u64, parent: &str, hears_done: bool) -> String {
    render_bell(msgs, now, parent, hears_done, false)
}

fn render_bell(msgs: &[Msg], now: u64, parent: &str, hears_done: bool, router: bool) -> String {
    if let [m] = msgs
        && is_peer_msg(m)
    {
        return valid_peer_bell(m).map(format_peer_bell).unwrap_or_default();
    }
    let ids: Vec<&str> = msgs.iter().map(|m| m.id.as_str()).collect();
    let mut out = format!("{} 条新消息({})", msgs.len(), ids.join(" "));
    if !router {
        out.push_str("· 全部:aca inbox");
    }
    for (i, m) in msgs.iter().enumerate() {
        if is_peer_msg(m) {
            if let Some(p) = valid_peer_bell(m) {
                out += &format!("\n{}. {}", i + 1, format_peer_bell(p));
            }
            continue;
        }
        let when = ago(now.saturating_sub(m.ts));
        let who = if m.from == "you" { "用户(在会话外面)".to_string() } else { m.who.clone() };
        if m.kind == "notice" {
            out += &format!("\n{}. {who} · {} · {when}\n   {}", i + 1, what_said(&m.what), m.text.replace('\n', "\n   "));
        } else if m.from == m.to {
            out += &format!("\n{}. 你自己 · 定时到点了 · {when}定的\n   「{}」", i + 1, m.text.replace('\n', "\n   "));
        } else {
            let back = match m.from.as_str() {
                "you" => String::new(),
                f if f == parent && hears_done => "  派你干活的会话交代的:直接在这里做、在这里回答,这一轮跑完它会收到你最后一句".into(),
                f if f == parent && router => "  派你干活的会话交代的:直接在这里做".into(),
                _ if router => String::new(),
                f if f == parent => format!("  派你干活的会话交代的:直接在这里做;要回它用 aca msg {f} \"…\""),
                f => format!("  回话:aca msg {f} \"…\""),
            };
            out += &format!("\n{}. {who} · 发来一句话 · {when}\n   「{}」{back}", i + 1, m.text.replace('\n', "\n   "));
        }
    }
    out
}

/// The text delivered by queueing / typing: to the agent it's just a user message, so only the message itself goes in.
/// What you send goes as is; from a session, a line in front says who; a notice says what happened. It doesn't say "this
/// was forwarded from another session, not typed by the user", and doesn't teach it how to reply: Codex takes those as
/// injection and won't comply; with just one line saying which session it's from, it complies (tested on 0.162). `parent`
/// = the session that delegated the receiving session
fn render_as_input(msgs: &[Msg], now: u64, parent: &str) -> String {
    if let [m] = msgs
        && is_peer_msg(m)
    {
        return valid_peer_bell(m).map(format_peer_bell).unwrap_or_default();
    }
    let one = |m: &Msg| {
        if is_peer_msg(m) {
            return valid_peer_bell(m).map(format_peer_bell).unwrap_or_default();
        }
        match (m.kind.as_str(), m.from.as_str()) {
            ("notice", _) => format!("[aca] {} {} · {}\n{}", m.who, what_said(&m.what), ago(now.saturating_sub(m.ts)), m.text),
            (_, "you") => m.text.clone(),
            (_, f) if f == m.to => format!("[aca] 定时到点了(你 {}定的):\n{}", ago(now.saturating_sub(m.ts)), m.text),
            (_, f) if f == parent => format!("[aca] 派你干活的会话 {} 说:\n{}", m.who, m.text),
            _ => format!("[aca] 来自会话 {}:\n{}", m.who, m.text),
        }
    };
    msgs.iter().map(one).collect::<Vec<_>>().join("\n\n")
}

/// Whether the session that delegated it gets a notice when this turn finishes (see [`render`])
fn hears_done_with(cfg: &Config, s: &Session, notify: &str) -> bool {
    !s.parent.is_empty() && wanted(notify, &cfg.inbox.notify, "done")
}

fn bound(r: &Run, pane: &backend::Pane) -> bool {
    r.queue_binding.as_ref().is_some_and(|(thread, handle, pid)| {
        !thread.is_empty() && *thread == r.conv && *handle == pane.pane && *pid == pane.pid && !pane.dead
    })
}

/// A thread claimed by two live sessions cannot identify the intended recipient.
pub(crate) fn verified_pane(id: &str, r: &Run) -> Option<String> {
    verified_in(&backend::get().panes(), id, r)
}

fn verified_in(panes: &[backend::Pane], id: &str, r: &Run) -> Option<String> {
    let pane = backend::agent_pane(panes, id)?;
    if !r.current_shift() || !bound(r, pane) {
        return None;
    }
    for other in panes.iter().filter(|p| !p.id.is_empty() && !p.dead && p.id != id) {
        let peer = runtime::load(&other.id);
        if peer.conv == r.conv && bound(&peer, other) {
            return None;
        }
    }
    Some(pane.pane.clone())
}

fn queue_target(s: &Session, r: &Run, pane: &str) -> bool {
    (s.conv.is_empty() || s.conv == r.conv) && verified_pane(&s.id, r).as_deref() == Some(pane)
}

/// Match a complete ACA-generated queue input, never a substring or an untagged body.
fn match_queued_batch(l: &Ledger, thread: &str, prompt: &str) -> Vec<String> {
    l.batches
        .iter()
        .find(|b| {
            b.thread == thread
                && prompt
                    .strip_suffix(&b.tag)
                    .is_some_and(|prefix| prefix.ends_with('\n') || prefix.ends_with(' '))
                && b.digest == digest_bytes(prompt)
                && b.ids.iter().all(|x| l.queued.contains(x) || l.unconfirmed.contains(x))
        })
        .map(|b| b.ids.clone())
        .unwrap_or_default()
}

fn queued_in(id: &str, thread: Option<&str>, prompt: &str) -> Vec<String> {
    let Some(thread) = thread.filter(|t| !t.is_empty()) else { return vec![] };
    let r = runtime::load(id);
    if r.conv != thread || verified_pane(id, &r).is_none_or(|p| backend::get().self_pane().as_ref() != Some(&p)) {
        return vec![];
    }
    let Ok(l) = ledger(id) else { return vec![] };
    match_queued_batch(&l, thread, prompt)
}

/// How the sender is shown to people: `ab12「修登录」claude:sub`
pub fn who(s: &Session, r: &Run) -> String {
    let acct = if s.account.is_empty() { s.tool.clone() } else { format!("{}:{}", s.tool, agent::account_label(&s.account)) };
    format!("{}「{}」{acct}", s.id, status::title(s, r))
}

/// Whether to notify the parent of this: the session's own choice (`aca new --notify`) wins, otherwise the config's, and
/// if the config says nothing, nothing is notified (nobody is woken unless asked). `all` = all four
fn wanted(own: &str, default: &[String], short: &str) -> bool {
    let own: Vec<&str> = own.split(',').map(str::trim).filter(|x| !x.is_empty()).collect();
    let list: Vec<&str> = if own.is_empty() { default.iter().map(String::as_str).collect() } else { own };
    list.iter().any(|x| *x == short || *x == "all")
}

/// The text of a notice: only what happened and where to look
fn notice_text(id: &str, ev: &str, r: &Run) -> String {
    let one_line = |s: &str, n: usize| clip(&s.split_whitespace().collect::<Vec<_>>().join(" "), n);
    match ev {
        "turn.done" if r.last.trim().is_empty() => tr!("全文:aca output {id}", "Full reply: aca output {id}"),
        "turn.done" => tr!(
            "最后一句:「{}」  全文:aca output {id}",
            "Last reply: \"{}\"  Full reply: aca output {id}",
            one_line(&r.last, 120)
        ),
        "turn.failed" if r.error_kind.is_empty() => tr!("原因:{}", "Reason: {}", one_line(&r.error, 200)),
        "turn.failed" => tr!("原因:{}({})", "Reason: {} ({})", one_line(&r.error, 200), r.error_kind_said()),
        "agent.exited" => t!("它的进程退出了", "Its process exited").into(),
        _ => match r.ask_kind.as_str() {
            "choice" if r.ask_multi => tr!(
                "在问:「{}」(一次问了好几题,得在它的界面里答)",
                "Asking: \"{}\" (multiple questions at once; answer in its pane)",
                r.ask
            ),
            "choice" => {
                let opts: Vec<String> = r.ask_opts.iter().enumerate().map(|(i, o)| format!("{} {o}", i + 1)).collect();
                tr!(
                    "在问:「{}」\n选项:{}  回答:aca answer {id} <选项号>",
                    "Asking: \"{}\"\nOptions: {}  Answer: aca answer {id} <option>",
                    r.ask,
                    opts.join("  ")
                )
            }
            "permission" => tr!(
                "要你同意:{}\n回答:aca answer {id} yes|no",
                "Needs permission: {}\nAnswer: aca answer {id} yes|no",
                r.ask
            ),
            _ => tr!("在等你:{}", "Waiting for you: {}", r.ask),
        },
    }
}

/// A hook's notices, one per watched ticket and at most one ordinary parent notice.
fn notices(store: &Store, s: &Session, r: &Run, ev: &str, short: &str, cfg: &Config) -> Vec<Msg> {
    let Ok(policy) = store.visibility_policy() else { return vec![] };
    let notice = |to: String, what: &str, text| Msg {
        from: s.id.clone(),
        who: who(s, r),
        to,
        kind: "notice".into(),
        what: what.into(),
        wake: true,
        text,
        ..Default::default()
    };
    let mut out = vec![];
    for t in store.watched_by_worker(&s.id).unwrap_or_default() {
        let Some(to) = crate::task::recipient(store, &t) else { continue };
        let Some(dest) = store.raw_get_exact(&to).ok().flatten() else { continue };
        if to == s.id
            || !policy.can_deliver_notice(&dest.group, &s.group)
            || !policy.can_deliver_notice(&dest.group, &t.group)
            || crate::sandbox::cage_of_session(cfg, &dest).is_some()
        {
            continue;
        }
        let state = match ev {
            "turn.done" => t!("跑完一轮", "finished a turn").into(),
            "turn.failed" => tr!("出错:{}", "failed: {}", r.error),
            "agent.waiting" => tr!("在问:{}", "asks: {}", r.ask),
            _ => t!("进程退出", "process exited").into(),
        };
        let mut text = format!("#{} · {state}", t.n);
        if !r.last.trim().is_empty() {
            text.push_str(&tr!("\n最后一句:{}", "\nLast reply: {}", clip(&r.last, 300)));
        }
        text.push_str(&tr!("\n全文:look {}", "\nFull reply: look {}", s.id));
        out.push(notice(to, &format!("task.{ev}"), text));
    }
    if wanted(&r.notify, &cfg.inbox.notify, short)
        && let Some(parent) = store.raw_get_exact(&s.parent).ok().flatten()
        && parent.id != s.id
        && policy.can_deliver_notice(&parent.group, &s.group)
        && !out.iter().any(|m| m.to == parent.id)
        && (ev == "agent.exited" || !store.task_routers(&s.id, None).is_ok_and(|routers| routers.contains(&parent.id)))
        && crate::sandbox::cage_of_session(cfg, &parent).is_none()
    {
        out.push(notice(parent.id, ev, notice_text(&s.id, ev, r)));
    }
    out
}

pub fn notify(id: &str, ev: &str, cfg: &Config) {
    notify_with_event(id, ev, cfg, &Value::Null, false);
}

pub fn notify_with_event(id: &str, ev: &str, cfg: &Config, v: &Value, turn_bounded: bool) {
    let short = match ev {
        "turn.done" => "done",
        "turn.failed" => "failed",
        "agent.exited" => "exited",
        "agent.waiting" => "waiting",
        _ => return,
    };
    let Ok(store) = Store::open() else { return };
    let Ok(Some(s)) = store.raw_get_exact(id) else { return };
    let run = runtime::load(id);
    let full_text = if turn_bounded { extract_turn_bounded_fulltext(ev, v, &run) } else { None };
    for mut msg in notices(&store, &s, &run, ev, short, cfg) {
        let Ok(Some(to)) = store.raw_get_exact(&msg.to) else { continue };
        if bind_target(&store, cfg, &to, &mut msg).is_err() {
            continue;
        }
        if let Some(ref text) = full_text
            && to.tool != "cursor"
            && agent::tool(cfg, &to.tool).is_none_or(|t| t.kind != "cursor")
        {
            if text.len() <= NOTICE_INLINE_MAX_BYTES {
                let already_inline = (ev == "agent.waiting" && text.as_str() == run.ask)
                    || (ev == "turn.failed" && text.as_str() == run.error);
                if !already_inline {
                    msg.text.push_str(&tr!("\n全文:\n{}", "\nFull reply:\n{}", text));
                }
            } else {
                let mid = format!("m{}", paths::short_id());
                if let Some((path, sha256)) = write_notice_snapshot(&to.id, &mid, text) {
                    msg.id = mid;
                    msg.text.push_str(&tr!(
                        "\n全文快照:{} (sha256:{})",
                        "\nFull reply snapshot: {} (sha256:{})",
                        path.display(),
                        sha256
                    ));
                }
            }
        }
        match post(msg) {
            Ok(m) if m.wake => later(&m.to, 0, &[]),
            Ok(_) => {}
            Err(e) => eprintln!("{e}"),
        }
    }
}

fn user_words(text: &str, via: &str, ts: u64) -> UserWords {
    UserWords { text: text.chars().take(4000).collect(), chars: text.chars().count(), via: via.into(), ts, sent_to: vec![] }
}

pub(crate) fn opening_words(msgs: &[Msg]) -> Option<UserWords> {
    let first = msgs.iter().find(|m| m.wake)?;
    (first.from == "you" && first.carries_user_words()).then(|| user_words(&first.text, &first.via, first.ts))
}

/// Claude can escape '<' inside a paste and use its final newline as the wrapper's separator.
pub(crate) fn input_hash(text: &str) -> u64 {
    exact_input_hash(text.replace(r"<\", "<").trim_end())
}

fn exact_input_hash(text: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

fn pasted_input_hash(r: &Run, text: &str) -> u64 {
    if r.shift.is_empty() { exact_input_hash(text) } else { input_hash(text) }
}

fn typed_words(r: &mut Run, prompt: &str, now: u64) -> Option<UserWords> {
    let (submitted, words) = if r.shift.is_empty() { (prompt, prompt.into()) } else { agent::paste_text(prompt, false) };
    if let Some((hash, origin)) = r.router_input.take()
        && hash == pasted_input_hash(r, submitted)
    {
        return origin;
    }
    // A different submit leaves the opening batch for the doorbell.
    r.opening_mail = None;
    (!words.trim().is_empty() && !crate::thread::not_typed(&words)).then(|| user_words(&words, "", now))
}

/// A recipient gets the original once in this turn, even if two tool calls run concurrently.
pub(crate) fn forward(store: &Store, me: Option<&Session>, to: &str, text: &str) -> String {
    router_quote(store, me, to) + text
}

fn router_quote(store: &Store, me: Option<&Session>, to: &str) -> String {
    let Some(router) = me.filter(|s| s.id != to && crate::task::is_router(store, s)) else { return String::new() };
    let mut prefix = String::new();
    runtime::update(&router.id, |r| {
        if let Some(words) = &mut r.user_words {
            prefix = quote(words, &router.title, to);
        }
    });
    prefix
}

fn quote(words: &mut UserWords, title: &str, to: &str) -> String {
    if words.sent_to.iter().any(|id| id == to) {
        return String::new();
    }
    words.sent_to.push(to.into());
    let via = if words.via.is_empty() { t!("界面", "interface") } else { &words.via };
    let clock = crate::schedule::clock(words.ts, words.ts);
    let text: String = words.text.chars().take(1500).collect();
    let n = words.chars;
    let cut = if n > 1500 { tr!("(共 {n} 字,已截)", " ({n} characters total, truncated)") } else { String::new() };
    tr!(
        "用户对「{title}」说({via},{clock}):\n「{text}」{cut}\n{title}:",
        "The user said to “{title}” ({via}, {clock}):\n“{text}”{cut}\n{title}: "
    )
}

/// The receiving side, in its own hook (waits for nothing):
/// - The prompt matches a queue batch on its target thread: mark them delivered
/// - The turn finished, or it just started: if anything is undelivered, start a detached delivery process (for doorbell
///   tools just starting, `aca inbox watch` handles it)
pub fn on_hook(id: &str, ev: &str, prompt: &str, bell_agent: bool, thread: Option<&str>) {
    if ev == "UserPromptSubmit" {
        let Ok(_mail) = lock(id) else { return };
        let ids = queued_in(id, thread, prompt);
        let router = Store::open().is_ok_and(|st| st.router_role(id).ok().flatten().is_some());
        if router || !ids.is_empty() || runtime::load(id).router_input.is_some() {
            let queued: Vec<_> = all(id).unwrap_or_default().into_iter().filter(|m| ids.contains(&m.id)).collect();
            let mut confirmed = vec![];
            runtime::update(id, |r| {
                if !r.current_shift() {
                    return;
                }
                if prompt.starts_with("<task-notification>")
                    && prompt.contains(&format!("<summary>{}</summary>", agent::BELL_SUMMARY))
                    && let Some(via) = r.bell_via.take()
                {
                    r.turn_via = via;
                    return;
                }
                let words = if queued.is_empty() {
                    let words = typed_words(r, prompt, paths::now());
                    confirmed = r.opening_mail.take().unwrap_or_default();
                    words
                } else {
                    r.opening_mail = None;
                    opening_words(&queued)
                };
                r.turn_via = words.as_ref().map(|w| w.via.clone()).unwrap_or_default();
                if router {
                    r.user_words = words;
                }
            });
            if let Err(e) = mark_locked(id, &confirmed, "handoff") {
                eprintln!("{e}");
            }
        }
        if !ids.is_empty()
            && let Err(e) = mark_locked(id, &ids, "queue")
        {
            eprintln!("{e}");
        }
    }
    if matches!(ev, "Stop" | "StopFailure" | "Interrupt" | "SessionEnd") {
        runtime::update(id, |r| {
            if r.current_shift() && !matches!(r.status.as_str(), "running" | "waiting") {
                // Without a matching submit, release the batch for redelivery after the turn.
                r.opening_mail = None;
                r.turn_via.clear();
                r.bell_via = None;
                r.user_words = None;
            }
        });
    }
    // A compaction finishing lets through what waited for it (see `held_for_compaction`)
    let again = matches!(ev, "Stop" | "StopFailure" | "PostCompact") || (ev == "SessionStart" && !bell_agent);
    if again && wants_wake(id) {
        later(id, 1, &[]);
    }
}

/// Delivers what's waiting once in the background, right away: a compaction that held it won't come after all
pub(crate) fn deliver_soon(id: &str) {
    if wants_wake(id) {
        later(id, 0, &[]);
    }
}

/// Whether what's waiting for it is held for a compaction, and why. Every way of delivering waits (typing, the doorbell,
/// Codex's queue): what goes in during a compaction is summarized away with the rest, or lands ahead of the `/compact` meant
/// to come first. Held while:
/// - it's compacting, or a compaction is on its way ([`crate::session::compaction_hold`]): its PostCompact delivers them
///   (`on_hook`); in case none comes, a look is set for the moment the hold runs out (30 minutes after the start at the most,
///   3 after it was set on its way)
/// - its screen shows it compacting (a session with no hooks): retried via the single-locked backoff chain (5s..60s, up to 30m) while it does
/// - a compaction is left for after its turn ([`Run::compact_after`]) and it's still running or asking: its turn's end puts the
///   compaction on its way. Not running any more on the screen: retried on the single-locked backoff chain (`retry=true` keeps the
///   existing single-recheck escape once the screen looks idle); still the same then, it was interrupted (Esc reports nothing) and they go, its next turn's end compacts it
fn held_for_compaction(
    cfg: &Config,
    s: &Session,
    agent: &dyn Agent,
    r: &Run,
    loc: Option<&LiveLoc>,
    retry: bool,
    sandbox_ro: bool,
) -> Option<String> {
    let now = paths::now();
    if let Some((why, until)) = crate::session::compaction_hold(r, now) {
        if sandbox_ro {
            let _ = later_via_host_tmux(&s.id, 0, &["--at", &until.to_string()]);
        } else {
            let (before, _) = runtime::update(&s.id, |x| x.compact_wake = until);
            if before.compact_wake != until {
                later_at(&s.id, until);
            }
        }
        return Some(why.into());
    }
    let loc = loc?;
    agent.compact()?;
    if agent.compacting(&backend::capture_in(loc.kind, &loc.pane.pane)) {
        schedule_hold_retry(&s.id, sandbox_ro);
        return Some(crate::session::HELD_COMPACTING.get().into());
    }
    r.compact_after.as_ref()?;
    let why = crate::session::HELD_AFTER_TURN.get();
    let schedule_retry = || {
        schedule_hold_retry(&s.id, sandbox_ro);
    };
    match status::one_in(cfg, s, backend::of(loc.kind), Some(&loc.pane), true).state {
        State::Running | State::Ask => {
            // Hooks never said a turn is running: its end won't be reported either, look again (as `wait_turn` does)
            if !retry && !matches!(r.status.as_str(), "running" | "waiting") {
                schedule_retry();
            }
            Some(why.into())
        }
        _ if !retry => {
            schedule_retry();
            Some(why.into())
        }
        _ => None,
    }
}

/// `aca start` / `new` just started it: if anything is undelivered, deliver once a few seconds later. Doorbell tools get
/// it once they connect the doorbell themselves (`aca inbox watch`); the rest can't wait for their SessionStart — Codex's
/// is only reported after the first prompt
pub fn launched(cfg: &Config, s: &Session) {
    let bell = agent::of(cfg, s).is_ok_and(|(a, _)| a.delivery() == Delivery::Bell);
    if !bell && wants_wake(&s.id) {
        later(&s.id, 5, &[]);
    }
}

pub(crate) fn connected_bell(cfg: &Config, s: &Session) -> bool {
    runtime::load(&s.id).bell && agent::of(cfg, s).is_ok_and(|(a, _)| a.delivery() == Delivery::Bell)
}

/// Running / waiting for a confirmation: don't deliver yet; its own end-of-turn hook stays the primary 1s flush path,
/// while `schedule_on_hold` also arms the single-locked fallback backoff chain unless the caller handles wake-up itself
/// (e.g. a connected doorbell).
fn wait_turn(id: &str, schedule_on_hold: bool, why: &str) -> Res<Sent> {
    wait_turn_after(id, schedule_on_hold, why, RETRY_SECS)
}

fn wait_turn_after(id: &str, schedule_on_hold: bool, why: &str, secs: u64) -> Res<Sent> {
    wait_turn_after_with(id, schedule_on_hold, why, secs, schedule_hold_retry_after)
}

fn wait_turn_after_with<F: FnOnce(&str, Option<u64>, bool)>(
    id: &str,
    schedule_on_hold: bool,
    why: &str,
    secs: u64,
    schedule: F,
) -> Res<Sent> {
    if schedule_on_hold {
        let initial = (secs < RETRY_BACKOFF_SECS[0]).then_some(secs.max(1));
        schedule(id, initial, false);
    }
    Ok(Sent::Held(why.into()))
}

/// Delivers a scheduled one once in the background when it's due
fn later_at(id: &str, at: u64) {
    later(id, 0, &["--at", &at.to_string()]);
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn later_tmux_shell_cmd(exe: &str, id: &str, secs: u64, more: &[&str]) -> String {
    later_tmux_shell_cmd_with_backend(exe, id, secs, more, backend::get().kind())
}

fn later_tmux_shell_cmd_with_backend(exe: &str, id: &str, secs: u64, more: &[&str], current_backend: &str) -> String {
    let mut exports = vec![format!("ACA_BACKEND={}", sh_quote(current_backend))];
    for k in ["ACA_HOME", "ACA_TMUX_SOCKET", "TMUX_TMPDIR", "ACA_LANG", "PATH"] {
        if let Some(v) = std::env::var(k).ok().filter(|v| !v.is_empty()) {
            exports.push(format!("{k}={}", sh_quote(&v)));
        }
    }
    let mut argv = vec![
        sh_quote(exe),
        sh_quote("inbox"),
        sh_quote("deliver"),
        sh_quote(id),
        sh_quote("--after"),
        sh_quote(&secs.to_string()),
    ];
    for a in more {
        argv.push(sh_quote(a));
    }
    let mut cmd = String::from(
        "unset ACA_SESSION_ID ACA_INSTANCE_TOKEN ACA_ATTEMPT_ID ACA_RUN_GEN ACA_ROUTER_SHIFT CODEX_SANDBOX SANDBOX_RUNTIME; ",
    );
    cmd.push_str("export ");
    cmd.push_str(&exports.join(" "));
    cmd.push_str("; exec ");
    cmd.push_str(&argv.join(" "));
    cmd.push_str(" </dev/null >/dev/null 2>&1");
    cmd
}

/// Attempts to schedule a host-side delivery via `tmux run-shell -b` ONLY (never falls back to
/// in-process `proc::detach`, which would be SIGKILLed when a `bwrap --as-pid-1` sandbox exits).
fn later_via_host_tmux(id: &str, secs: u64, more: &[&str]) -> bool {
    let allow_tmux_host = backend::get().kind() == "tmux"
        && (!cfg!(test) || std::env::var("ACA_TMUX_SOCKET").is_ok_and(|s| !s.is_empty()));
    if !allow_tmux_host {
        return false;
    }
    let exe = agent::self_exe();
    let shell_cmd = later_tmux_shell_cmd(&exe, id, secs, more);
    backend::tmux::run(&["run-shell", "-b", &shell_cmd]).is_ok()
}

/// Delivers once in the background after `secs` seconds (`aca inbox deliver`): not waited for, so hooks and commands
/// return at once. On tmux, prefers `tmux run-shell -b` so timers launched from inside a `bwrap --as-pid-1` sandbox
/// survive sandbox exit on the host tmux server, falling back to `proc::detach`.
fn later(id: &str, secs: u64, more: &[&str]) {
    if later_via_host_tmux(id, secs, more) {
        return;
    }
    let exe = agent::self_exe();
    let _ = crate::proc::detach(
        Command::new(exe)
            .args(["inbox", "deliver", id, "--after", &secs.to_string()])
            .args(more)
            .env("ACA_BACKEND", backend::get().kind())
            .env_remove("ACA_SESSION_ID")
            .env_remove("ACA_INSTANCE_TOKEN")
            .env_remove("ACA_ATTEMPT_ID")
            .env_remove("ACA_RUN_GEN")
            .env_remove("ACA_ROUTER_SHIFT")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct PendingKick {
    target: String,
    ts: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bell_check: Vec<String>,
}

fn kick_dir() -> PathBuf {
    paths::inbox_dir().join("kick")
}

fn kick_file(id: &str) -> PathBuf {
    kick_dir().join(format!("{id}.json"))
}

/// Whether `s` has observable signs of having been started and not stopped/archived
/// (never-started `--hold`, `ended`, `idle_stopped`, history, or archived sessions strictly return `false`).
fn target_likely_running(s: &Session, r: &Run) -> bool {
    s.archived == 0
        && s.history == 0
        && r.status != "ended"
        && r.idle_stopped == 0
        && (r.started > 0 || !r.status.is_empty() || r.type_pane.is_some() || r.bell || !r.conv.is_empty())
}

fn is_sandbox_permission_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("operation not permitted")
        || lower.contains("permission denied")
        || lower.contains("eperm")
        || lower.contains("eacces")
}

fn in_session_or_sandbox_env() -> bool {
    ["ACA_SESSION_ID", "CODEX_SANDBOX", "SANDBOX_RUNTIME", "TMUX", "TMUX_PANE"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()))
}

/// Whether this process cannot observe live backend panes due to sandbox restrictions:
/// (i) `backend.reachable()` failed with a permission/sandbox denial (`Operation not permitted` /
///     `Permission denied` / `EPERM` / `EACCES`), OR
/// (ii) caller is inside a session/sandbox environment (`ACA_SESSION_ID`, `CODEX_SANDBOX`,
///      `SANDBOX_RUNTIME`, `TMUX`, or `TMUX_PANE` non-empty) AND (`reachable().is_err()` or `panes().is_empty()`).
/// Ordinary host terminals with no tmux server running return `false`.
fn backend_blind_from_sandbox() -> bool {
    let in_env = in_session_or_sandbox_env();
    match backend::get().reachable() {
        Err(err) => is_sandbox_permission_error(&err) || in_env,
        Ok(()) => in_env && backend::get().panes().is_empty(),
    }
}

fn write_pending_kick(id: &str, bell_check: &[String]) -> bool {
    let dir = kick_dir();
    if let Ok(meta) = std::fs::symlink_metadata(&dir)
        && (meta.file_type().is_symlink() || !meta.file_type().is_dir())
    {
        return false;
    }
    let path = kick_file(id);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return false;
    }
    let mut kick = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PendingKick>(&raw).ok())
        .filter(|k| k.target == id)
        .unwrap_or_else(|| PendingKick { target: id.to_string(), ts: paths::now(), bell_check: Vec::new() });
    if kick.ts == 0 {
        kick.ts = paths::now();
    }
    for mid in bell_check {
        if !kick.bell_check.contains(mid) {
            kick.bell_check.push(mid.clone());
        }
    }
    serde_json::to_string(&kick).is_ok_and(|text| paths::write_atomic(&path, &text).is_ok())
}

/// Atomically claims and dispatches sandbox-originated pending delivery kicks once running on the host
/// (outside a restricted sandbox). Strictly idempotent: already-delivered mail is ignored.
pub(crate) fn flush_pending_kicks() {
    let dir = kick_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    if backend_blind_from_sandbox() {
        return;
    }
    let Ok(store) = Store::open() else { return };
    if store.is_readonly() {
        return;
    }
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.file_type().is_file() {
            continue;
        }
        let claimed = path.with_extension(format!("claimed-{}", paths::short_id()));
        if std::fs::rename(&path, &claimed).is_err() {
            continue;
        }
        let raw = std::fs::read_to_string(&claimed).unwrap_or_default();
        let _ = std::fs::remove_file(&claimed);
        let Ok(kick) = serde_json::from_str::<PendingKick>(&raw) else { continue };
        if kick.target.is_empty() || !wants_wake(&kick.target) {
            continue;
        }
        if !kick.bell_check.is_empty() {
            let elapsed = paths::now().saturating_sub(kick.ts);
            let wait_secs = BELL_CHECK_SECS.saturating_sub(elapsed);
            let ids = kick.bell_check.join(",");
            later(&kick.target, wait_secs, &["--check", &ids]);
        } else {
            later(&kick.target, 0, &[]);
        }
    }
}

fn ring(id: &str) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(paths::inbox_dir())?;
    // Changed in place, not replaced: with a new file, the side watching it might lose track.
    // Open non-blocking with O_NOFOLLOW and verify regular-file fstat before truncating/writing.
    let mut f = open_regular_write_nonblocking(&bell(id), true, false)?;
    f.set_len(0)?;
    f.write_all(paths::now_ms().to_string().as_bytes())
}

/// It isn't running: deliver once it starts
const NOT_RUNNING: Tr = Tr::new("它未运行:启动后再送达", "it isn't running: delivered when it starts");
/// Inside a restricted sandbox: mail is stored in the inbox and queued for host-side delivery
const SANDBOX_DEFERRED: Tr = Tr::new(
    "沙箱内无法直连后端,已入箱并排入宿主投递",
    "sandboxed; inboxed and queued for host delivery",
);

/// One delivery attempt at the moment of sending (and each retry after): looks at which tool the other side is and what
/// it's doing now, and picks a way to deliver. `retry` = this is already a retry after a while
pub fn deliver(store: &Store, cfg: &Config, id: &str, retry: bool) -> Res<Sent> {
    deliver_inner(store, cfg, id, retry, &[])
}

fn deliver_inner(store: &Store, cfg: &Config, id: &str, retry: bool, bell_check: &[String]) -> Res<Sent> {
    let mut s = store.get(id)?;
    let shift = crate::router::shift_lock(store, cfg, &s)?;
    if shift.is_some() {
        let current = store.get(&s.id)?;
        if current.id != s.id || current.created != s.created || !store.can_see_session_live(&s.id)? {
            return Ok(Sent::Held(NOT_RUNNING.get().into()));
        }
        s = current;
    }
    if s.history != 0 {
        return Ok(Sent::Held(NOT_RUNNING.get().into()));
    }
    let mut msgs = pending_deliverable(store, &s)?;
    if !msgs.iter().any(|m| m.wake) {
        return Ok(Sent::Nothing);
    }
    if !bell_check.is_empty() && !msgs.iter().any(|m| bell_check.contains(&m.id)) {
        return Ok(Sent::Nothing);
    }
    let (agent, _) = agent::of(cfg, &s)?;
    let sandbox_ro = store.is_readonly();
    let held = |why: &str| Ok(Sent::Held(why.to_string()));
    if shift.is_some() {
        let r_shift = runtime::load(&s.id);
        let shift_likely_running = target_likely_running(&s, &r_shift);
        // Never call `session::wake_shift` inside a read-only sandbox, or when sandbox-blind for a live
        // router or unreachable backend; still allow a host caller to wake a cold `--hold` router when
        // the backend is reachable and no server is running yet.
        let shift_blind = if sandbox_ro {
            true
        } else {
            let live_shift = match crate::session::location::live(&s.id) {
                Ok(t) => t,
                Err(_) if backend_blind_from_sandbox() => None,
                Err(e) => return Err(e),
            };
            live_shift.is_none()
                && backend_blind_from_sandbox()
                && (shift_likely_running || backend::get().reachable().is_err())
        };
        if shift_blind {
            if !shift_likely_running {
                return held(NOT_RUNNING.get());
            }
            if r_shift.opening_mail.is_some() {
                return Ok(Sent::Held(t!("等新一班接收交接", "waiting for the new shift to receive its handoff").into()));
            }
            if write_pending_kick(&s.id, &[]) {
                let _ = later_via_host_tmux(&s.id, 0, &[]);
                return held(SANDBOX_DEFERRED.get());
            }
            return held(NOT_RUNNING.get());
        }
        if crate::session::wake_shift(store, cfg, &s)? {
            return Ok(Sent::Starting);
        }
        // The hook may have acknowledged the opening while we checked the pane. Take a consistent new batch.
        let _mail = lock(&s.id)?;
        if runtime::load(&s.id).opening_mail.is_some() {
            return Ok(Sent::Held(t!("等新一班接收交接", "waiting for the new shift to receive its handoff").into()));
        }
        msgs = pending_deliverable(store, &s)?;
        if !msgs.iter().any(|m| m.wake) {
            return Ok(Sent::Nothing);
        }
    }
    let target = match crate::session::location::live(&s.id) {
        Ok(t) => t,
        Err(_) if sandbox_ro || backend_blind_from_sandbox() => None,
        Err(e) => return Err(e),
    };
    let loc = target.as_ref();
    let sandbox_deferred = sandbox_ro || (loc.is_none() && backend_blind_from_sandbox());
    let r = runtime::load(&s.id);
    let likely_running = target_likely_running(&s, &r);
    if agent.delivery() != Delivery::Keep
        && let Some(why) = held_for_compaction(cfg, &s, &*agent, &r, loc, retry, sandbox_ro)
    {
        return held(&why);
    }
    match agent.delivery() {
        Delivery::Keep => {
            held(t!("它是 shell,不会输入到其中;可在 aca inbox 中查看", "it's a shell, nothing is typed into it; see aca inbox"))
        }
        Delivery::Bell if sandbox_ro || loc.is_none() => {
            if likely_running && sandbox_deferred {
                if r.bell && bell_check.is_empty() {
                    let _mail = lock(&s.id)?;
                    let ring_store = Store::open()?;
                    let Some(ring_s) = ring_store.raw_get_exact(&s.id)? else {
                        return Ok(Sent::Nothing);
                    };
                    if ring_s.id != s.id
                        || ring_s.created != s.created
                        || ring_s.tool != s.tool
                        || ring_s.history != 0
                        || ring_s.archived != 0
                    {
                        return Ok(Sent::Nothing);
                    }
                    let ring_msgs = eligible_with(&ring_store, &ring_s, Target::Local)?;
                    let ring_ids: Vec<String> = ring_msgs.iter().filter(|m| m.wake).map(|m| m.id.clone()).collect();
                    if ring_ids.is_empty() {
                        return Ok(Sent::Nothing);
                    }
                    let attempt_id = format!("a{}", paths::short_id());
                    return match ring(&s.id) {
                        Ok(()) => {
                            record_batch_diag(&s.id, &ring_ids, &attempt_id, "bell", None, "rung", "ok", "none", None, None, None, None);
                            let _ = write_pending_kick(&s.id, &ring_ids);
                            let _ = later_via_host_tmux(&s.id, BELL_CHECK_SECS, &["--check", &ring_ids.join(",")]);
                            Ok(Sent::Bell)
                        }
                        Err(_) => {
                            record_batch_diag(
                                &s.id,
                                &ring_ids,
                                &attempt_id,
                                "bell",
                                None,
                                "ring_failed",
                                "failed",
                                "none",
                                Some("bell_io_error"),
                                None,
                                None,
                                None,
                            );
                            if write_pending_kick(&s.id, &[]) {
                                let _ = later_via_host_tmux(&s.id, 0, &[]);
                                held(SANDBOX_DEFERRED.get())
                            } else {
                                held(NOT_RUNNING.get())
                            }
                        }
                    };
                }
                if write_pending_kick(&s.id, &[]) {
                    let _ = later_via_host_tmux(&s.id, 0, &[]);
                    return held(SANDBOX_DEFERRED.get());
                }
            }
            held(NOT_RUNNING.get())
        }
        Delivery::Bell if !bell_check.is_empty() => {
            // Hold one continuous mailbox lock across pending re-check, compaction guard, `bell_timeout` diag,
            // disabling `r.bell`, and `deliver_type_locked()` so `take_bell()` cannot race in between and leave
            // `r.bell = false` after already taking the batch.
            let _mail = lock(&s.id)?;
            let fresh_store = Store::open()?;
            let Some(latest_s) = fresh_store.raw_get_exact(&s.id)? else {
                return Ok(Sent::Nothing);
            };
            if latest_s.id != s.id
                || latest_s.created != s.created
                || latest_s.tool != s.tool
                || latest_s.history != 0
                || latest_s.archived != 0
            {
                return Ok(Sent::Nothing);
            }
            let msgs = eligible_with(&fresh_store, &latest_s, Target::Local)?;
            let timed_out: Vec<String> = msgs.iter().filter(|m| bell_check.contains(&m.id)).map(|m| m.id.clone()).collect();
            if timed_out.is_empty() {
                return Ok(Sent::Nothing);
            }
            if crate::session::compaction_hold(&runtime::load(&s.id), paths::now()).is_some() {
                return Ok(Sent::Nothing);
            }
            if runtime::load(&s.id).bell {
                let attempt_id = format!("a{}", paths::short_id());
                record_batch_diag(
                    &s.id,
                    &timed_out,
                    &attempt_id,
                    "bell",
                    None,
                    "bell_timeout",
                    "failed",
                    "none",
                    Some("bell_unanswered"),
                    None,
                    None,
                    None,
                );
                runtime::update(&s.id, |r| r.bell = false);
            }
            if !msgs.iter().any(|m| m.wake) {
                return Ok(Sent::Nothing);
            }
            deliver_type_locked(cfg, &latest_s, &*agent, loc.unwrap(), retry, true, |st, target| {
                eligible_with(st, target, Target::Local)
            })
        }
        Delivery::Bell if r.bell => {
            // A concurrent sender or FileChanged hook may have taken the first snapshot.
            let _mail = lock(&s.id)?;
            let fresh_store = Store::open()?;
            let Some(latest_s) = fresh_store.raw_get_exact(&s.id)? else {
                return Ok(Sent::Nothing);
            };
            if latest_s.id != s.id
                || latest_s.created != s.created
                || latest_s.tool != s.tool
                || latest_s.history != 0
                || latest_s.archived != 0
            {
                return Ok(Sent::Nothing);
            }
            let all_local = eligible_with(&fresh_store, &latest_s, Target::Local)?;
            let ids: Vec<String> = all_local.iter().filter(|m| m.wake).map(|m| m.id.clone()).collect();
            if ids.is_empty() {
                return Ok(Sent::Nothing);
            }
            let has_user_words = all_local.iter().any(Msg::carries_user_words);
            // A connected bell may take over only before a paste is attempted.
            if has_user_words
                && let Ok(sent @ (Sent::Typed | Sent::Unconfirmed)) =
                    deliver_type_locked(cfg, &latest_s, &*agent, loc.unwrap(), retry, false, |st, target| {
                        let mut m = eligible_with(st, target, Target::Local)?;
                        m.retain(Msg::carries_user_words);
                        Ok(m)
                    })
            {
                return Ok(sent);
            }
            // Re-verify live deliverable set right before ringing the doorbell.
            let ring_store = Store::open()?;
            let Some(ring_s) = ring_store.raw_get_exact(&s.id)? else {
                return Ok(Sent::Nothing);
            };
            if ring_s.id != s.id
                || ring_s.created != s.created
                || ring_s.tool != s.tool
                || ring_s.history != 0
                || ring_s.archived != 0
            {
                return Ok(Sent::Nothing);
            }
            let ring_msgs = eligible_with(&ring_store, &ring_s, Target::Local)?;
            let ring_ids: Vec<String> = ring_msgs.iter().filter(|m| m.wake).map(|m| m.id.clone()).collect();
            if ring_ids.is_empty() {
                return Ok(Sent::Nothing);
            }
            let attempt_id = format!("a{}", paths::short_id());
            match ring(&s.id) {
                Ok(()) => {
                    record_batch_diag(&s.id, &ring_ids, &attempt_id, "bell", None, "rung", "ok", "none", None, None, None, None);
                    later(&s.id, BELL_CHECK_SECS, &["--check", &ring_ids.join(",")]);
                    Ok(Sent::Bell)
                }
                Err(_) => {
                    record_batch_diag(
                        &s.id,
                        &ring_ids,
                        &attempt_id,
                        "bell",
                        None,
                        "ring_failed",
                        "failed",
                        "none",
                        Some("bell_io_error"),
                        None,
                        None,
                        None,
                    );
                    runtime::update(&s.id, |r| r.bell = false);
                    deliver_type_locked(cfg, &ring_s, &*agent, loc.unwrap(), retry, true, |st, target| {
                        eligible_with(st, target, Target::Local)
                    })
                }
            }
        }
        // Not into a cage's queue: that's a Codex run here on its config directory, which the one inside has open too
        Delivery::Queue => {
            let pending_ids: Vec<String> = msgs.iter().filter(|m| m.to == s.id && m.wake).map(|m| m.id.clone()).collect();
            let log_queue_hold = |ids: &[String], reason: &str, thread: Option<&str>| {
                let attempt_id = format!("a{}", paths::short_id());
                record_batch_diag(&s.id, ids, &attempt_id, "queue", None, "held", "held", "none", Some(reason), None, None, thread);
            };
            if crate::sandbox::cage_of_session(cfg, &s).is_some() {
                log_queue_hold(&pending_ids, "unverified_target", (!r.conv.is_empty()).then_some(r.conv.as_str()));
                return held(t!("无法确认目标对话,不输入", "unverified target thread, no input"));
            }
            if sandbox_deferred {
                if !likely_running {
                    log_queue_hold(&pending_ids, "unverified_target", (!r.conv.is_empty()).then_some(r.conv.as_str()));
                    return held(NOT_RUNNING.get());
                }
                if write_pending_kick(&s.id, &[]) {
                    let _ = later_via_host_tmux(&s.id, 0, &[]);
                    log_queue_hold(&pending_ids, "sandbox_deferred", (!r.conv.is_empty()).then_some(r.conv.as_str()));
                    return held(SANDBOX_DEFERRED.get());
                }
                log_queue_hold(&pending_ids, "unverified_target", (!r.conv.is_empty()).then_some(r.conv.as_str()));
                return held(NOT_RUNNING.get());
            }
            let Some(loc) = loc else {
                log_queue_hold(&pending_ids, "unverified_target", (!r.conv.is_empty()).then_some(r.conv.as_str()));
                return held(NOT_RUNNING.get());
            };
            let bound_here = |sess: &Session, run: &Run| {
                (sess.conv.is_empty() || sess.conv == run.conv)
                    && verified_in(&backend::of(loc.kind).panes(), &sess.id, run).as_deref() == Some(loc.pane.pane.as_str())
            };
            if !bound_here(&s, &r) {
                log_queue_hold(&pending_ids, "unverified_target", (!r.conv.is_empty()).then_some(r.conv.as_str()));
                return held(t!("无法确认目标对话,不输入", "unverified target thread, no input"));
            }
            match status::one_in(cfg, &s, backend::of(loc.kind), Some(&loc.pane), true).state {
                State::Running => {
                    log_queue_hold(&pending_ids, "busy_running", Some(&r.conv));
                    return wait_turn(&s.id, true, t!("它正在运行:本轮结束后再排入", "it's running: queued after this turn"));
                }
                State::Ask => {
                    log_queue_hold(&pending_ids, "busy_asking", Some(&r.conv));
                    return wait_turn(
                        &s.id,
                        true,
                        t!(
                            "它正在等待确认:确认后、本轮结束时再排入",
                            "it's waiting for a confirmation: queued once that's answered and the turn ends"
                        ),
                    );
                }
                _ if r.event == "Interrupt" => {
                    log_queue_hold(&pending_ids, "interrupted", Some(&r.conv));
                    return held(t!(
                        "你刚按 Esc 中断了它:下一轮结束后再送达",
                        "you just interrupted it with Esc: delivered after your next turn ends"
                    ));
                }
                State::Idle | State::Unread => {}
                _ => {
                    log_queue_hold(&pending_ids, "unknown_state", Some(&r.conv));
                    return held(t!("无法确认目标状态", "cannot verify target state"));
                }
            }
            let pre_msgs = eligible_with(store, &s, Target::Queue(&r))?;
            if !pre_msgs.iter().any(|m| m.wake) {
                return held(t!("没有匹配此对话的消息", "no pending message for this thread"));
            }
            let pre_ids: Vec<String> = pre_msgs.iter().map(|m| m.id.clone()).collect();
            let hold_preflight = |ids: &[String], reason: &str, thread: &str| {
                log_queue_hold(ids, reason, Some(thread));
                schedule_hold_retry(&s.id, false);
                let why = match reason {
                    "daemon_transition" => {
                        t!("Codex 常驻服务正在切换状态,暂不排队", "Codex daemon is starting or stopping; holding queue attempt")
                    }
                    "daemon_probe_timeout" => {
                        t!("Codex 常驻服务控制通道无响应,暂不排队", "Codex daemon control socket timed out; holding queue attempt")
                    }
                    _ => t!("无法安全确认 Codex 队列模式,暂不排队", "cannot safely determine Codex queue mode; holding queue attempt"),
                };
                held(why)
            };
            let tool_home = agent::home(cfg, &s.tool, &s.account).ok().flatten().map(|p| {
                if !p.as_os_str().is_empty() && p.is_relative() && std::path::Path::new(&s.dir).is_dir() {
                    std::path::Path::new(&s.dir).join(p)
                } else {
                    p
                }
            });
            // Run the bounded control-socket probe BEFORE acquiring the mailbox lock so a stalled daemon never blocks the inbox.
            let pre_mode = match agent.queue_preflight(tool_home.as_deref()) {
                QueuePreflight::Ready(m) => m,
                QueuePreflight::Hold(reason) => return hold_preflight(&pre_ids, reason, &r.conv),
            };
            let (queue_session, ids, wire, mode, attempt_id, thread) = {
                let _mail = lock(&s.id)?;
                let mut reserved_batch = None;
                for attempt in 0..2 {
                    let fresh_store = Store::open()?;
                    let Some(latest_s) = fresh_store.raw_get_exact(&s.id)? else {
                        return Ok(Sent::Nothing);
                    };
                    if latest_s.id != s.id
                        || latest_s.created != s.created
                        || latest_s.tool != s.tool
                        || latest_s.history != 0
                        || latest_s.archived != 0
                    {
                        return Ok(Sent::Nothing);
                    }
                    let current = runtime::load(&s.id);
                    if current.conv != r.conv || !bound_here(&latest_s, &current) || loc.recheck().is_err() {
                        log_queue_hold(&pending_ids, "target_changed", Some(&r.conv));
                        return held(t!("目标对话已改变", "target thread changed"));
                    }
                    msgs = eligible_with(&fresh_store, &latest_s, Target::Queue(&current))?;
                    if !msgs.iter().any(|m| m.wake) {
                        return if attempt > 0 {
                            Ok(Sent::Nothing)
                        } else {
                            held(t!("没有匹配此对话的消息", "no pending message for this thread"))
                        };
                    }
                    let batch_ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
                    let latest_parent = visible_parent(&fresh_store, &latest_s);
                    let mode = pre_mode;
                    let attempt_id = format!("a{}", paths::short_id());
                    let prep_ids = match reserve_queue_prepare(&latest_s, &latest_parent, &msgs) {
                        Ok(prepared) => prepared,
                        Err(e) if is_acl_revoked(&e) => {
                            record_batch_diag(
                                &s.id,
                                &batch_ids,
                                &attempt_id,
                                "queue",
                                Some(mode.as_str()),
                                "held",
                                "held",
                                "none",
                                Some("acl_revoked"),
                                None,
                                None,
                                Some(&current.conv),
                            );
                            if attempt == 0 {
                                continue;
                            }
                            if let Ok(st) = Store::open()
                                && let Ok(Some(cur_s)) = st.raw_get_exact(&s.id)
                                && cur_s.history == 0
                                && cur_s.archived == 0
                                && eligible_with(&st, &cur_s, Target::Queue(&runtime::load(&s.id)))
                                    .is_ok_and(|rem| rem.iter().any(|m| m.wake))
                            {
                                schedule_hold_retry(&s.id, false);
                            }
                            return Ok(Sent::Nothing);
                        }
                        Err(e) => {
                            record_batch_diag(
                                &s.id,
                                &batch_ids,
                                &attempt_id,
                                "queue",
                                Some(mode.as_str()),
                                "reserve_failed",
                                "failed",
                                "none",
                                Some("reserve_storage_error"),
                                None,
                                None,
                                Some(&current.conv),
                            );
                            return Err(e);
                        }
                    };
                    record_batch_diag(
                        &s.id,
                        &prep_ids,
                        &attempt_id,
                        "queue",
                        Some(mode.as_str()),
                        "reserved",
                        "ok",
                        "none",
                        None,
                        None,
                        None,
                        Some(&current.conv),
                    );
                    // Complete every potentially blocking external/backend/runtime check (`runtime::load`,
                    // `bound_here`, `loc.recheck`, `queue_preflight_nonblocking`) FIRST, then atomically promote
                    // `preparing_ids -> unconfirmed + batches` via `promote_queue_checked` inside SQLite's
                    // `BEGIN IMMEDIATE` write tx right before releasing `_mail` and spawning `enqueue`.
                    let cur_after = runtime::load(&s.id);
                    let target_ok =
                        cur_after.conv == current.conv && bound_here(&latest_s, &cur_after) && loc.recheck().is_ok();
                    let preflight_reason = if target_ok {
                        match agent.queue_preflight_nonblocking(tool_home.as_deref()) {
                            QueuePreflight::Ready(m) if m == mode => None,
                            QueuePreflight::Ready(_) => Some("daemon_transition"),
                            QueuePreflight::Hold(reason) => Some(reason),
                        }
                    } else {
                        None
                    };
                    if !target_ok || preflight_reason.is_some() {
                        let _ = clear_preparing(&s.id);
                        let reason = if !target_ok {
                            "target_changed"
                        } else {
                            preflight_reason.unwrap_or("daemon_transition")
                        };
                        record_batch_diag(
                            &s.id,
                            &prep_ids,
                            &attempt_id,
                            "queue",
                            Some(mode.as_str()),
                            "rolled_back",
                            "held",
                            "none",
                            Some(reason),
                            None,
                            None,
                            Some(&current.conv),
                        );
                        if preflight_reason.is_some() {
                            schedule_hold_retry(&s.id, false);
                        }
                        return Ok(Sent::Nothing);
                    }
                    let rendered = render_as_input(&msgs, paths::now(), &latest_parent);
                    let (ids, wire) = match promote_queue_checked(&latest_s, &latest_parent, &current.conv, &msgs, &rendered) {
                        Ok(promoted) => promoted,
                        Err(e) if is_acl_revoked(&e) => {
                            let _ = clear_preparing(&s.id);
                            record_batch_diag(
                                &s.id,
                                &prep_ids,
                                &attempt_id,
                                "queue",
                                Some(mode.as_str()),
                                "rolled_back",
                                "held",
                                "none",
                                Some("acl_revoked"),
                                None,
                                None,
                                Some(&current.conv),
                            );
                            if attempt == 0 {
                                continue;
                            }
                            if let Ok(st) = Store::open()
                                && let Ok(Some(cur_s)) = st.raw_get_exact(&s.id)
                                && cur_s.history == 0
                                && cur_s.archived == 0
                                && eligible_with(&st, &cur_s, Target::Queue(&runtime::load(&s.id)))
                                    .is_ok_and(|rem| rem.iter().any(|m| m.wake))
                            {
                                schedule_hold_retry(&s.id, false);
                            }
                            return Ok(Sent::Nothing);
                        }
                        Err(e) => {
                            let _ = clear_preparing(&s.id);
                            record_batch_diag(
                                &s.id,
                                &prep_ids,
                                &attempt_id,
                                "queue",
                                Some(mode.as_str()),
                                "reserve_failed",
                                "failed",
                                "none",
                                Some("reserve_storage_error"),
                                None,
                                None,
                                Some(&current.conv),
                            );
                            return Err(e);
                        }
                    };
                    reserved_batch = Some((latest_s, ids, wire, mode, attempt_id, current.conv));
                    break;
                }
                let Some(batch) = reserved_batch else {
                    return Ok(Sent::Nothing);
                };
                batch
            };
            match enqueue(cfg, &queue_session, &*agent, &thread, &wire, mode) {
                EnqueueOutcome::SpawnFailed { error_class } => {
                    record_batch_diag(
                        &s.id,
                        &ids,
                        &attempt_id,
                        "queue",
                        Some(mode.as_str()),
                        "spawn_failed",
                        "failed",
                        "none",
                        Some(error_class),
                        None,
                        None,
                        Some(&thread),
                    );
                    Ok(Sent::Unconfirmed)
                }
                EnqueueOutcome::Timeout => {
                    record_batch_diag(
                        &s.id,
                        &ids,
                        &attempt_id,
                        "queue",
                        Some(mode.as_str()),
                        "timeout",
                        "failed",
                        "unknown",
                        Some("timeout"),
                        None,
                        None,
                        Some(&thread),
                    );
                    Ok(Sent::Unconfirmed)
                }
                EnqueueOutcome::Failed { phase, error_class, exit_code, signal } => {
                    record_batch_diag(
                        &s.id,
                        &ids,
                        &attempt_id,
                        "queue",
                        Some(mode.as_str()),
                        phase,
                        "failed",
                        "unknown",
                        Some(error_class),
                        exit_code,
                        signal,
                        Some(&thread),
                    );
                    Ok(Sent::Unconfirmed)
                }
                EnqueueOutcome::Succeeded => match queued(&s.id, &ids) {
                    Ok(Sent::Queued) => {
                        record_batch_diag(
                            &s.id,
                            &ids,
                            &attempt_id,
                            "queue",
                            Some(mode.as_str()),
                            "queued",
                            "ok",
                            "queued",
                            None,
                            Some(0),
                            None,
                            Some(&thread),
                        );
                        Ok(Sent::Queued)
                    }
                    Ok(Sent::Delivered) => {
                        record_batch_diag(
                            &s.id,
                            &ids,
                            &attempt_id,
                            "queue",
                            Some(mode.as_str()),
                            "queued",
                            "ok",
                            "received",
                            None,
                            Some(0),
                            None,
                            Some(&thread),
                        );
                        Ok(Sent::Delivered)
                    }
                    Ok(_) => {
                        record_batch_diag(
                            &s.id,
                            &ids,
                            &attempt_id,
                            "queue",
                            Some(mode.as_str()),
                            "writeback_failed",
                            "failed",
                            "queued",
                            Some("writeback_batch_missing"),
                            Some(0),
                            None,
                            Some(&thread),
                        );
                        Ok(Sent::Unconfirmed)
                    }
                    Err(e) => {
                        record_batch_diag(
                            &s.id,
                            &ids,
                            &attempt_id,
                            "queue",
                            Some(mode.as_str()),
                            "writeback_failed",
                            "failed",
                            "queued",
                            Some(classify_storage_error(&e)),
                            Some(0),
                            None,
                            Some(&thread),
                        );
                        Ok(Sent::Unconfirmed)
                    }
                },
            }
        }
        _ => {
            if sandbox_deferred {
                if likely_running && write_pending_kick(&s.id, &[]) {
                    let _ = later_via_host_tmux(&s.id, 0, &[]);
                    return held(SANDBOX_DEFERRED.get());
                }
                return held(NOT_RUNNING.get());
            }
            match loc {
                None => held(NOT_RUNNING.get()),
                Some(loc) => {
                    let _mail = lock(&s.id)?;
                    deliver_type_locked(cfg, &s, &*agent, loc, retry, true, |st, latest| {
                        if agent.name() == "agy" {
                            let latest_r = runtime::load(&latest.id);
                            let conv = if latest_r.conv.is_empty() { latest.conv.clone() } else { latest_r.conv.clone() };
                            eligible_with(st, latest, Target::Agy(&loc.pane, conv, latest_r.type_first_conv))
                        } else {
                            eligible_with(st, latest, Target::Local)
                        }
                    })
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EnqueueOutcome {
    Succeeded,
    SpawnFailed { error_class: &'static str },
    Timeout,
    Failed { phase: &'static str, error_class: &'static str, exit_code: Option<i32>, signal: Option<i32> },
}

fn classify_tool_cmd_error(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("isn't on path") || err.contains("PATH 中找不到") {
        "command_not_found"
    } else {
        "config_error"
    }
}

fn classify_spawn_io_error(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::NotFound => "command_not_found",
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        _ => "spawn_error",
    }
}

fn classify_storage_error(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("conflict") {
        "writeback_conflict"
    } else if lower.contains("busy") || lower.contains("locked") {
        "writeback_db_locked"
    } else {
        "writeback_storage_error"
    }
}

fn classify_bell_take_error(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("busy") || lower.contains("locked") {
        "inbox_db_locked"
    } else if lower.contains("not found") || lower.contains("找不到") || lower.contains("完整会话") || lower.contains("full session") {
        "session_lookup_error"
    } else {
        "inbox_storage_error"
    }
}

/// Map raw stderr (in-memory only, never persisted) and exit status to a sanitized failure class.
fn classify_queue_failure(stderr: &str, exit_code: Option<i32>, signal: Option<i32>) -> (&'static str, &'static str) {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("while a local app-server daemon is running")
        || lower.contains("cannot queue through an embedded app server")
    {
        return ("rejected", "daemon_conflict");
    }
    if lower.contains("no rollout found for thread") || lower.contains("thread not found") || lower.contains("unknown thread") {
        return ("rejected", "thread_not_found");
    }
    if lower.contains("unrecognized subcommand")
        || lower.contains("unexpected argument")
        || lower.contains("invalid value")
        || lower.contains("usage:")
    {
        return ("rejected", "invalid_args");
    }
    if lower.contains("unauthorized")
        || lower.contains("not logged in")
        || lower.contains("authentication")
        || lower.contains("login required")
    {
        return ("rejected", "auth_required");
    }
    if lower.contains("failed to connect to")
        || lower.contains("connection refused")
        || lower.contains("broken pipe")
        || lower.contains("websocket")
    {
        return ("exec_failed", "daemon_unreachable");
    }
    if lower.contains("database is locked")
        || lower.contains("database table is locked")
        || (lower.contains("sqlite") && lower.contains("busy"))
    {
        return ("exec_failed", "sqlite_locked");
    }
    if exit_code == Some(127) && (lower.contains("no such file") || lower.contains("not found")) {
        return ("exec_failed", "command_not_found");
    }
    if lower.contains("permission denied") {
        return ("exec_failed", "permission_denied");
    }
    if signal.is_some() && exit_code.is_none() {
        return ("exec_failed", "signal_terminated");
    }
    ("exec_failed", "exit_nonzero")
}

/// Unwrap the outer `/usr/bin/env -u VAR ... <program> <args...>` prefix added by `agent::without`
/// so `Command::spawn()` executes the target binary directly via `execve`, ensuring `SpawnFailed`
/// (`effect = "none"`) is only reported when the OS provably refused to start the program.
fn unwrap_env_cmd(argv: &[String]) -> Option<(Vec<&str>, &str, &[String])> {
    if argv.first().map(String::as_str) != Some("/usr/bin/env") {
        return Some((Vec::new(), argv.first()?.as_str(), &argv[1..]));
    }
    let mut unset = Vec::new();
    let mut i = 1;
    while i + 1 < argv.len() && argv[i] == "-u" {
        unset.push(argv[i + 1].as_str());
        i += 2;
    }
    let program = argv.get(i)?.as_str();
    Some((unset, program, &argv[i + 1..]))
}

/// One attempt only. Never retries with another mode or falls back to terminal input.
fn enqueue(cfg: &Config, s: &Session, agent: &dyn Agent, conv: &str, text: &str, mode: QueueMode) -> EnqueueOutcome {
    let l = match agent::tool_cmd(cfg, s, &agent.queue_args(conv, text, mode.is_shared())) {
        Ok(l) => l,
        Err(e) => return EnqueueOutcome::SpawnFailed { error_class: classify_tool_cmd_error(&e) },
    };
    let Some((unset, program, args)) = unwrap_env_cmd(&l.argv) else {
        return EnqueueOutcome::SpawnFailed { error_class: "config_error" };
    };
    let mut c = Command::new(program);
    for var in unset {
        c.env_remove(var);
    }
    c.args(args).envs(l.env).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    c.env_remove("TMUX").env_remove("TMUX_PANE");
    if std::path::Path::new(&s.dir).is_dir() {
        c.current_dir(&s.dir);
    }
    run_enqueue_cmd(c, Duration::from_secs(20))
}

fn run_enqueue_cmd(mut c: Command, timeout: Duration) -> EnqueueOutcome {
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return EnqueueOutcome::SpawnFailed { error_class: classify_spawn_io_error(e.kind()) },
    };
    // Drain stderr continuously in a bounded buffer to prevent pipe-buffer deadlock while never storing raw stderr.
    let stderr_rx = child.stderr.take().map(|mut pipe| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        std::thread::spawn(move || {
            const MAX_CAPTURE: usize = 8 * 1024;
            let mut captured = Vec::new();
            let mut buf = [0u8; 2048];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if captured.len() < MAX_CAPTURE {
                            let take = (MAX_CAPTURE - captured.len()).min(n);
                            captured.extend_from_slice(&buf[..take]);
                        }
                    }
                }
            }
            let _ = tx.send(captured);
        });
        rx
    });
    let t = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return EnqueueOutcome::Failed { phase: "exec_failed", error_class: "wait_error", exit_code: None, signal: None };
            }
        }
        if t.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return EnqueueOutcome::Timeout;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if status.success() {
        return EnqueueOutcome::Succeeded;
    }
    let raw = stderr_rx.and_then(|rx| rx.recv_timeout(Duration::from_millis(200)).ok()).unwrap_or_default();
    let stderr = String::from_utf8_lossy(&raw);
    let exit_code = status.code();
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal = None;
    let (phase, error_class) = classify_queue_failure(&stderr, exit_code, signal);
    EnqueueOutcome::Failed { phase, error_class, exit_code, signal }
}

pub(crate) struct InputBlock {
    pub(crate) text: &'static str,
    pub(crate) error_class: &'static str,
}

/// Shared final screen check for explicit send and inbox paste.
pub(crate) fn input_blocked(s: &Session, agent: &dyn Agent, owner: &dyn backend::Backend, pane: &str) -> Option<&'static str> {
    input_block_detail(s, agent, owner, pane).map(|b| b.text)
}

fn input_block_detail(s: &Session, agent: &dyn Agent, owner: &dyn backend::Backend, pane: &str) -> Option<InputBlock> {
    let unknown = InputBlock { text: t!("屏幕上找不到它的输入框", "cannot verify an empty input box"), error_class: "composer_not_found" };
    let panes = owner.panes();
    if !backend::agent_pane(&panes, &s.id).is_some_and(|p| !p.dead && p.pane == pane) {
        return Some(unknown);
    }
    if agent.delivery() == Delivery::Queue {
        let r = runtime::load(&s.id);
        if (!s.conv.is_empty() && s.conv != r.conv) || verified_in(&panes, &s.id, &r).as_deref() != Some(pane) {
            return Some(InputBlock { text: t!("无法确认目标对话", "cannot verify target thread"), error_class: "unverified_target" });
        }
    }
    if agent.name() == "agy"
        && let Some(agy) = runtime::load(&s.id).agy
    {
        if agy.tool_confirmation_pending == Some(true) {
            return Some(InputBlock {
                text: t!("它正在等待确认:不会输入到确认框", "it's waiting for a confirmation: nothing is typed into the prompt"),
                error_class: "permission_prompt",
            });
        }
        if !agy.agent_state.is_empty() && !matches!(agy.agent_state.as_str(), "idle" | "error") {
            let (text, error_class) = match agy.agent_state.as_str() {
                "authenticating" => (t!("它正在登录认证,不会输入", "it is authenticating: no input"), "auth_screen"),
                "reviewing" => (
                    t!("它正在等待确认:不会输入到确认框", "it's waiting for a confirmation: nothing is typed into the prompt"),
                    "permission_prompt",
                ),
                "working" | "tool_use" => (t!("它正在运行:本轮结束后再送达", "it's running: delivered after this turn"), "busy_running"),
                _ => (t!("无法确认输入状态", "cannot verify input state"), "unknown_state"),
            };
            return Some(InputBlock { text, error_class });
        }
    }
    if owner.typing(pane, TYPING_SECS) {
        return Some(InputBlock { text: t!("你正在该窗格中输入", "you're typing in that pane"), error_class: "typing_active" });
    }
    let screen = owner.capture(pane, backend::Shot { ansi: true, ..Default::default() });
    let lines: Vec<String> = screen.lines().map(String::from).collect();
    match agent.composer_check_ansi(&lines) {
        ComposerCheck::Ready => None,
        ComposerCheck::Draft => Some(InputBlock {
            text: t!("输入框中有你未发送的内容", "its input box has text you haven't sent"),
            error_class: "draft_present",
        }),
        ComposerCheck::Busy => Some(InputBlock {
            text: t!("屏幕显示它正在忙碌,不会输入", "screen shows it is busy: no input"),
            error_class: "busy_on_screen",
        }),
        ComposerCheck::Modal => Some(InputBlock {
            text: t!("屏幕上存在菜单或确认框,不会输入", "a menu or dialog is visible on screen: no input"),
            error_class: "modal_or_menu",
        }),
        ComposerCheck::Auth => Some(InputBlock {
            text: t!("屏幕显示登录认证界面,不会输入", "a login or authentication screen is visible: no input"),
            error_class: "auth_screen",
        }),
        ComposerCheck::Unknown => Some(unknown),
    }
}

enum TypeResult {
    Done(Sent),
    AclRevoked,
    /// Multi-message batch failed to stage into the terminal paste buffer before any bytes reached the PTY (`!promoted`).
    SplitBatch,
    /// Single message failed to stage before any bytes reached the PTY (`!promoted`) and was quarantined into `unconfirmed`.
    QuarantinedOne,
}

fn deliver_type_locked<F>(
    cfg: &Config,
    s: &Session,
    agent: &dyn Agent,
    loc: &LiveLoc,
    _retry: bool,
    schedule_on_hold: bool,
    select_msgs: F,
) -> Res<Sent>
where
    F: Fn(&Store, &Session) -> Res<Vec<Msg>>,
{
    let mut split_first = false;
    let mut quarantined_any = false;
    let mut acl_retries = 0usize;
    let mut max_steps: Option<usize> = None;
    let mut steps = 0usize;
    loop {
        let fresh_store = Store::open()?;
        let Some(latest_s) = fresh_store.raw_get_exact(&s.id)? else {
            return Ok(if quarantined_any { Sent::Unconfirmed } else { Sent::Nothing });
        };
        if latest_s.id != s.id
            || latest_s.created != s.created
            || latest_s.tool != s.tool
            || latest_s.history != 0
            || latest_s.archived != 0
        {
            return Ok(if quarantined_any { Sent::Unconfirmed } else { Sent::Nothing });
        }
        let msgs = select_msgs(&fresh_store, &latest_s)?;
        if !msgs.iter().any(|m| m.wake) {
            return Ok(if quarantined_any { Sent::Unconfirmed } else { Sent::Nothing });
        }
        let limit = *max_steps.get_or_insert_with(|| msgs.len().saturating_mul(2).saturating_add(4));
        if steps >= limit {
            return Ok(if quarantined_any { Sent::Unconfirmed } else { Sent::Nothing });
        }
        steps += 1;
        let parent = visible_parent(&fresh_store, &latest_s);
        let batch = if split_first { &msgs[..1] } else { msgs.as_slice() };
        match type_in_locked(cfg, &latest_s, &parent, agent, loc, batch, schedule_on_hold)? {
            TypeResult::Done(sent) => {
                if split_first
                    && matches!(sent, Sent::Typed | Sent::Unconfirmed)
                    && let Ok(st) = Store::open()
                    && let Ok(Some(cur)) = st.raw_get_exact(&s.id)
                    && cur.history == 0
                    && cur.archived == 0
                    && (select_msgs(&st, &cur).is_ok_and(|rem| rem.iter().any(|m| m.wake))
                        || (agent.name() != "agy"
                            && eligible_with(&st, &cur, Target::Local).is_ok_and(|rem| rem.iter().any(|m| m.wake))))
                {
                    schedule_hold_retry(&s.id, false);
                }
                return Ok(sent);
            }
            TypeResult::SplitBatch => {
                split_first = true;
            }
            TypeResult::QuarantinedOne => {
                quarantined_any = true;
                split_first = false;
            }
            TypeResult::AclRevoked => {
                if acl_retries == 0 {
                    acl_retries += 1;
                    continue;
                }
                if schedule_on_hold
                    && let Ok(st) = Store::open()
                    && let Ok(Some(cur)) = st.raw_get_exact(&s.id)
                    && cur.history == 0
                    && cur.archived == 0
                    && select_msgs(&st, &cur).is_ok_and(|rem| rem.iter().any(|m| m.wake))
                {
                    schedule_hold_retry(&s.id, false);
                }
                return Ok(if quarantined_any { Sent::Unconfirmed } else { Sent::Nothing });
            }
        }
    }
}

/// Delivers by typing: only types when it's idle, you aren't typing in that pane, and the input box has no unsent text of
/// yours; otherwise look again after a while
fn type_in_locked(
    cfg: &Config,
    s: &Session,
    parent: &str,
    agent: &dyn Agent,
    loc: &LiveLoc,
    msgs: &[Msg],
    schedule_on_hold: bool,
) -> Res<TypeResult> {
    let pane = &loc.pane;
    let owner = backend::of(loc.kind);
    let ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
    let conv = current_conversation(s);
    let thread = (!conv.is_empty()).then_some(conv.as_str());
    let attempt_id = format!("a{}", paths::short_id());
    let inflight_wait_secs = || -> Option<u64> {
        let r_now = runtime::load(&s.id);
        let inflight = r_now.type_inflight.as_ref()?;
        if inflight.pane != pane.pane || inflight.pid != pane.pid {
            return None;
        }
        let cur_conv = if r_now.conv.is_empty() { s.conv.as_str() } else { r_now.conv.as_str() };
        if !inflight.conv.is_empty() && !cur_conv.is_empty() && inflight.conv != cur_conv {
            return None;
        }
        let now_ms = paths::now_ms();
        if now_ms < inflight.ts_ms {
            return None;
        }
        let elapsed_ms = now_ms.saturating_sub(inflight.ts_ms);
        if elapsed_ms >= TYPE_INFLIGHT_GUARD_MS {
            return None;
        }
        Some(TYPE_INFLIGHT_GUARD_MS.saturating_sub(elapsed_ms).div_ceil(1000).max(1))
    };
    let check_type_ready = || -> Option<(InputBlock, Option<u64>)> {
        if let Some(wait_secs) = inflight_wait_secs() {
            return Some((
                InputBlock {
                    text: t!("它正在运行:本轮结束后再送达", "it's running: delivered after this turn"),
                    error_class: "busy_running",
                },
                Some(wait_secs),
            ));
        }
        let block = match status::one_in(cfg, s, owner, Some(pane), true).state {
            State::Running => Some(InputBlock {
                text: t!("它正在运行:本轮结束后再送达", "it's running: delivered after this turn"),
                error_class: "busy_running",
            }),
            State::Ask => Some(InputBlock {
                text: t!("它正在等待确认:不会输入到确认框", "it's waiting for a confirmation: nothing is typed into the prompt"),
                error_class: "busy_asking",
            }),
            State::Idle | State::Unread => input_block_detail(s, agent, owner, &pane.pane),
            _ => Some(InputBlock { text: t!("无法确认输入状态", "cannot verify input state"), error_class: "unknown_state" }),
        };
        block.map(|b| (b, None))
    };
    if let Some((block, wait_secs)) = check_type_ready() {
        record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "held", "held", "none", Some(block.error_class), None, None, thread);
        if matches!(block.error_class, "busy_running" | "busy_asking") {
            return wait_turn_after(&s.id, schedule_on_hold, block.text, wait_secs.unwrap_or(RETRY_SECS)).map(TypeResult::Done);
        }
        if schedule_on_hold {
            schedule_hold_retry(&s.id, false);
        }
        return Ok(TypeResult::Done(Sent::Held(block.text.into())));
    }
    let still_current = || {
        if loc.recheck().is_err() {
            return false;
        }
        if agent.name() == "agy" {
            Store::open().is_ok_and(|db| type_batch_current_in_store(&db, s, pane, msgs))
        } else {
            true
        }
    };
    if !still_current() {
        record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "held", "held", "none", Some("target_changed"), None, None, thread);
        return Ok(TypeResult::Done(Sent::Nothing));
    }
    // Callers hold the inbox lock across this recoverable pre-reservation and the output-boundary promotion.
    // `preparing_ids` stays `Stage::Pending` so a crash or SQLite timeout before `paste-buffer` never strands mail.
    let mut prep = ledger(&s.id)?;
    prep.preparing_ids = ids.clone();
    if let Err(e) = save_checked(&s.id, &prep, |tx_store| verify_batch_acl(tx_store, s, Some(parent), msgs)) {
        if is_acl_revoked(&e) {
            record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "held", "held", "none", Some("acl_revoked"), None, None, thread);
            return Ok(TypeResult::AclRevoked);
        }
        record_batch_diag(
            &s.id,
            &ids,
            &attempt_id,
            "type",
            None,
            "reserve_failed",
            "failed",
            "none",
            Some("reserve_storage_error"),
            None,
            None,
            thread,
        );
        return Err(e);
    }
    record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "reserved", "ok", "none", None, None, None, thread);
    // Run every potentially blocking external/backend readiness check (`check_type_ready`, `still_current`) FIRST
    // plus a fast pre-buffer ACL check so already-revoked payloads never even reach `tmux load-buffer`.
    let post_block = check_type_ready();
    let current_ok = if post_block.is_none() { still_current() } else { true };
    let acl_ok = if post_block.is_none() && current_ok {
        verify_batch_acl_fresh(s, Some(parent), msgs).is_ok()
    } else {
        true
    };
    if post_block.is_some() || !current_ok || !acl_ok {
        let _ = clear_preparing(&s.id);
        let reason = if let Some((block, _)) = &post_block {
            block.error_class
        } else if !current_ok {
            "target_changed"
        } else {
            "acl_revoked"
        };
        record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "rolled_back", "held", "none", Some(reason), None, None, thread);
        if !acl_ok {
            return Ok(TypeResult::AclRevoked);
        }
        if let Some((block, wait_secs)) = post_block {
            if matches!(block.error_class, "busy_running" | "busy_asking") {
                return wait_turn_after(&s.id, schedule_on_hold, block.text, wait_secs.unwrap_or(RETRY_SECS)).map(TypeResult::Done);
            }
            if schedule_on_hold {
                schedule_hold_retry(&s.id, false);
            }
            return Ok(TypeResult::Done(Sent::Held(block.text.into())));
        }
        return Ok(TypeResult::Done(Sent::Nothing));
    }
    let input = render_as_input(msgs, paths::now(), parent);
    // Output-boundary verification & atomic promotion: `Tmux::paste_with_guard` runs `pane_in_mode`
    // and `load-buffer` FIRST (0 B to PTY), then executes `before_emit` right before `paste-buffer`. Inside
    // `before_emit`, SQLite `BEGIN IMMEDIATE` re-verifies ACL, `visible_parent`, `history == 0`, and live
    // pane PID/generation identity via `loc.recheck()`, and atomically promotes `preparing_ids -> unconfirmed`.
    // Any abort deletes the tmux buffer and leaves 0 B on the PTY.
    let mut promoted = false;
    match owner.paste_with_guard(&pane.pane, backend::Paste::Text(&input), &mut || {
        if !still_current() {
            return Err(TARGET_CHANGED_ERR.into());
        }
        let mut l = ledger(&s.id)?;
        l.preparing_ids.clear();
        for id in &ids {
            if !l.unconfirmed.contains(id) {
                l.unconfirmed.push(id.clone());
            }
        }
        save_checked(&s.id, &l, |tx_store| {
            verify_batch_acl(tx_store, s, Some(parent), msgs)?;
            if loc.recheck().is_err() {
                return Err(TARGET_CHANGED_ERR.into());
            }
            if agent.name() == "agy" && !type_batch_current_in_store(tx_store, s, pane, msgs) {
                return Err(TARGET_CHANGED_ERR.into());
            }
            Ok(())
        })?;
        promoted = true;
        Ok(())
    }) {
        Ok(()) => {}
        Err(backend::GuardedPasteError::Aborted(e)) => {
            let _ = clear_preparing(&s.id);
            if is_target_changed(&e) {
                record_batch_diag(
                    &s.id,
                    &ids,
                    &attempt_id,
                    "type",
                    None,
                    "rolled_back",
                    "held",
                    "none",
                    Some("target_changed"),
                    None,
                    None,
                    thread,
                );
                return Ok(TypeResult::Done(Sent::Nothing));
            }
            if is_acl_revoked(&e) {
                record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "rolled_back", "held", "none", Some("acl_revoked"), None, None, thread);
                return Ok(TypeResult::AclRevoked);
            }
            record_batch_diag(
                &s.id,
                &ids,
                &attempt_id,
                "type",
                None,
                "reserve_failed",
                "failed",
                "none",
                Some("reserve_storage_error"),
                None,
                None,
                thread,
            );
            return Err(e);
        }
        Err(backend::GuardedPasteError::InMode) => {
            let _ = clear_preparing(&s.id);
            record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "rolled_back", "held", "none", Some("pane_in_mode"), None, None, thread);
            if schedule_on_hold {
                schedule_hold_retry(&s.id, false);
            }
            return Ok(TypeResult::Done(Sent::Held(t!("窗格处于 tmux 模式", "the pane is in a tmux mode").into())));
        }
        Err(backend::GuardedPasteError::Failed(_)) if !promoted => {
            if msgs.len() > 1 {
                let _ = clear_preparing(&s.id);
                record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "rolled_back", "held", "none", Some("paste_failed"), None, None, thread);
                return Ok(TypeResult::SplitBatch);
            }
            let mut l = ledger(&s.id)?;
            l.preparing_ids.clear();
            for id in &ids {
                if !l.unconfirmed.contains(id) {
                    l.unconfirmed.push(id.clone());
                }
            }
            match save_checked(&s.id, &l, |tx_store| verify_batch_acl(tx_store, s, Some(parent), msgs)) {
                Ok(()) => {
                    record_batch_diag(
                        &s.id,
                        &ids,
                        &attempt_id,
                        "type",
                        None,
                        "paste_failed",
                        "failed",
                        "none",
                        Some("paste_failed"),
                        None,
                        None,
                        thread,
                    );
                    return Ok(TypeResult::QuarantinedOne);
                }
                Err(e) if is_acl_revoked(&e) => {
                    let _ = clear_preparing(&s.id);
                    record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "rolled_back", "held", "none", Some("acl_revoked"), None, None, thread);
                    return Ok(TypeResult::AclRevoked);
                }
                Err(e) => {
                    let _ = clear_preparing(&s.id);
                    record_batch_diag(
                        &s.id,
                        &ids,
                        &attempt_id,
                        "type",
                        None,
                        "reserve_failed",
                        "failed",
                        "none",
                        Some("reserve_storage_error"),
                        None,
                        None,
                        thread,
                    );
                    return Err(e);
                }
            }
        }
        Err(backend::GuardedPasteError::Failed(_)) => {
            record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "paste_failed", "failed", "unknown", Some("paste_failed"), None, None, thread);
            return Ok(TypeResult::Done(Sent::Unconfirmed));
        }
    }
    let words = opening_words(msgs);
    if words.as_ref().is_some_and(|w| !w.via.is_empty()) || Store::open().is_ok_and(|st| crate::task::is_router(&st, s)) {
        runtime::update(&s.id, |r| r.router_input = Some((pasted_input_hash(r, &input), words)));
    }
    std::thread::sleep(Duration::from_millis(150));
    let current_ok_before_enter = still_current();
    let acl_ok_before_enter = if current_ok_before_enter {
        verify_batch_acl_fresh(s, Some(parent), msgs).is_ok()
    } else {
        true
    };
    if !current_ok_before_enter || !acl_ok_before_enter {
        let (phase, reason) = if !current_ok_before_enter {
            ("target_changed_before_enter", "target_changed")
        } else {
            ("acl_revoked_before_enter", "acl_revoked")
        };
        record_batch_diag(
            &s.id,
            &ids,
            &attempt_id,
            "type",
            None,
            phase,
            "failed",
            "pasted_no_enter",
            Some(reason),
            None,
            None,
            thread,
        );
        return Ok(TypeResult::Done(Sent::Unconfirmed));
    }
    if owner.keys(&pane.pane, &[backend::Key::Enter]).is_err() {
        record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "enter_failed", "failed", "unknown", Some("enter_failed"), None, None, thread);
        return Ok(TypeResult::Done(Sent::Unconfirmed));
    }
    let enter_ts_ms = paths::now_ms();
    let enter_conv = current_conversation(s);
    let _ = runtime::try_update(&s.id, |r| {
        r.type_inflight = Some(runtime::TypeInflight {
            pane: pane.pane.clone(),
            pid: pane.pid,
            ts_ms: enter_ts_ms,
            conv: enter_conv,
        });
    });
    record_batch_diag(&s.id, &ids, &attempt_id, "type", None, "typed", "unconfirmed", "enter_pressed", None, None, None, thread);
    Ok(TypeResult::Done(Sent::Typed))
}

fn bind_target(store: &Store, cfg: &Config, to: &Session, msg: &mut Msg) -> Res<()> {
    let (agent, _) = agent::of(cfg, to)?;
    if agent.name() == "agy" && agent.delivery() == Delivery::Type {
        let pinned = std::mem::take(&mut msg.target_thread);
        let conv = if !pinned.is_empty() { pinned } else { current_conversation(to) };
        msg.type_target = Some(if !conv.is_empty() {
            TypeTarget::Conversation(conv)
        } else if msg.what != "task.ref" {
            if let Some(p) = crate::session::location::live(&to.id).ok().flatten().map(|l| l.pane) {
                TypeTarget::BlankPane(p.pane, p.pid)
            } else if (store.is_readonly() || backend_blind_from_sandbox())
                && let Some((pane, pid)) = runtime::load(&to.id).type_pane
            {
                TypeTarget::BlankPane(pane, pid)
            } else {
                TypeTarget::Unbound
            }
        } else {
            TypeTarget::Unbound
        });
        return Ok(());
    }
    let pinned = (msg.what == "task.ref").then(|| std::mem::take(&mut msg.target_thread));
    if agent.delivery() == Delivery::Queue {
        let r = runtime::load(&to.id);
        msg.target_thread = if r.conv.is_empty() { to.conv.clone() } else { r.conv };
        if pinned.is_some_and(|t| !t.is_empty() && t != msg.target_thread) {
            return Err("task reference conversation changed".into());
        }
        if msg.target_thread.is_empty() {
            msg.target_launch = if r.queue_launch.is_empty() { "unbound".into() } else { r.queue_launch };
        }
    }
    Ok(())
}

/// `aca msg`: puts a message in the other side's inbox and tries delivering it at once. Called from inside a session, the
/// sender is that session; `parent` = the session that delegated it. A nonzero `at` makes it scheduled: delivered at that
/// moment, and it may be sent to yourself (to wake yourself up later). `via`: the channel your words came in through,
/// named by whatever relays them (empty = none); only what is sent from outside a session can name one
pub fn send(store: &Store, cfg: &Config, to: &str, text: &str, at: u64, via: &str) -> Res<(Msg, Sent)> {
    let me = if let Some(s) = store.caller_session() {
        Some(s)
    } else if !store.is_owner() {
        None
    } else {
        std::env::var("ACA_SESSION_ID").ok().filter(|x| !x.is_empty()).and_then(|x| store.raw_get_exact(&x).ok().flatten())
    };
    send_as(store, cfg, me, to, text, at, via)
}

/// [`send`] from the sender named (None = you) instead of the session this process runs in: for what aca passes on in
/// someone's name, wherever it happens to run
pub fn send_as(store: &Store, cfg: &Config, me: Option<Session>, to: &str, text: &str, at: u64, via: &str) -> Res<(Msg, Sent)> {
    send_message(store, cfg, me, to, Msg { text: text.into(), at, via: via.into(), ..Default::default() })
}

pub(crate) fn send_message(store: &Store, cfg: &Config, me: Option<Session>, to_key: &str, mut msg: Msg) -> Res<(Msg, Sent)> {
    let (via, at) = (msg.via.as_str(), msg.at);
    if !via.is_empty() {
        // A session's own messages say who sent them already; a channel is where the user's words came from
        if me.is_some() {
            return Err(t!("--via 只能在会话外使用", "--via only works from outside a session").into());
        }
        crate::plugin::Channel::check_name(via)?;
    }
    let policy = store.visibility_policy()?;
    let to = match to_key {
        "parent" => {
            let me = me.as_ref().ok_or(t!(
                "parent 指派出当前会话的那个会话:只能在会话中使用",
                "parent is the session that dispatched this one: only works from inside a session"
            ))?;
            store
                .get(&me.parent)
                .map_err(|_| t!("当前会话没有 parent(不是被派出的会话)", "this session has no parent (it wasn't dispatched)").to_string())?
        }
        key => store.get(key)?,
    };
    if let Some(m) = &me {
        let allowed = policy.can_see_session(&crate::acl::Actor::session(&m.id, &m.group), &to.group)
            && (msg.what != "task.done" || policy.can_deliver_notice(&to.group, &m.group));
        if !allowed {
            return if to_key == "parent" {
                Err(t!("当前会话没有 parent(不是被派出的会话)", "this session has no parent (it wasn't dispatched)").into())
            } else {
                Err(tr!("没有会话 {to_key}", "no session {to_key}"))
            };
        }
    }
    // A cage is closed (see crate::sandbox): you can talk to its sessions, other sessions can't (unless it takes work in)
    if let (Some(m), Some((name, _))) = (&me, crate::sandbox::cage_of_session(cfg, &to).filter(|(_, b)| !b.delegate))
        && m.id != to.id
    {
        return Err(tr!(
            "{} 在沙箱 {name} 中,沙箱是封闭的:不从别的会话往里传话([sandbox.{name}] 写 delegate = true 打开)",
            "{} is inside sandbox {name}, which is closed: no messages go in from other sessions (delegate = true in [sandbox.{name}] opens it)",
            to.id
        ));
    }
    let (from, who) = match &me {
        Some(m) if m.id == to.id && at == 0 => {
            return Err(t!("不能发送给自己(定时的可以:--in)", "can't send to yourself (a scheduled one can: --in)").into());
        }
        Some(m) => (m.id.clone(), who(m, &runtime::load(&m.id))),
        None => ("you".to_string(), "你".to_string()),
    };
    // Preserve whitespace and long pastes in the input box and the router's handoff.
    let keep_words = me.is_none() && msg.what.is_empty() && (crate::task::is_router(store, &to) || (at == 0 && connected_bell(cfg, &to)));
    if !keep_words {
        msg.text = crate::task::said(store, me.as_ref(), &msg.text).to_owned();
        if at == 0 && msg.what.is_empty() {
            msg.prepend_quote(&router_quote(store, me.as_ref(), &to.id));
        }
    }
    bind_target(store, cfg, &to, &mut msg)?;
    let what = if !msg.what.is_empty() && crate::task::is_router(store, &to) { msg.what } else { String::new() };
    let m = post(Msg { from, who, to: to.id.clone(), kind: "msg".into(), wake: true, what, ..msg })?;
    if m.wake && at > paths::now() {
        if store.is_readonly() {
            let _ = later_via_host_tmux(&to.id, 0, &["--at", &at.to_string()]);
        } else {
            later_at(&to.id, at);
        }
        return Ok((m, Sent::Scheduled(at)));
    }
    if !m.wake {
        return Ok((
            m,
            Sent::Held(
                t!("10 分钟内发送过多:此条只保存,不唤醒", "too many within 10 minutes: this one is only kept, nobody is woken").into(),
            ),
        ));
    }
    // The message is in the inbox now: a failed attempt (a router's new shift that didn't come up, a paste tmux refused…)
    // doesn't undo that. Saying it failed would have the sender send it again and the inbox hold it twice; instead it's
    // held and retried on the single-locked backoff chain (5s..60s cap, up to 30m TTL) while waiting for the receiver's hooks
    let sent = deliver(store, cfg, &to.id, false).unwrap_or_else(|e| {
        schedule_hold_retry(&to.id, store.is_readonly());
        let e = clip(e.trim(), 300);
        Sent::Held(tr!(
            "无法送达({e}),将在 5 秒起退避重试(最长 30 分钟)",
            "couldn't deliver it ({e}); retrying with backoff from 5s (up to 30m)"
        ))
    });
    let sent = match ledger(&to.id) {
        Ok(l) => taken_along(sent, stage(&l, &m)),
        Err(_) if sent == Sent::Unconfirmed => sent,
        Err(e) => Sent::Held(e),
    };
    Ok((m, sent))
}

const QUEUED_BEHIND_BATCH: Tr = Tr::new(
    "前序消息先行处理,此条暂存于收件箱待后续送达",
    "earlier mail went first; kept in the inbox for the next delivery",
);

/// This message wakes its receiver, so a delivery that found nothing to do means another one running at the same moment (a
/// second sender, the receiver's own end of turn) already took it along: say where it got to rather than 「无需唤醒」(no need
/// to wake it)
fn taken_along(sent: Sent, st: Stage) -> Sent {
    match (sent, st) {
        (Sent::Held(why), Stage::Unconfirmed) if why == SANDBOX_DEFERRED.get() => Sent::Held(why),
        (Sent::Typed, Stage::Unconfirmed) => Sent::Typed,
        (_, Stage::Unconfirmed) => Sent::Unconfirmed,
        (Sent::Nothing, Stage::Queued) => Sent::Queued,
        (Sent::Nothing, Stage::Got) => Sent::Delivered,
        (Sent::Typed | Sent::Queued | Sent::Delivered | Sent::Unconfirmed, Stage::Pending) => {
            Sent::Held(QUEUED_BEHIND_BATCH.get().into())
        }
        (sent, _) => sent,
    }
}

/// `aca inbox take`: Claude's doorbell hook (FileChanged, asyncRewake). If there's something to wake for, writes it to
/// stderr and exits 2; otherwise exits 0
pub fn take_cmd() -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let Some(id) = std::env::var("ACA_SESSION_ID").ok().filter(|s| !s.is_empty()) else { return 0 };
    // Claude's background sessions inherit the original pane's environment; they aren't this session itself
    if std::env::var_os("CLAUDE_JOB_DIR").is_some() {
        return 0;
    }
    if matches!(runtime::SourceGen::from_env_for(&id), runtime::SourceGen::Invalid) {
        return 0;
    }
    let mut stderr = std::io::stderr();
    match take_bell_to_writer(&id, &mut stderr) {
        Ok(true) => 2,
        Ok(false) => 0,
        Err(e) => {
            let err_class = classify_bell_take_error(&e);
            let attempt_id = format!("a{}", paths::short_id());
            let diag_res = match try_pending(&id) {
                Ok(msgs) => {
                    let pending_ids: Vec<String> = msgs.into_iter().filter(|m| m.wake).map(|m| m.id).collect();
                    if pending_ids.is_empty() {
                        try_record_session_diag(&id, &attempt_id, "bell", "take_failed", "failed", "none", Some(err_class))
                    } else {
                        try_record_batch_diag(
                            &id,
                            &pending_ids,
                            &attempt_id,
                            "bell",
                            None,
                            "take_failed",
                            "failed",
                            "none",
                            Some(err_class),
                            None,
                            None,
                            None,
                        )
                    }
                }
                Err(_) => try_record_session_diag(&id, &attempt_id, "bell", "take_failed", "failed", "none", Some(err_class)),
            };
            if let Err(diag_err) = diag_res {
                eprintln!("aca: failed to record bell take_failed diag: {diag_err}");
            }
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
fn take_bell(id: &str) -> Res<Option<String>> {
    let mut buf = Vec::new();
    if take_bell_to_writer(id, &mut buf)? {
        Ok(Some(String::from_utf8(buf).map_err(mail_error)?))
    } else {
        Ok(None)
    }
}

fn take_bell_to_writer<W: std::io::Write>(id: &str, writer: &mut W) -> Res<bool> {
    let store = Store::open()?;
    let Some(me) = store.raw_get_exact(id)? else {
        return Err(t!("收件箱需要完整会话 id", "inbox requires the full session id").into());
    };
    let cfg = crate::config::load();
    // Fixed lock order: `_shift` -> `_mail` (`inbox/<id>.lock`) -> `run_lock` (`run/<id>.lock`).
    // Pre-acquiring `run/<id>.lock` BEFORE reading ACL or committing `got` eliminates every lock wait between
    // SQLite COMMIT and flushing `writer`, and ensures any external holder of `run/<id>.lock` blocks before ACL
    // evaluation so revoked mail is never committed or leaked.
    let _shift = crate::router::shift_lock(&store, &cfg, &me)?;
    let _mail = lock(id)?;
    let run_lock = runtime::lock_run(id)?;
    for attempt in 0..2 {
        let cur_r = run_lock.load();
        if !cur_r.current_shift()
            || !runtime::SourceGen::from_env_for(id).matches(cur_r.run_gen)
            || cur_r.opening_mail.is_some()
            || crate::session::compaction_hold(&cur_r, paths::now()).is_some()
        {
            return Ok(false);
        }
        let fresh_store = Store::open()?;
        let Some(latest_me) = fresh_store.raw_get_exact(id)? else {
            return Err(tr!("没有会话 {id}", "no session {id}"));
        };
        if latest_me.history != 0 || latest_me.archived != 0 {
            return Ok(false);
        }
        if !matches!(agent::of(&cfg, &latest_me)?.0.delivery(), Delivery::Bell | Delivery::Keep) {
            return Ok(false);
        }
        let got = eligible_with(&fresh_store, &latest_me, Target::Local)?;
        if !got.iter().any(|m| m.wake) {
            return Ok(false);
        }
        let parent = visible_parent(&fresh_store, &latest_me);
        let router = crate::task::is_router(&fresh_store, &latest_me);
        let hears = !parent.is_empty() && hears_done_with(&cfg, &latest_me, &cur_r.notify);
        let ids: Vec<String> = got.iter().map(|m| m.id.clone()).collect();
        let rendered = render_bell(&got, paths::now(), &parent, hears, router);
        let mut l = ledger(&latest_me.id)?;
        let fresh: Vec<String> = ids.iter().filter(|x| !l.got.contains(x)).cloned().collect();
        if fresh.is_empty() {
            return Ok(false);
        }
        let was_unconfirmed: std::collections::HashSet<String> =
            fresh.iter().filter(|x| l.unconfirmed.contains(x)).cloned().collect();
        let threads: std::collections::HashMap<String, String> =
            l.batches.iter().flat_map(|b| b.ids.iter().map(|mid| (mid.clone(), b.thread.clone()))).collect();
        l.got.extend(fresh.iter().cloned());
        l.unconfirmed.retain(|x| !ids.contains(x));
        l.queued.retain(|x| !ids.contains(x));
        l.preparing_ids.clear();
        l.batches.retain(|b| !b.ids.iter().any(|x| ids.contains(x)));
        match save_checked(&latest_me.id, &l, |tx_store| {
            verify_batch_acl(tx_store, &latest_me, Some(&parent), &got)
        }) {
            Ok(()) => {}
            Err(e) if is_acl_revoked(&e) => {
                let attempt_id = format!("r{}", paths::short_id());
                record_batch_diag(
                    &latest_me.id,
                    &fresh,
                    &attempt_id,
                    "bell",
                    None,
                    "rolled_back",
                    "held",
                    "none",
                    Some("acl_revoked"),
                    None,
                    None,
                    None,
                );
                if attempt == 0 {
                    continue;
                }
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
        // Strictly ZERO file locks or subprocesses between `save_checked` COMMIT and flushing `writer` (stderr).
        writer.write_all(rendered.as_bytes()).map_err(mail_error)?;
        writer.flush().map_err(mail_error)?;
        let words = opening_words(&got);
        let _ = run_lock.update(|r| {
            r.bell = true;
            if !matches!(r.status.as_str(), "running" | "waiting") {
                r.turn_via = words.as_ref().map(|w| w.via.clone()).unwrap_or_default();
            }
            if router {
                r.router_input = None;
                r.user_words = words;
                r.bell_via = Some(r.turn_via.clone());
            }
        });
        drop(run_lock);
        record_receipt_diag(&latest_me.id, &fresh, &was_unconfirmed, &threads, "bell");
        for x in &fresh {
            event::emit("message.delivered", id, json!({ "id": x, "how": "bell" }));
        }
        return Ok(true);
    }
    Ok(false)
}

/// `aca inbox watch`: the extra one run on Claude's SessionStart and CwdChanged. Replies with `watchPaths` so it watches
/// the doorbell; if anything is undelivered, rings once two seconds later (after it starts watching).
///
/// CwdChanged too because Claude replaces its watch list with what the CwdChanged hooks return whenever its working
/// directory changes, even a `cd` it resets right away (read in 2.1.318's code, reproduced: after `cd /tmp && pwd` the
/// doorbell went unanswered and the message fell back to typing)
pub fn watch_cmd() -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let Some(id) = std::env::var("ACA_SESSION_ID").ok().filter(|s| !s.is_empty()) else { return 0 };
    if std::env::var_os("CLAUDE_JOB_DIR").is_some() {
        return 0;
    }
    // The reply has to name the event it answers
    let event = serde_json::from_str::<Value>(&input)
        .ok()
        .and_then(|v| v["hook_event_name"].as_str().map(str::to_string))
        .filter(|e| e == "CwdChanged")
        .unwrap_or_else(|| "SessionStart".into());
    let cur_r = runtime::load(&id);
    if !cur_r.current_shift() || !runtime::SourceGen::from_env_for(&id).matches(cur_r.run_gen) {
        return 0;
    }
    let b = bell(&id);
    let bell_ready = match std::fs::symlink_metadata(&b) {
        Ok(meta) => meta.file_type().is_file(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ring(&id).is_ok(),
        Err(_) => false,
    };
    if !bell_ready {
        runtime::update(&id, |r| r.bell = false);
        let attempt_id = format!("a{}", paths::short_id());
        let _ = try_record_session_diag(&id, &attempt_id, "bell", "ring_failed", "failed", "none", Some("bell_io_error"));
        if wants_wake(&id) {
            later(&id, 2, &[]);
        }
        return 0;
    }
    runtime::update(&id, |r| r.bell = true);
    println!("{}", json!({ "hookSpecificOutput": { "hookEventName": event, "watchPaths": [b] } }));
    if wants_wake(&id) {
        later(&id, 2, &[]);
    }
    0
}

/// `aca inbox peer-wake <request_id>`: derive the peer target from `peer.db` + active pair binding,
/// enqueue a canonical peer doorbell, and trigger delivery. Returns exit code `0` or `10..=15`.
pub fn peer_wake_cmd(request_id: &str) -> i32 {
    peer_wake_with(request_id, |id| later(id, 0, &[]))
}

fn peer_wake_with<F: FnOnce(&str)>(request_id: &str, spawn_later: F) -> i32 {
    if !is_lower_hex32(request_id) {
        eprintln!("aca: peer-wake invalid request_id");
        return 10;
    }
    let ticket = match crate::peer::store::load_wake_ticket(request_id) {
        Ok(Some(t)) => t,
        Ok(None) => {
            eprintln!("aca: peer-wake ticket not found: {request_id}");
            return 10;
        }
        Err(err) => {
            eprintln!("aca: peer-wake ticket db error: {}", err.message);
            return 10;
        }
    };
    let (from_sid, target_sid) = match ticket.state.as_str() {
        "SUBMITTED" => (&ticket.sender_sid, &ticket.recipient_sid),
        "REPLIED" => (&ticket.recipient_sid, &ticket.sender_sid),
        _ => return 0,
    };
    let store = match Store::open() {
        Ok(s) => s,
        Err(err) => {
            eprintln!("aca: peer-wake registry unavailable: {err}");
            return 11;
        }
    };
    let target = match store.raw_get_exact(target_sid) {
        Ok(Some(s)) if s.history == 0 && s.archived == 0 => s,
        Ok(_) => {
            eprintln!("aca: peer-wake target unavailable: {target_sid}");
            return 12;
        }
        Err(err) => {
            eprintln!("aca: peer-wake registry lookup failed: {err}");
            return 11;
        }
    };
    let policy = match store.visibility_policy() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("aca: peer-wake visibility policy error: {err}");
            return 11;
        }
    };
    let pair = match store.pair_for(&target.id) {
        Ok(Some(p)) => p,
        Ok(None) => {
            eprintln!("aca: peer-wake pair not active for {target_sid}");
            return 12;
        }
        Err(err) => {
            eprintln!("aca: peer-wake pair lookup failed: {err}");
            return 12;
        }
    };
    if ticket.binding_id.is_empty() || pair.binding_id.is_empty() || ticket.binding_id != pair.binding_id {
        eprintln!("aca: peer-wake pair generation mismatch");
        return 12;
    }
    let bell = PeerBell {
        request_id: ticket.request_id.clone(),
        round: ticket.round,
        state: ticket.state.clone(),
        binding_id: ticket.binding_id.clone(),
    };
    let canonical = format_peer_bell(&bell);
    let mut msg = Msg {
        from: from_sid.clone(),
        who: PEER_WHO.to_string(),
        to: target.id.clone(),
        kind: PEER_KIND.to_string(),
        wake: true,
        text: canonical,
        peer: Some(bell),
        ..Default::default()
    };
    if !is_deliverable(&store, &policy, &target, &msg) {
        eprintln!("aca: peer-wake pair authorization rejected");
        return 12;
    }
    let cfg = crate::config::load();
    if let Some((name, _)) = crate::sandbox::cage_of_session(&cfg, &target).filter(|(_, b)| !b.delegate)
        && from_sid != &target.id
    {
        eprintln!("aca: peer-wake target {} is inside closed sandbox {name}", target.id);
        return 13;
    }
    if let Err(err) = bind_target(&store, &cfg, &target, &mut msg) {
        eprintln!("aca: peer-wake bind_target failed: {err}");
        return 14;
    }
    if let Err(err) = post(msg) {
        eprintln!("aca: peer-wake enqueue failed: {err}");
        return 14;
    }
    if store.is_readonly() || backend_blind_from_sandbox() {
        if let Err(err) = deliver(&store, &cfg, &target.id, false) {
            eprintln!("aca: peer-wake inline delivery failed: {err}");
            return 15;
        }
    } else {
        spawn_later(&target.id);
    }
    0
}

/// `aca inbox deliver <id> [--after secs] [--at time] [--retry] [--attempt n] [--expect-gen g] [--check id,…]`:
/// the follow-up hooks and commands leave, delivering once after a while or running the single-locked capped backoff chain.
pub fn deliver_cmd(
    id: &str,
    after: u64,
    at: u64,
    retry: bool,
    check: &[String],
    attempt: u32,
    expect_gen: Option<u64>,
) -> i32 {
    deliver_cmd_with(id, after, at, retry, check, attempt, expect_gen, schedule_hold_retry)
}

fn deliver_cmd_with<F: FnOnce(&str, bool)>(
    id: &str,
    after: u64,
    at: u64,
    retry: bool,
    check: &[String],
    attempt: u32,
    expect_gen: Option<u64>,
    schedule_retry: F,
) -> i32 {
    if attempt >= 1 {
        return run_retry_chain(id, after, check, attempt, expect_gen, paths::now());
    }
    let mut rem = after;
    while rem > 0 {
        if !paths::run_file(id).exists() {
            return 0;
        }
        let step = rem.min(1);
        std::thread::sleep(Duration::from_secs(step));
        rem -= step;
    }
    // The due moment goes by the wall clock: time asleep with the lid closed counts as passed, so it's delivered on waking.
    // A session deleted meanwhile has nothing left to wait for (a look set for when a compaction's hold runs out is half an
    // hour away)
    while paths::now() < at && paths::run_file(id).exists() {
        std::thread::sleep(Duration::from_secs(at.saturating_sub(paths::now()).min(30)));
    }
    // The session was deleted while waiting: don't open the registry (opening it would recreate the whole directory)
    if !paths::run_file(id).exists() {
        return 0;
    }
    match Store::open() {
        Ok(store) => {
            if deliver_inner(&store, &crate::config::load(), id, retry, check).is_err()
                && !retry_lock_held_externally(id)
            {
                schedule_retry(id, store.is_readonly());
            }
        }
        Err(_) => {
            if !retry_lock_held_externally(id) {
                schedule_retry(id, false);
            }
        }
    }
    0
}

fn retry_chain_should_continue(res: &Res<Sent>, rescheduled: bool) -> bool {
    match res {
        Ok(Sent::Starting) | Ok(Sent::Unconfirmed) => false,
        Ok(Sent::Held(_)) | Err(_) => true,
        Ok(_) => rescheduled,
    }
}

fn run_retry_chain(
    id: &str,
    after: u64,
    check: &[String],
    attempt: u32,
    expect_gen: Option<u64>,
    started_at: u64,
) -> i32 {
    run_retry_chain_with(id, after, check, attempt, expect_gen, started_at, retry_backoff_secs)
}

fn run_retry_chain_with<F: Fn(u32) -> u64>(
    id: &str,
    after: u64,
    check: &[String],
    attempt: u32,
    expect_gen: Option<u64>,
    started_at: u64,
    backoff: F,
) -> i32 {
    let target_gen = expect_gen.unwrap_or_else(|| runtime::load(id).run_gen);
    let _guard = match RetryLockGuard::acquire_outcome(id, target_gen, started_at) {
        RetryLockOutcome::Acquired(g) => g,
        RetryLockOutcome::AlreadyLocked => return 0,
        RetryLockOutcome::Error => {
            record_retry_diag(id, "retry_lock_error");
            return 0;
        }
    };
    let mut cur_attempt = attempt;
    let sleep_step_ok = |id: &str, target_gen: u64, started_at: u64| -> bool {
        if !paths::run_file(id).exists() {
            return false;
        }
        if paths::now().saturating_sub(started_at) >= MAX_RETRY_TTL_SECS {
            record_retry_diag(id, "retry_ttl_expired");
            return false;
        }
        let cur_r = runtime::load(id);
        cur_r.run_gen == target_gen && cur_r.status != "ended" && cur_r.idle_stopped == 0
    };
    loop {
        let wait_secs = if cur_attempt == attempt && after > 0 { after } else { backoff(cur_attempt) };
        let mut rem = wait_secs;
        while rem > 0 {
            if !sleep_step_ok(id, target_gen, started_at) {
                return 0;
            }
            std::thread::sleep(Duration::from_secs(1));
            rem -= 1;
        }
        if !sleep_step_ok(id, target_gen, started_at) {
            return 0;
        }
        let store = match Store::open() {
            Ok(store) => store,
            Err(_) => {
                cur_attempt = cur_attempt.saturating_add(1);
                continue;
            }
        };
        let s = match store.raw_get_exact(id) {
            Ok(Some(s)) => s,
            Ok(None) => return 0,
            Err(_) => {
                cur_attempt = cur_attempt.saturating_add(1);
                continue;
            }
        };
        let cur_r = runtime::load(id);
        if !target_likely_running(&s, &cur_r) || !wants_wake(id) {
            return 0;
        }
        if !crate::task::is_router(&store, &s)
            && !backend_blind_from_sandbox()
            && !matches!(crate::session::location::live(id), Ok(Some(_)))
        {
            return 0;
        }
        RETRY_RESCHEDULE.with(|c| c.set(false));
        let res = deliver_inner(&store, &crate::config::load(), id, true, check);
        let rescheduled = RETRY_RESCHEDULE.with(|c| {
            let v = c.get();
            c.set(false);
            v
        });
        if !retry_chain_should_continue(&res, rescheduled) {
            return 0;
        }
        if !crate::task::is_router(&store, &s)
            && !backend_blind_from_sandbox()
            && !matches!(crate::session::location::live(id), Ok(Some(_)))
        {
            return 0;
        }
        cur_attempt = cur_attempt.saturating_add(1);
    }
}

/// What `aca wait` ended on
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// Finished a turn (or went idle)
    Done,
    Asking,
    Failed,
    Exited,
    Timeout,
}

impl Outcome {
    pub fn code(self) -> i32 {
        match self {
            Outcome::Done => 0,
            Outcome::Asking => 2,
            Outcome::Failed => 3,
            Outcome::Exited => 4,
            Outcome::Timeout => 124,
        }
    }
}

/// Whether a session counts as "done waiting" right now. `since` = when waiting started: in the first few seconds, a
/// finish has to come after waiting started (a prompt just sent hasn't become "running" yet, so it still looks like the
/// last turn's "finished"); with messages still undelivered, it hasn't started yet
fn outcome(store: &Store, cfg: &Config, s: &Session, since: u64, now: u64) -> Option<Outcome> {
    // Read the screen: Claude sends no hook when interrupted with Esc, so going by hooks alone it would be "running" forever
    let Ok((pane, r, seen)) = status::observe_local(cfg, s, true) else { return Some(Outcome::Failed) };
    let (state, _, _) = status::merge(pane.as_ref(), &r, seen.as_ref(), now);
    match state {
        State::Running => None,
        // Asking at startup whether to trust the folder, with the setting on: the follow-up left when starting it is about to
        // answer for you, so it doesn't need you yet
        State::Ask if crate::trust::answering(cfg, s) => None,
        State::Ask => Some(Outcome::Asking),
        State::Error | State::Unknown => Some(Outcome::Failed),
        State::Exited | State::Stopped => Some(Outcome::Exited),
        State::Idle | State::Unread => {
            if pane.and_then(|p| r.codex_turn(p.pid)).is_some_and(|t| t != runtime::CodexTurn::Done) {
                return None;
            }
            let Ok(policy) = store.visibility_policy() else { return Some(Outcome::Failed) };
            let Ok(items) = list(&s.id) else { return Some(Outcome::Failed) };
            // An uncertain paste cannot make progress on its own. A later turn can still finish
            // normally without changing the older message's delivery record.
            if items.iter().any(|(m, st)| m.wake && *st == Stage::Unconfirmed && m.ts >= r.turn) {
                return Some(Outcome::Failed);
            }
            let busy = items
                .iter()
                .any(|(m, st)| m.wake && !matches!(st, Stage::Got | Stage::Unconfirmed) && is_deliverable(store, &policy, s, m));
            let never = r.turn == 0 && r.done == 0;
            let early = now.saturating_sub(since) < 3 && r.done < since;
            // Ended the turn with background tasks still running (Claude): it's woken for a new turn when they end, so it
            // isn't done yet. One that never ends (a server left running) is waited on until --timeout
            let bg = r.status == "done" && r.bg > 0;
            (!busy && !never && !early && !bg).then_some(Outcome::Done)
        }
    }
}

/// `aca wait`: waits for these sessions to finish a turn / wait for a confirmation / error / exit. `any` = return as soon
/// as one does. Called from inside a session: notices from the ones waited for are marked delivered, so the doorbell
/// won't wake it for them again
pub fn wait(store: &Store, cfg: &Config, keys: &[String], any: bool, timeout: Option<Duration>) -> Res<Vec<(Session, Outcome)>> {
    flush_pending_kicks();
    let sessions: Vec<Session> = keys.iter().map(|k| store.get(k)).collect::<Res<_>>()?;
    if sessions.is_empty() {
        return Err(t!("需要会话", "needs a session").into());
    }
    let caller = store
        .caller_session()
        .or_else(|| {
            store.is_owner().then(|| {
                std::env::var("ACA_SESSION_ID").ok().and_then(|id| store.raw_get_exact(&id).ok().flatten())
            }).flatten()
        })
        .map(|s| (runtime::load(&s.id), s));
    let since = paths::now();
    let t = Instant::now();
    let mut done: Vec<Option<Outcome>> = vec![None; sessions.len()];
    loop {
        let now = paths::now();
        for ((key, s), d) in keys.iter().zip(sessions.iter()).zip(done.iter_mut()) {
            if !store.is_owner() && !store.can_see_session_live(&s.id)? {
                return Err(tr!("没有会话 {key}", "no session {key}"));
            }
            if d.is_none() {
                *d = outcome(store, cfg, s, since, now);
            }
        }
        let finished = done.iter().filter(|d| d.is_some()).count();
        if finished == sessions.len() || (any && finished > 0) {
            break;
        }
        if timeout.is_some_and(|w| t.elapsed() >= w) {
            if !any {
                done.iter_mut().filter(|d| d.is_none()).for_each(|d| *d = Some(Outcome::Timeout));
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let out: Vec<(Session, Outcome)> = sessions.into_iter().zip(done).filter_map(|(s, d)| d.map(|d| (s, d))).collect();
    if let Some((before, me)) = caller {
        // Give the worker hook time to post, then check eligibility and acknowledge under the same lock.
        std::thread::sleep(Duration::from_millis(600));
        let Some(me) = store.raw_get_exact(&me.id)? else {
            if !store.is_owner() {
                return Err(t!("无法确认调用者身份", "can't verify the caller").into());
            }
            return Ok(out);
        };
        let _mail = lock(&me.id)?;
        let (me_agent, _) = agent::of(cfg, &me)?;
        let mail = if me_agent.delivery() == Delivery::Queue {
            let r = runtime::load(&me.id);
            if r.run_gen != before.run_gen
                || r.queue_launch != before.queue_launch
                || r.queue_binding != before.queue_binding
                || r.conv != before.conv
                || !runtime::SourceGen::from_env_for(&me.id).matches(r.run_gen)
                || !backend::get().self_pane().is_some_and(|p| queue_target(&me, &r, &p))
            {
                return Ok(out);
            }
            eligible_unisolated_with(store, &me, Target::Queue(&r))?
        } else if me_agent.name() == "agy" && me_agent.delivery() == Delivery::Type {
            let r = runtime::load(&me.id);
            let before_conv = if before.conv.is_empty() { me.conv.as_str() } else { before.conv.as_str() };
            let now_conv = if r.conv.is_empty() { me.conv.clone() } else { r.conv.clone() };
            let Some(pane) = backend::find(&me.id).filter(|p| {
                !p.dead && backend::get().self_pane().as_ref().is_none_or(|sp| sp == &p.pane)
            }) else {
                return Ok(out);
            };
            if r.run_gen != before.run_gen || now_conv != before_conv || !runtime::SourceGen::from_env_for(&me.id).matches(r.run_gen) {
                return Ok(out);
            }
            eligible_unisolated_with(store, &me, Target::Agy(&pane, now_conv, r.type_first_conv))?
        } else {
            let r = runtime::load(&me.id);
            if r.run_gen != before.run_gen || !runtime::SourceGen::from_env_for(&me.id).matches(r.run_gen) {
                return Ok(out);
            }
            eligible_unisolated_with(store, &me, Target::Local)?
        };
        let mut matched: Vec<Msg> = vec![];
        for (worker, outcome) in &out {
            let event = match outcome {
                Outcome::Done => "turn.done",
                Outcome::Failed => "turn.failed",
                Outcome::Asking => "agent.waiting",
                Outcome::Exited => "agent.exited",
                Outcome::Timeout => continue,
            };
            if let Some(m) = mail.iter().rev().find(|m| {
                m.kind == "notice" && m.from == worker.id && m.what == event && m.ts.saturating_add(2) >= since
            }) && !matched.iter().any(|x| x.id == m.id)
            {
                matched.push(m.clone());
            }
        }
        if !matched.is_empty() {
            match mark_locked_checked(&me, None, &matched, "wait") {
                Ok(()) => {}
                Err(e) if is_acl_revoked(&e) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_immediate_user_messages_and_router_quotes_carry_user_words() {
        // The interface and the external CLI both post as "you"; a relay also names its channel.
        let user = Msg { from: "you".into(), ..msg("m1", "msg", "可以") };
        let peer = msg("m2", "msg", "用户对「router」说(界面,10:00):\n「可以」");
        let mut words = user_words("可以", "Discord", 100);
        let mut from_router = || {
            let mut m = peer.clone();
            m.prepend_quote(&quote(&mut words, "router", &peer.to));
            m
        };
        let quoted = from_router();
        for m in [&user, &Msg { via: "Discord".into(), ..user.clone() }, &quoted] {
            assert!(m.carries_user_words(), "{m:?}");
        }
        assert!(opening_words(&[quoted]).is_none());
        for m in [
            from_router(),
            peer.clone(),
            Msg { kind: "notice".into(), ..user.clone() },
            Msg { what: "task.created".into(), ..user.clone() },
            Msg { at: 1, ..user.clone() },
            Msg { from: peer.to.clone(), at: 1, ..peer },
            Msg { via: NATIVE.into(), ..user },
        ] {
            assert!(!m.carries_user_words(), "{m:?}");
        }
    }

    #[test]
    fn old_inbox_lines_default_to_no_quote_and_only_quotes_write_the_flag() {
        let line = r#"{"id":"m1","from":"router","kind":"msg","wake":true,"text":"可以"}"#;
        let mut m: Msg = serde_json::from_str(line).unwrap();
        assert!(!m.quoted);
        assert!(serde_json::to_value(&m).unwrap().get("quoted").is_none());
        m.quoted = true;
        let record = serde_json::to_value(&m).unwrap();
        assert_eq!(record["quoted"], true);
        assert_eq!(serde_json::from_value::<Msg>(record).unwrap(), m);
    }

    #[test]
    fn a_message_another_delivery_took_along_says_where_it_got_to() {
        assert_eq!(taken_along(Sent::Nothing, Stage::Queued), Sent::Queued);
        assert_eq!(taken_along(Sent::Nothing, Stage::Got), Sent::Delivered);
        assert_eq!(taken_along(Sent::Nothing, Stage::Pending), Sent::Nothing);
        // Its own delivery's result stands
        assert_eq!(taken_along(Sent::Typed, Stage::Got), Sent::Typed);
        assert_eq!(taken_along(Sent::Held("x".into()), Stage::Pending), Sent::Held("x".into()));
    }

    fn msg(id: &str, kind: &str, text: &str) -> Msg {
        Msg {
            id: id.into(),
            ts: 100,
            from: "ef56".into(),
            who: "ef56「读文档」codex:labs".into(),
            to: "ab12".into(),
            kind: kind.into(),
            what: if kind == "notice" { "turn.done".into() } else { String::new() },
            wake: true,
            text: text.into(),
            at: 0,
            via: String::new(),
            quoted: false,
            target_thread: String::new(),
            target_launch: String::new(),
            type_target: None,
            peer: None,
        }
    }

    #[test]
    fn watched_worker_events_go_to_the_project_or_its_dispatcher_only_while_assigned() {
        use crate::store::Task;
        let store = Store::memory();
        let worker = Session { id: "worker".into(), group: "project".into(), ..Default::default() };
        for id in ["project-router", "desk", "worker"] {
            store.insert(&Session { id: id.into(), ..worker.clone() }).unwrap();
        }
        let r =
            Run {
                last: "最后一句".into(), ask: "选哪项？".into(), error: "连接失败".into(), notify: "none".into(), ..Default::default()
            };
        let events = [("turn.done", "done"), ("agent.waiting", "waiting"), ("turn.failed", "failed"), ("agent.exited", "exited")];
        let check = |expected: Option<&str>| {
            for (ev, short) in events {
                let got = notices(&store, &worker, &r, ev, short, &Config::default());
                assert_eq!(got.len(), usize::from(expected.is_some()), "{ev}: {got:?}");
                if let Some(to) = expected {
                    let m = &got[0];
                    assert_eq!(m.to, to);
                    assert_eq!(m.what, format!("task.{ev}"));
                    assert!(m.wake && m.text.contains("#1") && m.text.contains(&r.last) && m.text.contains("look worker"));
                    if short == "waiting" {
                        assert!(m.text.contains(&r.ask));
                    }
                    if short == "failed" {
                        assert!(m.text.contains(&r.error));
                    }
                }
            }
        };
        let task = Task { group: worker.group.clone(), given_by: "desk".into(), session: worker.id.clone(), ..Task::default() };
        let t = store.task_add(&task).unwrap();
        check(None);
        store.with_watch(t.n, Some(true), || Ok(())).unwrap();
        check(Some("desk"));
        store.group_set_router("project", "project-router").unwrap();
        check(Some("project-router"));
        store.task_done(t.n, "好了").unwrap();
        check(None);
    }

    #[test]
    fn a_router_parent_gets_one_exit_notice_for_a_worker_with_a_ticket() {
        let store = Store::memory();
        let parent = Session { id: "router".into(), group: "project".into(), ..Default::default() };
        let worker = Session { id: "worker".into(), group: parent.group.clone(), parent: parent.id.clone(), ..Default::default() };
        store.insert(&parent).unwrap();
        store.insert(&worker).unwrap();
        store.group_set_router(&parent.group, &parent.id).unwrap();
        let task = crate::store::Task { group: parent.group.clone(), session: worker.id.clone(), ..Default::default() };
        let t = store.task_add(&task).unwrap();

        let mut cfg = Config::default();
        cfg.inbox.notify = vec!["exited".into(), "done".into(), "waiting".into(), "failed".into()];
        let run = Run::default();
        for (ev, short) in [("turn.done", "done"), ("agent.waiting", "waiting"), ("turn.failed", "failed")] {
            assert!(notices(&store, &worker, &run, ev, short, &cfg).is_empty(), "{ev}");
        }
        let check_exit = |what: &str| {
            let msgs = notices(&store, &worker, &run, "agent.exited", "exited", &cfg);
            assert_eq!(msgs.len(), 1, "{msgs:?}");
            assert_eq!(msgs[0].to, parent.id);
            assert_eq!(msgs[0].what, what);
            assert!(msgs[0].wake);
        };
        check_exit("agent.exited");
        store.with_watch(t.n, Some(true), || Ok(())).unwrap();
        check_exit("task.agent.exited");
    }

    #[test]
    fn doorbell_submit_preserves_the_taken_words_and_channel_for_forwarding() {
        // Exercise the real inbox, registry and hook in an isolated process.
        let name = "inbox::tests::doorbell_submit_preserves_the_taken_words_and_channel_for_forwarding";
        if std::env::var_os("ACA_TEST_BELL").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-unit-bell-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env("ACA_TEST_BELL", "1")
                .env("HOME", &dir)
                .env("ACA_HOME", &dir)
                .env("ACA_TMUX_SOCKET", dir.file_name().unwrap())
                .env_remove("ACA_ROUTER_SHIFT")
                .output()
                .unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
            return;
        }
        let store = Store::open().unwrap();
        let s = Session { id: "ab12".into(), title: "aps".into(), tool: "claude".into(), group: "probe".into(), ..Default::default() };
        store.insert(&s).unwrap();
        store.group_set_router(&s.group, &s.id).unwrap();
        let cfg = crate::config::load();
        let (agent, _) = agent::of(&cfg, &s).unwrap();
        let words = "怎么还失败了,派个 agent 看看。…";
        for via in ["", "Discord"] {
            let m = post(Msg { via: via.into(), from: "you".into(), ..msg("", "msg", words) }).unwrap();
            let text = take_bell(&s.id).unwrap().unwrap();
            let prompt = format!(
                "<task-notification>\n<summary>aca: 收件箱有新消息</summary>\n</task-notification>\n<system-reminder>\n[aca] {text}\n</system-reminder>"
            );
            crate::hook::feed(&cfg, &s.id, &*agent, &json!({"hook_event_name":"UserPromptSubmit", "prompt":prompt}));
            let source = if via.is_empty() { "界面" } else { via };
            let clock = crate::schedule::clock(m.ts, m.ts);
            assert_eq!(
                forward(&store, Some(&s), "worker", "查一下"),
                format!("用户对「aps」说({source},{clock}):\n「{words}」\naps:查一下")
            );
            assert_eq!(forward(&store, Some(&s), "worker", "补一句"), "补一句");
            assert_eq!(runtime::load(&s.id).turn_via, via);
            crate::hook::feed(&cfg, &s.id, &*agent, &json!({"hook_event_name":"Stop","last_assistant_message":"好"}));
        }
    }

    #[test]
    fn only_the_user_who_opened_this_turn_is_quoted_once_per_recipient() {
        let mut r = Run::default();
        let now = 1234;
        let clock = crate::schedule::clock(now, now);
        let mut words = typed_words(&mut r, "  可以,,你定吧\n ", now).unwrap();
        assert_eq!(quote(&mut words, "aps", "w1"), format!("用户对「aps」说(界面,{clock}):\n「  可以,,你定吧\n 」\naps:"));
        assert!(quote(&mut words, "aps", "w1").is_empty());
        assert!(!quote(&mut words, "aps", "w2").is_empty());
        let mut m = Msg { from: "you".into(), text: "界".repeat(4501), ts: now, ..msg("m1", "msg", "") };
        for via in ["", "Discord"] {
            m.via = via.into();
            let mut w = opening_words(std::slice::from_ref(&m)).unwrap();
            assert_eq!((w.text.chars().count(), w.chars, w.via.as_str()), (4000, 4501, via));
            let source = if via.is_empty() { "界面" } else { via };
            assert_eq!(
                quote(&mut w, "aps", "w1"),
                format!("用户对「aps」说({source},{clock}):\n「{}」(共 4501 字,已截)\naps:", "界".repeat(1500))
            );
        }
        r.router_input = Some((input_hash(&m.text), opening_words(std::slice::from_ref(&m))));
        assert_eq!(typed_words(&mut r, &m.text, 9999).unwrap().ts, now);
        assert_eq!(typed_words(&mut r, &m.text, 9999).unwrap().ts, 9999);
        for input in ["[aca] 来自会话 w1:消息", "<task-notification>ok", "<cross-session-message/>"] {
            assert!(typed_words(&mut r, input, now).is_none());
        }
        m.at = now;
        assert!(opening_words(std::slice::from_ref(&m)).is_none());
        m.from = "w1".into();
        m.at = 0;
        assert!(opening_words(&[m]).is_none());
    }

    #[test]
    fn only_a_single_claude_paste_confirms_the_expected_router_input() {
        let body = "  [aca] 项目交接\n「保留原话」\n`echo literal`  \n";
        let wrapped = format!("\n\n<pasted_content id=\"402f\">\n{body}\n</pasted_content id=\"402f\">\n");
        let matched = |expected: &str, prompt: &str| {
            let mut r = Run {
                shift: "current".into(),
                router_input: Some((input_hash(expected), Some(user_words("原信", "Discord", 1)))),
                opening_mail: Some(vec!["mail".into()]),
                ..Default::default()
            };
            let origin = typed_words(&mut r, prompt, 2);
            assert!(r.router_input.is_none());
            let confirmed = r.opening_mail.is_some();
            assert_eq!(origin.is_some_and(|w| w.via == "Discord" && w.text == "原信" && w.ts == 1), confirmed);
            confirmed
        };
        assert!(matched(body, body));
        assert!(matched(body, &wrapped));
        assert!(matched(body, &wrapped.replace("402f", "ab19")));
        assert!(!matched(body.trim(), &wrapped));
        assert!(!matched(body, &wrapped.replacen("402f", "ab19", 1)));
        assert!(!matched(body, &format!("前{wrapped}")));
        assert!(!matched(body, &format!("{wrapped}后")));
        assert!(!matched(&format!("前\n\n{body}\n后"), &format!("前{wrapped}后")));
        let pair = format!("{wrapped}{wrapped}");
        let joined = pair.trim().strip_prefix("<pasted_content id=\"402f\">\n").unwrap();
        let joined = joined.strip_suffix("\n</pasted_content id=\"402f\">").unwrap();
        assert!(!matched(joined, &pair));
    }

    #[test]
    fn a_wrapped_reply_pasted_by_aca_keeps_its_inbox_origin_once() {
        let mail = [Msg { from: "you".into(), via: "Discord".into(), ..msg("m1", "msg", "  请继续\n保留「这句」  ") }];
        let input = render_as_input(&mail, 1000, "");
        let origin = opening_words(&mail).unwrap();
        let mut router = Run {
            shift: "current".into(),
            router_input: Some((input_hash(&input), Some(origin.clone()))),
            ..Default::default()
        };
        let prompt = format!("\n\n<pasted_content id=\"402f\">\n{input}\n</pasted_content id=\"402f\">\n");
        assert_eq!(typed_words(&mut router, &prompt, 2000), Some(origin));
        assert_eq!(typed_words(&mut router, &prompt, 3000), Some(user_words(&input, "", 3000)));
    }

    #[test]
    fn claude_paste_quotes_keep_the_body_and_the_users_surrounding_text() {
        let body = "  第一行\n「第二行」\n ";
        let block = format!("<pasted_content id=\"402f\">\n{body}\n</pasted_content id=\"402f\">");
        let wrapped = format!("\n\n{block}\n");
        let mut router = Run { shift: "current".into(), ..Default::default() };
        let mut words = |prompt: &str| typed_words(&mut router, prompt, 1).unwrap().text;
        assert_eq!(words(&wrapped), body);
        let mixed = format!("我说\n{block} 接着 {}。\n", block.replace("402f", "a0be"));
        assert_eq!(words(&mixed), format!("我说\n{body} 接着 {body}。\n"));
        let mismatched = block.replacen("402f", "ab19", 1);
        assert_eq!(words(&mismatched), mismatched);
        assert_eq!(typed_words(&mut Run::default(), &wrapped, 1).unwrap().text, wrapped);
    }

    #[test]
    fn escaped_tags_and_a_final_newline_confirm_only_the_same_handoff() {
        let original = concat!(
            "[aca] 项目交接 · probe\n",
            "17:57  用户  <pasted_content id=\"402f\"> 上一班\n",
            "</pasted_content id=\"402f\">\n",
        );
        let received = concat!(
            "\n\n<pasted_content id=\"c90b\">\n",
            "[aca] 项目交接 · probe\n",
            "17:57  用户  <\\pasted_content id=\"402f\"> 上一班\n",
            "<\\/pasted_content id=\"402f\">\n",
            "</pasted_content id=\"c90b\">\n",
        );
        for (prompt, matches) in [(received.to_owned(), true), (received.replace("上一班", "下一班"), false)] {
            let mut router = Run {
                shift: "current".into(),
                opening_mail: Some(vec!["m1".into()]),
                router_input: Some((input_hash(original), None)),
                ..Default::default()
            };
            assert!(typed_words(&mut router, &prompt, 100).is_none());
            assert_eq!(router.opening_mail.is_some(), matches);
        }
        assert_eq!(input_hash("a<\\b \t\n"), input_hash("a<b"));
        assert_ne!(input_hash(" a<b"), input_hash("a<b"));
        let mut ordinary = Run::default();
        ordinary.router_input = Some((pasted_input_hash(&ordinary, "reply \n"), Some(user_words("reply \n", "Discord", 1))));
        assert_eq!(typed_words(&mut ordinary, "reply", 2), Some(user_words("reply", "", 2)));
    }

    #[test]
    fn claude_user_quotes_restore_only_paste_tag_escapes() {
        let original = r#"请保留 <pasted_content id="abcd"> 和 </pasted_content>，还有 a<\b 与 <\pasted_content-extra"#;
        let escaped = r#"请保留 <\pasted_content id="abcd"> 和 <\/pasted_content>，还有 a<\b 与 <\pasted_content-extra"#;
        let prompt = format!("\n\n<pasted_content id=\"c90b\">\n{escaped}\n</pasted_content id=\"c90b\">\n");
        let mut router = Run { shift: "current".into(), ..Default::default() };
        assert_eq!(typed_words(&mut router, &prompt, 100).unwrap().text, original);
        assert_eq!(typed_words(&mut Run::default(), &prompt, 100).unwrap().text, prompt);
    }

    #[test]
    fn only_router_doorbells_omit_the_inbox_and_reply_commands() {
        let m = msg("m1", "msg", "原话里有 aca inbox");
        let batch = std::slice::from_ref(&m);
        let body = "1 条新消息(m1)\n1. ef56「读文档」codex:labs · 发来一句话 · 刚刚\n   「原话里有 aca inbox」";
        assert_eq!(render_bell(batch, 100, "", false, true), body);
        assert_eq!(render_bell(batch, 100, "ef56", false, true), format!("{body}  派你干活的会话交代的:直接在这里做"));
        assert_eq!(
            render(batch, 100, "", false),
            "1 条新消息(m1)· 全部:aca inbox\n1. ef56「读文档」codex:labs · 发来一句话 · 刚刚\n   「原话里有 aca inbox」  回话:aca msg ef56 \"…\""
        );
    }

    #[test]
    fn what_the_agent_sees_says_who_what_and_where_to_look_and_carries_the_ids() {
        let a = msg("m0000000a", "notice", "最后一句:「整理好了」  全文:aca output ef56");
        let b = Msg { from: "you".into(), ..msg("m0000000b", "msg", "先别动数据库\n等我回来") };
        let c = msg("m0000000c", "msg", "补一下测试");
        let text = render(&[a.clone(), b.clone(), c.clone()], 220, "", false);
        assert!(text.starts_with("3 条新消息(m0000000a m0000000b m0000000c)"), "{text}");
        assert!(text.contains("1. ef56「读文档」codex:labs · 跑完一轮 · 2 分钟前\n   最后一句:「整理好了」"), "{text}");
        // Multiple lines are indented to line up; messages from the user outside have no 「回话」 (reply)
        assert!(text.contains("2. 用户(在会话外面) · 发来一句话 · 2 分钟前\n   「先别动数据库\n   等我回来」\n"), "{text}");
        assert!(text.contains("「补一下测试」  回话:aca msg ef56"), "{text}");
        // From the session that delegated it: marked as assigned work; it hears "finished", so answering in place gets back,
        // and it isn't told to aca msg again
        let text = render(std::slice::from_ref(&c), 220, "ef56", true);
        assert!(text.contains("「补一下测试」  派你干活的会话交代的:直接在这里做、在这里回答") && !text.contains("aca msg"), "{text}");
        let text = render(std::slice::from_ref(&c), 220, "ef56", false);
        assert!(text.contains("「补一下测试」  派你干活的会话交代的:直接在这里做;要回它用 aca msg ef56"), "{text}");
        // Queued / typed in: the user's go as is, a session's only gets one extra line saying who, without "not typed by the
        // user" or how to reply
        let other = Msg { from: "zz99".into(), who: "zz99「别的」claude:sub".into(), ..c.clone() };
        let input = render_as_input(&[a, b, c, other], 220, "ef56");
        assert_eq!(
            input,
            "[aca] ef56「读文档」codex:labs 跑完一轮 · 2 分钟前\n最后一句:「整理好了」  全文:aca output ef56\n\n\
             先别动数据库\n等我回来\n\n\
             [aca] 派你干活的会话 ef56「读文档」codex:labs 说:\n补一下测试\n\n\
             [aca] 来自会话 zz99「别的」claude:sub:\n补一下测试"
        );
        // A message it scheduled for itself is due: say it scheduled it itself and how long ago, don't teach it to reply to itself
        let me =
            Msg { from: "ab12".into(), who: "ab12「主线」claude:sub".into(), at: 200, ..msg("m0000000d", "msg", "回来看看 CI") };
        let text = render(std::slice::from_ref(&me), 220, "", false);
        assert!(text.ends_with("\n1. 你自己 · 定时到点了 · 2 分钟前定的\n   「回来看看 CI」"), "{text}");
        assert_eq!(render_as_input(&[me], 220, ""), "[aca] 定时到点了(你 2 分钟前定的):\n回来看看 CI");
    }

    #[test]
    fn a_draft_is_any_non_dim_character_after_the_prompt_mark() {
        let l = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Both tools' hints are gray (SGR 2), as captured 2026-10-08
        assert_eq!(draft('❯', &l(&["● 好了", "\x1b[0m❯ \x1b[2mTry \"fix typecheck errors\"\x1b[0m"])), Some(false));
        assert_eq!(draft('›', &l(&["\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[22m"])), Some(false));
        assert_eq!(draft('❯', &l(&["❯ "])), Some(false));
        // You typed something
        assert_eq!(draft('❯', &l(&["❯ 人打的草稿"])), Some(true));
        assert_eq!(draft('›', &l(&["\x1b[2m›\x1b[0m half"])), Some(true));
        // Gray followed by normal-colored text (gray canceled)
        assert_eq!(draft('❯', &l(&["❯ \x1b[2mTry\x1b[22m x"])), Some(true));
        // A 2 among color parameters isn't gray
        assert_eq!(draft('❯', &l(&["❯ \x1b[38;2;2;2;2mx"])), Some(true));
        // Earlier lines in the conversation also start with the mark: look at the last one
        assert_eq!(draft('›', &l(&["› 上一句我说的", "• 回复", "› \x1b[2mAsk Codex to do anything"])), Some(false));
        // No input box (waiting for you to choose, interface not drawn yet)
        assert_eq!(draft('❯', &l(&["Loading…"])), None);
    }

    #[test]
    fn who_gets_told_follows_the_session_then_the_config_and_otherwise_nobody() {
        // Nobody asked for it: no notice
        assert!(!wanted("", &[], "done") && !wanted("", &[], "waiting"));
        let cfg = vec!["done".to_string(), "failed".to_string()];
        assert!(wanted("", &cfg, "done") && !wanted("", &cfg, "waiting"));
        assert!(wanted("waiting, exited", &cfg, "waiting") && !wanted("waiting,exited", &cfg, "done"));
        assert!(!wanted("none", &cfg, "done"));
        assert!(wanted("all", &[], "exited") && wanted("", &["all".to_string()], "waiting"));
    }

    #[test]
    fn a_notice_only_says_what_happened_and_how_to_answer() {
        let r = Run { last: "改好了。\n\n细节:\n  1. 改了 a.rs".into(), ..Default::default() };
        assert_eq!(notice_text("w2", "turn.done", &r), "最后一句:「改好了。 细节: 1. 改了 a.rs」  全文:aca output w2");
        let ask =
            Run { ask: "用哪个库?".into(), ask_kind: "choice".into(), ask_opts: vec!["A".into(), "B".into()], ..Default::default() };
        assert_eq!(notice_text("w2", "agent.waiting", &ask), "在问:「用哪个库?」\n选项:1 A  2 B  回答:aca answer w2 <选项号>");
        let perm = Run { ask: "Bash:rm -rf build".into(), ask_kind: "permission".into(), ..Default::default() };
        assert!(notice_text("w2", "agent.waiting", &perm).ends_with("aca answer w2 yes|no"));
        let multi = Run { ask_multi: true, ..ask };
        assert!(notice_text("w2", "agent.waiting", &multi).contains("界面里答"));
    }

    #[test]
    fn v03_a1_notices_and_deliverability_respect_live_group_visibility() {
        let store = Store::memory();
        store.group_create("A", "").unwrap();
        store.group_create("B", "").unwrap();
        store.group_create("C", "").unwrap();
        store.group_set_visibility("B", crate::acl::Visibility::Private).unwrap();
        store.group_set_visibility("C", crate::acl::Visibility::Private).unwrap();

        let mk = |id: &str, group: &str, parent: &str| Session {
            id: id.into(),
            title: id.into(),
            group: group.into(),
            tool: "shell".into(),
            parent: parent.into(),
            ..Session::default()
        };
        let a1 = mk("a1", "A", "");
        let b1 = mk("b1", "B", "a1");
        let b2 = mk("b2", "B", "b1");
        let a_child = mk("a2", "A", "b1");
        let c1 = mk("c1", "C", "b1");
        for s in [&a1, &b1, &b2, &a_child, &c1] {
            store.insert(s).unwrap();
        }
        let cfg = Config::default();
        let r = Run { notify: "all".into(), last: "done".into(), ..Run::default() };

        // Private worker b1 MUST NOT send parent notices to share parent a1.
        assert!(notices(&store, &b1, &r, "turn.done", "done", &cfg).is_empty());
        // Intra-group private b2 -> b1 notice IS allowed.
        assert_eq!(notices(&store, &b2, &r, "turn.done", "done", &cfg).len(), 1);
        // One-way: share child a2 -> private parent b1 notice IS allowed (B can see A).
        assert_eq!(notices(&store, &a_child, &r, "turn.done", "done", &cfg).len(), 1);
        // Cross-private: C worker c1 -> B parent b1 MUST NOT send notice.
        assert!(notices(&store, &c1, &r, "turn.done", "done", &cfg).is_empty());

        // Live deliverability check after group turned private (stale pending mail / late replies).
        let policy = store.visibility_policy().unwrap();
        let from_a_to_b = Msg { from: "a1".into(), to: "b1".into(), kind: "msg".into(), wake: true, ..Msg::default() };
        assert!(!is_deliverable(&store, &policy, &b1, &from_a_to_b));
        let late_notice_b_to_a = Msg { from: "b1".into(), to: "a1".into(), kind: "notice".into(), wake: true, ..Msg::default() };
        assert!(!is_deliverable(&store, &policy, &a1, &late_notice_b_to_a));
        let late_task_done_b_to_a =
            Msg { from: "b1".into(), to: "a1".into(), kind: "msg".into(), what: "task.done".into(), wake: true, ..Msg::default() };
        assert!(!is_deliverable(&store, &policy, &a1, &late_task_done_b_to_a));
        // Allowed: Owner -> private, self-scheduled, intra-group private, one-way private -> share msg.
        let from_owner = Msg { from: "you".into(), to: "b1".into(), kind: "msg".into(), wake: true, ..Msg::default() };
        let self_sched = Msg { from: "b1".into(), to: "b1".into(), kind: "msg".into(), wake: true, ..Msg::default() };
        let intra = Msg { from: "b2".into(), to: "b1".into(), kind: "msg".into(), wake: true, ..Msg::default() };
        let one_way = Msg { from: "b1".into(), to: "a1".into(), kind: "msg".into(), wake: true, ..Msg::default() };
        assert!(is_deliverable(&store, &policy, &b1, &from_owner));
        assert!(is_deliverable(&store, &policy, &b1, &self_sched));
        assert!(is_deliverable(&store, &policy, &b1, &intra));
        assert!(is_deliverable(&store, &policy, &a1, &one_way));
    }

    #[test]
    fn queue_failure_classifier_maps_known_errors_to_sanitized_classes_without_raw_text() {
        assert_eq!(
            classify_queue_failure(
                "Error: cannot queue through an embedded app server while a local app-server daemon is running; secret=TOKEN123",
                Some(1),
                None,
            ),
            ("rejected", "daemon_conflict")
        );
        assert_eq!(
            classify_queue_failure("Error: no rollout found for thread id 1234", Some(1), None),
            ("rejected", "thread_not_found")
        );
        assert_eq!(classify_queue_failure("error: unrecognized subcommand 'foo'", Some(2), None), ("rejected", "invalid_args"));
        assert_eq!(classify_queue_failure("Error: failed to connect to /tmp/x.sock", Some(1), None), ("exec_failed", "daemon_unreachable"));
        assert_eq!(classify_queue_failure("sqlite error: database is locked", Some(1), None), ("exec_failed", "sqlite_locked"));
        assert_eq!(classify_queue_failure("Authentication required", Some(1), None), ("rejected", "auth_required"));
        assert_eq!(classify_queue_failure("something unexpected", Some(7), None), ("exec_failed", "exit_nonzero"));
        assert_eq!(classify_queue_failure("", None, Some(9)), ("exec_failed", "signal_terminated"));
    }

    #[test]
    fn enqueue_runner_handles_spawn_failure_timeout_large_stderr_and_exit_codes() {
        let missing = Command::new("/nonexistent/aca-missing-codex-bin");
        assert_eq!(
            run_enqueue_cmd(missing, Duration::from_secs(1)),
            EnqueueOutcome::SpawnFailed { error_class: "command_not_found" }
        );

        let mut slow = Command::new("/bin/sh");
        slow.args(["-c", "sleep 5"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        assert_eq!(run_enqueue_cmd(slow, Duration::from_millis(120)), EnqueueOutcome::Timeout);

        let mut flood = Command::new("/bin/sh");
        flood
            .args([
                "-c",
                "echo 'Error: cannot queue through an embedded app server while a local app-server daemon is running' >&2; \
                 dd if=/dev/zero bs=1024 count=160 2>/dev/null | tr '\\0' 'x' >&2; exit 1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        assert_eq!(
            run_enqueue_cmd(flood, Duration::from_secs(5)),
            EnqueueOutcome::Failed { phase: "rejected", error_class: "daemon_conflict", exit_code: Some(1), signal: None }
        );

        let mut ok = Command::new("/bin/sh");
        ok.args(["-c", "exit 0"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        assert_eq!(run_enqueue_cmd(ok, Duration::from_secs(2)), EnqueueOutcome::Succeeded);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let nonexec = std::env::temp_dir().join(format!("aca-nonexec-{}.sh", paths::short_id()));
            std::fs::write(&nonexec, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&nonexec, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                run_enqueue_cmd(Command::new(&nonexec), Duration::from_secs(1)),
                EnqueueOutcome::SpawnFailed { error_class: "permission_denied" }
            );
            let _ = std::fs::remove_file(&nonexec);
        }

        let marker = std::env::temp_dir().join(format!("aca-exec-eff-{}.txt", paths::short_id()));
        let _ = std::fs::remove_file(&marker);

        let mut e127 = Command::new("/usr/bin/env");
        e127.args([
            "-u",
            "TMUX",
            "/bin/sh",
            "-c",
            &format!("echo synthetic-effect-127 >> '{}'; echo 'not found' >&2; exit 127", marker.display()),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
        assert_eq!(
            run_enqueue_cmd(e127, Duration::from_secs(2)),
            EnqueueOutcome::Failed {
                phase: "exec_failed",
                error_class: "command_not_found",
                exit_code: Some(127),
                signal: None,
            }
        );

        let mut e126 = Command::new("/usr/bin/env");
        e126.args([
            "-u",
            "TMUX",
            "/bin/sh",
            "-c",
            &format!("echo synthetic-effect-126 >> '{}'; echo 'permission denied' >&2; exit 126", marker.display()),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
        assert_eq!(
            run_enqueue_cmd(e126, Duration::from_secs(2)),
            EnqueueOutcome::Failed {
                phase: "exec_failed",
                error_class: "permission_denied",
                exit_code: Some(126),
                signal: None,
            }
        );

        let mut e1 = Command::new("/usr/bin/env");
        e1.args([
            "-u",
            "TMUX",
            "/bin/sh",
            "-c",
            &format!("echo synthetic-effect-1 >> '{}'; echo 'broken pipe' >&2; exit 1", marker.display()),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
        assert_eq!(
            run_enqueue_cmd(e1, Duration::from_secs(2)),
            EnqueueOutcome::Failed {
                phase: "exec_failed",
                error_class: "daemon_unreachable",
                exit_code: Some(1),
                signal: None,
            }
        );

        let recorded = std::fs::read_to_string(&marker).unwrap();
        assert!(recorded.contains("synthetic-effect-127"), "{recorded}");
        assert!(recorded.contains("synthetic-effect-126"), "{recorded}");
        assert!(recorded.contains("synthetic-effect-1"), "{recorded}");
        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn diag_lock_serializes_concurrent_record_diag_and_prune_diag_without_losing_tail_entries() {
        let name = "inbox::tests::diag_lock_serializes_concurrent_record_diag_and_prune_diag_without_losing_tail_entries";
        if std::env::var_os("ACA_UNIT_DIAG_LOCK").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-unit-diag-lock-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("ACA_UNIT_DIAG_LOCK", "1")
                .env("ACA_HOME", &dir)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let sid = "sdiaglock";
        let seed: Vec<DeliveryDiag> = (0..2100)
            .map(|i| DeliveryDiag {
                ts: i as u64,
                msg_id: format!("mold{i:04}"),
                attempt_id: format!("a{i:04}"),
                channel: "queue".into(),
                mode: Some("standalone".into()),
                phase: "queued".into(),
                outcome: "ok".into(),
                effect: "queued".into(),
                error_class: None,
                exit_code: Some(0),
                signal: None,
                thread: None,
                batch_size: Some(1),
            })
            .collect();
        try_record_diag(sid, &seed).unwrap();

        let kept: Vec<Msg> = (0..20).map(|i| msg(&format!("mkeep{i:02}"), "msg", "keep")).collect();
        let writer = std::thread::spawn(move || {
            let mut accepted = Vec::new();
            for i in 0..40 {
                let mid = format!("mkeep{:02}", i % 20);
                let aid = format!("aw{i:02}");
                if try_record_batch_diag(sid, &[mid], &aid, "bell", None, "rung", "ok", "none", None, None, None, None).is_ok() {
                    accepted.push(aid);
                }
            }
            accepted
        });
        for _ in 0..10 {
            prune_diag(sid, &kept);
            std::thread::sleep(Duration::from_millis(1));
        }
        let accepted = writer.join().unwrap();
        assert!(!accepted.is_empty(), "expected concurrent diagnostic writes to succeed alongside prune_diag");

        let all_after = read_diag(sid).unwrap();
        let kept_written: std::collections::HashSet<String> =
            all_after.iter().filter(|e| e.msg_id.starts_with("mkeep")).map(|e| e.attempt_id.clone()).collect();
        for aid in &accepted {
            assert!(kept_written.contains(aid), "lost acknowledged diagnostic write {aid} during concurrent prune");
        }
    }

    #[test]
    fn diagnostics_surfaces_session_take_failed_even_when_inbox_storage_is_corrupted() {
        let name = "inbox::tests::diagnostics_surfaces_session_take_failed_even_when_inbox_storage_is_corrupted";
        if std::env::var_os("ACA_UNIT_SESSION_DIAG").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-unit-sess-diag-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("ACA_UNIT_SESSION_DIAG", "1")
                .env("ACA_HOME", &dir)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let sid = "scorrupt";
        std::fs::create_dir_all(paths::inbox_dir()).unwrap();
        try_record_batch_diag(sid, &["m0000001".into()], "am1", "bell", None, "rung", "ok", "none", None, None, None, None).unwrap();
        try_record_batch_diag(
            sid,
            &["m0000002".into()],
            "am2",
            "queue",
            Some("standalone"),
            "queued",
            "ok",
            "queued",
            None,
            Some(0),
            None,
            Some("th-1"),
        )
        .unwrap();
        std::fs::write(file(sid), "{not valid json\n").unwrap();
        try_record_session_diag(sid, "asess1", "bell", "take_failed", "failed", "none", Some("inbox_storage_error")).unwrap();

        let rows = diagnostics(sid, None).unwrap();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0].message_id, SESSION_DIAG_ID);
        assert_eq!(rows[0].stage, "session");
        let latest = rows[0].latest.as_ref().unwrap();
        assert_eq!(
            (latest.channel.as_str(), latest.phase.as_str(), latest.error_class.as_deref()),
            ("bell", "take_failed", Some("inbox_storage_error"))
        );
        assert_eq!((rows[1].message_id.as_str(), rows[1].stage.as_str()), ("m0000001", "storage_error"));
        assert_eq!(
            (rows[2].message_id.as_str(), rows[2].stage.as_str(), rows[2].target_thread.as_str()),
            ("m0000002", "storage_error", "th-1")
        );
        let single = diagnostics(sid, Some("m0000001")).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].stage, "storage_error");
    }

    #[test]
    fn diag_lock_bounded_timeout_never_blocks_and_remove_cleans_without_resurrection() {
        let name = "inbox::tests::diag_lock_bounded_timeout_never_blocks_and_remove_cleans_without_resurrection";
        if std::env::var_os("ACA_UNIT_DIAG_BOUNDED").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-unit-diag-bnd-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("ACA_UNIT_DIAG_BOUNDED", "1")
                .env("ACA_HOME", &dir)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let sid = "sbounded";
        std::fs::create_dir_all(paths::inbox_dir()).unwrap();
        let lock_path = diag_lock_file(sid);
        let holder = std::fs::OpenOptions::new().create(true).append(true).open(&lock_path).unwrap();
        holder.lock().unwrap();
        let start = Instant::now();
        let res = try_record_session_diag(sid, "abnd", "bell", "rung", "ok", "none", None);
        let elapsed = start.elapsed();
        assert!(res.is_err(), "expected bounded timeout error when diag.lock is held");
        assert!(elapsed < Duration::from_millis(150), "try_record_diag blocked too long: {elapsed:?}");
        drop(holder);

        try_record_session_diag(sid, "abnd2", "bell", "rung", "ok", "none", None).unwrap();
        assert!(diag_file(sid).exists());
        remove(sid);
        assert!(!diag_file(sid).exists());
        assert!(!lock_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn nonblocking_regular_io_rejects_fifo_dir_and_symlinks_on_diag_and_bell_paths() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let name = "inbox::tests::nonblocking_regular_io_rejects_fifo_dir_and_symlinks_on_diag_and_bell_paths";
        if std::env::var_os("ACA_UNIT_DIAG_NONBLOCK").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-unit-diag-nb-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("ACA_UNIT_DIAG_NONBLOCK", "1")
                .env("ACA_HOME", &dir)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let sid = "snbio";
        std::fs::create_dir_all(paths::inbox_dir()).unwrap();
        let mk_fifo = |p: &std::path::Path| {
            let cpath = CString::new(p.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        };
        let real_target = paths::inbox_dir().join("real-target.txt");
        std::fs::write(&real_target, "target").unwrap();
        let missing_target = paths::inbox_dir().join("dangling-target.txt");

        for target_path in [diag_lock_file(sid), diag_file(sid), bell(sid)] {
            for kind in ["fifo", "dir", "symlink", "dangling"] {
                let _ = std::fs::remove_file(diag_lock_file(sid));
                let _ = std::fs::remove_file(diag_file(sid));
                let _ = std::fs::remove_file(bell(sid));
                let _ = std::fs::remove_dir_all(&target_path);
                match kind {
                    "fifo" => mk_fifo(&target_path),
                    "dir" => std::fs::create_dir_all(&target_path).unwrap(),
                    "symlink" => std::os::unix::fs::symlink(&real_target, &target_path).unwrap(),
                    "dangling" => std::os::unix::fs::symlink(&missing_target, &target_path).unwrap(),
                    _ => unreachable!(),
                }
                let t0 = Instant::now();
                if target_path == bell(sid) {
                    assert!(ring(sid).is_err(), "{kind} on .bell must fail immediately");
                } else {
                    assert!(
                        try_record_session_diag(sid, "anb", "bell", "rung", "ok", "none", None).is_err(),
                        "{kind} on {} must fail immediately",
                        target_path.display()
                    );
                    if target_path == diag_file(sid) {
                        assert!(read_diag(sid).is_err(), "{kind} on .diag.jsonl read must fail immediately");
                    }
                }
                assert!(t0.elapsed() < Duration::from_millis(80), "{kind} on {} took {:?}", target_path.display(), t0.elapsed());
                assert!(!missing_target.exists(), "dangling symlink target must never be created");
            }
            remove(sid);
            assert!(!target_path.exists() && std::fs::symlink_metadata(&target_path).is_err());
        }
    }

    #[test]
    fn remove_preserves_nonempty_directories_and_sentinel_files() {
        let name = "inbox::tests::remove_preserves_nonempty_directories_and_sentinel_files";
        if std::env::var_os("ACA_UNIT_REMOVE_NONEMPTY").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-unit-rm-nonempty-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("ACA_UNIT_REMOVE_NONEMPTY", "1")
                .env("ACA_HOME", &dir)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let sid = "skeepdir";
        std::fs::create_dir_all(paths::inbox_dir()).unwrap();
        let non_empty_paths = [diag_file(sid), bell(sid), diag_lock_file(sid)];
        for p in &non_empty_paths {
            std::fs::create_dir_all(p).unwrap();
            std::fs::write(p.join("sentinel.txt"), "do-not-delete").unwrap();
        }
        let empty_dir = paths::inbox_dir().join(format!("{sid}.shift"));
        std::fs::create_dir_all(&empty_dir).unwrap();
        let regular_jsonl = file(sid);
        std::fs::write(&regular_jsonl, "{}\n").unwrap();

        remove(sid);

        for p in &non_empty_paths {
            assert!(p.is_dir(), "non-empty dir {} must be preserved", p.display());
            assert_eq!(
                std::fs::read_to_string(p.join("sentinel.txt")).unwrap(),
                "do-not-delete",
                "sentinel file inside {} must be preserved",
                p.display()
            );
        }
        assert!(!empty_dir.exists(), "empty inbox directory should still be removed");
        assert!(!regular_jsonl.exists(), "regular inbox file should still be removed");
    }

    #[test]
    fn save_checked_aborts_and_restores_mirror_when_acl_check_fails() {
        let name = "inbox::tests::save_checked_aborts_and_restores_mirror_when_acl_check_fails";
        if std::env::var_os("ACA_UNIT_SAVE_CHECKED").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-unit-save-chk-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("ACA_UNIT_SAVE_CHECKED", "1")
                .env("ACA_HOME", &dir)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let sid = "ssavechk";
        std::fs::create_dir_all(paths::inbox_dir()).unwrap();
        let initial = Ledger { got: vec!["m0000001".into()], ..Default::default() };
        save(sid, &initial).unwrap();
        let state_before = std::fs::read_to_string(ledger_file(sid)).unwrap();

        let mut next = initial.clone();
        next.unconfirmed.push("m0000002".into());
        let err = save_checked(sid, &next, |_| Err(ACL_REVOKED_ERR.into())).unwrap_err();
        assert!(is_acl_revoked(&err), "unexpected error: {err}");

        let store = Store::open().unwrap();
        let head_after = store.receipt_head(sid).unwrap().unwrap();
        assert_eq!(head_after, state_before, "SQLite receipt head must remain unchanged on abort");
        assert_eq!(
            std::fs::read_to_string(ledger_file(sid)).unwrap(),
            state_before,
            ".state mirror must be restored to original snapshot on abort"
        );
        let parsed = ledger(sid).unwrap();
        assert_eq!(parsed.got, vec!["m0000001"]);
        assert!(parsed.unconfirmed.is_empty());
    }

    #[test]
    fn preparing_ids_stay_pending_omit_when_empty_and_auto_clear_on_next_write() {
        let name = "inbox::tests::preparing_ids_stay_pending_omit_when_empty_and_auto_clear_on_next_write";
        if std::env::var_os("ACA_UNIT_PREP_IDS").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-unit-prep-ids-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("ACA_UNIT_PREP_IDS", "1")
                .env("ACA_HOME", &dir)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let sid = "sprepids";
        std::fs::create_dir_all(paths::inbox_dir()).unwrap();
        let empty = Ledger::default();
        assert_eq!(serde_json::to_string(&empty).unwrap(), r#"{"got":[],"queued":[]}"#);
        let prepared = Ledger {
            got: vec!["m0000001".into()],
            preparing_ids: vec!["m0000002".into(), "m0000003".into()],
            ..Default::default()
        };
        save(sid, &prepared).unwrap();
        let loaded = ledger(sid).unwrap();
        assert_eq!(loaded.preparing_ids, vec!["m0000002", "m0000003"]);
        assert_eq!(stage(&loaded, &msg("m0000001", "msg", "a")), Stage::Got);
        assert_eq!(stage(&loaded, &msg("m0000002", "msg", "b")), Stage::Pending);
        assert_eq!(stage(&loaded, &msg("m0000003", "msg", "c")), Stage::Pending);

        {
            let _l = lock(sid).unwrap();
            mark_locked(sid, &["m0000002".to_string()], "bell").unwrap();
        }
        let after_mark = ledger(sid).unwrap();
        assert_eq!(after_mark.got, vec!["m0000001", "m0000002"]);
        assert!(after_mark.preparing_ids.is_empty());
        assert!(!std::fs::read_to_string(ledger_file(sid)).unwrap().contains("preparing_ids"));

        let mut with_prep = after_mark.clone();
        with_prep.preparing_ids.push("m0000003".into());
        save(sid, &with_prep).unwrap();
        clear_preparing(sid).unwrap();
        assert!(ledger(sid).unwrap().preparing_ids.is_empty());

        let overlap = Ledger {
            got: vec!["m0000001".into()],
            preparing_ids: vec!["m0000001".into()],
            ..Default::default()
        };
        save(sid, &overlap).unwrap();
        assert!(ledger(sid).is_err(), "overlapping preparing_ids/got must fail ledger consistency check");
    }

    #[cfg(unix)]
    #[test]
    fn nonblocking_runtime_and_event_io_reject_fifo_dir_and_symlinks() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let name = "inbox::tests::nonblocking_runtime_and_event_io_reject_fifo_dir_and_symlinks";
        if std::env::var_os("ACA_UNIT_RUN_EVENT_NB").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-unit-re-nb-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env("ACA_UNIT_RUN_EVENT_NB", "1")
                .env("ACA_HOME", &dir)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let sid = "srunnb";
        let run_lock_path = paths::run_file(sid).with_extension("lock");
        let events_log = paths::state_dir().join("events.jsonl");
        let events_lock = paths::state_dir().join("events.lock");
        std::fs::create_dir_all(run_lock_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(events_log.parent().unwrap()).unwrap();

        let mk_fifo = |p: &std::path::Path| {
            let cpath = CString::new(p.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        };
        let real_target = paths::state_dir().join("real-target.txt");
        std::fs::write(&real_target, "target").unwrap();
        let missing_target = paths::state_dir().join("dangling-target.txt");

        for target_path in [run_lock_path.clone(), events_lock.clone(), events_log.clone()] {
            for kind in ["fifo", "dir", "symlink", "dangling"] {
                let _ = std::fs::remove_file(&run_lock_path);
                let _ = std::fs::remove_file(&events_lock);
                let _ = std::fs::remove_file(&events_log);
                let _ = std::fs::remove_dir_all(&target_path);
                match kind {
                    "fifo" => mk_fifo(&target_path),
                    "dir" => std::fs::create_dir_all(&target_path).unwrap(),
                    "symlink" => std::os::unix::fs::symlink(&real_target, &target_path).unwrap(),
                    "dangling" => std::os::unix::fs::symlink(&missing_target, &target_path).unwrap(),
                    _ => unreachable!(),
                }
                let t0 = Instant::now();
                if target_path == run_lock_path {
                    assert!(runtime::lock_run(sid).is_err(), "{kind} on run.lock must fail immediately");
                    assert!(runtime::try_update(sid, |r| r.bell = true).is_err(), "{kind} on run.lock update must fail immediately");
                } else {
                    event::emit("message.delivered", sid, json!({ "id": "m1", "how": "bell" }));
                }
                assert!(t0.elapsed() < Duration::from_millis(80), "{kind} on {} took {:?}", target_path.display(), t0.elapsed());
                assert!(!missing_target.exists(), "dangling symlink target must never be created");
            }
            let _ = std::fs::remove_file(&target_path);
            let _ = std::fs::remove_dir_all(&target_path);
        }
    }

    #[test]
    fn blank_pane_inherits_only_first_conversation_on_same_pane_and_pid() {
        let pane = backend::Pane { pane: "%7".into(), pid: 4242, ..Default::default() };
        let other_pid = backend::Pane { pane: "%7".into(), pid: 9999, ..Default::default() };
        let other_pane = backend::Pane { pane: "%8".into(), pid: 4242, ..Default::default() };
        let blank_msg = Msg {
            id: "m1".into(),
            type_target: Some(TypeTarget::BlankPane("%7".into(), 4242)),
            ..Default::default()
        };
        let first = ("%7".to_string(), 4242u32, "conv-1".to_string());

        assert!(type_matches(&blank_msg, "", &pane, None));
        assert!(!type_matches(&blank_msg, "", &other_pid, None));
        assert!(!type_matches(&blank_msg, "", &other_pane, None));

        assert!(type_matches(&blank_msg, "conv-1", &pane, Some(&first)));

        assert!(!type_matches(&blank_msg, "conv-2", &pane, Some(&first)));
        assert!(!type_matches(&blank_msg, "conv-1", &other_pid, Some(&first)));
        assert!(!type_matches(&blank_msg, "conv-1", &other_pane, Some(&first)));
        assert!(!type_matches(&blank_msg, "conv-1", &pane, None));

        let conv_msg = Msg {
            id: "m2".into(),
            type_target: Some(TypeTarget::Conversation("conv-1".into())),
            ..Default::default()
        };
        assert!(type_matches(&conv_msg, "conv-1", &pane, Some(&first)));
        assert!(!type_matches(&conv_msg, "conv-2", &pane, Some(&first)));
    }

    #[test]
    fn later_tmux_shell_cmd_quotes_args_and_clears_caller_session_vars() {
        let cmd = later_tmux_shell_cmd_with_backend("/opt/a'b/aca", "sid1", 10, &["--check", "m1,m2"], "tmux");
        assert!(
            cmd.starts_with(
                "unset ACA_SESSION_ID ACA_INSTANCE_TOKEN ACA_ATTEMPT_ID ACA_RUN_GEN ACA_ROUTER_SHIFT CODEX_SANDBOX SANDBOX_RUNTIME; export ACA_BACKEND='tmux'"
            ),
            "{cmd}"
        );
        assert!(
            cmd.contains("exec '/opt/a'\\''b/aca' 'inbox' 'deliver' 'sid1' '--after' '10' '--check' 'm1,m2' </dev/null >/dev/null 2>&1"),
            "{cmd}"
        );
        let rex_cmd = later_tmux_shell_cmd_with_backend("/bin/aca", "sid2", 5, &["--retry"], "rex");
        assert!(rex_cmd.contains("export ACA_BACKEND='rex'"), "{rex_cmd}");
        let live_cmd = later_tmux_shell_cmd("/bin/aca", "sid3", 1, &[]);
        assert!(live_cmd.contains(&format!("ACA_BACKEND='{}'", backend::get().kind())), "{live_cmd}");
    }

    #[test]
    fn target_likely_running_and_sandbox_error_boundaries() {
        let base_s = Session { id: "s1".into(), archived: 0, ..Default::default() };
        let empty_r = Run::default();
        assert!(!target_likely_running(&base_s, &empty_r));

        let active_r = Run { started: 100, status: "idle".into(), bell: true, conv: "c1".into(), ..Default::default() };
        assert!(target_likely_running(&base_s, &active_r));
        assert!(!target_likely_running(&Session { archived: 1, ..base_s.clone() }, &active_r));
        assert!(!target_likely_running(&Session { history: 1, ..base_s.clone() }, &active_r));
        assert!(!target_likely_running(&base_s, &Run { status: "ended".into(), ..active_r.clone() }));
        assert!(!target_likely_running(&base_s, &Run { idle_stopped: 100, ..active_r.clone() }));

        assert!(target_likely_running(&base_s, &Run { started: 1, ..Default::default() }));
        assert!(target_likely_running(&base_s, &Run { status: "idle".into(), ..Default::default() }));
        assert!(target_likely_running(&base_s, &Run { type_pane: Some(("%1".into(), 42)), ..Default::default() }));
        assert!(target_likely_running(&base_s, &Run { bell: true, ..Default::default() }));
        assert!(target_likely_running(&base_s, &Run { conv: "conv-1".into(), ..Default::default() }));

        assert!(is_sandbox_permission_error("error connecting to /tmp/tmux/sock (Operation not permitted)"));
        assert!(is_sandbox_permission_error("Permission denied"));
        assert!(is_sandbox_permission_error("connect failed: EPERM"));
        assert!(is_sandbox_permission_error("connect failed: EACCES"));
        assert!(!is_sandbox_permission_error("no server running on /tmp/tmux-1000/default"));
        assert!(!is_sandbox_permission_error("can't run tmux: No such file or directory"));

        let deferred = Sent::Held(SANDBOX_DEFERRED.get().into());
        assert_eq!(taken_along(deferred.clone(), Stage::Unconfirmed), deferred);
        assert_eq!(taken_along(deferred.clone(), Stage::Pending), deferred);

        let behind = Sent::Held(QUEUED_BEHIND_BATCH.get().into());
        assert_eq!(taken_along(Sent::Typed, Stage::Pending), behind);
        assert_eq!(taken_along(Sent::Queued, Stage::Pending), behind);
        assert_eq!(taken_along(Sent::Delivered, Stage::Pending), behind);
        assert_eq!(taken_along(Sent::Unconfirmed, Stage::Pending), behind);
        assert_eq!(taken_along(Sent::Typed, Stage::Unconfirmed), Sent::Typed);
        assert_eq!(taken_along(Sent::Bell, Stage::Pending), Sent::Bell);
    }

    #[test]
    fn run_gen_source_gen_rejects_stale_and_invalid_and_keeps_legacy() {
        use runtime::SourceGen;
        assert!(SourceGen::Legacy.matches(2));
        assert!(SourceGen::Gen(2).matches(2));
        assert!(!SourceGen::Gen(1).matches(2));
        assert!(!SourceGen::Invalid.matches(2));
        assert_eq!(SourceGen::parse(None), SourceGen::Legacy);
        assert_eq!(SourceGen::parse(Some("")), SourceGen::Legacy);
        assert_eq!(SourceGen::parse(Some("0")), SourceGen::Invalid);
        assert_eq!(SourceGen::parse(Some("abc")), SourceGen::Invalid);
        assert_eq!(SourceGen::parse(Some("2")), SourceGen::Gen(2));
    }

    #[test]
    fn run_gen_guards_take_watch_and_wait_reject_stale_and_invalid_and_keep_legacy() {
        let name = "inbox::tests::run_gen_guards_take_watch_and_wait_reject_stale_and_invalid_and_keep_legacy";
        let Some(phase) = std::env::var("ACA_TEST_INBOX_GEN").ok() else {
            let dir = std::env::temp_dir().join(format!("aca-inbox-gen-{}", paths::short_id()));
            std::fs::create_dir_all(&dir).unwrap();
            let run_phase = |phase: &str, sid: Option<&str>, run_gen: Option<&str>| {
                let mut cmd = Command::new(std::env::current_exe().unwrap());
                cmd.args(["--exact", name])
                    .stdin(std::process::Stdio::null())
                    .env("ACA_TEST_INBOX_GEN", phase)
                    .env("HOME", &dir)
                    .env("ACA_HOME", &dir)
                    .env("ACA_TMUX_SOCKET", dir.file_name().unwrap())
                    .env_remove("CLAUDE_JOB_DIR")
                    .env_remove("ACA_ROUTER_SHIFT");
                match sid {
                    Some(v) => {
                        cmd.env("ACA_SESSION_ID", v);
                    }
                    None => {
                        cmd.env_remove("ACA_SESSION_ID");
                    }
                }
                match run_gen {
                    Some(v) => {
                        cmd.env("ACA_RUN_GEN", v);
                    }
                    None => {
                        cmd.env_remove("ACA_RUN_GEN");
                    }
                }
                let out = cmd.output().unwrap();
                assert!(
                    out.status.success(),
                    "phase {phase} failed:\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            };
            run_phase("setup", None, None);
            // inbox.rs:3768 take_cmd early exit on Invalid vs entering take_bell_to_writer on valid gen
            run_phase("take_cmd_invalid", Some("missing-s"), Some("not-a-num"));
            run_phase("take_cmd_live", Some("missing-s"), Some("2"));
            // inbox.rs:3837 take_bell_to_writer
            run_phase("take_bell_stale", Some("s1"), Some("1"));
            run_phase("take_bell_invalid", Some("s1"), Some("abc"));
            run_phase("take_bell_live", Some("s1"), Some("2"));
            run_phase("take_bell_legacy", Some("s1"), None);
            // inbox.rs:3948 watch_cmd
            run_phase("watch_stale", Some("s2"), Some("1"));
            run_phase("watch_invalid", Some("s2"), Some("bad"));
            run_phase("watch_live", Some("s2"), Some("2"));
            run_phase("watch_legacy", Some("s2"), None);
            // inbox.rs:4145 wait (Claude else branch)
            run_phase("wait_stale", Some("me"), Some("1"));
            run_phase("wait_invalid", Some("me"), Some("bad"));
            run_phase("wait_live", Some("me"), Some("2"));
            run_phase("wait_legacy", Some("me"), None);
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };

        match phase.as_str() {
            "setup" => {
                let store = Store::open().unwrap();
                let mk = |id: &str, group: &str, parent: &str| Session {
                    id: id.into(),
                    title: id.into(),
                    tool: "claude".into(),
                    group: group.into(),
                    parent: parent.into(),
                    ..Default::default()
                };
                store.insert(&mk("s1", "g", "")).unwrap();
                store.insert(&mk("s2", "g", "")).unwrap();
                store.insert(&mk("me", "g", "")).unwrap();
                store.insert(&mk("w1", "g", "me")).unwrap();
                runtime::update("s1", |r| r.run_gen = 2);
                runtime::update("s2", |r| {
                    r.run_gen = 2;
                    r.bell = false;
                });
                runtime::update("me", |r| r.run_gen = 2);
                runtime::update("w1", |r| r.status = "ended".into());
                post(Msg { to: "s1".into(), from: "you".into(), ..msg("", "msg", "bell-1") }).unwrap();
            }
            "take_cmd_invalid" => assert_eq!(take_cmd(), 0),
            "take_cmd_live" => assert_eq!(take_cmd(), 1),
            "take_bell_stale" | "take_bell_invalid" => assert!(take_bell("s1").unwrap().is_none()),
            "take_bell_live" => assert!(take_bell("s1").unwrap().is_some()),
            "take_bell_legacy" => {
                post(Msg { to: "s1".into(), from: "you".into(), ..msg("", "msg", "bell-legacy") }).unwrap();
                assert!(take_bell("s1").unwrap().is_some());
            }
            "watch_stale" | "watch_invalid" => {
                assert_eq!(watch_cmd(), 0);
                assert!(!runtime::load("s2").bell);
            }
            "watch_live" => {
                assert_eq!(watch_cmd(), 0);
                assert!(runtime::load("s2").bell);
            }
            "watch_legacy" => {
                runtime::update("s2", |r| r.bell = false);
                assert_eq!(watch_cmd(), 0);
                assert!(runtime::load("s2").bell);
            }
            "wait_stale" | "wait_invalid" => {
                let n = post(Msg {
                    ts: paths::now(),
                    to: "me".into(),
                    from: "w1".into(),
                    what: "agent.exited".into(),
                    ..msg("", "notice", "worker exited blocked")
                })
                .unwrap();
                let store = Store::open().unwrap().scoped_to_session("me").unwrap();
                let cfg = crate::config::load();
                let out = wait(&store, &cfg, &["w1".into()], false, Some(Duration::from_secs(2))).unwrap();
                assert_eq!(out.len(), 1);
                assert_eq!(out[0].1, Outcome::Exited);
                assert!(!ledger("me").unwrap().got.contains(&n.id));
            }
            "wait_live" => {
                let n = post(Msg {
                    ts: paths::now(),
                    to: "me".into(),
                    from: "w1".into(),
                    what: "agent.exited".into(),
                    ..msg("", "notice", "worker exited live")
                })
                .unwrap();
                let store = Store::open().unwrap().scoped_to_session("me").unwrap();
                let cfg = crate::config::load();
                let out = wait(&store, &cfg, &["w1".into()], false, Some(Duration::from_secs(2))).unwrap();
                assert_eq!(out.len(), 1);
                assert_eq!(out[0].1, Outcome::Exited);
                assert!(ledger("me").unwrap().got.contains(&n.id));
            }
            "wait_legacy" => {
                let n = post(Msg {
                    ts: paths::now(),
                    to: "me".into(),
                    from: "w1".into(),
                    what: "agent.exited".into(),
                    ..msg("", "notice", "worker exited legacy")
                })
                .unwrap();
                let store = Store::open().unwrap().scoped_to_session("me").unwrap();
                let cfg = crate::config::load();
                let out = wait(&store, &cfg, &["w1".into()], false, Some(Duration::from_secs(2))).unwrap();
                assert_eq!(out.len(), 1);
                assert_eq!(out[0].1, Outcome::Exited);
                assert!(ledger("me").unwrap().got.contains(&n.id));
            }
            other => panic!("unknown phase {other}"),
        }
    }

    #[test]
    fn notify_fulltext_inline_snapshot_truncation_rotation_symlink_bilingual_and_remove() {
        let name = "inbox::tests::notify_fulltext_inline_snapshot_truncation_rotation_symlink_bilingual_and_remove";
        if std::env::var_os("ACA_TEST_F10").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-f10-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env("ACA_TEST_F10", "1")
                .env("HOME", &dir)
                .env("ACA_HOME", &dir)
                .env("ACA_TMUX_SOCKET", dir.file_name().unwrap())
                .env_remove("ACA_ROUTER_SHIFT")
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        use sha2::{Digest, Sha256};

        // Bilingual notice_text assertions (preserve zh, add en).
        let r_done = Run { last: "summary ok".into(), ..Default::default() };
        let r_fail = Run { error: "boom".into(), ..Default::default() };
        let r_ask = Run { ask: "pick".into(), ask_kind: "choice".into(), ask_opts: vec!["A".into(), "B".into()], ..Default::default() };
        let r_perm = Run { ask: "run ls".into(), ask_kind: "permission".into(), ..Default::default() };
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert!(notice_text("w1", "turn.done", &r_done).contains("Last reply:"));
            assert!(notice_text("w1", "turn.done", &r_done).contains("Full reply: aca output w1"));
            assert!(notice_text("w1", "turn.failed", &r_fail).contains("Reason: boom"));
            assert!(notice_text("w1", "agent.exited", &Run::default()).contains("Its process exited"));
            assert!(notice_text("w1", "agent.waiting", &r_ask).contains("Options: 1 A  2 B"));
            assert!(notice_text("w1", "agent.waiting", &r_perm).contains("Needs permission: run ls"));
        });

        let ws = paths::home().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Store::open().unwrap();
        let mk = |id: &str, tool: &str, parent: &str| Session {
            id: id.into(),
            title: id.into(),
            group: "g".into(),
            tool: tool.into(),
            dir: ws.to_string_lossy().into_owned(),
            parent: parent.into(),
            ..Default::default()
        };
        store.insert(&mk("par", "claude", "")).unwrap();
        store.insert(&mk("wrk", "claude", "par")).unwrap();
        store.insert(&mk("curp", "cursor", "")).unwrap();
        store.insert(&mk("curw", "cursor", "curp")).unwrap();
        runtime::update("wrk", |r| r.notify = "all".into());
        runtime::update("curw", |r| r.notify = "all".into());
        let mut cfg = crate::config::load();
        cfg.tools.insert("cursor".into(), crate::config::Tool { cmd: vec!["true".into()], ..Default::default() });

        // 1. Inline <= 4 KiB
        let short_body = "short-ok-".repeat(20);
        notify_with_event(
            "wrk",
            "turn.done",
            &cfg,
            &json!({"hook_event_name":"Stop","last_assistant_message":short_body}),
            true,
        );
        let m_short = all("par").unwrap().pop().unwrap();
        assert!(m_short.text.contains(&short_body), "inline text missing: {}", m_short.text);
        assert!(!paths::notice_dir("par").exists(), "inline reply should not create snapshot file");

        // 2. Snapshot > 8,000 chars -> 0600 file under notices/par/<msg_id>.txt with matching sha256, zero workspace writes
        let long_body = "L".repeat(8_500);
        notify_with_event(
            "wrk",
            "turn.done",
            &cfg,
            &json!({"hook_event_name":"Stop","last_assistant_message":long_body}),
            true,
        );
        let m_long = all("par").unwrap().pop().unwrap();
        let snap_path = paths::notice_dir("par").join(format!("{}.txt", m_long.id));
        assert!(snap_path.is_file(), "snapshot missing: {}", snap_path.display());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&snap_path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let disk = std::fs::read_to_string(&snap_path).unwrap();
        assert_eq!(disk, long_body);
        let sha = format!("{:x}", Sha256::digest(disk.as_bytes()));
        assert!(m_long.text.contains(&snap_path.display().to_string()), "{}", m_long.text);
        assert!(m_long.text.contains(&sha), "{}", m_long.text);
        assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 0, "workspace must stay untouched");

        // 3. Cursor parent excluded from F10 snapshot/inline
        notify_with_event(
            "curw",
            "turn.done",
            &cfg,
            &json!({"hook_event_name":"Stop","last_assistant_message":long_body}),
            true,
        );
        assert!(!paths::notice_dir("curp").exists());
        let m_cur = all("curp").unwrap().pop().unwrap();
        assert!(!m_cur.text.contains(&long_body) && !m_cur.text.contains("sha256:"));

        // 4. > 1 MiB truncated with marker and total <= 1 MiB
        let huge = "H".repeat(NOTICE_SNAPSHOT_MAX_BYTES + 20_000);
        notify_with_event(
            "wrk",
            "turn.done",
            &cfg,
            &json!({"hook_event_name":"Stop","last_assistant_message":huge}),
            true,
        );
        let m_huge = all("par").unwrap().pop().unwrap();
        let huge_path = paths::notice_dir("par").join(format!("{}.txt", m_huge.id));
        let huge_disk = std::fs::read_to_string(&huge_path).unwrap();
        assert!(huge_disk.len() <= NOTICE_SNAPSHOT_MAX_BYTES);
        assert!(huge_disk.ends_with("[truncated at 1 MiB]"));

        // 5. 64-file rotation protects Pending/Unconfirmed snapshot files
        let mut l = ledger("par").unwrap();
        l.got.push(m_huge.id.clone());
        save("par", &l).unwrap();
        let protected_name = format!("{}.txt", m_long.id);
        let ndir = paths::notice_dir("par");
        for i in 0..70 {
            let p = ndir.join(format!("old-{i:03}.txt"));
            std::fs::write(&p, "old").unwrap();
        }
        notify_with_event(
            "wrk",
            "turn.done",
            &cfg,
            &json!({"hook_event_name":"Stop","last_assistant_message":long_body}),
            true,
        );
        assert!(ndir.join(&protected_name).is_file(), "pending snapshot must be protected from rotation");
        let count_after = std::fs::read_dir(&ndir).unwrap().count();
        assert!(count_after <= NOTICE_ROTATE_MAX_FILES, "expected <= 64 files after rotation, got {count_after}");

        // 6. Symlink dir/file refusal
        let sym_target = paths::home().join("sym-target");
        std::fs::create_dir_all(&sym_target).unwrap();
        let sym_parent = "symp";
        store.insert(&mk(sym_parent, "claude", "")).unwrap();
        store.insert(&mk("symw", "claude", sym_parent)).unwrap();
        runtime::update("symw", |r| r.notify = "all".into());
        #[cfg(unix)]
        {
            std::fs::create_dir_all(paths::inbox_dir().join("notices")).unwrap();
            std::os::unix::fs::symlink(&sym_target, paths::notice_dir(sym_parent)).unwrap();
            notify_with_event(
                "symw",
                "turn.done",
                &cfg,
                &json!({"hook_event_name":"Stop","last_assistant_message":long_body}),
                true,
            );
            assert_eq!(std::fs::read_dir(&sym_target).unwrap().count(), 0, "must not follow directory symlink");
        }
        // Remove must not delete symlink target
        save_pending_notice("par", 1, 1, "p1", "pending");
        assert!(paths::notice_pending_file("par").is_file());
        remove("par");
        assert!(!paths::notice_dir("par").exists(), "remove must clean notices/<id>/");
        assert!(!paths::notice_pending_file("par").exists(), "remove must clean .pending-<id>.json");
        remove(sym_parent);
        assert!(sym_target.is_dir(), "remove must not touch symlink target dir");
    }

    #[test]
    fn notify_fulltext_codex_relay_three_orderings_and_four_negative_guards() {
        let name = "inbox::tests::notify_fulltext_codex_relay_three_orderings_and_four_negative_guards";
        if std::env::var_os("ACA_TEST_F10_NEG").is_none() {
            let dir = std::env::temp_dir().join(format!("aca-f10neg-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env("ACA_TEST_F10_NEG", "1")
                .env("HOME", &dir)
                .env("ACA_HOME", &dir)
                .env("ACA_TMUX_SOCKET", dir.file_name().unwrap())
                .env_remove("ACA_ROUTER_SHIFT")
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let store = Store::open().unwrap();
        let ws = paths::home().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let mk = |id: &str, tool: &str, parent: &str| Session {
            id: id.into(),
            title: id.into(),
            group: "g".into(),
            tool: tool.into(),
            dir: ws.to_string_lossy().into_owned(),
            parent: parent.into(),
            ..Default::default()
        };
        store.insert(&mk("par", "claude", "")).unwrap();
        store.insert(&mk("wrk", "codex", "par")).unwrap();
        runtime::update("wrk", |r| {
            r.run_gen = 3;
            r.turn = 100;
            r.notify = "all".into();
        });
        let cfg = crate::config::load();
        let old_long = "O".repeat(8_200);
        let new_long = "N".repeat(8_300);

        // Codex relay ordering 1: Stop arrives first -> saves .pending -> done consumes it & deletes .pending
        save_pending_notice("wrk", 3, 100, "t1", &new_long);
        assert!(paths::notice_pending_file("wrk").is_file());
        let consumed = take_pending_notice("wrk", 3, 100, "t1");
        assert_eq!(consumed.as_deref(), Some(new_long.as_str()));
        assert!(!paths::notice_pending_file("wrk").exists());

        // Three-key mismatch guards: wrong run_gen, wrong turn, wrong prompt_id all reject & delete .pending
        for (rg, trn, pid) in [(2, 100, "t1"), (3, 99, "t1"), (3, 100, "other")] {
            save_pending_notice("wrk", 3, 100, "t1", &old_long);
            assert!(take_pending_notice("wrk", rg, trn, pid).is_none());
            assert!(!paths::notice_pending_file("wrk").exists());
        }

        // Negative guard (i): turn.done with empty/missing last_assistant_message must NOT leak previous r.last (>8 KiB)
        runtime::update("wrk", |r| r.last = old_long.clone());
        notify_with_event("wrk", "turn.done", &cfg, &json!({"hook_event_name":"Stop","last_assistant_message":""}), true);
        let m1 = all("par").unwrap().pop().unwrap();
        assert!(!m1.text.contains("sha256:") && !m1.text.contains("全文:\n") && !m1.text.contains("Full reply:\n"));
        notify_with_event("wrk", "turn.done", &cfg, &json!({"hook_event_name":"Stop"}), true);
        let m2 = all("par").unwrap().pop().unwrap();
        assert!(!m2.text.contains("sha256:") && !m2.text.contains("全文:\n") && !m2.text.contains("Full reply:\n"));

        // Negative guard (ii): turn.failed with no output must NOT leak r.last
        runtime::update("wrk", |r| r.error.clear());
        notify_with_event("wrk", "turn.failed", &cfg, &json!({"hook_event_name":"StopFailure"}), true);
        let m3 = all("par").unwrap().pop().unwrap();
        assert!(!m3.text.contains("sha256:") && !m3.text.contains(&old_long));

        // Negative guard (iii): agent.waiting with no long text must NOT leak r.last
        runtime::update("wrk", |r| r.ask.clear());
        notify_with_event("wrk", "agent.waiting", &cfg, &json!({"hook_event_name":"Notification"}), true);
        let m4 = all("par").unwrap().pop().unwrap();
        assert!(!m4.text.contains("sha256:") && !m4.text.contains(&old_long));

        // Negative guard (iv): turn_bounded=false (sandbox_report) must NEVER emit F10 snapshot even if event carries >8 KiB
        notify_with_event(
            "wrk",
            "turn.done",
            &cfg,
            &json!({"hook_event_name":"Stop","last_assistant_message":old_long}),
            false,
        );
        let m5 = all("par").unwrap().pop().unwrap();
        assert!(!m5.text.contains("sha256:") && !m5.text.contains("全文:\n") && !m5.text.contains("Full reply:\n"));
        assert!(!paths::notice_dir("par").exists(), "no snapshot may be created by any negative guard");
    }

    #[test]
    fn idle_retry_backoff_schedule_lock_reentry_stop_ttl_and_cleanup() {
        let name = "inbox::tests::idle_retry_backoff_schedule_lock_reentry_stop_ttl_and_cleanup";
        let phase = std::env::var("ACA_TEST_IDLE_RETRY").unwrap_or_default();
        if phase == "hold_ignore_term" {
            // Child process holding retry lock and ignoring SIGTERM; must exit via 1s gen-bump check.
            let id = std::env::var("ACA_TEST_RETRY_ID").unwrap();
            let run_gen: u64 = std::env::var("ACA_TEST_RETRY_GEN").unwrap().parse().unwrap();
            #[cfg(unix)]
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
            }
            let _ = deliver_cmd(&id, 10, 0, true, &[], 1, Some(run_gen));
            return;
        }
        if phase == "hold_external" {
            let id = std::env::var("ACA_TEST_RETRY_ID").unwrap();
            let _g = RetryLockGuard::acquire(&id, 1, paths::now()).unwrap();
            if let Ok(ready) = std::env::var("ACA_TEST_READY_FILE") {
                let _ = std::fs::write(ready, "1");
            }
            std::thread::sleep(Duration::from_secs(10));
            return;
        }
        if phase.is_empty() {
            let dir = std::env::temp_dir().join(format!("aca-idle-retry-{}", paths::short_id()));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env("ACA_TEST_IDLE_RETRY", "main")
                .env("HOME", &dir)
                .env("ACA_HOME", &dir)
                .env("ACA_TMUX_SOCKET", dir.file_name().unwrap())
                .env_remove("ACA_ROUTER_SHIFT")
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }

        // 1. Capped backoff schedule [5, 10, 20, 40, 60, 60]
        let seq: Vec<u64> = (1..=7).map(retry_backoff_secs).collect();
        assert_eq!(seq, vec![5, 10, 20, 40, 60, 60, 60]);
        assert_eq!(MAX_RETRY_TTL_SECS, 1800);
        assert_eq!(STOP_RETRY_WAIT_MS, 2000);

        let store = Store::open().unwrap();
        let ws = paths::home().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let s = Session {
            id: "rtry1".into(),
            title: "rtry1".into(),
            group: "g".into(),
            tool: "claude".into(),
            dir: ws.to_string_lossy().into_owned(),
            ..Default::default()
        };
        store.insert(&s).unwrap();
        runtime::update(&s.id, |r| {
            r.run_gen = 2;
            r.started = paths::now();
            r.status = "idle".into();
        });

        // 2. Single lock file + self-reentry guard (no self-SIGTERM, no deadlock, sets RETRY_RESCHEDULE)
        {
            let _g = RetryLockGuard::acquire(&s.id, 2, paths::now()).unwrap();
            assert!(self_holds_retry_lock(&s.id));
            assert!(RetryLockGuard::acquire(&s.id, 2, paths::now()).is_none(), "second concurrent holder must fail");
            let t0 = Instant::now();
            assert!(stop_retry_chain(&s.id).is_ok());
            assert!(t0.elapsed() < Duration::from_millis(500), "re-entrant stop_retry_chain must return immediately");
            RETRY_RESCHEDULE.with(|c| c.set(false));
            schedule_hold_retry(&s.id, false);
            assert!(RETRY_RESCHEDULE.with(|c| c.get()));
            let lock_files: Vec<_> = std::fs::read_dir(paths::inbox_dir().join("retry")).unwrap().flatten().collect();
            assert_eq!(lock_files.len(), 1, "must keep exactly one <sid>.lock file");
        }
        assert!(!self_holds_retry_lock(&s.id));

        let is_locked = |id: &str| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(paths::retry_lock_file(id))
                .is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
        };

        // 3. SIGTERM-ignoring holder exits within <= 1.5s once run_gen bumps
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("ACA_TEST_IDLE_RETRY", "hold_ignore_term")
            .env("ACA_TEST_RETRY_ID", &s.id)
            .env("ACA_TEST_RETRY_GEN", "2")
            .env("HOME", paths::home())
            .env("ACA_HOME", paths::home())
            .env("ACA_TMUX_SOCKET", std::env::var("ACA_TMUX_SOCKET").unwrap_or_default())
            .spawn()
            .unwrap();
        let wait_locked = Instant::now();
        while !is_locked(&s.id) {
            if wait_locked.elapsed() > Duration::from_secs(3) {
                let _ = child.kill();
                panic!("child failed to acquire retry lock");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let bump_t = Instant::now();
        runtime::update(&s.id, |r| r.run_gen = 3);
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if bump_t.elapsed() > Duration::from_millis(1500) {
                let _ = child.kill();
                panic!("SIGTERM-ignoring retry chain did not exit within 1.5s after gen bump");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        assert!(status.success());

        // 4. SIGKILL of holder lets a new chain immediately take over
        let ready_kill = paths::home().join("ready-kill");
        let _ = std::fs::remove_file(&ready_kill);
        let mut killed = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("ACA_TEST_IDLE_RETRY", "hold_external")
            .env("ACA_TEST_RETRY_ID", &s.id)
            .env("ACA_TEST_READY_FILE", &ready_kill)
            .env("HOME", paths::home())
            .env("ACA_HOME", paths::home())
            .spawn()
            .unwrap();
        let wait_locked = Instant::now();
        while !ready_kill.exists() {
            if wait_locked.elapsed() > Duration::from_secs(3) {
                let _ = killed.kill();
                panic!("hold_external child failed to acquire retry lock");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        killed.kill().unwrap();
        let _ = killed.wait();
        assert!(RetryLockGuard::acquire(&s.id, 3, paths::now()).is_some(), "new chain must take over after SIGKILL");

        // 5. Unkillable non-aca holder triggers STOP_RETRY_WAIT_MS timeout diag and returns Ok(())
        let ready_block = paths::home().join("ready-block");
        let _ = std::fs::remove_file(&ready_block);
        let mut blocker = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("ACA_TEST_IDLE_RETRY", "hold_external")
            .env("ACA_TEST_RETRY_ID", &s.id)
            .env("ACA_TEST_READY_FILE", &ready_block)
            .env("HOME", paths::home())
            .env("ACA_HOME", paths::home())
            .spawn()
            .unwrap();
        let wait_locked = Instant::now();
        while !ready_block.exists() {
            if wait_locked.elapsed() > Duration::from_secs(3) {
                let _ = blocker.kill();
                panic!("blocker child failed to acquire retry lock");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let t_stop = Instant::now();
        assert!(stop_retry_chain(&s.id).is_ok());
        assert!(t_stop.elapsed() >= Duration::from_millis(STOP_RETRY_WAIT_MS.saturating_sub(200)));
        let _ = blocker.kill();
        let _ = blocker.wait();
        let diag_raw = std::fs::read_to_string(diag_file(&s.id)).unwrap_or_default();
        assert!(diag_raw.contains("stop_retry_timeout"), "expected stop_retry_timeout diag, got: {diag_raw}");

        // 6. Real TTL expiry circuit breaker (`retry_ttl_expired`)
        runtime::update(&s.id, |r| {
            r.run_gen = 3;
            r.status = "idle".into();
        });
        let t_ttl = Instant::now();
        assert_eq!(run_retry_chain(&s.id, 5, &[], 1, Some(3), paths::now().saturating_sub(MAX_RETRY_TTL_SECS)), 0);
        assert!(t_ttl.elapsed() < Duration::from_millis(500), "expired TTL must exit immediately");
        let ttl_diag = std::fs::read_to_string(diag_file(&s.id)).unwrap_or_default();
        assert!(ttl_diag.contains("retry_ttl_expired"), "expected retry_ttl_expired diag, got: {ttl_diag}");

        // 7. Dead / missing live pane circuit breaker exits promptly (bounded via thread channel)
        let m_live = post(Msg { to: s.id.clone(), from: "you".into(), ..msg("", "msg", "no-pane") }).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let sid_dead = s.id.clone();
        std::thread::spawn(move || {
            let rc = run_retry_chain(&sid_dead, 1, &[], 1, Some(3), paths::now());
            let _ = tx.send(rc);
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(2500)).expect("dead/missing pane circuit breaker did not exit within 2.5s"),
            0
        );

        // 8. Stage::Unconfirmed never auto-retries & pure transition guard refuses Starting/Unconfirmed even if rescheduled
        assert!(!retry_chain_should_continue(&Ok(Sent::Starting), true));
        assert!(!retry_chain_should_continue(&Ok(Sent::Unconfirmed), true));
        assert!(retry_chain_should_continue(&Ok(Sent::Held("x".into())), false));
        assert!(retry_chain_should_continue(&Err("err".into()), false));
        assert!(retry_chain_should_continue(&Ok(Sent::Nothing), true));
        assert!(!retry_chain_should_continue(&Ok(Sent::Nothing), false));
        let mut l = ledger(&s.id).unwrap();
        l.unconfirmed.push(m_live.id.clone());
        save(&s.id, &l).unwrap();
        assert!(!wants_wake(&s.id), "unconfirmed mail must not trigger wake");
        let t_unc = Instant::now();
        assert_eq!(run_retry_chain(&s.id, 1, &[], 1, Some(3), paths::now()), 0);
        assert!(t_unc.elapsed() < Duration::from_millis(1500));
        assert!(ledger(&s.id).unwrap().unconfirmed.contains(&m_live.id));

        // 9. Router is exempt from dead-pane breaker yet still stops on TTL expiry and ended status
        let rt_s = Session { id: "rtryrt".into(), title: "rt".into(), group: "g".into(), tool: "claude".into(), ..Default::default() };
        store.insert(&rt_s).unwrap();
        store.group_set_router("g", &rt_s.id).unwrap();
        runtime::update(&rt_s.id, |r| {
            r.run_gen = 1;
            r.started = paths::now();
            r.status = "idle".into();
        });
        assert_eq!(run_retry_chain(&rt_s.id, 1, &[], 1, Some(1), paths::now().saturating_sub(MAX_RETRY_TTL_SECS)), 0);
        assert!(std::fs::read_to_string(diag_file(&rt_s.id)).unwrap_or_default().contains("retry_ttl_expired"));
        runtime::update(&rt_s.id, |r| r.status = "ended".into());
        assert_eq!(run_retry_chain(&rt_s.id, 10, &[], 1, Some(1), paths::now()), 0);
        remove(&rt_s.id);

        // 10. Directly verify deliver_cmd exits immediately on ended status without spinning
        runtime::update(&s.id, |r| r.status = "ended".into());
        let t_end = Instant::now();
        assert_eq!(deliver_cmd(&s.id, 10, 0, true, &[], 1, Some(3)), 0);
        assert!(t_end.elapsed() < Duration::from_millis(500), "ended session must exit retry loop immediately");

        // 11. Ancestor symlinks (e.g. symlinked root/state like GNU Stow or macOS /var -> /private/var) are allowed;
        //     symlinked aca-owned subdirs (`inbox/retry`) are rejected AND logged as retry_lock_error.
        #[cfg(unix)]
        {
            let real_root = paths::home().join("real-inbox");
            let sym_root = paths::home().join("sym-inbox");
            std::fs::create_dir_all(&real_root).unwrap();
            std::os::unix::fs::symlink(&real_root, &sym_root).unwrap();
            let sub = ensure_safe_subdir(&sym_root, &["notices", "p1"]).unwrap();
            assert!(sub.is_dir());
            assert!(write_private_nofollow_in(&sym_root, &["notices", "p1"], "m1.txt", b"ok").is_ok());

            let real_retry = paths::home().join("real-retry-escape");
            std::fs::create_dir_all(&real_retry).unwrap();
            let sym_s = Session { id: "rtrysym".into(), title: "sym".into(), group: "g".into(), tool: "claude".into(), ..Default::default() };
            store.insert(&sym_s).unwrap();
            runtime::update(&sym_s.id, |r| {
                r.run_gen = 1;
                r.status = "idle".into();
            });
            let retry_path = paths::inbox_dir().join("retry");
            let _ = std::fs::remove_file(paths::retry_lock_file(&s.id));
            let _ = std::fs::remove_dir(&retry_path);
            std::os::unix::fs::symlink(&real_retry, &retry_path).unwrap();
            assert!(matches!(RetryLockGuard::acquire_outcome(&sym_s.id, 1, paths::now()), RetryLockOutcome::Error));
            assert_eq!(run_retry_chain(&sym_s.id, 1, &[], 1, Some(1), paths::now()), 0);
            let sym_diag = std::fs::read_to_string(diag_file(&sym_s.id)).unwrap_or_default();
            assert!(sym_diag.contains("retry_lock_error"), "expected retry_lock_error diag, got: {sym_diag}");
            let _ = std::fs::remove_file(&retry_path);
            remove(&sym_s.id);
        }

        save_pending_notice(&s.id, 3, 1, "p", "hello");
        std::fs::create_dir_all(paths::notice_dir(&s.id)).unwrap();
        std::fs::write(paths::notice_dir(&s.id).join("m1.txt"), "snap").unwrap();
        remove(&s.id);
        assert!(!paths::retry_lock_file(&s.id).exists());
        assert!(!paths::notice_dir(&s.id).exists());
        assert!(!paths::notice_pending_file(&s.id).exists());
    }

    #[test]
    fn busy_fallback_retry_wait_turn_after_with_covers_status_flag_and_secs() {
        run_isolated_inbox_test(
            "inbox::tests::busy_fallback_retry_wait_turn_after_with_covers_status_flag_and_secs",
            "ACA_TEST_BUSY_FALLBACK_WITH",
            || {
                let id = "busywith";
                for st in ["running", "waiting", "idle"] {
                    runtime::update(id, |r| {
                        r.run_gen = 1;
                        r.status = st.into();
                    });
                    for (schedule_on_hold, secs, expected) in [
                        (true, 20, Some((id.to_string(), None, false))),
                        (true, 3, Some((id.to_string(), Some(3), false))),
                        (true, 0, Some((id.to_string(), Some(1), false))),
                        (false, 20, None),
                        (false, 3, None),
                        (false, 0, None),
                    ] {
                        let mut seen = None;
                        let res = wait_turn_after_with(id, schedule_on_hold, "busy", secs, |sid, initial, sandbox_ro| {
                            seen = Some((sid.to_string(), initial, sandbox_ro));
                        });
                        assert_eq!(res.unwrap(), Sent::Held("busy".into()));
                        assert_eq!(seen, expected, "status={st} schedule_on_hold={schedule_on_hold} secs={secs}");
                    }
                }
                remove(id);
            },
        );
    }

    #[test]
    fn busy_fallback_retry_wait_turn_real_path_sets_reschedule_only_when_allowed() {
        run_isolated_inbox_test(
            "inbox::tests::busy_fallback_retry_wait_turn_real_path_sets_reschedule_only_when_allowed",
            "ACA_TEST_BUSY_FALLBACK_REAL",
            || {
                let id = "busyreal";
                let _guard = RetryLockGuard::acquire(id, 1, paths::now()).expect("retry lock must be acquired");
                for st in ["running", "waiting"] {
                    runtime::update(id, |r| {
                        r.run_gen = 1;
                        r.status = st.into();
                    });

                    RETRY_RESCHEDULE.with(|c| c.set(false));
                    assert_eq!(wait_turn(id, true, "busy").unwrap(), Sent::Held("busy".into()));
                    assert!(RETRY_RESCHEDULE.with(|c| c.get()), "wait_turn(true) must reschedule while {st}");

                    RETRY_RESCHEDULE.with(|c| c.set(false));
                    assert_eq!(wait_turn(id, false, "busy").unwrap(), Sent::Held("busy".into()));
                    assert!(!RETRY_RESCHEDULE.with(|c| c.get()), "wait_turn(false) must not reschedule while {st}");

                    RETRY_RESCHEDULE.with(|c| c.set(false));
                    assert_eq!(wait_turn_after(id, true, "busy", 3).unwrap(), Sent::Held("busy".into()));
                    assert!(RETRY_RESCHEDULE.with(|c| c.get()), "wait_turn_after(true) must reschedule while {st}");

                    RETRY_RESCHEDULE.with(|c| c.set(false));
                    assert_eq!(wait_turn_after(id, false, "busy", 3).unwrap(), Sent::Held("busy".into()));
                    assert!(!RETRY_RESCHEDULE.with(|c| c.get()), "wait_turn_after(false) must not reschedule while {st}");
                }
                drop(_guard);
                remove(id);
            },
        );
    }

    #[test]
    fn busy_fallback_retry_ttl_warning_checks_all_six_conditions_and_bilingual_text() {
        run_isolated_inbox_test(
            "inbox::tests::busy_fallback_retry_ttl_warning_checks_all_six_conditions_and_bilingual_text",
            "ACA_TEST_BUSY_TTL_WARN_CONDS",
            || {
                let store = Store::open().unwrap();
                let target = Session {
                    id: "ttlwarn1".into(),
                    title: "worker".into(),
                    group: "team".into(),
                    tool: "claude".into(),
                    ..Default::default()
                };
                let other_sender = Session {
                    id: "othsrc1".into(),
                    title: "other".into(),
                    group: "other".into(),
                    tool: "claude".into(),
                    ..Default::default()
                };
                store.insert(&target).unwrap();
                store.insert(&other_sender).unwrap();
                store.group_set_visibility("team", crate::acl::Visibility::Private).unwrap();

                let expired_secs: u64 = 2_000;
                let expired_ms: u64 = expired_secs * 1000 + 750;
                let diag_entry = DeliveryDiag {
                    ts: expired_ms,
                    msg_id: SESSION_DIAG_ID.into(),
                    attempt_id: "rttl1".into(),
                    channel: "retry".into(),
                    mode: None,
                    phase: "retry_ttl_expired".into(),
                    outcome: "held".into(),
                    effect: "none".into(),
                    error_class: Some("retry_ttl_expired".into()),
                    exit_code: None,
                    signal: None,
                    thread: None,
                    batch_size: None,
                };
                try_record_diag(&target.id, &[diag_entry]).unwrap();

                runtime::update(&target.id, |r| {
                    r.run_gen = 1;
                    r.status = "running".into();
                    r.started = expired_secs - 10;
                    r.idle_stopped = 0;
                });

                let make_msg = |id: &str, from: &str, ts: u64, at: u64, wake: bool| Msg {
                    id: id.into(),
                    ts,
                    from: from.into(),
                    who: from.into(),
                    to: target.id.clone(),
                    kind: "msg".into(),
                    what: String::new(),
                    wake,
                    text: "ping".into(),
                    at,
                    via: String::new(),
                    quoted: false,
                    target_thread: String::new(),
                    target_launch: String::new(),
                    type_target: None,
                    peer: None,
                };

                let good = vec![(make_msg("m1", "you", expired_secs - 1, 0, true), Stage::Pending)];

                // Positive case: bilingual text check (Zh + En)
                let zh = crate::i18n::with(crate::i18n::Lang::Zh, || retry_ttl_expired_warning(&store, &target, &good));
                assert_eq!(
                    zh.as_deref(),
                    Some("⚠ 曾有后台保底重试达 30 分钟上限停止,仍有未送达消息待处理(用 aca inbox ttlwarn1 --diag 查看诊断)")
                );
                let en = crate::i18n::with(crate::i18n::Lang::En, || retry_ttl_expired_warning(&store, &target, &good));
                assert_eq!(
                    en.as_deref(),
                    Some("! a background fallback retry stopped at the 30m limit with undelivered mail still pending (run: aca inbox ttlwarn1 --diag)")
                );

                // Scheduled message due strictly before expiry still warns
                let sched_due_before = vec![(make_msg("m2", "you", expired_secs - 20, expired_secs - 1, true), Stage::Pending)];
                assert!(retry_ttl_expired_warning(&store, &target, &sched_due_before).is_some());

                // Same-second negatives: r.started == expired_secs, m.ts == expired_secs, m.at == expired_secs
                runtime::update(&target.id, |r| r.started = expired_secs);
                assert!(retry_ttl_expired_warning(&store, &target, &good).is_none());
                runtime::update(&target.id, |r| r.started = expired_secs + 1);
                assert!(retry_ttl_expired_warning(&store, &target, &good).is_none());
                runtime::update(&target.id, |r| r.started = expired_secs - 10);

                let same_sec_ts = vec![(make_msg("m3", "you", expired_secs, 0, true), Stage::Pending)];
                assert!(retry_ttl_expired_warning(&store, &target, &same_sec_ts).is_none());
                let same_sec_at = vec![(make_msg("m4", "you", expired_secs - 10, expired_secs, true), Stage::Pending)];
                assert!(retry_ttl_expired_warning(&store, &target, &same_sec_at).is_none());

                // Scheduled message due after expiry or still future scheduled
                let sched_after = vec![(make_msg("m5", "you", expired_secs - 10, expired_secs + 5, true), Stage::Pending)];
                assert!(retry_ttl_expired_warning(&store, &target, &sched_after).is_none());
                let future_sched = vec![(make_msg("m6", "you", expired_secs - 10, expired_secs + 60, true), Stage::Scheduled)];
                assert!(retry_ttl_expired_warning(&store, &target, &future_sched).is_none());

                // Delivered / non-pending stages
                for st in [Stage::Got, Stage::Queued, Stage::Unconfirmed] {
                    let items = vec![(make_msg("m7", "you", expired_secs - 5, 0, true), st)];
                    assert!(retry_ttl_expired_warning(&store, &target, &items).is_none(), "stage={st:?}");
                }

                // Non-wake message
                let non_wake = vec![(make_msg("m8", "you", expired_secs - 5, 0, false), Stage::Pending)];
                assert!(retry_ttl_expired_warning(&store, &target, &non_wake).is_none());

                // Undeliverable message (target group is private; cross-group sender cannot deliver)
                let undeliverable = vec![(make_msg("m9", &other_sender.id, expired_secs - 5, 0, true), Stage::Pending)];
                assert!(retry_ttl_expired_warning(&store, &target, &undeliverable).is_none());

                // Non-owner store
                let scoped = Store::open().unwrap().scoped_to_session(&target.id).unwrap();
                assert!(retry_ttl_expired_warning(&scoped, &target, &good).is_none());

                // Stopped / idle_stopped / history / archived
                runtime::update(&target.id, |r| r.status = "ended".into());
                assert!(retry_ttl_expired_warning(&store, &target, &good).is_none());
                runtime::update(&target.id, |r| {
                    r.status = "running".into();
                    r.idle_stopped = 1;
                });
                assert!(retry_ttl_expired_warning(&store, &target, &good).is_none());
                runtime::update(&target.id, |r| r.idle_stopped = 0);

                let mut hist_s = target.clone();
                hist_s.history = 1;
                assert!(retry_ttl_expired_warning(&store, &hist_s, &good).is_none());
                let mut arch_s = target.clone();
                arch_s.archived = 1;
                assert!(retry_ttl_expired_warning(&store, &arch_s, &good).is_none());

                remove(&target.id);
                remove(&other_sender.id);
            },
        );
    }

    #[test]
    fn busy_fallback_retry_ttl_warning_is_zero_lock_readonly_under_held_retry_lock() {
        run_isolated_inbox_test(
            "inbox::tests::busy_fallback_retry_ttl_warning_is_zero_lock_readonly_under_held_retry_lock",
            "ACA_TEST_BUSY_TTL_WARN_NOLOCK",
            || {
                let store = Store::open().unwrap();
                let target = Session {
                    id: "ttlwarn2".into(),
                    title: "worker".into(),
                    group: "team".into(),
                    tool: "claude".into(),
                    ..Default::default()
                };
                store.insert(&target).unwrap();

                let expired_secs: u64 = 3_000;
                let diag_entry = DeliveryDiag {
                    ts: expired_secs * 1000 + 200,
                    msg_id: SESSION_DIAG_ID.into(),
                    attempt_id: "rttl2".into(),
                    channel: "retry".into(),
                    mode: None,
                    phase: "retry_ttl_expired".into(),
                    outcome: "held".into(),
                    effect: "none".into(),
                    error_class: Some("retry_ttl_expired".into()),
                    exit_code: None,
                    signal: None,
                    thread: None,
                    batch_size: None,
                };
                try_record_diag(&target.id, &[diag_entry]).unwrap();
                runtime::update(&target.id, |r| {
                    r.run_gen = 1;
                    r.status = "running".into();
                    r.started = expired_secs - 5;
                    r.idle_stopped = 0;
                });

                let items = vec![(
                    Msg {
                        id: "m1".into(),
                        ts: expired_secs - 2,
                        from: "you".into(),
                        who: "you".into(),
                        to: target.id.clone(),
                        kind: "msg".into(),
                        what: String::new(),
                        wake: true,
                        text: "ping".into(),
                        at: 0,
                        via: String::new(),
                        quoted: false,
                        target_thread: String::new(),
                        target_launch: String::new(),
                        type_target: None,
                        peer: None,
                    },
                    Stage::Pending,
                )];

                // Must not create retry/<id>.lock when absent
                let lock_path = paths::retry_lock_file(&target.id);
                assert!(!lock_path.exists());
                assert!(retry_ttl_expired_warning(&store, &target, &items).is_some());
                assert!(!lock_path.exists(), "warning lookup must not create retry lock file");

                // Must return Some immediately without blocking while RetryLockGuard holds flock
                let guard = RetryLockGuard::acquire(&target.id, 1, paths::now()).expect("acquire retry lock");
                let t0 = Instant::now();
                assert!(retry_ttl_expired_warning(&store, &target, &items).is_some());
                assert!(t0.elapsed() < Duration::from_millis(200), "must not block on held retry lock");
                drop(guard);

                // Also verify with a raw OS flock not registered in HELD_RETRY_LOCKS
                let raw_lock = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path).unwrap();
                raw_lock.try_lock().unwrap();
                let t1 = Instant::now();
                assert!(retry_ttl_expired_warning(&store, &target, &items).is_some());
                assert!(t1.elapsed() < Duration::from_millis(200), "must not block on external OS retry flock");
                drop(raw_lock);

                remove(&target.id);
            },
        );
    }

    fn run_isolated_inbox_test(name: &str, env_key: &str, body: impl FnOnce()) {
        run_isolated_inbox_test_env(name, env_key, &[], body);
    }

    fn run_isolated_inbox_test_env(name: &str, env_key: &str, extra_env: &[(&str, &str)], body: impl FnOnce()) {
        if std::env::var_os(env_key).is_none() {
            let dir = std::env::temp_dir().join(format!("aca-unit-peer-{}", paths::short_id()));
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", name, "--nocapture"])
                .env(env_key, "1")
                .env("ACA_HOME", &dir)
                .env("ACA_TMUX_SOCKET", dir.file_name().unwrap())
                .env_remove("ACA_SESSION_ID")
                .env_remove("CODEX_SANDBOX")
                .env_remove("SANDBOX_RUNTIME")
                .env_remove("TMUX")
                .env_remove("TMUX_PANE");
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            let out = cmd.output().unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        body();
    }

    fn peer_bell_sample(from: &str, to: &str, req_id: &str, round: u64, state: &str, binding_id: &str) -> Msg {
        Msg {
            id: String::new(),
            ts: 100,
            from: from.into(),
            who: "aca.peer".into(),
            to: to.into(),
            kind: "peer".into(),
            what: String::new(),
            wake: true,
            text: String::new(),
            at: 0,
            via: String::new(),
            quoted: false,
            target_thread: String::new(),
            target_launch: String::new(),
            type_target: None,
            peer: Some(PeerBell {
                request_id: req_id.into(),
                round,
                state: state.into(),
                binding_id: binding_id.into(),
            }),
        }
    }

    #[test]
    fn peer_bell_render_matches_canonical_literal_without_leaking_text_or_title() {
        let req = "0123456789abcdef0123456789abcdef";
        let bid = "fedcba9876543210fedcba9876543210";
        let mut submitted = peer_bell_sample("pb_s1", "pb_s2", req, 2, "SUBMITTED", bid);
        submitted.id = "mpeer001".into();
        // Poison text with Chinese and shell command substitution to verify zero leakage.
        submitted.text = "不应出现的中文正文 $(touch /tmp/pwn)".into();

        let expected_submitted =
            format!("[aca.peer] origin_kind=peer_agent request_id={req} round=2 state=SUBMITTED action=peer_read");
        assert_eq!(render(std::slice::from_ref(&submitted), 200, "pb_s1", true), expected_submitted);
        assert_eq!(render_bell(std::slice::from_ref(&submitted), 200, "pb_s1", false, false), expected_submitted);
        assert_eq!(render_bell(std::slice::from_ref(&submitted), 200, "pb_s1", true, true), expected_submitted);
        assert_eq!(render_as_input(std::slice::from_ref(&submitted), 200, "pb_s1"), expected_submitted);

        let mut replied = peer_bell_sample("pb_s2", "pb_s1", req, 3, "REPLIED", bid);
        replied.id = "mpeer002".into();
        replied.text = "中文标题 $(x)".into();
        let expected_replied =
            format!("[aca.peer] origin_kind=peer_agent request_id={req} round=3 state=REPLIED action=peer_read");
        assert_eq!(render_bell(std::slice::from_ref(&replied), 200, "", false, false), expected_replied);
        assert_eq!(render_as_input(std::slice::from_ref(&replied), 200, ""), expected_replied);
        for out in [&expected_submitted, &expected_replied] {
            assert!(out.is_ascii() && !out.contains('\n') && !out.contains('\r'));
            assert!(!out.contains("$(x)") && !out.contains("中文") && !out.contains("不应出现"));
        }

        // Even if a caller attaches a poisoned sender title in `who` on a malformed peer msg,
        // rendering must never leak `who` or `text`.
        let mut poisoned_who = submitted.clone();
        poisoned_who.who = "pb_s1「中文标题 $(x)」claude".into();
        for rendered in [
            render_bell(std::slice::from_ref(&poisoned_who), 200, "pb_s1", false, false),
            render_as_input(std::slice::from_ref(&poisoned_who), 200, "pb_s1"),
        ] {
            assert!(!rendered.contains("中文") && !rendered.contains("$(x)") && !rendered.contains("不应出现"), "{rendered}");
        }

        // Ordinary message rendering stays byte-for-byte unchanged.
        let ordinary = msg("mord001", "msg", "hello");
        assert_eq!(
            render_bell(std::slice::from_ref(&ordinary), 100, "", false, true),
            "1 条新消息(mord001)\n1. ef56「读文档」codex:labs · 发来一句话 · 刚刚\n   「hello」"
        );
        assert_eq!(
            render_as_input(std::slice::from_ref(&ordinary), 100, ""),
            "[aca] 来自会话 ef56「读文档」codex:labs:\nhello"
        );
    }

    #[test]
    fn peer_bell_requires_kind_who_and_valid_structured_fields() {
        let store = Store::memory();
        let a = Session { id: "pb_v_a".into(), title: "中文标题 $(x)".into(), group: "g_pb_v".into(), tool: "claude".into(), ..Default::default() };
        let b = Session { id: "pb_v_b".into(), title: "target".into(), group: "g_pb_v".into(), tool: "claude".into(), ..Default::default() };
        store.insert(&a).unwrap();
        store.insert(&b).unwrap();
        let pair = store.bind_pair(&a.id, &b.id, 3).unwrap();
        let policy = store.visibility_policy().unwrap();

        let req = "abcdef0123456789abcdef0123456789";
        let bid = pair.binding_id.as_str();
        let valid = peer_bell_sample(&a.id, &b.id, req, 1, "SUBMITTED", bid);
        assert!(is_deliverable(&store, &policy, &b, &valid));

        // Missing `peer` struct with kind="peer" -> undeliverable.
        let mut missing_peer = valid.clone();
        missing_peer.peer = None;
        assert!(!is_deliverable(&store, &policy, &b, &missing_peer));

        // Wrong `kind` with `peer` present -> undeliverable.
        let mut wrong_kind = valid.clone();
        wrong_kind.kind = "msg".into();
        assert!(!is_deliverable(&store, &policy, &b, &wrong_kind));

        // Wrong `who` -> undeliverable.
        let mut wrong_who = valid.clone();
        wrong_who.who = "pb_v_a「中文标题 $(x)」claude".into();
        assert!(!is_deliverable(&store, &policy, &b, &wrong_who));

        // `from = "you"` or self -> undeliverable.
        let mut from_you = valid.clone();
        from_you.from = "you".into();
        assert!(!is_deliverable(&store, &policy, &b, &from_you));
        let mut from_self = valid.clone();
        from_self.from = b.id.clone();
        assert!(!is_deliverable(&store, &policy, &b, &from_self));

        // Invalid structured fields -> undeliverable.
        let bad_cases = [
            peer_bell_sample(&a.id, &b.id, "UPPER0123456789abcdef0123456789a", 1, "SUBMITTED", bid),
            peer_bell_sample(&a.id, &b.id, "short", 1, "SUBMITTED", bid),
            peer_bell_sample(&a.id, &b.id, req, 0, "SUBMITTED", bid),
            peer_bell_sample(&a.id, &b.id, req, 1, "ACKED", bid),
            peer_bell_sample(&a.id, &b.id, req, 1, "SUBMITTED", ""),
        ];
        for bad in &bad_cases {
            assert!(!is_deliverable(&store, &policy, &b, bad), "expected undeliverable: {bad:?}");
        }
    }

    #[test]
    fn peer_bell_eligible_isolates_interleaved_bells_and_ordinary_mail() {
        run_isolated_inbox_test(
            "inbox::tests::peer_bell_eligible_isolates_interleaved_bells_and_ordinary_mail",
            "ACA_UNIT_PB_ISO",
            || {
                let store = Store::open().unwrap();
                let src = Session { id: "pb_iso_a".into(), title: "中文标题 $(x)".into(), group: "g_pb_iso".into(), tool: "claude".into(), ..Default::default() };
                let dst = Session { id: "pb_iso_b".into(), title: "dst".into(), group: "g_pb_iso".into(), tool: "claude".into(), ..Default::default() };
                store.insert(&src).unwrap();
                store.insert(&dst).unwrap();
                let pair = store.bind_pair(&src.id, &dst.id, 5).unwrap();
                remove(&dst.id);

                let bid = pair.binding_id.as_str();
                let bell1 = post(peer_bell_sample(&src.id, &dst.id, "10000000000000000000000000000001", 1, "SUBMITTED", bid)).unwrap();
                let ord1 = post(Msg { from: src.id.clone(), to: dst.id.clone(), ..msg("", "msg", "first ordinary") }).unwrap();
                let bell2 = post(peer_bell_sample(&src.id, &dst.id, "10000000000000000000000000000002", 2, "REPLIED", bid)).unwrap();
                let ord2 = post(Msg { from: src.id.clone(), to: dst.id.clone(), ..msg("", "msg", "second ordinary") }).unwrap();

                // Batch 1: first waking message is bell1 -> isolated single bell only.
                let b1 = eligible_with(&store, &dst, Target::Local).unwrap();
                assert_eq!(b1.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![bell1.id.as_str()]);

                // After bell1 is delivered, Stop hook sees wants_wake == true; batch 2 takes ordinary messages without bell2.
                mark(&dst.id, std::slice::from_ref(&bell1.id), "bell").unwrap();
                assert!(wants_wake(&dst.id));
                let b2 = eligible_with(&store, &dst, Target::Local).unwrap();
                assert_eq!(b2.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![ord1.id.as_str(), ord2.id.as_str()]);

                // After ordinary batch is delivered, Stop hook sees wants_wake == true; batch 3 takes bell2 alone.
                mark(&dst.id, &[ord1.id.clone(), ord2.id.clone()], "bell").unwrap();
                assert!(wants_wake(&dst.id));
                let b3 = eligible_with(&store, &dst, Target::Local).unwrap();
                assert_eq!(b3.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![bell2.id.as_str()]);
                mark(&dst.id, std::slice::from_ref(&bell2.id), "bell").unwrap();
                assert!(!wants_wake(&dst.id));

                // Non-waking ordinary message ahead of a waking bell must not mix into the bell batch.
                let quiet = post(Msg { from: src.id.clone(), to: dst.id.clone(), wake: false, ..msg("", "msg", "quiet") }).unwrap();
                let bell3 = post(peer_bell_sample(&src.id, &dst.id, "10000000000000000000000000000003", 3, "SUBMITTED", bid)).unwrap();
                let ord3 = post(Msg { from: src.id.clone(), to: dst.id.clone(), ..msg("", "msg", "wake ord") }).unwrap();
                let b4 = eligible_with(&store, &dst, Target::Local).unwrap();
                assert_eq!(b4.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![bell3.id.as_str()]);
                mark(&dst.id, std::slice::from_ref(&bell3.id), "bell").unwrap();
                let b5 = eligible_with(&store, &dst, Target::Local).unwrap();
                assert_eq!(b5.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![quiet.id.as_str(), ord3.id.as_str()]);

                let _ = store.unbind_pair(&src.id);
                remove(&dst.id);
            },
        );
    }

    #[test]
    fn peer_bell_pending_handoff_filters_bells_without_dropping_ordinary_mail() {
        run_isolated_inbox_test(
            "inbox::tests::peer_bell_pending_handoff_filters_bells_without_dropping_ordinary_mail",
            "ACA_UNIT_PB_PND",
            || {
                let store = Store::open().unwrap();
                let src = Session { id: "pb_pnd_a".into(), title: "src".into(), group: "g_pb_pnd".into(), tool: "claude".into(), ..Default::default() };
                let dst = Session { id: "pb_pnd_b".into(), title: "dst".into(), group: "g_pb_pnd".into(), tool: "claude".into(), ..Default::default() };
                store.insert(&src).unwrap();
                store.insert(&dst).unwrap();
                let pair = store.bind_pair(&src.id, &dst.id, 5).unwrap();
                remove(&dst.id);

                let bid = pair.binding_id.as_str();
                let bell1 = post(peer_bell_sample(&src.id, &dst.id, "20000000000000000000000000000001", 1, "SUBMITTED", bid)).unwrap();
                let ord1 = post(Msg { from: src.id.clone(), to: dst.id.clone(), ..msg("", "msg", "ordinary one") }).unwrap();

                // With [bell, ordinary], pending() must return exactly [ordinary].
                let p = pending(&dst.id);
                assert_eq!(p.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![ord1.id.as_str()]);

                // Add another bell and ordinary message: pending() keeps all ordinary mail in original order.
                let bell2 = post(peer_bell_sample(&src.id, &dst.id, "20000000000000000000000000000002", 2, "REPLIED", bid)).unwrap();
                let ord2 = post(Msg { from: src.id.clone(), to: dst.id.clone(), ..msg("", "msg", "ordinary two") }).unwrap();
                let p2 = pending(&dst.id);
                assert_eq!(p2.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![ord1.id.as_str(), ord2.id.as_str()]);

                // mark() uses unisolated selection so marking ordinary mail succeeds even while bell1 is first.
                mark(&dst.id, &[ord1.id.clone(), ord2.id.clone()], "handoff").unwrap();
                assert!(pending(&dst.id).is_empty());
                // Both bells remain pending for delivery.
                let rem = eligible_with(&store, &dst, Target::Local).unwrap();
                assert_eq!(rem.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![bell1.id.as_str()]);
                mark(&dst.id, std::slice::from_ref(&bell1.id), "bell").unwrap();
                let rem2 = eligible_with(&store, &dst, Target::Local).unwrap();
                assert_eq!(rem2.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![bell2.id.as_str()]);

                let _ = store.unbind_pair(&src.id);
                remove(&dst.id);
            },
        );
    }

    #[test]
    fn peer_bell_queue_wire_is_single_line_ascii_and_matches_receipt() {
        run_isolated_inbox_test(
            "inbox::tests::peer_bell_queue_wire_is_single_line_ascii_and_matches_receipt",
            "ACA_UNIT_PB_Q",
            || {
                let store = Store::open().unwrap();
                let src = Session { id: "pb_q_a".into(), title: "中文标题 $(x)".into(), group: "g_pb_q".into(), tool: "codex".into(), ..Default::default() };
                let dst = Session { id: "pb_q_b".into(), title: "dst".into(), group: "g_pb_q".into(), tool: "codex".into(), ..Default::default() };
                store.insert(&src).unwrap();
                store.insert(&dst).unwrap();
                let pair = store.bind_pair(&src.id, &dst.id, 5).unwrap();
                remove(&dst.id);

                let req = "30000000000000000000000000000001";
                let bid = pair.binding_id.as_str();
                let mut bell = peer_bell_sample(&src.id, &dst.id, req, 4, "SUBMITTED", bid);
                bell.text = "不应泄露 $(x)".into();
                bell.target_thread = "thr-peer-1".into();
                let bell = post(bell).unwrap();

                let rendered = render_as_input(std::slice::from_ref(&bell), paths::now(), "");
                let expected_literal =
                    format!("[aca.peer] origin_kind=peer_agent request_id={req} round=4 state=SUBMITTED action=peer_read");
                assert_eq!(rendered, expected_literal);

                let (ids, wire) = promote_queue_checked(&dst, "", "thr-peer-1", std::slice::from_ref(&bell), &rendered).unwrap();
                assert_eq!(ids, vec![bell.id.clone()]);
                assert!(wire.is_ascii() && !wire.contains('\n') && !wire.contains('\r'), "wire must be single-line ASCII: {wire:?}");
                let prefix = wire.strip_prefix(&format!("{expected_literal} [aca queue ")).expect("wire must follow canonical literal + space + queue tag");
                assert!(prefix.ends_with(&format!(" {}]", bell.id)), "unexpected receipt suffix: {wire}");

                let l = ledger(&dst.id).unwrap();
                assert_eq!(match_queued_batch(&l, "thr-peer-1", &wire), vec![bell.id.clone()]);
                // Tampering with body or changing space to newline must fail receipt digest match.
                assert!(match_queued_batch(&l, "thr-peer-1", &wire.replacen(" [aca queue ", "\n[aca queue ", 1)).is_empty());
                assert!(match_queued_batch(&l, "thr-peer-1", &wire.replace("round=4", "round=5")).is_empty());
                assert!(match_queued_batch(&l, "thr-other", &wire).is_empty());

                // Ordinary queue batch retains newline separator and still matches receipt.
                let mut ord = Msg { from: src.id.clone(), to: dst.id.clone(), target_thread: "thr-peer-1".into(), ..msg("", "msg", "ordinary queue text") };
                ord = post(ord).unwrap();
                let ord_rendered = render_as_input(std::slice::from_ref(&ord), paths::now(), "");
                let (ord_ids, ord_wire) = promote_queue_checked(&dst, "", "thr-peer-1", std::slice::from_ref(&ord), &ord_rendered).unwrap();
                assert_eq!(ord_ids, vec![ord.id.clone()]);
                assert!(ord_wire.starts_with(&format!("{ord_rendered}\n[aca queue ")), "ordinary wire changed: {ord_wire:?}");
                let l2 = ledger(&dst.id).unwrap();
                assert_eq!(match_queued_batch(&l2, "thr-peer-1", &ord_wire), vec![ord.id.clone()]);

                let _ = store.unbind_pair(&src.id);
                remove(&dst.id);
            },
        );
    }

    #[test]
    fn peer_bell_post_bypasses_brake_and_does_not_count_toward_ordinary_quota() {
        run_isolated_inbox_test(
            "inbox::tests::peer_bell_post_bypasses_brake_and_does_not_count_toward_ordinary_quota",
            "ACA_UNIT_PB_BRK",
            || {
                let dst1 = "pb_brk_1";
                let dst2 = "pb_brk_2";
                remove(dst1);
                remove(dst2);

                let bid = "dddd1111eeee2222ffff333300001111";
                // Fill ordinary quota with 20 messages, then send 21 peer bells: every bell stays wake=true.
                for i in 0..BRAKE {
                    let m = post(Msg { from: "pb_src".into(), to: dst1.into(), ..msg("", "msg", &format!("ord {i}")) }).unwrap();
                    assert!(m.wake);
                }
                for i in 1..=(BRAKE + 1) {
                    let req = format!("{i:032x}");
                    let b = post(peer_bell_sample("pb_src", dst1, &req, i as u64, "SUBMITTED", bid)).unwrap();
                    assert!(b.wake, "peer bell #{i} must stay wake=true even past brake limit");
                }

                // Send 20 peer bells first to dst2, then 1 ordinary message: ordinary message must stay wake=true.
                for i in 1..=BRAKE {
                    let req = format!("a{i:031x}");
                    let b = post(peer_bell_sample("pb_src", dst2, &req, i as u64, "SUBMITTED", bid)).unwrap();
                    assert!(b.wake);
                }
                let ord_after_bells = post(Msg { from: "pb_src".into(), to: dst2.into(), ..msg("", "msg", "still wakes") }).unwrap();
                assert!(ord_after_bells.wake, "peer bells must not consume ordinary sender brake quota");

                remove(dst1);
                remove(dst2);
            },
        );
    }

    #[test]
    fn peer_bell_post_deduplicates_same_request_id_and_state() {
        run_isolated_inbox_test(
            "inbox::tests::peer_bell_post_deduplicates_same_request_id_and_state",
            "ACA_UNIT_PB_DUP",
            || {
                let dst = "pb_dup_1";
                remove(dst);

                let req = "40000000000000000000000000000001";
                let bid = "eeee1111ffff22220000333311112222";
                let first = post(peer_bell_sample("pb_src", dst, req, 1, "SUBMITTED", bid)).unwrap();
                let second = post(peer_bell_sample("pb_src", dst, req, 1, "SUBMITTED", bid)).unwrap();
                assert_eq!(second.id, first.id);
                assert_eq!(all(dst).unwrap().len(), 1);

                // Same request_id with different state (REPLIED) is allowed as a distinct message.
                let replied = post(peer_bell_sample("pb_src", dst, req, 1, "REPLIED", bid)).unwrap();
                assert_ne!(replied.id, first.id);
                assert_eq!(all(dst).unwrap().len(), 2);

                // Duplicate REPLIED does not append a third message.
                let replied_dup = post(peer_bell_sample("pb_src", dst, req, 1, "REPLIED", bid)).unwrap();
                assert_eq!(replied_dup.id, replied.id);
                assert_eq!(all(dst).unwrap().len(), 2);

                remove(dst);
            },
        );
    }

    #[test]
    fn peer_bell_legacy_inbox_without_peer_field_remains_readable() {
        run_isolated_inbox_test(
            "inbox::tests::peer_bell_legacy_inbox_without_peer_field_remains_readable",
            "ACA_UNIT_PB_LEG",
            || {
                let dst = "pb_leg_1";
                remove(dst);
                std::fs::create_dir_all(paths::inbox_dir()).unwrap();
                let legacy_line = r#"{"id":"mlegacy01","ts":1700000000,"from":"you","who":"user","to":"pb_leg_1","kind":"msg","what":"","wake":true,"text":"legacy body","at":0}"#;
                std::fs::write(file(dst), format!("{legacy_line}\n")).unwrap();

                let items = list(dst).unwrap();
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].0.id, "mlegacy01");
                assert_eq!(items[0].0.text, "legacy body");
                assert_eq!(items[0].0.peer, None);
                assert_eq!(items[0].1, Stage::Pending);

                // Serializing an ordinary message omits the optional `peer` field.
                let serialized = serde_json::to_string(&items[0].0).unwrap();
                assert!(!serialized.contains("\"peer\""), "{serialized}");

                remove(dst);
            },
        );
    }

    #[test]
    fn peer_acl_cross_group_pairs_allow_bell_and_still_block_ordinary_mail() {
        use crate::acl::Visibility;

        let store = Store::memory();
        let sh = Session { id: "pa_sh".into(), title: "share".into(), group: "g_share".into(), tool: "claude".into(), ..Default::default() };
        let p1 = Session { id: "pa_p1".into(), title: "priv1".into(), group: "g_priv1".into(), tool: "claude".into(), ..Default::default() };
        let p2 = Session { id: "pa_p2".into(), title: "priv2".into(), group: "g_priv2".into(), tool: "claude".into(), ..Default::default() };
        let p3 = Session { id: "pa_p3".into(), title: "priv3".into(), group: "g_priv3".into(), tool: "claude".into(), ..Default::default() };
        for s in [&sh, &p1, &p2, &p3] {
            store.insert(s).unwrap();
        }
        store.group_set_visibility("g_priv1", Visibility::Private).unwrap();
        store.group_set_visibility("g_priv2", Visibility::Private).unwrap();
        store.group_set_visibility("g_priv3", Visibility::Private).unwrap();

        let pair_sp = store.bind_pair(&sh.id, &p1.id, 3).unwrap();
        let pair_pp = store.bind_pair(&p2.id, &p3.id, 3).unwrap();
        let policy = store.visibility_policy().unwrap();
        let req = "50000000000000000000000000000001";

        // 1) share -> private: peer bell allowed, ordinary message still blocked.
        let bell_s_to_p = peer_bell_sample(&sh.id, &p1.id, req, 1, "SUBMITTED", &pair_sp.binding_id);
        let ord_s_to_p = Msg { from: sh.id.clone(), to: p1.id.clone(), kind: "msg".into(), wake: true, ..Msg::default() };
        assert!(is_deliverable(&store, &policy, &p1, &bell_s_to_p));
        assert!(!is_deliverable(&store, &policy, &p1, &ord_s_to_p));

        // 2) private -> share: peer bell allowed, ordinary notice still blocked.
        let bell_p_to_s = peer_bell_sample(&p1.id, &sh.id, req, 1, "REPLIED", &pair_sp.binding_id);
        let notice_p_to_s = Msg { from: p1.id.clone(), to: sh.id.clone(), kind: "notice".into(), wake: true, ..Msg::default() };
        assert!(is_deliverable(&store, &policy, &sh, &bell_p_to_s));
        assert!(!is_deliverable(&store, &policy, &sh, &notice_p_to_s));

        // 3) private <-> private (two distinct private groups): peer bells allowed both ways,
        //    ordinary messages and notices still blocked both ways.
        let bell_p2_to_p3 = peer_bell_sample(&p2.id, &p3.id, req, 1, "SUBMITTED", &pair_pp.binding_id);
        let bell_p3_to_p2 = peer_bell_sample(&p3.id, &p2.id, req, 1, "REPLIED", &pair_pp.binding_id);
        let ord_p2_to_p3 = Msg { from: p2.id.clone(), to: p3.id.clone(), kind: "msg".into(), wake: true, ..Msg::default() };
        let ord_p3_to_p2 = Msg { from: p3.id.clone(), to: p2.id.clone(), kind: "msg".into(), wake: true, ..Msg::default() };
        assert!(is_deliverable(&store, &policy, &p3, &bell_p2_to_p3));
        assert!(is_deliverable(&store, &policy, &p2, &bell_p3_to_p2));
        assert!(!is_deliverable(&store, &policy, &p3, &ord_p2_to_p3));
        assert!(!is_deliverable(&store, &policy, &p2, &ord_p3_to_p2));
    }

    #[test]
    fn peer_acl_reset_and_same_second_rebind_reject_stale_bell_and_leave_inbox_silent() {
        run_isolated_inbox_test(
            "inbox::tests::peer_acl_reset_and_same_second_rebind_reject_stale_bell_and_leave_inbox_silent",
            "ACA_UNIT_PA_RST",
            || {
                use crate::acl::Visibility;

                let store = Store::open().unwrap();
                let a = Session { id: "pa_rst_a".into(), title: "a".into(), group: "g_pa_rst_a".into(), tool: "claude".into(), ..Default::default() };
                let b = Session { id: "pa_rst_b".into(), title: "b".into(), group: "g_pa_rst_b".into(), tool: "claude".into(), ..Default::default() };
                store.insert(&a).unwrap();
                store.insert(&b).unwrap();
                store.group_set_visibility("g_pa_rst_a", Visibility::Private).unwrap();
                store.group_set_visibility("g_pa_rst_b", Visibility::Private).unwrap();
                remove(&b.id);

                let b1 = store.bind_pair(&a.id, &b.id, 3).unwrap();
                let req1 = "60000000000000000000000000000001";
                let bell1 = post(peer_bell_sample(&a.id, &b.id, req1, 1, "SUBMITTED", &b1.binding_id)).unwrap();
                assert!(wants_wake(&b.id));
                assert_eq!(eligible_with(&store, &b, Target::Local).unwrap().len(), 1);

                // Unbind (reset): stale bell stays in inbox file but is no longer deliverable or waking.
                store.unbind_pair(&a.id).unwrap();
                let policy = store.visibility_policy().unwrap();
                assert!(!is_deliverable(&store, &policy, &b, &bell1));
                assert!(eligible_with(&store, &b, Target::Local).unwrap().is_empty());
                assert!(!wants_wake(&b.id));
                assert_eq!(all(&b.id).unwrap().len(), 1, "stale bell remains stored without waking anyone");

                // Immediate reset + rebind without waiting (and force identical created_at even across a second boundary):
                // new generation must differ and still reject the old bell.
                let b2 = store.bind_pair(&a.id, &b.id, 3).unwrap();
                let raw = rusqlite::Connection::open(paths::db()).unwrap();
                raw.execute(
                    "update pair_bindings set created_at = ?1, updated_at = ?1 where session_a = ?2 and session_b = ?3",
                    rusqlite::params![b1.created_at as i64, b2.session_a, b2.session_b],
                )
                .unwrap();
                let b2_same_sec = store.pair_for(&b.id).unwrap().unwrap();
                assert_eq!(b2_same_sec.created_at, b1.created_at);
                assert_ne!(b2_same_sec.binding_id, b1.binding_id);

                assert!(!is_deliverable(&store, &policy, &b, &bell1));
                assert!(eligible_with(&store, &b, Target::Local).unwrap().is_empty());
                assert!(!wants_wake(&b.id));

                // A bell carrying the new generation is deliverable.
                let req2 = "60000000000000000000000000000002";
                let bell2 = post(peer_bell_sample(&a.id, &b.id, req2, 1, "SUBMITTED", &b2_same_sec.binding_id)).unwrap();
                assert!(is_deliverable(&store, &policy, &b, &bell2));
                let sel = eligible_with(&store, &b, Target::Local).unwrap();
                assert_eq!(sel.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![bell2.id.as_str()]);

                let _ = store.unbind_pair(&a.id);
                remove(&b.id);
            },
        );
    }

    #[test]
    fn peer_acl_rejects_forged_from_missing_fields_and_empty_generation() {
        run_isolated_inbox_test(
            "inbox::tests::peer_acl_rejects_forged_from_missing_fields_and_empty_generation",
            "ACA_UNIT_PA_FG",
            || {
                use crate::acl::Visibility;

                let store = Store::memory();
                let a = Session { id: "pa_fg_a".into(), title: "a".into(), group: "g_fg_a".into(), tool: "claude".into(), ..Default::default() };
                let b = Session { id: "pa_fg_b".into(), title: "b".into(), group: "g_fg_b".into(), tool: "claude".into(), ..Default::default() };
                let c = Session { id: "pa_fg_c".into(), title: "c".into(), group: "g_fg_b".into(), tool: "claude".into(), ..Default::default() };
                for s in [&a, &b, &c] {
                    store.insert(s).unwrap();
                }
                store.group_set_visibility("g_fg_a", Visibility::Private).unwrap();
                store.group_set_visibility("g_fg_b", Visibility::Private).unwrap();

                let pair = store.bind_pair(&a.id, &b.id, 3).unwrap();
                let policy = store.visibility_policy().unwrap();
                let req = "70000000000000000000000000000001";
                let valid = peer_bell_sample(&a.id, &b.id, req, 1, "SUBMITTED", &pair.binding_id);
                assert!(is_deliverable(&store, &policy, &b, &valid));

                // Forged sender `c` (even in same private group as `b`) -> rejected.
                let forged_c = peer_bell_sample(&c.id, &b.id, req, 1, "SUBMITTED", &pair.binding_id);
                assert!(!is_deliverable(&store, &policy, &b, &forged_c));

                // Forged sender `"you"` -> rejected BEFORE `from == "you"` branch.
                let mut forged_you = valid.clone();
                forged_you.from = "you".into();
                assert!(!is_deliverable(&store, &policy, &b, &forged_you));

                // Forged self sender -> rejected BEFORE `from == target.id` branch.
                let mut forged_self = valid.clone();
                forged_self.from = b.id.clone();
                assert!(!is_deliverable(&store, &policy, &b, &forged_self));

                // Mismatched `to` -> rejected.
                let mut wrong_to = valid.clone();
                wrong_to.to = c.id.clone();
                assert!(!is_deliverable(&store, &policy, &b, &wrong_to));

                // Missing peer field, wrong kind, wrong who, empty generation, mismatched generation -> all rejected.
                let mut no_peer = valid.clone();
                no_peer.peer = None;
                let mut bad_kind = valid.clone();
                bad_kind.kind = "msg".into();
                let mut bad_who = valid.clone();
                bad_who.who = "pa_fg_a「a」claude".into();
                let empty_gen = peer_bell_sample(&a.id, &b.id, req, 1, "SUBMITTED", "");
                let wrong_gen = peer_bell_sample(&a.id, &b.id, req, 1, "SUBMITTED", "99999999999999999999999999999999");
                for m in [&no_peer, &bad_kind, &bad_who, &empty_gen, &wrong_gen] {
                    assert!(!is_deliverable(&store, &policy, &b, m), "expected rejection: {m:?}");
                }

                // Legacy empty `binding_id` stored in DB (simulated on disk via empty generation) -> also rejected.
                let disk_store = Store::open().unwrap();
                let la = Session { id: "pa_emp_a".into(), title: "a".into(), group: "g_emp_a".into(), tool: "claude".into(), ..Default::default() };
                let lb = Session { id: "pa_emp_b".into(), title: "b".into(), group: "g_emp_b".into(), tool: "claude".into(), ..Default::default() };
                disk_store.insert(&la).unwrap();
                disk_store.insert(&lb).unwrap();
                let p_emp = disk_store.bind_pair(&la.id, &lb.id, 3).unwrap();
                let raw = rusqlite::Connection::open(paths::db()).unwrap();
                raw.execute(
                    "update pair_bindings set binding_id = '' where session_a = ?1 and session_b = ?2",
                    rusqlite::params![p_emp.session_a, p_emp.session_b],
                )
                .unwrap();
                let disk_policy = disk_store.visibility_policy().unwrap();
                let bell_vs_empty_db = peer_bell_sample(&la.id, &lb.id, req, 1, "SUBMITTED", &p_emp.binding_id);
                assert!(!is_deliverable(&disk_store, &disk_policy, &lb, &bell_vs_empty_db));
                let bell_both_empty = peer_bell_sample(&la.id, &lb.id, req, 1, "SUBMITTED", "");
                assert!(!is_deliverable(&disk_store, &disk_policy, &lb, &bell_both_empty));
                let _ = disk_store.unbind_pair(&la.id);
            },
        );
    }

    #[test]
    fn peer_acl_unbind_after_selection_aborts_in_tx_with_zero_paste() {
        run_isolated_inbox_test(
            "inbox::tests::peer_acl_unbind_after_selection_aborts_in_tx_with_zero_paste",
            "ACA_UNIT_PA_TX",
            || {
                use crate::acl::Visibility;

                let store = Store::open().unwrap();
                let a = Session { id: "pa_tx_a".into(), title: "a".into(), group: "g_pa_tx_a".into(), tool: "claude".into(), ..Default::default() };
                let b = Session { id: "pa_tx_b".into(), title: "b".into(), group: "g_pa_tx_b".into(), tool: "claude".into(), ..Default::default() };
                store.insert(&a).unwrap();
                store.insert(&b).unwrap();
                store.group_set_visibility("g_pa_tx_a", Visibility::Private).unwrap();
                store.group_set_visibility("g_pa_tx_b", Visibility::Private).unwrap();
                remove(&b.id);

                let pair = store.bind_pair(&a.id, &b.id, 3).unwrap();
                let req = "80000000000000000000000000000001";
                let bell = post(peer_bell_sample(&a.id, &b.id, req, 1, "SUBMITTED", &pair.binding_id)).unwrap();

                // Step 1: selection succeeds while pair is active.
                let selected = eligible_with(&store, &b, Target::Local).unwrap();
                assert_eq!(selected.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![bell.id.as_str()]);

                // Step 2: unbind occurs AFTER selection and BEFORE output-boundary SQLite tx.
                store.unbind_pair(&b.id).unwrap();

                // Step 3: output-boundary SQLite write tx (`save_checked` + `verify_batch_acl(tx_store, ...)`)
                // must reject the batch and abort before any paste can run (0 pastes, 0 unconfirmed).
                let mut pasted = false;
                let mut next = ledger(&b.id).unwrap();
                next.unconfirmed.push(bell.id.clone());
                let tx_res = save_checked(&b.id, &next, |tx_store| verify_batch_acl(tx_store, &b, Some(""), &selected));
                if tx_res.is_ok() {
                    pasted = true;
                }
                assert!(is_acl_revoked(&tx_res.unwrap_err()));
                assert!(!pasted, "paste must never execute after tx ACL abort");
                assert!(ledger(&b.id).unwrap().unconfirmed.is_empty());

                // Also verify queue output-boundary tx rejects after unbind.
                let rendered = render_as_input(&selected, paths::now(), "");
                let q_err = promote_queue_checked(&b, "", "thr-tx-1", &selected, &rendered).unwrap_err();
                assert!(is_acl_revoked(&q_err));
                assert!(ledger(&b.id).unwrap().batches.is_empty());

                remove(&b.id);
            },
        );
    }

    fn seed_peer_ticket(
        sender: &str,
        recipient: &str,
        request_id: &str,
        round: u64,
        state: &str,
        binding_id: &str,
    ) {
        let dir = paths::peer_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let conn = rusqlite::Connection::open(paths::peer_db()).unwrap();
        conn.execute_batch(
            "create table if not exists peer_requests(
               id integer primary key autoincrement,
               backend_ns text not null,
               sender_sid text not null,
               origin_dir text not null,
               request_id text not null,
               recipient_sid text not null,
               pair_a text not null,
               pair_b text not null,
               round integer not null check(round >= 1),
               origin_kind text not null check(origin_kind = 'peer_agent'),
               state text not null check(state in ('SUBMITTED', 'ACKED', 'REPLIED')),
               artifact_ref text not null,
               digest text not null,
               content text not null,
               sender_role text not null,
               sender_port text not null check(sender_port in ('mcp', 'cli')),
               recipient_port text not null default '' check(recipient_port in ('', 'mcp', 'cli')),
               acked_by text not null default '',
               acked_gen integer not null default 0,
               reply_artifact_ref text not null default '',
               reply_digest text not null default '',
               reply_content text not null default '',
               binding_id text not null default '',
               created_at integer not null,
               updated_at integer not null,
               unique(backend_ns, sender_sid, origin_dir, request_id)
             );",
        )
        .unwrap();
        let (lo, hi) = if sender < recipient { (sender, recipient) } else { (recipient, sender) };
        conn.execute(
            "insert or replace into peer_requests(
               backend_ns, sender_sid, origin_dir, request_id, recipient_sid,
               pair_a, pair_b, round, origin_kind, state,
               artifact_ref, digest, content, sender_role, sender_port,
               binding_id, created_at, updated_at
             ) values('ns', ?1, '/w', ?2, ?3, ?4, ?5, ?6, 'peer_agent', ?7, 'a.md', 'd', 'body', 'exec', 'cli', ?8, 100, 100)",
            rusqlite::params![sender, request_id, recipient, lo, hi, round as i64, state, binding_id],
        )
        .unwrap();
    }

    #[test]
    fn peer_wake_routes_submitted_to_recipient_and_replied_to_sender() {
        run_isolated_inbox_test(
            "inbox::tests::peer_wake_routes_submitted_to_recipient_and_replied_to_sender",
            "ACA_UNIT_PW_ROUTE",
            || {
                use crate::acl::Visibility;

                let store = Store::open().unwrap();
                let a = Session { id: "pw_rt_a".into(), title: "alpha".into(), group: "g_pw_a".into(), tool: "claude".into(), ..Default::default() };
                let b = Session { id: "pw_rt_b".into(), title: "beta".into(), group: "g_pw_b".into(), tool: "claude".into(), ..Default::default() };
                store.insert(&a).unwrap();
                store.insert(&b).unwrap();
                store.group_set_visibility("g_pw_a", Visibility::Private).unwrap();
                store.group_set_visibility("g_pw_b", Visibility::Private).unwrap();
                let pair = store.bind_pair(&a.id, &b.id, 3).unwrap();

                let req = "a1000000000000000000000000000001";
                seed_peer_ticket(&a.id, &b.id, req, 1, "SUBMITTED", &pair.binding_id);

                let mut woken = Vec::new();
                assert_eq!(peer_wake_with(req, |id| woken.push(id.to_string())), 0);
                assert_eq!(woken, vec![b.id.clone()]);
                assert!(all(&a.id).unwrap().is_empty());
                let b_mail = all(&b.id).unwrap();
                assert_eq!(b_mail.len(), 1);
                assert_eq!(b_mail[0].from, a.id);
                assert_eq!(b_mail[0].to, b.id);
                assert_eq!(b_mail[0].kind, "peer");
                assert_eq!(b_mail[0].who, "aca.peer");
                assert_eq!(
                    b_mail[0].text,
                    format!("[aca.peer] origin_kind=peer_agent request_id={req} round=1 state=SUBMITTED action=peer_read")
                );
                assert_eq!(b_mail[0].peer.as_ref().unwrap().binding_id, pair.binding_id);

                // Transition ticket to REPLIED -> wakes sender `a` instead of `b`.
                seed_peer_ticket(&a.id, &b.id, req, 1, "REPLIED", &pair.binding_id);
                woken.clear();
                assert_eq!(peer_wake_with(req, |id| woken.push(id.to_string())), 0);
                assert_eq!(woken, vec![a.id.clone()]);
                let a_mail = all(&a.id).unwrap();
                assert_eq!(a_mail.len(), 1);
                assert_eq!(a_mail[0].from, b.id);
                assert_eq!(a_mail[0].to, a.id);
                assert_eq!(a_mail[0].peer.as_ref().unwrap().state, "REPLIED");
            },
        );
    }

    #[test]
    fn peer_wake_acked_is_noop_with_zero_inbox_writes() {
        run_isolated_inbox_test(
            "inbox::tests::peer_wake_acked_is_noop_with_zero_inbox_writes",
            "ACA_UNIT_PW_ACK",
            || {
                let store = Store::open().unwrap();
                let a = Session { id: "pw_ack_a".into(), title: "a".into(), group: "g_pw_ack".into(), tool: "claude".into(), ..Default::default() };
                let b = Session { id: "pw_ack_b".into(), title: "b".into(), group: "g_pw_ack".into(), tool: "claude".into(), ..Default::default() };
                store.insert(&a).unwrap();
                store.insert(&b).unwrap();
                let pair = store.bind_pair(&a.id, &b.id, 3).unwrap();

                let req = "a2000000000000000000000000000001";
                seed_peer_ticket(&a.id, &b.id, req, 1, "ACKED", &pair.binding_id);

                let mut woken = Vec::new();
                assert_eq!(peer_wake_with(req, |id| woken.push(id.to_string())), 0);
                assert!(woken.is_empty());
                assert!(!file(&a.id).exists());
                assert!(!file(&b.id).exists());
                assert!(!diag_file(&a.id).exists());
                assert!(!diag_file(&b.id).exists());
            },
        );
    }

    #[test]
    fn peer_wake_exit_10_on_missing_or_unreadable_ticket_db() {
        run_isolated_inbox_test(
            "inbox::tests::peer_wake_exit_10_on_missing_or_unreadable_ticket_db",
            "ACA_UNIT_PW_10",
            || {
                let req = "a3000000000000000000000000000001";
                // Missing peer.db -> 10, must not create peer.db.
                assert_eq!(peer_wake_with(req, |_| panic!("must not schedule")), 10);
                assert!(!paths::peer_db().exists());
                // Invalid request_id -> 10.
                assert_eq!(peer_wake_with("not-hex", |_| panic!("must not schedule")), 10);

                // Ticket not found -> 10.
                seed_peer_ticket("pw10_a", "pw10_b", "a3000000000000000000000000000099", 1, "SUBMITTED", "11111111111111111111111111111111");
                assert_eq!(peer_wake_with(req, |_| panic!("must not schedule")), 10);
                assert!(!file("pw10_b").exists());

                // Corrupt peer.db -> 10.
                std::fs::write(paths::peer_db(), b"not a sqlite file").unwrap();
                assert_eq!(peer_wake_with(req, |_| panic!("must not schedule")), 10);
                assert!(!file("pw10_b").exists());
                assert!(!diag_file("pw10_a").exists());
                assert!(!diag_file("pw10_b").exists());
            },
        );
    }

    #[test]
    fn peer_wake_exit_11_on_unreadable_registry() {
        run_isolated_inbox_test(
            "inbox::tests::peer_wake_exit_11_on_unreadable_registry",
            "ACA_UNIT_PW_11",
            || {
                let req = "a4000000000000000000000000000001";
                seed_peer_ticket("pw11_a", "pw11_b", req, 1, "SUBMITTED", "22222222222222222222222222222222");
                // Make registry path a directory so Store::open() fails.
                std::fs::create_dir_all(paths::db()).unwrap();

                assert_eq!(peer_wake_with(req, |_| panic!("must not schedule")), 11);
                assert!(!file("pw11_a").exists());
                assert!(!file("pw11_b").exists());
                assert!(!diag_file("pw11_a").exists());
                assert!(!diag_file("pw11_b").exists());
            },
        );
    }

    #[test]
    fn peer_wake_exit_12_on_missing_target_or_revoked_pair() {
        run_isolated_inbox_test(
            "inbox::tests::peer_wake_exit_12_on_missing_target_or_revoked_pair",
            "ACA_UNIT_PW_12",
            || {
                let store = Store::open().unwrap();
                let a = Session { id: "pw12_a".into(), title: "a".into(), group: "g_pw12".into(), tool: "claude".into(), ..Default::default() };
                let b = Session { id: "pw12_b".into(), title: "b".into(), group: "g_pw12".into(), tool: "claude".into(), ..Default::default() };
                store.insert(&a).unwrap();
                store.insert(&b).unwrap();
                let pair = store.bind_pair(&a.id, &b.id, 3).unwrap();

                // Empty binding_id on legacy ticket -> 12, zero inbox writes.
                let req_empty = "a5000000000000000000000000000001";
                seed_peer_ticket(&a.id, &b.id, req_empty, 1, "SUBMITTED", "");
                assert_eq!(peer_wake_with(req_empty, |_| panic!("must not schedule")), 12);
                assert!(!file(&b.id).exists());

                // Unbound pair -> 12, zero inbox writes.
                let req_unbound = "a5000000000000000000000000000002";
                seed_peer_ticket(&a.id, &b.id, req_unbound, 1, "SUBMITTED", &pair.binding_id);
                store.unbind_pair(&a.id).unwrap();
                assert_eq!(peer_wake_with(req_unbound, |_| panic!("must not schedule")), 12);
                assert!(!file(&b.id).exists());

                // Missing target session -> 12.
                store.remove(&b.id).unwrap();
                assert_eq!(peer_wake_with(req_unbound, |_| panic!("must not schedule")), 12);
                assert!(!file(&b.id).exists());
                assert!(!diag_file(&a.id).exists());
                assert!(!diag_file(&b.id).exists());
            },
        );
    }

    #[test]
    fn peer_wake_exit_12_rejects_stale_replied_ticket_after_reset_and_rebind() {
        run_isolated_inbox_test(
            "inbox::tests::peer_wake_exit_12_rejects_stale_replied_ticket_after_reset_and_rebind",
            "ACA_UNIT_PW_STALE",
            || {
                let store = Store::open().unwrap();
                let a = Session { id: "pwst_a".into(), title: "a".into(), group: "g_pwst".into(), tool: "claude".into(), ..Default::default() };
                let b = Session { id: "pwst_b".into(), title: "b".into(), group: "g_pwst".into(), tool: "claude".into(), ..Default::default() };
                store.insert(&a).unwrap();
                store.insert(&b).unwrap();
                let b1 = store.bind_pair(&a.id, &b.id, 3).unwrap();

                let req = "a6000000000000000000000000000001";
                seed_peer_ticket(&a.id, &b.id, req, 1, "REPLIED", &b1.binding_id);

                // Reset pair (keeping REPLIED ticket) and immediately re-bind with a fresh generation.
                store.unbind_pair(&a.id).unwrap();
                crate::peer::reset_pair_state(&a.id, &b.id).unwrap();
                let b2 = store.bind_pair(&a.id, &b.id, 3).unwrap();
                assert_ne!(b1.binding_id, b2.binding_id);

                // Calling peer-wake on the old REPLIED ticket must fail with 12 and write zero inbox entries.
                assert_eq!(peer_wake_with(req, |_| panic!("must not schedule")), 12);
                assert!(!file(&a.id).exists());
                assert!(!file(&b.id).exists());
                assert!(!diag_file(&a.id).exists());
                assert!(!diag_file(&b.id).exists());
            },
        );
    }

    #[test]
    fn peer_wake_exit_13_on_closed_cage_with_zero_inbox_writes() {
        run_isolated_inbox_test(
            "inbox::tests::peer_wake_exit_13_on_closed_cage_with_zero_inbox_writes",
            "ACA_UNIT_PW_13",
            || {
                std::fs::create_dir_all(paths::config_dir()).unwrap();
                std::fs::write(
                    paths::config_dir().join("config.toml"),
                    "[sandbox.box1]\nssh = \"user@box1\"\ndelegate = false\n\n[accounts.claude]\ncaged = { sandbox = \"box1\" }\n",
                )
                .unwrap();

                let store = Store::open().unwrap();
                let a = Session { id: "pw13_a".into(), title: "a".into(), group: "g_pw13".into(), tool: "claude".into(), ..Default::default() };
                let b = Session {
                    id: "pw13_b".into(),
                    title: "b".into(),
                    group: "g_pw13".into(),
                    tool: "claude".into(),
                    account: "caged".into(),
                    ..Default::default()
                };
                store.insert(&a).unwrap();
                store.insert(&b).unwrap();
                let pair = store.bind_pair(&a.id, &b.id, 3).unwrap();

                let req = "a7000000000000000000000000000001";
                seed_peer_ticket(&a.id, &b.id, req, 1, "SUBMITTED", &pair.binding_id);

                assert_eq!(peer_wake_with(req, |_| panic!("must not schedule")), 13);
                assert!(!file(&b.id).exists());
                assert!(!diag_file(&a.id).exists());
                assert!(!diag_file(&b.id).exists());

                // Opening the cage with `delegate = true` allows enqueue and returns 0.
                std::fs::write(
                    paths::config_dir().join("config.toml"),
                    "[sandbox.box1]\nssh = \"user@box1\"\ndelegate = true\n\n[accounts.claude]\ncaged = { sandbox = \"box1\" }\n",
                )
                .unwrap();
                let mut woken = Vec::new();
                assert_eq!(peer_wake_with(req, |id| woken.push(id.to_string())), 0);
                assert_eq!(woken, vec![b.id.clone()]);
                assert_eq!(all(&b.id).unwrap().len(), 1);
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn peer_wake_readonly_registry_rings_bell_and_writes_zero_to_store() {
        run_isolated_inbox_test(
            "inbox::tests::peer_wake_readonly_registry_rings_bell_and_writes_zero_to_store",
            "ACA_UNIT_PW_RO",
            || {
                use std::os::unix::fs::PermissionsExt;

                let store = Store::open().unwrap();
                let a = Session { id: "pwro_a".into(), title: "a".into(), group: "g_pwro".into(), tool: "claude".into(), ..Default::default() };
                let b = Session { id: "pwro_b".into(), title: "b".into(), group: "g_pwro".into(), tool: "claude".into(), ..Default::default() };
                let c = Session { id: "pwro_c".into(), title: "c".into(), group: "g_pwro".into(), tool: "codex".into(), ..Default::default() };
                let d = Session { id: "pwro_d".into(), title: "d".into(), group: "g_pwro".into(), tool: "codex".into(), ..Default::default() };
                for s in [&a, &b, &c, &d] {
                    store.insert(s).unwrap();
                }
                let pair_bell = store.bind_pair(&a.id, &b.id, 3).unwrap();
                let pair_queue = store.bind_pair(&c.id, &d.id, 3).unwrap();
                runtime::update(&b.id, |r| {
                    r.started = paths::now();
                    r.status = "idle".into();
                    r.bell = true;
                });
                runtime::update(&d.id, |r| {
                    r.started = paths::now();
                    r.status = "idle".into();
                    r.conv = "thr-ro-1".into();
                });

                let req_bell = "a8000000000000000000000000000001";
                let req_queue = "a8000000000000000000000000000002";
                seed_peer_ticket(&a.id, &b.id, req_bell, 1, "SUBMITTED", &pair_bell.binding_id);
                seed_peer_ticket(&c.id, &d.id, req_queue, 1, "SUBMITTED", &pair_queue.binding_id);

                // Checkpoint WAL and freeze data/ + aca.db read-only to prove zero Store writes.
                {
                    let raw = rusqlite::Connection::open(paths::db()).unwrap();
                    let _: (i64, i64, i64) =
                        raw.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
                }
                drop(store);

                let data_dir = paths::db().parent().unwrap().to_path_buf();
                let db_path = paths::db();
                let before_bytes = std::fs::read(&db_path).unwrap();
                for entry in std::fs::read_dir(&data_dir).unwrap() {
                    let p = entry.unwrap().path();
                    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444));
                }
                std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

                // Claude target under read-only registry rings `.bell` inline without calling `later`.
                let mut later_called = false;
                assert_eq!(peer_wake_with(req_bell, |_| later_called = true), 0);
                assert!(!later_called, "read-only registry must deliver inline, not detach via later()");
                assert!(bell(&b.id).exists(), "Claude target should receive inline .bell ring");
                assert_eq!(all(&b.id).unwrap().len(), 1);

                // Codex target under read-only registry writes pending kick inline without calling `later`.
                assert_eq!(peer_wake_with(req_queue, |_| later_called = true), 0);
                assert!(!later_called);
                assert!(kick_file(&d.id).exists(), "Codex target should receive pending kick file");
                assert_eq!(all(&d.id).unwrap().len(), 1);

                // Verify zero writes to aca.db.
                assert_eq!(std::fs::read(&db_path).unwrap(), before_bytes);

                // Restore permissions so temp dir cleanup succeeds.
                std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
                for entry in std::fs::read_dir(&data_dir).unwrap() {
                    let p = entry.unwrap().path();
                    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644));
                }
            },
        );
    }

    #[test]
    fn peer_wake_retry_chain_recovers_after_store_open_failure_and_respects_ttl() {
        run_isolated_inbox_test_env(
            "inbox::tests::peer_wake_retry_chain_recovers_after_store_open_failure_and_respects_ttl",
            "ACA_UNIT_PW_RETRY",
            &[("SANDBOX_RUNTIME", "1")],
            || {
                let store = Store::open().unwrap();
                let a = Session { id: "pwr_a".into(), title: "a".into(), group: "g_pwr".into(), tool: "claude".into(), ..Default::default() };
                let b = Session { id: "pwr_b".into(), title: "b".into(), group: "g_pwr".into(), tool: "claude".into(), ..Default::default() };
                store.insert(&a).unwrap();
                store.insert(&b).unwrap();
                let pair = store.bind_pair(&a.id, &b.id, 3).unwrap();
                runtime::update(&b.id, |r| {
                    r.run_gen = 1;
                    r.started = paths::now();
                    r.status = "idle".into();
                    r.bell = true;
                });
                let req = "a9000000000000000000000000000001";
                post(peer_bell_sample(&a.id, &b.id, req, 1, "SUBMITTED", &pair.binding_id)).unwrap();
                drop(store);

                // Move real aca.db aside and place a directory at aca.db so Store::open() fails on attempt 1.
                let db_path = paths::db();
                let backup = db_path.with_extension("db.bak");
                std::fs::rename(&db_path, &backup).unwrap();
                std::fs::create_dir(&db_path).unwrap();

                let db_restore = db_path.clone();
                let bak_restore = backup.clone();
                let restorer = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(250));
                    std::fs::remove_dir(&db_restore).unwrap();
                    std::fs::rename(&bak_restore, &db_restore).unwrap();
                });

                let rc = run_retry_chain_with(&b.id, 0, &[], 1, Some(1), paths::now(), |a| if a == 1 { 0 } else { 1 });
                restorer.join().unwrap();
                assert_eq!(rc, 0);
                assert!(bell(&b.id).exists(), "retry chain must recover after Store::open failure and ring .bell");
                let diag_text = std::fs::read_to_string(diag_file(&b.id)).unwrap_or_default();
                assert!(diag_text.contains("\"phase\":\"rung\""), "expected rung diag, got: {diag_text}");

                // Expired TTL must still terminate immediately even when Store::open() keeps failing.
                std::fs::rename(&db_path, &backup).unwrap();
                std::fs::create_dir(&db_path).unwrap();
                let t0 = std::time::Instant::now();
                let rc_ttl = run_retry_chain_with(
                    &b.id,
                    0,
                    &[],
                    1,
                    Some(1),
                    paths::now().saturating_sub(MAX_RETRY_TTL_SECS),
                    |_| 1,
                );
                std::fs::remove_dir(&db_path).unwrap();
                std::fs::rename(&backup, &db_path).unwrap();
                assert_eq!(rc_ttl, 0);
                assert!(t0.elapsed() < Duration::from_millis(500));
                let diag_after = std::fs::read_to_string(diag_file(&b.id)).unwrap_or_default();
                assert!(diag_after.contains("retry_ttl_expired"), "expected retry_ttl_expired: {diag_after}");

                // Also verify exported session-level peer wake diagnostic writes without emitting events.
                record_peer_wake_diag(&a.id, "none", "wake_pair_invalid").unwrap();
                let a_diags = read_diag(&a.id).unwrap();
                assert_eq!(a_diags.len(), 1);
                assert_eq!(a_diags[0].channel, "peer");
                assert_eq!(a_diags[0].phase, "wake");
                assert_eq!(a_diags[0].outcome, "failed");
                assert_eq!(a_diags[0].effect, "none");
                assert_eq!(a_diags[0].error_class.as_deref(), Some("wake_pair_invalid"));
            },
        );
    }

    #[test]
    fn peer_wake_deliver_cmd_schedules_retry_on_store_open_failure_and_recovers() {
        run_isolated_inbox_test_env(
            "inbox::tests::peer_wake_deliver_cmd_schedules_retry_on_store_open_failure_and_recovers",
            "ACA_UNIT_PW_DCMD",
            &[("SANDBOX_RUNTIME", "1")],
            || {
                let store = Store::open().unwrap();
                let a = Session { id: "pwdc_a".into(), title: "a".into(), group: "g_pwdc".into(), tool: "claude".into(), ..Default::default() };
                let b = Session { id: "pwdc_b".into(), title: "b".into(), group: "g_pwdc".into(), tool: "claude".into(), ..Default::default() };
                store.insert(&a).unwrap();
                store.insert(&b).unwrap();
                let pair = store.bind_pair(&a.id, &b.id, 3).unwrap();
                runtime::update(&b.id, |r| {
                    r.run_gen = 1;
                    r.started = paths::now();
                    r.status = "idle".into();
                    r.bell = true;
                });
                let req = "aa000000000000000000000000000001";
                post(peer_bell_sample(&a.id, &b.id, req, 1, "SUBMITTED", &pair.binding_id)).unwrap();
                drop(store);

                // Break aca.db so Store::open() fails at the deliver_cmd entry point.
                let db_path = paths::db();
                let backup = db_path.with_extension("db.bak");
                std::fs::rename(&db_path, &backup).unwrap();
                std::fs::create_dir(&db_path).unwrap();

                // 1) Directly invoke public `deliver_cmd` while holding the in-process retry guard:
                //    proves `deliver_cmd` routes `Store::open()` errors into `schedule_hold_retry`
                //    (removing `schedule_hold_retry` from `deliver_cmd` turns this assertion red).
                {
                    let _guard = RetryLockGuard::acquire(&b.id, 1, paths::now()).unwrap();
                    RETRY_RESCHEDULE.with(|c| c.set(false));
                    assert_eq!(deliver_cmd(&b.id, 0, 0, false, &[], 0, None), 0);
                    assert!(
                        RETRY_RESCHEDULE.with(|c| c.get()),
                        "deliver_cmd must invoke schedule_hold_retry when Store::open() fails"
                    );
                }

                // 2) When an external retry chain already holds `retry/<id>.lock`, `deliver_cmd`
                //    must NOT spawn a duplicate retry process.
                {
                    let lock_path = paths::retry_lock_file(&b.id);
                    let ext_lock = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(&lock_path)
                        .unwrap();
                    ext_lock.try_lock().unwrap();
                    let mut duplicate_scheduled = false;
                    assert_eq!(
                        deliver_cmd_with(&b.id, 0, 0, false, &[], 0, None, |_, _| duplicate_scheduled = true),
                        0
                    );
                    assert!(
                        !duplicate_scheduled,
                        "deliver_cmd must not spawn duplicate retry chain while retry lock is already held"
                    );
                    drop(ext_lock);
                }

                // 3) With no existing retry lock, `deliver_cmd_with` schedules the single-lock retry
                //    chain, which survives Store::open() failure and rings `.bell` once aca.db recovers.
                let db_restore = db_path.clone();
                let bak_restore = backup.clone();
                let restorer = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(250));
                    std::fs::remove_dir(&db_restore).unwrap();
                    std::fs::rename(&bak_restore, &db_restore).unwrap();
                });

                let mut scheduled_for = Vec::new();
                assert_eq!(
                    deliver_cmd_with(&b.id, 0, 0, false, &[], 0, None, |sid, _| {
                        scheduled_for.push(sid.to_string());
                        let rc = run_retry_chain_with(sid, 0, &[], 1, Some(1), paths::now(), |a| if a == 1 { 0 } else { 1 });
                        assert_eq!(rc, 0);
                    }),
                    0
                );
                restorer.join().unwrap();
                assert_eq!(scheduled_for, vec![b.id.clone()]);
                assert!(bell(&b.id).exists(), "retry scheduled by deliver_cmd must ring .bell after recovery");
            },
        );
    }
}
