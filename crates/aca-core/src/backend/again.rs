//! Starting the agent again in the same terminal with something changed in between (`aca restart --as`: another account),
//! for the backends whose runner holds the terminal (Rex's `aca rex-run`, Tern's `aca tern-run`). The runner is asked to
//! stop its agent and wait instead of starting it again at once: the same SIGUSR1 as a plain restart in place, with a hold
//! file beside it (`state/<kind>/<id>.hold`).
//!
//! 1. [`pause`] writes the hold file and signals the runner. The runner hangs the agent up, sets the terminal back, marks
//!    the hold file paused and lets go of the session's pane (`runner_pid` cleared): to the rest of aca the session is
//!    stopped, its pane the same block.
//! 2. Whatever starts the session next (the backend's `respawn` / `respawn_as`, as `aca start` or the restart that paused
//!    it) leaves the new command ([`Seat::leave`]) instead of opening anything: the waiting runner takes it, takes the pane
//!    back and starts it in the same block.
//! 3. Nothing comes within [`WAIT_AT_MOST`]: the runner ends as if the agent had been stopped (`aca stop`). The hold file
//!    taken away while it waits: it starts the session again as it's registered now.
//!
//! Each backend says where its things are with a [`Seat`].

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::backend::Spawn;
use crate::paths::{self, Res};
use crate::runtime::{self, Attempt, BackendState, Confirmation};
use crate::tr;

/// How long a paused runner waits for the next command
pub const WAIT_AT_MOST: u64 = 120;
/// How long [`pause`] waits for the agent to be gone
const GONE_WITHIN: Duration = Duration::from_secs(20);

/// Where one backend keeps what this needs
pub struct Seat {
    /// The backend's kind, as `Run.backend` records it; its hold files are under `state/<kind>/`
    pub kind: &'static str,
    /// The blocks aca's sessions run in, from their state files: (session id, where)
    pub marks: fn() -> Vec<(String, BackendState)>,
    /// Whether a command is left for this session's runner
    pub left: fn(&str) -> bool,
    /// Leaves the command for this session's runner
    pub leave: fn(&str, &Spawn) -> Res<()>,
    /// Takes back what was left for this session's runner
    pub take: fn(&str),
    /// Notes the block a session's runner is to run in and waits for the runner to say it's up there
    pub wait_up: fn(&str, &str, &Spawn) -> Res<()>,
    /// Whether this pid is alive
    pub alive: fn(u32) -> bool,
    /// Whether the runner of this session with this pid waits when paused (one of an aca from before this doesn't: it starts
    /// the agent again at once)
    pub knows: fn(&str, u32) -> bool,
}

/// The hold file: until when the runner waits, whether it has stopped its agent and is waiting, and which runner it is
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Hold {
    pub until: u64,
    pub paused: bool,
    pub runner: u32,
}

fn hold_file(seat: &Seat, id: &str) -> PathBuf {
    paths::state_dir().join(seat.kind).join(format!("{id}.hold"))
}

/// The hold file of session `id`, if there is one
pub fn held(seat: &Seat, id: &str) -> Option<Hold> {
    serde_json::from_str(&std::fs::read_to_string(hold_file(seat, id)).ok()?).ok()
}

pub(crate) fn write(seat: &Seat, id: &str, h: &Hold) -> Res<()> {
    paths::write_private(&hold_file(seat, id), &serde_json::to_string(h).unwrap_or_default()).map_err(|e| e.to_string())
}

pub(crate) fn drop_hold(seat: &Seat, id: &str) {
    let _ = std::fs::remove_file(hold_file(seat, id));
}

/// Stops the agent running in block `pane` and keeps its runner waiting there. false: no runner of aca's runs there, or
/// one that doesn't wait (nothing to keep: stop it the usual way). An error: the agent didn't go within [`GONE_WITHIN`]
/// (the runner starts it again by itself once it does go, as it's registered then)
pub fn pause(seat: &Seat, pane: &str) -> Res<bool> {
    let Some((id, b)) = (seat.marks)().into_iter().find(|(_, m)| m.pane == pane && m.runner_pid.is_some_and(seat.alive)) else {
        return Ok(false);
    };
    let runner = b.runner_pid.unwrap_or_default();
    if !(seat.knows)(&id, runner) {
        return Ok(false);
    }
    // A command left over from before isn't the one to start next
    (seat.take)(&id);
    write(seat, &id, &Hold { until: paths::now() + WAIT_AT_MOST, paused: false, runner })?;
    // SAFETY: a plain kill(2) with a pid we just saw alive
    if unsafe { libc::kill(runner as i32, libc::SIGUSR1) } != 0 {
        drop_hold(seat, &id);
        return Ok(false);
    }
    let t = Instant::now();
    loop {
        // Gone along with its agent: nothing waits there, starting it is starting it afresh
        if !(seat.alive)(runner) {
            drop_hold(seat, &id);
            return Ok(true);
        }
        if t.elapsed() > GONE_WITHIN || crate::backend::out_of_time() {
            cancel_pause(seat, &id, pane, runner)?;
            return Err(tr!(
                "{id} 的 agent 在 {} 秒内没有停下",
                "the agent of {id} didn't stop within {} seconds",
                t.elapsed().as_secs()
            ));
        }
        if waiting(seat, &id, pane) == Some(runner) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Serialize timeout and acknowledgement with the same run-file lock. A late
/// acknowledgement must never recreate a cancelled hold. If the runner already
/// acknowledged, it resumes the original session as soon as the hold disappears.
pub(super) fn cancel_pause(seat: &Seat, id: &str, pane: &str, runner: u32) -> Res<()> {
    runtime::try_update(id, |r| {
        let Some(h) = held(seat, id).filter(|h| h.runner == runner) else { return };
        if h.paused
            && let Some(b) = &mut r.backend
            && b.kind == seat.kind
            && b.pane == pane
            && b.runner_pid.is_none()
            && b.agent_pid.is_none()
        {
            b.runner_pid = Some(runner);
        }
        drop_hold(seat, id);
    })
    .map(drop)
}

/// The runner paused in block `pane` for session `id` (its pid), if one is waiting there
pub fn waiting(seat: &Seat, id: &str, pane: &str) -> Option<u32> {
    let h = held(seat, id).filter(|h| h.paused && h.until > paths::now() && (seat.alive)(h.runner))?;
    let here = runtime::try_load(id).ok()?.backend.is_some_and(|b| b.kind == seat.kind && b.pane == pane && b.runner_pid.is_none());
    here.then_some(h.runner)
}

/// Starts `run` in the runner waiting in block `pane` ([`waiting`]); returns once it has taken the pane back
pub fn resume(seat: &Seat, id: &str, pane: &str, run: &Spawn) -> Res<()> {
    (seat.leave)(id, run)?;
    (seat.wait_up)(id, pane, run)
}

/// A runner PID only acknowledges the terminal. A transactional command acknowledges itself after spawning the child.
pub(super) fn wait_for_agent(id: &str, run: &Spawn, limit: Duration, ready: impl Fn() -> bool) -> Res<()> {
    let attempt = Attempt::from_env(run.env);
    let start = Instant::now();
    loop {
        if let Some(key) = &attempt {
            // The session layer inspects the final outcome. Never retract an unconfirmed command on timeout.
            if !matches!(key.confirmation(id), Ok(Confirmation::PendingUnconfirmed)) {
                return Ok(());
            }
        } else if ready() {
            return Ok(());
        }
        if start.elapsed() >= limit || crate::backend::out_of_time() {
            return if attempt.is_some() {
                Ok(())
            } else {
                Err(tr!("{id} 的启动器未及时就绪", "runner for {id} did not become ready in time"))
            };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// In the runner (pid `me`, block `block`), its agent gone after SIGUSR1: whether this is a pause ([`pause`] left a hold
/// file for it); if so, waits for the next command. true = go on (a command was left, or the hold was taken away: the next
/// one is worked out as registered); false = nothing came in time, end as stopped
pub fn wait_here(seat: &Seat, id: &str, block: &str, me: u32) -> bool {
    // A plain restart has no hold. Read and acknowledge a pause under the
    // same lock as cancellation, then release it before waiting for a command.
    let ack = runtime::try_update_with(id, |r| {
        let Some(h) = held(seat, id).filter(|h| h.runner == me) else { return Ok(None) };
        let Some(b) = r.backend.as_mut().filter(|b| b.kind == seat.kind && b.pane == block && b.runner_pid == Some(me)) else {
            return Ok(None);
        };
        write(seat, id, &Hold { paused: true, ..h.clone() })?;
        b.runner_pid = None;
        Ok(Some(h))
    });
    let Ok((before, _, hold)) = ack else { return false };
    let Some(h) = hold else { return true };
    let server = before.backend.and_then(|b| b.server);
    let go_on = loop {
        if (seat.left)(id) || held(seat, id).is_none() {
            break true;
        }
        if paths::now() >= h.until {
            break false;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    drop_hold(seat, id);
    if go_on {
        runtime::update(id, |r| {
            if let Some(b) = r.backend.as_mut().filter(|b| b.pane == block) {
                b.runner_pid = Some(me);
            } else if r.backend.is_none() {
                r.backend =
                    Some(BackendState { kind: seat.kind.into(), pane: block.to_string(), runner_pid: Some(me), agent_pid: None, server: server.clone() });
            }
        });
    }
    go_on
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_readiness_and_timeout_leave_the_attempt_open_for_a_late_report() {
        use crate::runtime::{MountReceipt, MountState, PendingMount};
        paths::keep_in(std::env::temp_dir().join(format!("aca-core-unit-{}", std::process::id())));
        let id = paths::short_id();
        let key = Attempt { id: runtime::new_attempt_id(), run_gen: 5, token: runtime::new_instance_token() };
        let env = [
            ("ACA_ATTEMPT_ID".into(), key.id.clone()),
            ("ACA_RUN_GEN".into(), key.run_gen.to_string()),
            ("ACA_INSTANCE_TOKEN".into(), key.token.clone()),
        ];
        let run = Spawn { dir: "/", env: &env, argv: &[] };
        let pending = PendingMount {
            attempt_id: key.id.clone(),
            run_gen: 5,
            instance_token: key.token.clone(),
            backend_kind: "rex".into(),
            receipt: MountReceipt { version: 1, state: MountState::Committed, ..Default::default() },
            ..Default::default()
        };
        runtime::update_mount_record(&id, |record| {
            record.pending = Some(pending.clone());
            Ok(())
        })
        .unwrap();
        wait_for_agent(&id, &run, Duration::ZERO, || panic!("runner readiness is not an acknowledgement")).unwrap();
        assert_eq!(key.confirmation(&id).unwrap(), Confirmation::PendingUnconfirmed);
        for obsolete in [
            Attempt { id: runtime::new_attempt_id(), ..key.clone() },
            Attempt { run_gen: 4, ..key.clone() },
            Attempt { token: runtime::new_instance_token(), ..key.clone() },
        ] {
            assert_eq!(obsolete.commit_start(&id, None).unwrap(), Confirmation::Ignored);
            assert_eq!(obsolete.rollback_start(&id, &crate::store::Store::memory()).unwrap(), Confirmation::Ignored);
            assert_eq!(runtime::load_mount_record(&id).unwrap().unwrap().pending.as_ref(), Some(&pending));
        }
        assert_eq!(key.commit_start(&id, Some("socket".into())).unwrap(), Confirmation::Committed);
        assert_eq!(key.confirmation(&id).unwrap(), Confirmation::Committed);
        assert_eq!(key.rollback_start(&id, &crate::store::Store::memory()).unwrap(), Confirmation::Ignored);
        let record = runtime::load_mount_record(&id).unwrap().unwrap();
        assert!(record.pending.is_none());
        assert_eq!(record.committed.unwrap().backend_endpoint, "socket");
    }

    #[test]
    fn an_old_or_partial_hold_file_still_reads() {
        let h: Hold = serde_json::from_str(r#"{"until":5}"#).unwrap();
        assert_eq!(h, Hold { until: 5, paused: false, runner: 0 });
        let back: Hold = serde_json::from_str(&serde_json::to_string(&Hold { until: 9, paused: true, runner: 42 }).unwrap()).unwrap();
        assert_eq!(back, Hold { until: 9, paused: true, runner: 42 });
    }
}
