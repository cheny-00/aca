//! Starting the agent again in the same Tern tab with something changed in between (`aca restart --as`: another account):
//! [`crate::backend::again`] with Tern's places. The runner (`aca tern-run`) is the block's program, so it waits there and
//! the tab stays where it is, with its name and its place among the session's tabs.

use std::path::PathBuf;

use super::{KIND, Spawned, alive, leave_spawn, marks, spawn_left, take_spawn, wait_up};
use crate::backend::Spawn;
use crate::backend::again::{self, Seat};
use crate::paths::{self, Res};

fn leave(id: &str, run: &Spawn) -> Res<()> {
    leave_spawn(id, &Spawned::of(run))
}

fn take(id: &str) {
    take_spawn(id);
}

fn waits_file(id: &str) -> PathBuf {
    paths::state_dir().join(KIND).join(format!("{id}.waits"))
}

/// Said by a runner as it starts (its pid): it waits when paused. A runner of an aca from before this starts the agent
/// again at once on SIGUSR1, under the account it was on: paused, that one is stopped and opened anew instead
pub fn note_waits(id: &str, me: u32) {
    let _ = paths::write_private(&waits_file(id), &me.to_string());
}

/// Taken back by a runner on its way out
pub fn unnote_waits(id: &str, me: u32) {
    if knows(id, me) {
        let _ = std::fs::remove_file(waits_file(id));
    }
}

fn knows(id: &str, runner: u32) -> bool {
    std::fs::read_to_string(waits_file(id)).is_ok_and(|t| t.trim().parse() == Ok(runner))
}

const SEAT: Seat = Seat { kind: KIND, marks, left: spawn_left, leave, take, wait_up, alive, knows };

/// [`again::pause`] for Tern block `pane`
pub fn pause(pane: &str) -> Res<bool> {
    again::pause(&SEAT, pane)
}

/// [`again::waiting`]: the runner paused in Tern block `pane` for session `id`
pub fn waiting(id: &str, pane: &str) -> Option<u32> {
    again::waiting(&SEAT, id, pane)
}

/// [`again::resume`]: starts `run` in the runner waiting in Tern block `pane`
pub fn resume(id: &str, pane: &str, run: &Spawn) -> Res<()> {
    again::resume(&SEAT, id, pane, run)
}

/// [`again::wait_here`], in the Tern runner
pub fn wait_here(id: &str, block: &str, me: u32) -> bool {
    again::wait_here(&SEAT, id, block, me)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::backend::again::{Hold, held, write};
    use crate::paths;
    use crate::runtime::{self, BackendState};

    /// Switching accounts in the same Tern tab: the runner paused by its hold file lets go of the block, the restart finds it
    /// waiting there and leaves it the new command, which the runner takes along with the block
    #[test]
    fn a_paused_tern_runner_takes_the_new_command_in_its_own_block() {
        paths::keep_in(std::env::temp_dir().join(format!("aca-core-unit-{}", std::process::id())));
        let (id, block, me) = ("t-tern-again-1", "4294967298", std::process::id());
        let up = move |r: &mut runtime::Run| {
            r.backend = Some(BackendState { kind: KIND.into(), pane: block.into(), runner_pid: Some(me), agent_pid: None, server: None })
        };
        runtime::update(id, up);
        write(&SEAT, id, &Hold { until: paths::now() + 60, paused: false, runner: me }).unwrap();
        let runner = std::thread::spawn(move || wait_here(id, block, me));
        let t = Instant::now();
        while !(held(&SEAT, id).is_some_and(|h| h.paused) && runtime::load(id).backend.is_some_and(|b| b.runner_pid.is_none())) {
            assert!(t.elapsed() < Duration::from_secs(5), "the runner didn't pause");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(waiting(id, block), Some(me));
        assert_eq!(waiting(id, "77"), None);
        // Its hold file sits with Tern's things, not Rex's
        assert!(paths::state_dir().join("tern").join(format!("{id}.hold")).is_file());
        let env = [("CLAUDE_CONFIG_DIR".to_string(), "/acct/two".to_string())];
        let argv = ["claude".to_string(), "--resume".into(), "c-1".into()];
        resume(id, block, &Spawn { dir: "/w", env: &env, argv: &argv }).unwrap();
        assert!(runner.join().unwrap());
        assert_eq!(runtime::load(id).backend.and_then(|b| b.runner_pid), Some(me));
        assert_eq!(held(&SEAT, id), None);
        assert_eq!(take_spawn(id), Some(Spawned { dir: "/w".into(), env: env.to_vec(), argv: argv.to_vec() }));
    }

    /// A runner of an aca from before (it never said it waits) isn't paused: it would start the agent again at once on the
    /// account it was on. It is stopped the usual way instead, and nothing is signalled
    #[test]
    fn a_runner_that_never_said_it_waits_is_not_paused() {
        paths::keep_in(std::env::temp_dir().join(format!("aca-core-unit-{}", std::process::id())));
        let (id, block, me) = ("t-tern-again-2", "8589934595", std::process::id());
        runtime::update(id, move |r| {
            r.backend = Some(BackendState { kind: KIND.into(), pane: block.into(), runner_pid: Some(me), agent_pid: None, server: None })
        });
        assert!(!knows(id, me));
        assert_eq!(pause(block).ok(), Some(false));
        assert_eq!(held(&SEAT, id), None);
        // Said by another runner of it (an earlier one): not this one
        note_waits(id, me + 1);
        assert!(!knows(id, me));
        note_waits(id, me);
        assert!(knows(id, me));
        unnote_waits(id, me + 1);
        assert!(knows(id, me));
        unnote_waits(id, me);
        assert!(!knows(id, me));
    }
}
