//! A session's runtime state: `~/.local/state/aca/run/<id>.json`. Hooks change it on every event; the list and the CLI read it.
//!
//! One file per session, not in the registry: a hook writing it doesn't wait for other sessions, and isn't held up by the
//! interface querying the database. Changing = take this session's lock → read → change → write back atomically, so two events
//! of the same session arriving back to back don't lose one.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::{paths, t};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountState {
    Legacy,
    #[default]
    Unknown,
    Unstarted,
    Adopted,
    Sandbox,
    Committed,
}

impl MountState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Committed => t!("已挂载", "mounted"),
            Self::Adopted => t!("外部启动", "started externally"),
            Self::Sandbox => t!("沙箱受限", "sandbox restricted"),
            Self::Unstarted => t!("未启动", "not started"),
            Self::Legacy => t!("旧版挂载", "legacy mounts"),
            Self::Unknown => t!("挂载状态未知", "unknown mount state"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub source_id: String,
    pub kind: String,
    pub path: std::path::PathBuf,
    pub hash: String,
    pub version: String,
}

/// Static launch results only. The gateway's downstream servers can change at runtime.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountReceipt {
    pub version: u32,
    pub state: MountState,
    pub artifacts: Vec<ArtifactRef>,
    pub plugins: Vec<String>,
    pub direct_mcps: Vec<String>,
    pub has_relay: bool,
    pub settings_digest: String,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedMount {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub run_gen: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instance_token: String,
    pub backend_kind: String,
    pub backend_endpoint: String,
    pub receipt: MountReceipt,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMount {
    pub attempt_id: String,
    pub run_gen: u64,
    pub instance_token: String,
    pub backend_kind: String,
    pub backend_endpoint: String,
    pub receipt: MountReceipt,
    pub pre_start_fields: PreStartSnapshot,
    pub prepared_at: u64,
}

/// Separate from Run so an older writer cannot discard the launch identity.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMountRecord {
    pub version: u32,
    pub committed: Option<CommittedMount>,
    pub pending: Option<PendingMount>,
}

// Keep the before and staged values together. A hook can take ownership of any one field during spawn.
macro_rules! start_fields {
    ($($field:ident: $ty:ty),+ $(,)?) => {
        #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        pub struct PreStartSnapshot {
            pub had_store_conv: bool,
            pub store_conv: String,
            pub staged_conv: String,
            $(pub $field: ($ty, $ty),)+
        }

        impl PreStartSnapshot {
            pub(crate) fn capture(old: &Run, staged: &Run, conv: Option<(String, String)>) -> Self {
                let had_store_conv = conv.is_some();
                let (store_conv, staged_conv) = conv.unwrap_or_default();
                Self {
                    had_store_conv, store_conv, staged_conv,
                    $($field: (old.$field.clone(), staged.$field.clone()),)+
                }
            }

            pub(crate) fn restore(&self, r: &mut Run) {
                $(if r.$field == self.$field.1 {
                    r.$field.clone_from(&self.$field.0);
                })+
            }
        }
    };
}

start_fields! {
    queue_binding: Option<(String, String, u32)>, queue_launch: String, queue_first_thread: String,
    run_gen: u64, mounts: String, conv: String, convs: Vec<String>, transcript: String, status: String,
    user_words: Option<UserWords>, turn_via: String, bell_via: Option<String>, bell: bool,
    router_input: Option<(u64, Option<UserWords>)>, opening_mail: Option<Vec<String>>, tools_listed: bool, shift: String,
    ask: String, ask_kind: String, ask_opts: Vec<String>, ask_multi: bool, ask_seq: u64, error: String, error_kind: String,
    ps: Option<Program>, compacting: u64, bg: u32, started_file: String, started_len: u64, turn: u64, done: u64, peer: String,
    started: u64, idle_stopped: u64, codex_submit_pid: Option<u32>, agy: Option<AgyTitle>, agy_quota: Option<u64>,
}

pub fn new_instance_token() -> String {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .expect(crate::t!("无法生成启动令牌", "cannot generate launch token"));
    format!("{:032x}", u128::from_be_bytes(bytes))
}

pub fn new_attempt_id() -> String {
    paths::uuid4()
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Attempt {
    pub id: String,
    pub run_gen: u64,
    pub token: String,
}

impl Attempt {
    pub(crate) fn from_env(env: &[(String, String)]) -> Option<Self> {
        let get = |key: &str| env.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v);
        Some(Self {
            id: get("ACA_ATTEMPT_ID")?.clone(),
            run_gen: get("ACA_RUN_GEN")?.parse().ok()?,
            token: get("ACA_INSTANCE_TOKEN")?.clone(),
        })
    }

    pub(crate) fn matches(&self, pending: &PendingMount) -> bool {
        self.id == pending.attempt_id && self.run_gen == pending.run_gen && self.token == pending.instance_token
    }

    pub(crate) fn committed(&self, record: &SessionMountRecord) -> bool {
        record.pending.is_none() && record.committed.as_ref().is_some_and(|c| c.run_gen == self.run_gen && c.instance_token == self.token)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Confirmation {
    Committed,
    RolledBack,
    PendingUnconfirmed,
    Ignored,
}

impl Attempt {
    pub(crate) fn confirmation(&self, id: &str) -> paths::Res<Confirmation> {
        let Some(record) = load_mount_record(id)? else { return Ok(Confirmation::Ignored) };
        Ok(if self.committed(&record) {
            Confirmation::Committed
        } else if record.pending.as_ref().is_some_and(|p| self.matches(p)) {
            Confirmation::PendingUnconfirmed
        } else if record.pending.is_some() || record.committed.as_ref().is_some_and(|c| c.run_gen >= self.run_gen) {
            Confirmation::Ignored
        } else {
            Confirmation::RolledBack
        })
    }

    pub(crate) fn commit_start(&self, id: &str, endpoint: Option<String>) -> paths::Res<Confirmation> {
        update_mount_record(id, |record| {
            if !record.pending.as_ref().is_some_and(|p| self.matches(p)) {
                return Ok(Confirmation::Ignored);
            }
            let p = record.pending.take().unwrap();
            record.committed = Some(CommittedMount {
                run_gen: p.run_gen,
                instance_token: p.instance_token,
                backend_kind: p.backend_kind,
                backend_endpoint: endpoint.unwrap_or(p.backend_endpoint),
                receipt: p.receipt,
            });
            Ok(Confirmation::Committed)
        })
    }
}

impl PendingMount {
    pub(crate) fn attempt(&self) -> Attempt {
        Attempt { id: self.attempt_id.clone(), run_gen: self.run_gen, token: self.instance_token.clone() }
    }
}

fn mount_path(id: &str) -> std::path::PathBuf {
    paths::state_dir().join("mounts").join(format!("{id}.json"))
}

pub fn load_mount_record(id: &str) -> paths::Res<Option<SessionMountRecord>> {
    read_mount_record(id, false)
}

pub(crate) fn mounts_for_start(id: &str) -> paths::Res<Option<SessionMountRecord>> {
    read_mount_record(id, true)
}

fn read_mount_record(id: &str, rebuilding: bool) -> paths::Res<Option<SessionMountRecord>> {
    check_id(id)?;
    let bytes = match fs::read(mount_path(id)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(crate::tr!("无法读取 {id} 的挂载记录:{e}", "cannot read mount record for {id}: {e}")),
    };
    let record: SessionMountRecord = match serde_json::from_slice(&bytes) {
        Ok(record) => record,
        Err(e) => {
            // Only a real start may rebuild a corrupt sidecar. Never overwrite a newer format.
            if rebuilding
                && !serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|v| v["version"].as_u64().is_some_and(|n| n > 1))
            {
                return Ok(None);
            }
            return Err(crate::tr!("{id} 的挂载记录已损坏:{e}", "corrupt mount record for {id}: {e}"));
        }
    };
    if record.version != 1
        || record.committed.as_ref().is_some_and(|c| c.receipt.version != 1)
        || record.pending.as_ref().is_some_and(|p| p.receipt.version != 1)
    {
        return Err(crate::tr!("{id} 的挂载记录版本不受支持", "unsupported mount record version for {id}"));
    }
    Ok(Some(record))
}

/// Unknown or pending records cannot establish that any previous cache entry is safe to collect.
pub fn mount_state(id: &str) -> MountState {
    match load_mount_record(id) {
        Ok(Some(record)) if record.pending.is_none() => record.committed.map_or(MountState::Unknown, |c| c.receipt.state),
        // The lock inode survives atomic replacement and loss of an existing sidecar.
        Ok(None) if !mount_path(id).with_extension("lock").exists() && try_load(id).is_ok_and(|r| !r.mounts.is_empty()) => {
            MountState::Legacy
        }
        _ => MountState::Unknown,
    }
}

// When both files are needed, take this lock before the runtime lock.
pub(crate) struct MountLock<'a> {
    id: &'a str,
    _lock: File,
}

impl<'a> MountLock<'a> {
    pub(crate) fn acquire(id: &'a str) -> paths::Res<Self> {
        check_id(id)?;
        let path = mount_path(id);
        let lock = (|| {
            fs::create_dir_all(path.parent().unwrap())?;
            let lock = File::options().create(true).append(true).mode(0o600).open(path.with_extension("lock"))?;
            lock.lock()?;
            Ok::<_, std::io::Error>(lock)
        })()
        .map_err(|e| crate::tr!("无法锁定 {id} 的挂载记录:{e}", "cannot lock mount record for {id}: {e}"))?;
        Ok(Self { id, _lock: lock })
    }

    pub(crate) fn save(&self, record: &SessionMountRecord) -> paths::Res<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = self.id;
        let path = mount_path(id);
        let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let write = || {
            let mut file = File::options().create_new(true).write(true).mode(0o600).open(&tmp)?;
            let result = (|| {
                file.write_all(&serde_json::to_vec(record)?)?;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
                fs::rename(&tmp, &path)
            })();
            if result.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            result
        };
        write().map_err(|e| crate::tr!("无法写入 {id} 的挂载记录:{e}", "cannot write mount record for {id}: {e}"))
    }
}

pub fn update_mount_record<T>(id: &str, f: impl FnOnce(&mut SessionMountRecord) -> paths::Res<T>) -> paths::Res<T> {
    let lock = MountLock::acquire(id)?;
    let mut record = load_mount_record(id)?.unwrap_or(SessionMountRecord { version: 1, ..Default::default() });
    let before = record.clone();
    let result = f(&mut record)?;
    if record != before {
        lock.save(&record)?;
    }
    Ok(result)
}

pub(crate) fn record_unlaunched(id: &str, state: MountState) -> paths::Res<()> {
    update_mount_record(id, |record| {
        record.pending = None;
        record.committed = Some(CommittedMount { receipt: MountReceipt { version: 1, state, ..Default::default() }, ..Default::default() });
        Ok(())
    })
}

pub fn remove_mount_record(id: &str) -> paths::Res<()> {
    let _lock = MountLock::acquire(id)?;
    match fs::remove_file(mount_path(id)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(crate::tr!("无法删除 {id} 的挂载记录:{e}", "cannot remove mount record for {id}: {e}"))
        }
        _ => Ok(()),
    }
}

/// A short piece of text a plugin hangs on the session row (`aca meta set`), picked by name in the list row
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Token {
    pub value: String,
    /// No longer shown after this moment; 0 = kept forever
    #[serde(default, skip_serializing_if = "is_zero")]
    pub until: u64,
}

/// How a hung piece of text is written on the row: "[pr #12]"; a name starting with _ writes only the value, for icons, numbers
/// and the like that read at a glance ("▣2")
pub fn mark(name: &str, value: &str) -> String {
    if name.starts_with('_') { value.into() } else { format!("[{name} {value}]") }
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The user's opening words for a router turn, and the sessions that have already received them.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct UserWords {
    pub text: String,
    pub chars: usize,
    pub via: String,
    pub ts: u64,
    pub sent_to: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Run {
    /// The state the hook reports: running / waiting / done / idle / error / ended; empty = no event received yet
    pub status: String,
    /// The last event and its time
    pub event: String,
    pub ts: u64,
    /// The id of the current conversation (changes after /clear or compaction), and every one it has had (billing uses them to
    /// assign usage to the session)
    pub conv: String,
    pub convs: Vec<String>,
    /// Last Codex SessionStart observed in this session's own pane (thread, pane, PID).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_binding: Option<(String, String, u32)>,
    /// Fresh for each local Queue launch. Only its first verified thread may inherit unbound mail.
    pub queue_launch: String,
    pub queue_first_thread: String,
    pub transcript: String,
    pub cwd: String,
    /// The question it asks when it needs you
    pub ask: String,
    /// What kind of question: choice (multiple choice) / permission (whether to let it run) / empty = can't tell (recognized only on
    /// the screen, the gates at startup)
    pub ask_kind: String,
    /// The options of a multiple-choice question (only the first question's); `ask_multi` = several questions at once, or
    /// multi-select: can't be answered with one number
    pub ask_opts: Vec<String>,
    pub ask_multi: bool,
    /// What you said this turn (truncated). A Claude turn opened by another session's message or a background task's notice
    /// gets what you last said yourself back when the turn ends ([`crate::agent::Agent::turn_record`])
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_words: Option<UserWords>,
    /// External channel that opened this turn. A later message in an active turn does not redirect its reply.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub turn_via: String,
    /// The channel at inbox take, restored when Claude submits the corresponding doorbell notification.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bell_via: Option<String>,
    /// The next input pasted by aca (or its opening handoff), matched once by its fingerprint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub router_input: Option<(u64, Option<UserWords>)>,
    /// Mail included in the handoff remains pending until UserPromptSubmit confirms its fingerprint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opening_mail: Option<Vec<String>>,
    /// This shift's MCP server has flushed its router tools to the client.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tools_listed: bool,
    /// Initial conversation id for this router process, also passed to its hooks to discard late hooks from the old shift.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub shift: String,
    /// The id of the prompt that opened this turn (Claude's `prompt_id`, Codex's `turn_id`), also found in its record
    #[serde(skip_serializing_if = "String::is_empty")]
    pub prompt_id: String,
    /// The four agy title fields that drive lifecycle events. Other title fields change on almost every redraw.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agy: Option<AgyTitle>,
    /// Last recorded title quota, excluding the countdown that changes on every redraw.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agy_quota: Option<u64>,
    /// Successive agy permission boxes can appear within the same second and in the same turn.
    #[serde(skip_serializing_if = "is_zero")]
    pub agy_confirmation: u64,
    /// A new title update may arrive while the previous command box is still visible.
    #[serde(skip_serializing_if = "is_zero")]
    pub agy_previous_command: u64,
    /// A Codex submit hook can finish before the relay processes its first working report for the same turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_submit_pid: Option<u32>,
    /// The last reply (truncated): `c` copy, notices and plugins all take it from here, without digging through the conversation
    /// record again
    pub last: String,
    /// Background tasks still running when this turn ended
    pub bg: u32,
    /// When this turn started / last finished
    pub turn: u64,
    pub done: u64,
    /// When it was last looked at: finishing after this counts as unread
    pub seen: u64,
    /// The title the agent set itself; `locked` = renamed by a person, no longer followed
    pub auto_title: String,
    /// The title reported in the hook (the protocol's `title`). Whether it's reported, and whether `auto_title` follows it, depends on
    /// each tool's `Agent::title`
    pub hook_title: String,
    pub locked: bool,
    /// The name handed to Claude by `aca hook-name`, or the registered fallback for agy's title command.
    pub named: String,
    /// Claude's inbox address for messages from other Claude sessions (`uds:` + this socket), as Claude exports it to hooks
    /// (`CLAUDE_CODE_MESSAGING_SOCKET`); a new one each start. Empty for others, and for Claude before 2.1.224
    #[serde(skip_serializing_if = "String::is_empty")]
    pub peer: String,
    /// Up to when the messages other sessions passed it through the agent's own channel have been taken into its inbox (see
    /// [`crate::inbox::native`]); 0 = not looked yet, start from the current turn
    #[serde(skip_serializing_if = "is_zero")]
    pub native_seen: u64,
    pub error: String,
    /// What kind of failure this turn was: transient (just carry on in a while) / account (limits, login: needs a person) / fatal
    /// (see [`crate::agent::lifecycle::error_kind`])
    pub error_kind: String,
    /// A forked session: which conversation it forked from. One stopped before saying anything after the fork has no conversation
    /// record of its own, and has to be forked again when started
    pub fork_from: String,
    /// The doorbell is connected: on this start, SessionStart had it watch its own doorbell file (`aca inbox watch`). Lowered at
    /// every start, raised once connected
    pub bell: bool,
    /// Which events to tell the parent about (some of done,failed,exited,waiting, comma-separated; none = no events); empty = as
    /// configured
    pub notify: String,
    pub tokens: BTreeMap<String, Token>,
    /// What plugins gave it on this start (see `mount::signature`): compared with the current one, a difference means a
    /// restart is needed to pick it up
    pub mounts: String,
    /// When the agent was started this time (`session::launch`): for a short while after starting, the startup gates get answered
    /// for you (see [`crate::trust`])
    #[serde(skip_serializing_if = "is_zero")]
    pub started: u64,
    /// Which conversation record it was at the moment of starting, and how long it already was (`session::launch`): schedules set
    /// this time are only written after that, so finding schedules only needs to read on from there ([`crate::schedule::due`]). A
    /// new conversation from /clear is a new file, read from the start as usual
    #[serde(skip_serializing_if = "String::is_empty")]
    pub started_file: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub started_len: u64,
    /// When aca stopped it for sitting idle ([`crate::session::stop_idle`]): the list draws ☾, apart from ■ for one a person stopped.
    /// Cleared when it's started again or a person stops it again
    #[serde(skip_serializing_if = "is_zero")]
    pub idle_stopped: u64,
    /// Actual stop or first verified observation of an exit, independent of last activity.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub stopped_at: u64,
    /// Last real user/agent interaction timestamp captured before stopping (excludes idle reminders, redraws, and transcript mtimes).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub last_active: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub history_token: String,
    /// When the session was restored or restarted.
    #[serde(skip_serializing_if = "is_zero")]
    pub restored: u64,
    /// When compacting the conversation started (Claude's PreCompact; manual /compact, a full context, and the compaction it does
    /// itself after nearly an hour idle are all reported), cleared once done. With compaction done on its own while idle, the hook
    /// state stays "done" the whole time; only this tells it's compacting, so it isn't stopped then ([`crate::session::stop_idle`])
    #[serde(skip_serializing_if = "is_zero")]
    pub compacting: u64,
    /// When compacting last finished (PostCompact): `aca compact` sees by it that the one it started is done, even when it
    /// was over before it looked again
    #[serde(skip_serializing_if = "is_zero")]
    pub compacted: u64,
    /// `aca compact` asked while its turn ran (itself, or `--after-turn`): compacted once the turn ends, with this hint
    /// (empty = none). Dropped when it exits or starts a new conversation
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_after: Option<String>,
    /// When a compaction was set on its way and its PreCompact hasn't come yet: `aca compact` about to type it (the one
    /// left for after the turn, once that ends; one starting a stopped session first, from before the start). Messages for it
    /// wait meanwhile, as they do while it compacts ([`crate::session::compaction_hold`]); cleared by PreCompact /
    /// PostCompact / exiting, or by `aca compact` when it gives up
    #[serde(skip_serializing_if = "is_zero")]
    pub compact_pending: u64,
    /// The moment a delivery waiting for a compaction was last set to look again ([`crate::inbox::deliver`]): one look per
    /// moment, however many messages wait
    #[serde(skip_serializing_if = "is_zero")]
    pub compact_wake: u64,
    /// Account changes it carried on through ([`crate::session::rehome`]), one row each. The turns before a change are in both account
    /// directories; billing uses this to assign them back to the original one
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub moves: Vec<Move>,
    /// What the agent last reported about itself over the program status protocol, relayed by `aca pty` ([`crate::relay`]); None =
    /// nothing ever reported
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ps: Option<Program>,
    /// Where a backend other than tmux runs it ([`crate::backend`]): tmux marks its sessions itself, so None there
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<BackendState>,
    /// Read/sequence state schema version (`0` = pre-migration legacy state, `>= STATE_VERSION` = migrated).
    #[serde(skip_serializing_if = "is_zero")]
    pub state_version: u64,
    /// Process run generation; incremented on start/restart to invalidate stale viewport receipts.
    #[serde(skip_serializing_if = "is_zero")]
    pub run_gen: u64,
    /// Monotonic sequence number for unread-relevant events.
    #[serde(skip_serializing_if = "is_zero")]
    pub event_seq: u64,
    /// Highest `event_seq` confirmed seen by a viewer or explicit read action.
    #[serde(skip_serializing_if = "is_zero")]
    pub seen_seq: u64,
    /// Revision bumped on every manual mark change (including clearing a mark).
    #[serde(skip_serializing_if = "is_zero")]
    pub mark_rev: u64,
    /// Monotonic sequence number for waiting/ask prompts.
    #[serde(skip_serializing_if = "is_zero")]
    pub ask_seq: u64,
    /// Last attempted answer and its numbered screen, kept across redraws and ambiguous key delivery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_attempt: Option<(u64, Option<u64>)>,
    /// Explicitly marked unread; keeps the session unread until cleared or confirmed seen.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub manual_unread: bool,
}

/// Current migrated schema version for sequence-based read/unread fields on [`Run`].
pub const STATE_VERSION: u64 = 1;

/// Where the session runs, for a backend that can't mark its panes itself (Rex): written by the backend when it opens the
/// pane and by the runner in it when that starts (`aca rex-run`); always through [`update`], so a hook writing the state at the
/// same moment doesn't drop it
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct BackendState {
    /// Which backend: "rex"
    pub kind: String,
    /// The pane handle (Rex: the block id, as `$REX_BLOCK`)
    pub pane: String,
    /// The process running the session in that pane (`aca rex-run`); it's what the backend gives as the pane's pid
    pub runner_pid: Option<u32>,
    /// An agent aca didn't start, adopted where it ran (`aca adopt`, Tern): its own process, with no runner around it
    /// (`runner_pid` is None). The session runs in `pane` while this process lives; what else runs there (the shell it was
    /// typed into) isn't aca's
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_pid: Option<u32>,
    /// The server the pane is on, as the runner first had it (Rex: `REX_SERVER`). A tab Rex brings back after a restart of a
    /// server with its own `--listen` comes back without it, and the runner puts this one back ([`crate::rex_run`]), so what
    /// runs in the tab doesn't go to the default server
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct AgyTitle {
    pub agent_state: String,
    #[serde(default)]
    pub conversation_id: String,
    pub conversation_title: Option<String>,
    pub tool_confirmation_pending: Option<bool>,
}

/// The agent's own report of its state (OSC 7501's root record)
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Program {
    /// The relay that got it (it's the pane's root process): a report counts only while that process is still the one in the pane,
    /// so one left from an earlier start is never taken for the current one
    pub pid: u32,
    /// idle / working / done / blocked / error; empty = it cleared its records (state unknown)
    pub state: String,
    /// With blocked: permission / question / auth, or empty
    pub kind: String,
    /// One line on what it's doing or waiting for
    pub msg: String,
    pub at: u64,
    /// The turn witnessed by this local Codex relay; opening its conversation isn't one ([`CodexTurn::Opening`]). A bare done
    /// has no completed turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_turn: Option<CodexTurn>,
    /// A late hook from the preceding turn must not supply the reply for an OSC-only submit.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub previous_turn_id: String,
    /// When this local Codex began opening its conversation ([`CodexTurn::Opening`]): where a turn that runs straight on from
    /// it without a hook began
    #[serde(skip_serializing_if = "is_zero")]
    pub opened: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CodexTurn {
    /// A new process that hasn't opened its conversation yet
    Starting,
    /// Opening its conversation: the first "working" of a process is Codex starting or resuming the thread (thread/start, MCP
    /// servers), not a turn. It ends in "idle", or goes straight on into a turn when a prompt is submitted (one passed at
    /// startup)
    Opening,
    Ready,
    Working,
    Done,
}

/// One account change: when, which conversation, which configuration directory it was copied from and to
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Move {
    pub at: u64,
    pub conv: String,
    pub from: String,
    pub to: String,
}

impl Run {
    pub(crate) fn mark_started(&mut self, now: u64) {
        self.idle_stopped = 0;
        self.stopped_at = 0;
        self.restored = now;
        self.history_token.clear();
    }

    pub(crate) fn current_shift(&self) -> bool {
        self.shift.is_empty() || std::env::var("ACA_ROUTER_SHIFT").map_or(true, |generation| generation == self.shift)
    }

    pub fn codex_turn(&self, pane_pid: u32) -> Option<CodexTurn> {
        self.ps.as_ref().filter(|p| pane_pid != 0 && p.pid == pane_pid)?.codex_turn
    }

    /// The last time the agent really did something (0 if the hook never reported an event): this turn starting / finishing, aca
    /// starting it, starting to ask you. An idle Claude also redraws and adds a few lines to the conversation record when settings
    /// change or the window resizes, so the window's activity time and the record's modified time both become "just now"; the
    /// reminder after a while idle (Notification) doesn't count either. How long the list says it's been untouched, and auto-stop,
    /// both go by this
    pub fn hook_at(&self) -> u64 {
        if self.ts == 0 {
            return 0;
        }
        let asked = if self.status == "waiting" { self.ts } else { 0 };
        [self.turn, self.done, self.started, asked].into_iter().max().unwrap_or(0)
    }

    /// Last real activity timestamp for sorting, history cards, and stopped rows.
    /// Excludes `ts` (which idle reminders bump), `idle_stopped`, and `stopped_at`.
    pub fn activity_at(&self, created: u64) -> u64 {
        [
            self.last_active,
            self.turn,
            self.done,
            self.started,
            self.restored,
            self.user_words.as_ref().map_or(0, |w| w.ts),
            created,
        ]
        .into_iter()
        .max()
        .unwrap_or(0)
    }

    /// The ones not expired yet
    pub fn live_tokens(&self, now: u64) -> BTreeMap<String, String> {
        self.tokens.iter().filter(|(_, t)| t.until == 0 || t.until > now).map(|(k, t)| (k.clone(), t.value.clone())).collect()
    }

    /// No longer needs you: clear the question, options, and active ask sequence together
    pub fn clear_ask(&mut self) {
        self.ask.clear();
        self.ask_kind.clear();
        self.ask_opts.clear();
        self.ask_multi = false;
        self.ask_seq = 0;
    }

    /// No longer an error: clear the text and the kind together
    pub fn clear_error(&mut self) {
        self.error.clear();
        self.error_kind.clear();
    }

    /// The few words shown to people for the error kind (empty when there's no kind)
    pub fn error_kind_said(&self) -> &'static str {
        match self.error_kind.as_str() {
            "transient" => crate::t!(
                "临时错误:限流、过载或连接中断,稍后让它继续通常即可恢复",
                "transient: rate limit, overload or a dropped stream; letting it carry on in a while usually works"
            ),
            "account" => crate::t!("账号问题:额度、登录或欠费,需要人工处理", "account: quota, login or billing; needs a person"),
            "fatal" => {
                crate::t!("重试无效:上下文、请求或内容策略问题", "fatal: context, request or content policy; retrying won't help")
            }
            _ => "",
        }
    }

    pub fn note_conv(&mut self, conv: &str) {
        if conv.is_empty() {
            return;
        }
        if !self.convs.iter().any(|c| c == conv) {
            self.convs.push(conv.to_string());
        }
        self.conv = conv.to_string();
    }

    /// Whether this runtime state has been migrated to sequence-based read/unread tracking.
    pub fn is_migrated(&self) -> bool {
        self.state_version >= STATE_VERSION
    }

    /// Unread predicate for migrated runtime state.
    pub fn has_unread(&self) -> bool {
        self.manual_unread || self.event_seq > self.seen_seq
    }
}

/// Generation carried by a hook or relay process (`ACA_RUN_GEN`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceGen {
    /// Legacy or adopted process without `ACA_RUN_GEN`.
    Legacy,
    /// Process launched with a specific positive `ACA_RUN_GEN`.
    Gen(u64),
    /// Malformed or zero `ACA_RUN_GEN`; never matches any live run.
    Invalid,
}

impl SourceGen {
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            None | Some("") => Self::Legacy,
            Some(s) => match s.parse::<u64>() {
                Ok(n) if n > 0 => Self::Gen(n),
                _ => Self::Invalid,
            },
        }
    }

    pub(crate) fn from_env_for(id: &str) -> Self {
        if std::env::var("ACA_SESSION_ID").ok().as_deref() != Some(id) {
            return Self::Legacy;
        }
        Self::parse(std::env::var("ACA_RUN_GEN").ok().as_deref())
    }

    pub(crate) fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Option<Self> {
        let mut found = None;
        for (k, v) in pairs {
            if k == "ACA_RUN_GEN" {
                found = Some(Self::parse(Some(v)));
            }
        }
        found
    }

    pub(crate) fn matches(self, run_gen: u64) -> bool {
        match self {
            Self::Legacy => true,
            Self::Gen(g) => run_gen == g,
            Self::Invalid => false,
        }
    }
}

/// Validates that a local session id is safe as a single filename stem under `run/` and a key in `ui/read`.
pub(crate) fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && !id.contains("..")
        && !id.chars().any(|c| matches!(c, '/' | '\\' | '@' | '\0') || c.is_whitespace() || c.is_control())
}

/// Parses a `--notify` value into its stored `Run::notify` string.
///
/// Accepts comma-separated items from `done`, `failed`, `exited`, `waiting`, `all`, `none`, or `default`
/// (ignoring surrounding whitespace and empty items). `none` and `default` must be used alone: `none` stores
/// `"none"`, `default` and empty input store `""` (follow `[inbox] notify`), and other combinations store
/// deduplicated comma-separated names.
pub fn parse_notify(raw: &str) -> paths::Res<String> {
    let mut out: Vec<&str> = Vec::new();
    let mut special: Option<&str> = None;
    let mut count = 0usize;
    for part in raw.split(',').map(str::trim).filter(|x| !x.is_empty()) {
        count += 1;
        match part {
            "done" | "failed" | "exited" | "waiting" | "all" => {
                if !out.contains(&part) {
                    out.push(part);
                }
            }
            "none" | "default" => {
                if special.is_some() {
                    return Err(crate::t!(
                        "none 和 default 只能单独使用,不能与其他通知事件混用",
                        "none and default must be used alone, not combined with other events"
                    )
                    .into());
                }
                special = Some(part);
            }
            odd => {
                return Err(crate::tr!(
                    "通知事件只能为 done、failed、exited、waiting(逗号分隔)、all、none 或 default,无法识别 {odd}",
                    "notify takes done, failed, exited, waiting (comma-separated), all, none or default, not {odd}"
                ));
            }
        }
    }
    if let Some(s) = special {
        if count > 1 {
            return Err(crate::t!(
                "none 和 default 只能单独使用,不能与其他通知事件混用",
                "none and default must be used alone, not combined with other events"
            )
            .into());
        }
        return Ok(if s == "none" { "none".into() } else { String::new() });
    }
    Ok(out.join(","))
}

pub fn check_id(id: &str) -> paths::Res<()> {
    if safe_id(id) { Ok(()) } else { Err(crate::tr!("会话 id 无效:{id}", "invalid session id: {id}")) }
}

pub fn load(id: &str) -> Run {
    load_from(&paths::run_file(id))
}

/// Strict read of a session's runtime state: missing file yields default (legacy tmux sessions), while I/O or JSON
/// parse errors fail without touching the file.
pub fn try_load(id: &str) -> paths::Res<Run> {
    check_id(id)?;
    try_load_from(&paths::run_file(id))
}

pub(crate) fn try_load_from(path: &std::path::Path) -> paths::Res<Run> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Run::default()),
        Err(e) => return Err(crate::tr!("无法读取运行状态 {}:{e}", "can't read runtime state {}: {e}", path.display())),
    };
    let mut r: Run = serde_json::from_str(&text)
        .map_err(|e| crate::tr!("运行状态 {} 已损坏:{e}", "runtime state {} is corrupted: {e}", path.display()))?;
    r.forget_future(paths::now());
    Ok(r)
}

fn load_from(path: &std::path::Path) -> Run {
    try_load_from(path).unwrap_or_default()
}

impl Run {
    /// Times written while the clock was wrong ([`paths::not_future`]) are dropped as unknown on reading; the next
    /// [`update`] writes the corrected state back
    fn forget_future(&mut self, now: u64) {
        let f = |t: &mut u64| *t = paths::not_future(*t, now);
        for t in [
            &mut self.ts,
            &mut self.turn,
            &mut self.done,
            &mut self.seen,
            &mut self.native_seen,
            &mut self.started,
            &mut self.idle_stopped,
            &mut self.stopped_at,
            &mut self.last_active,
            &mut self.restored,
            &mut self.compacting,
            &mut self.compacted,
            &mut self.compact_pending,
            &mut self.compact_wake,
        ] {
            f(t);
        }
        if let Some(ps) = &mut self.ps {
            f(&mut ps.at);
        }
        if let Some(w) = &mut self.user_words {
            f(&mut w.ts);
        }
    }
}

/// Call only after confirming the session has stopped. Failed writes leave the age unknown.
pub fn ensure_stopped_at(id: &str, now: u64) -> u64 {
    try_update(id, |r| {
        if r.stopped_at == 0 {
            r.stopped_at = now;
        }
    })
    .map_or(0, |(_, r)| r.stopped_at)
}

/// Take the lock, strictly read, change, and write back atomically if changed; returns `(before, after)`.
pub fn try_update(id: &str, f: impl FnOnce(&mut Run)) -> paths::Res<(Run, Run)> {
    try_update_with(id, |r| {
        f(r);
        Ok(())
    })
    .map(|(before, after, ())| (before, after))
}

/// Like [`try_update`], allowing the callback to fail before writing and return a value.
pub(crate) fn try_update_with<T>(id: &str, f: impl FnOnce(&mut Run) -> paths::Res<T>) -> paths::Res<(Run, Run, T)> {
    check_id(id)?;
    try_update_at(&paths::run_file(id), f)
}

/// Take the lock, read, change, write back; returns (before the change, after the change)
pub fn update(id: &str, f: impl FnOnce(&mut Run)) -> (Run, Run) {
    update_at(&paths::run_file(id), f)
}

fn update_at(path: &std::path::Path, f: impl FnOnce(&mut Run)) -> (Run, Run) {
    try_update_at(path, |r| {
        f(r);
        Ok(())
    })
    .map(|(before, after, ())| (before, after))
    .unwrap_or_default()
}

fn try_update_at<T>(path: &std::path::Path, f: impl FnOnce(&mut Run) -> paths::Res<T>) -> paths::Res<(Run, Run, T)> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| crate::tr!("无法创建运行状态目录 {}:{e}", "can't create runtime state directory {}: {e}", parent.display()))?;
    }
    // Lock a separate file that stays put: the state file itself is replaced by a new one every time
    let lock_path = path.with_extension("lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lock_path)
        .map_err(|e| crate::tr!("无法打开运行状态锁 {}:{e}", "can't open runtime state lock {}: {e}", lock_path.display()))?;
    lock.lock().map_err(|e| crate::tr!("无法锁定运行状态 {}:{e}", "can't lock runtime state {}: {e}", lock_path.display()))?;
    let before = try_load_from(path)?;
    let mut after = before.clone();
    let out = f(&mut after)?;
    if after != before {
        let json = serde_json::to_string(&after)
            .map_err(|e| crate::tr!("无法序列化运行状态 {}:{e}", "can't serialize runtime state {}: {e}", path.display()))?;
        paths::write_atomic(path, &json)
            .map_err(|e| crate::tr!("无法写入运行状态 {}:{e}", "can't write runtime state {}: {e}", path.display()))?;
    }
    drop(lock);
    Ok((before, after, out))
}

/// Deletes the session's state file. Its account switches are kept first (see [`kept_moves`])
pub fn remove(id: &str) {
    let path = paths::run_file(id);
    append_moves(&moves_log(), &load(id).moves);
    let _ = std::fs::remove_file(path.with_extension("lock"));
    let _ = std::fs::remove_file(path);
}

/// The account switches of deleted sessions, one JSON line each. Their conversations' turns before a switch stay in both
/// account directories after the session is gone, and billing still needs to know which account ran them
fn moves_log() -> std::path::PathBuf {
    paths::state_dir().join("moves.jsonl")
}

fn append_moves(log: &std::path::Path, moves: &[Move]) {
    use std::io::Write;
    if moves.is_empty() {
        return;
    }
    let text: String = moves.iter().filter_map(|m| serde_json::to_string(m).ok()).map(|l| l + "\n").collect();
    let _ = std::fs::create_dir_all(log.parent().unwrap_or(std::path::Path::new(".")));
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// The account switches kept from deleted sessions ([`remove`]); lines that don't parse are skipped
pub fn kept_moves() -> Vec<Move> {
    read_moves(&moves_log())
}

fn read_moves(log: &std::path::Path) -> Vec<Move> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Keep the first n characters
pub fn clip(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_written_while_the_clock_was_in_2099_are_forgotten_on_reading() {
        let now = 1_796_287_535;
        let glitch = 4_099_134_902;
        let mut r = Run {
            ts: glitch,
            idle_stopped: glitch,
            turn: now - 60,
            ps: Some(Program { at: glitch, ..Default::default() }),
            ..Default::default()
        };
        r.forget_future(now);
        assert_eq!((r.ts, r.idle_stopped, r.turn, r.ps.unwrap().at), (0, 0, now - 60, 0));
    }

    #[test]
    fn account_switches_outlive_the_session() {
        let dir = std::env::temp_dir().join(format!("aca-moves-{}", paths::short_id()));
        let log = dir.join("moves.jsonl");
        let m = |at: u64, conv: &str| Move { at, conv: conv.into(), from: "/ca".into(), to: "/cb".into() };
        assert!(read_moves(&log).is_empty());
        append_moves(&log, &[m(1, "c1"), m(2, "c1")]);
        // A session that never switched adds nothing
        append_moves(&log, &[]);
        append_moves(&log, &[m(3, "c2")]);
        assert_eq!(read_moves(&log), vec![m(1, "c1"), m(2, "c1"), m(3, "c2")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_conversation_is_remembered_once_and_becomes_current() {
        let mut r = Run::default();
        r.note_conv("a");
        r.note_conv("b");
        r.note_conv("a");
        r.note_conv("");
        assert_eq!((r.conv.as_str(), r.convs.len()), ("a", 2));
    }

    #[test]
    fn expired_tokens_are_not_shown() {
        let mut r = Run::default();
        r.tokens.insert("pr".into(), Token { value: "#12".into(), until: 0 });
        r.tokens.insert("ci".into(), Token { value: "红".into(), until: 100 });
        assert_eq!(r.live_tokens(99).len(), 2);
        assert_eq!(r.live_tokens(100).keys().collect::<Vec<_>>(), ["pr"]);
    }

    #[test]
    fn a_name_starting_with_underscore_shows_only_the_value() {
        assert_eq!((mark("pr", "#12").as_str(), mark("_float", "▣2").as_str()), ("[pr #12]", "▣2"));
    }

    #[test]
    fn clipping_counts_characters_not_bytes() {
        assert_eq!(clip("修登录bug", 3), "修登录…");
        assert_eq!(clip("ok", 3), "ok");
    }

    #[test]
    fn where_a_backend_runs_it_outlives_a_hook_writing_the_state() {
        let dir = std::env::temp_dir().join(format!("aca-run-backend-{}", paths::short_id()));
        let file = dir.join("run").join("ab12.json");
        let here = BackendState { kind: "rex".into(), pane: "block:01a2".into(), runner_pid: Some(4242), agent_pid: None, server: None };
        update_at(&file, |r| r.backend = Some(here.clone()));
        // A hook's event: it only knows the fields it changes
        update_at(&file, |r| {
            r.status = "running".into();
            r.event = "UserPromptSubmit".into();
        });
        let r = load_from(&file);
        assert_eq!((r.status.as_str(), r.backend), ("running", Some(here)));
        // Written only when there is one: the state files of tmux sessions don't change
        assert!(!serde_json::to_string(&Run::default()).unwrap().contains("backend"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_server_a_runner_recorded_outlives_other_writes() {
        let dir = std::env::temp_dir().join(format!("aca-run-server-{}", paths::short_id()));
        let file = dir.join("run").join("ab12.json");
        let lab = Some("unix:///lab/rex.sock".to_string());
        let here = BackendState { kind: "rex".into(), pane: "block:01a2".into(), runner_pid: Some(4242), agent_pid: None, server: lab.clone() };
        update_at(&file, |r| r.backend = Some(here.clone()));
        // A hook's event, a read mark, and the backend noting a new block for the same session (as `create` does before the
        // runner comes up): none of them knows the server, and none drops it
        update_at(&file, |r| {
            r.status = "done".into();
            r.done = 7;
        });
        update_at(&file, |r| r.seen = 9);
        update_at(&file, |r| {
            let b = r.backend.get_or_insert_with(Default::default);
            b.pane = "block:01b3".into();
            b.runner_pid = None;
        });
        let r = load_from(&file);
        assert_eq!(r.backend.as_ref().and_then(|b| b.server.clone()), lab);
        assert_eq!((r.status.as_str(), r.seen), ("done", 9));
        // Written only when there is one, and an older file without it still reads
        let none = BackendState { server: None, ..here };
        assert!(!serde_json::to_string(&none).unwrap().contains("server"));
        let old: BackendState = serde_json::from_str(r#"{"kind":"rex","pane":"block:1","runner_pid":5}"#).unwrap();
        assert_eq!(old.server, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_file_without_newer_fields_still_reads() {
        let r: Run = serde_json::from_str(r#"{"status":"done","conv":"x"}"#).unwrap();
        assert_eq!((r.status.as_str(), r.seen, r.tokens.len()), ("done", 0, 0));
    }

    #[test]
    fn dormant_activity_excludes_waiting_reminder_and_stop_timestamps() {
        let r = Run {
            status: "waiting".into(),
            event: "Notification".into(),
            ts: 900,
            turn: 100,
            done: 200,
            started: 50,
            restored: 80,
            idle_stopped: 1_500,
            stopped_at: 1_600,
            last_active: 250,
            user_words: Some(UserWords { text: "hi".into(), chars: 2, via: String::new(), ts: 220, sent_to: vec![] }),
            ..Default::default()
        };
        assert_eq!(r.hook_at(), 900);
        assert_eq!(r.activity_at(30), 250);
        let from_words = Run { last_active: 0, ..r.clone() };
        assert_eq!(from_words.activity_at(30), 220);
        let only_created = Run {
            status: "waiting".into(),
            ts: 900,
            idle_stopped: 1_500,
            stopped_at: 1_600,
            ..Default::default()
        };
        assert_eq!(only_created.activity_at(42), 42);
        assert!(!serde_json::to_string(&Run::default()).unwrap().contains("last_active"));
    }

    #[test]
    fn dormant_activity_forget_future_clears_last_active_and_user_words_ts() {
        let now = 1_796_287_535;
        let glitch = now + paths::CLOCK_JUMP;
        let mut r = Run {
            ts: glitch,
            last_active: glitch,
            done: now - 60,
            user_words: Some(UserWords { text: "hello".into(), chars: 5, via: String::new(), ts: glitch, sent_to: vec![] }),
            ..Default::default()
        };
        r.forget_future(now);
        assert_eq!(r.last_active, 0);
        assert_eq!(r.user_words.as_ref().unwrap().ts, 0);
        assert_eq!(r.activity_at(10), now - 60);
        // A valid past last_active survives forget_future and respects the 365-day clock_sane boundary.
        let mut past = Run { last_active: now - paths::CLOCK_JUMP + 1, ..Default::default() };
        past.forget_future(now);
        assert_eq!(past.last_active, now - paths::CLOCK_JUMP + 1);
        assert!(paths::clock_sane(now, past.activity_at(0)));
        let stale = Run { last_active: now - paths::CLOCK_JUMP, ..Default::default() };
        assert!(!paths::clock_sane(now, stale.activity_at(0)));
    }

    #[test]
    fn notify_rule_parses_default_empty_none_and_events() {
        assert_eq!(parse_notify("").unwrap(), "");
        assert_eq!(parse_notify("  ,  ").unwrap(), "");
        assert_eq!(parse_notify("default").unwrap(), "");
        assert_eq!(parse_notify(" default ").unwrap(), "");
        assert_eq!(parse_notify("none").unwrap(), "none");
        assert_eq!(parse_notify(" done , failed , , done ").unwrap(), "done,failed");
        assert_eq!(parse_notify("exited,waiting").unwrap(), "exited,waiting");
        assert_eq!(parse_notify("all").unwrap(), "all");
    }

    #[test]
    fn notify_rule_rejects_exclusive_combinations_and_unknown_tokens() {
        for bad in ["done,none", "all,none", "default,done", "none,default", "none,none", "default,default", "bogus", "done,bogus"] {
            assert!(parse_notify(bad).is_err(), "expected error for {bad:?}");
        }
    }
}
