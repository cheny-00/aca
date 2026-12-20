//! Starting the agent again in the same Rex terminal with something changed in between (`aca restart --as`: another
//! account): [`crate::backend::again`] with Rex's places. The runner (`aca rex-run`) waits in its block; Rex brought it back
//! with the same resume record (it reports itself again).

use super::{KIND, Spawned, alive, leave_spawn, marks, spawn_file, take_spawn, wait_up};
use crate::backend::Spawn;
use crate::backend::again::{self, Seat};
use crate::paths::Res;

pub use crate::backend::again::{Hold, WAIT_AT_MOST};

fn left(id: &str) -> bool {
    spawn_file(id).exists()
}

fn leave(id: &str, run: &Spawn) -> Res<()> {
    leave_spawn(id, &Spawned::of(run))
}

fn take(id: &str) {
    take_spawn(id);
}

/// Every Rex runner waits when paused: it has since Rex's backend was made
fn knows(_: &str, _: u32) -> bool {
    true
}

const SEAT: Seat = Seat { kind: KIND, marks, left, leave, take, wait_up, alive, knows };

/// The hold file of session `id`, if there is one
pub fn held(id: &str) -> Option<Hold> {
    again::held(&SEAT, id)
}

/// [`again::pause`] for Rex block `pane`
pub fn pause(pane: &str) -> Res<bool> {
    again::pause(&SEAT, pane)
}

/// [`again::waiting`]: the runner paused in Rex block `pane` for session `id`
pub fn waiting(id: &str, pane: &str) -> Option<u32> {
    again::waiting(&SEAT, id, pane)
}

/// [`again::resume`]: starts `run` in the runner waiting in Rex block `pane`
pub fn resume(id: &str, pane: &str, run: &Spawn) -> Res<()> {
    again::resume(&SEAT, id, pane, run)
}

/// [`again::wait_here`], in the Rex runner
pub fn wait_here(id: &str, block: &str, me: u32) -> bool {
    again::wait_here(&SEAT, id, block, me)
}

#[cfg(test)]
fn write(id: &str, h: &Hold) -> Res<()> {
    again::write(&SEAT, id, h)
}

#[cfg(test)]
fn drop_hold(id: &str) {
    again::drop_hold(&SEAT, id)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::paths;
    use crate::runtime::{self, BackendState};

    #[test]
    fn a_cancelled_pause_cannot_strand_or_unbind_the_runner() {
        paths::keep_in(std::env::temp_dir().join(format!("aca-core-unit-{}", std::process::id())));
        let (id, block, me) = ("t-rex-cancel", "block:cancel", std::process::id());
        for paused in [false, true] {
            runtime::update(id, |r| {
                r.backend =
                    Some(BackendState { kind: KIND.into(), pane: block.into(), runner_pid: (!paused).then_some(me), ..Default::default() });
            });
            write(id, &Hold { until: paths::now() + 60, paused, runner: me }).unwrap();
            again::cancel_pause(&SEAT, id, block, me).unwrap();
            assert!(wait_here(id, block, me));
            assert!(held(id).is_none());
            assert_eq!(runtime::load(id).backend.unwrap().runner_pid, Some(me));
        }
    }

    /// Switching accounts in place, the runner's side and the starter's: the runner paused by its hold file lets go of the
    /// pane, the restart finds it waiting there and leaves it the new command (the new account's environment), which the
    /// runner takes along with the pane
    #[test]
    fn a_paused_runner_takes_the_new_command_and_its_pane_back() {
        paths::keep_in(std::env::temp_dir().join(format!("aca-core-unit-{}", std::process::id())));
        let (id, block, me) = ("t-again-1", "block:t1", std::process::id());
        let server = Some("unix:///lab/rex.sock".to_string());
        let on = server.clone();
        let up = move |r: &mut runtime::Run| {
            r.backend = Some(BackendState { kind: KIND.into(), pane: block.into(), runner_pid: Some(me), agent_pid: None, server: on.clone() })
        };
        runtime::update(id, up);
        // What `pause` leaves before signalling
        write(id, &Hold { until: paths::now() + 60, paused: false, runner: me }).unwrap();
        let runner = std::thread::spawn(move || wait_here(id, block, me));
        let t = Instant::now();
        while !(held(id).is_some_and(|h| h.paused) && runtime::load(id).backend.is_some_and(|b| b.runner_pid.is_none())) {
            assert!(t.elapsed() < Duration::from_secs(5), "the runner didn't pause");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Stopped to the rest of aca, waiting in its own block only
        assert_eq!(waiting(id, block), Some(me));
        assert_eq!(waiting(id, "block:elsewhere"), None);
        let env = [("CLAUDE_CONFIG_DIR".to_string(), "/acct/two".to_string()), ("ACA_SESSION_ID".to_string(), id.to_string())];
        let argv = ["claude".to_string(), "--resume".into(), "c-1".into()];
        resume(id, block, &Spawn { dir: "/w", env: &env, argv: &argv }).unwrap();
        assert!(runner.join().unwrap());
        // The runner has its pane back on the server it was on, the hold is gone, and what it starts next is the new command
        // as prepared
        let back = runtime::load(id).backend.unwrap();
        assert_eq!((back.runner_pid, back.server), (Some(me), server));
        assert_eq!(held(id), None);
        assert_eq!(take_spawn(id), Some(Spawned { dir: "/w".into(), env: env.to_vec(), argv: argv.to_vec() }));
        // Nothing came in time: it ends as stopped, the pane let go
        write(id, &Hold { until: paths::now(), paused: false, runner: me }).unwrap();
        assert!(!wait_here(id, block, me));
        assert_eq!((held(id), runtime::load(id).backend.and_then(|b| b.runner_pid)), (None, None));
        // A plain restart in place (no hold file, or another runner's): go on at once
        assert!(wait_here(id, block, me));
        write(id, &Hold { until: paths::now() + 60, paused: false, runner: me + 1 }).unwrap();
        assert!(wait_here(id, block, me));
        drop_hold(id);
    }
}
