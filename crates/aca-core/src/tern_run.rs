//! `aca tern-run <id>`: the program of a session's Tern tab ([`crate::backend::tern`]), between Tern and the agent.
//!
//! - **Where it is**: on start it writes its block (`$TERN_PANE`), its own pid and its daemon into `Run.backend`; the backend
//!   takes a pane's pid and liveness from that pid.
//! - **The agent's state**: the agent runs behind the relay in [`Mode::Pass`]: the program status query and reports (OSC
//!   7501) go on to Tern untouched, which shows them itself (the tab's dot, the inbox, the banner), and are recorded for
//!   aca on the side (see [`crate::relay`]).
//! - **Coming back after Tern restarts**: it reports itself over the program resume protocol (OSC 7577) as
//!   `<aca> tern-run <id> ACA_BACKEND=tern …`, and keeps the token to itself (out of its own environment as soon as it's
//!   read), so the agent can't report a command of its own in its place. Tern runs that command as the block's program again;
//!   brought back, the runner finds no command left for it and starts the agent as `aca start` would, resuming the
//!   conversation, under the session's own account. The variables are part of the command because a block's program gets
//!   your login shell's environment from Tern, not the one its opener had.
//! - **What it runs**: the command [`crate::backend::Backend::create`] left for it, else the one worked out afresh
//!   ([`crate::session::relaunch`]).
//! - **Stopped stays stopped**: brought back with nothing left to start for a session that was stopped since, it ends at
//!   once and takes its report back. Tern's record of its tabs can be a few seconds behind when Tern is killed, so a tab
//!   closed just before can come back with what its runner had reported. Stopped means its state says `ended` *and* its
//!   last runner took itself off the record ([`stopped_since`]): an agent whose terminal went away says it ended too
//!   (Claude's SessionEnd), and that one is to come back.
//! - **Never twice**: a session that runs in another block, in another daemon's, or under another backend (tmux, Rex) isn't
//!   started here as well.
//! - **Starting the agent again in place** (SIGUSR1): the agent is hung up; once it's gone the terminal is set back and the
//!   agent starts again as the session is registered then. Paused for a change in between (another account, see
//!   [`crate::backend::again`]): it waits in the block for the command to start next, and ends as stopped when none comes.
//! - **How it ends**: with status 0 when the agent ended well or was stopped (`aca stop` ends the agent with SIGTERM, or
//!   this runner when it finds no agent under it), so Tern closes the tab and nothing is listed as failed; with the agent's
//!   own status otherwise, which leaves the block there to read. Hung up with its terminal (the tab closed, Tern stopping)
//!   it just goes, as an unhandled hangup ends a process: the agent's terminal closes with it, which is what ends the
//!   agent, and what it reported for coming back stays, as does its pid on the record. A hangup with the terminal still
//!   there is `aca stop` reaping what's left after the agent went: it ends as stopped ([`on_hup`]).

use std::io::Write;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::backend::tern::{self, Spawned};
use crate::config;
use crate::paths::{self, Res};
use crate::relay::{Mode, Ran, Term};
use crate::rex_run::{RESET, TOKEN, resume_clear, server_for};
use crate::runtime::{self, BackendState};
use crate::store::Store;
use crate::tr;

/// Raised by SIGUSR1: start the agent again in place
static AGAIN: AtomicBool = AtomicBool::new(false);

/// Raised by SIGTERM: stop the agent and end as stopped
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_usr1(_: libc::c_int) {
    AGAIN.store(true, Ordering::Relaxed);
}

/// The relay watches one flag ([`AGAIN`]) to hang the agent up: stopping raises it too
extern "C" fn on_term(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
    AGAIN.store(true, Ordering::Relaxed);
}

/// SIGHUP comes two ways. The terminal went away (Tern stopping, the tab closed): go at once, as without a handler, so
/// the agent's terminal closes too and nothing of this session lingers for the runner Tern starts next. Or `aca stop`,
/// done with the agent, reaps what's left: the terminal is still there, and this ends as a stop does, taking itself off
/// the record. Told apart by asking the terminal (a pty whose other end closed polls as hung up; its settings still read)
extern "C" fn on_hup(_: libc::c_int) {
    let mut p = libc::pollfd { fd: 1, events: libc::POLLOUT, revents: 0 };
    // SAFETY: poll, signal and raise are async-signal-safe
    unsafe {
        if libc::poll(&mut p, 1, 0) > 0 && p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            libc::raise(libc::SIGHUP);
            return;
        }
    }
    on_term(0);
}

/// The status the agent ends with when it was told to go (SIGTERM, as `aca stop` sends it): stopped, not failed
const TOLD_TO_GO: i32 = 128 + libc::SIGTERM;

/// What this runner exits with, given how its agent ended ([`TOLD_TO_GO`], or the runner itself was stopped: 0)
pub fn exit_status(agent: i32, stopped: bool) -> i32 {
    if stopped || agent == TOLD_TO_GO { 0 } else { agent }
}

/// Whether the session was stopped on purpose since a runner of it last ran: its state says `ended` and that runner took
/// itself off the record on its way out (`aca stop`, the agent's own exit). A runner hung up with its terminal leaves its
/// pid there, and the agent's own word that it ended (Claude's SessionEnd hook fires then too) doesn't count as a stop
pub fn stopped_since(status: &str, backend: Option<&BackendState>) -> bool {
    status == "ended" && backend.is_none_or(|b| b.kind != tern::KIND || b.runner_pid.is_none())
}

/// Runs session `id` in this Tern block; the agent's exit status (1 with a message when it can't). `vars` are the
/// `NAME=value` words after the id ([`tern::runner_env`]): taken into this process's environment first, as a block's
/// program starts with your login shell's and not its opener's. Only the names the backend sends are taken
pub fn run(id: &str, vars: &[String]) -> i32 {
    for (k, v) in vars.iter().filter_map(|w| w.split_once('=')) {
        if tern::RUNNER_VARS.contains(&k) {
            // SAFETY: nothing else runs in this process yet
            unsafe { std::env::set_var(k, v) };
        }
    }
    match go(id) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("aca tern-run: {e}");
            1
        }
    }
}

fn go(id: &str) -> Res<i32> {
    let token = std::env::var(TOKEN).ok().filter(|t| !t.is_empty());
    // Nothing this starts gets the token: not the agent, nor what aca starts beside it (trust-watch, hooks run from here)
    // SAFETY: read and removed before this process starts any thread
    unsafe { std::env::remove_var(TOKEN) };
    let block = std::env::var("TERN_PANE").ok().filter(|b| !b.is_empty());
    let block = block.ok_or_else(|| tr!("只能在 Tern 的终端中运行(没有 TERN_PANE)", "runs only in a Tern terminal (no TERN_PANE)"))?;
    // Everything started from here (the agent, its hooks, aca run by the agent) works with the sessions in Tern, on the
    // daemon this block is on: the one in our environment, else the one recorded when a runner of this session first ran
    let given = tern::server();
    let server = server_for(given.clone(), runtime::load(id).backend.filter(|b| b.kind == tern::KIND).and_then(|b| b.server));
    // SAFETY: as above, before this process starts any thread
    unsafe {
        std::env::set_var("ACA_BACKEND", tern::KIND);
        if given.is_none()
            && let Some(sv) = &server
        {
            std::env::set_var("TERN_DAEMON_SOCKET", sv);
        }
    }
    let store = Store::open()?;
    let s = store.get(id)?;
    let me = std::process::id();
    if let Some(kind) = crate::session::elsewhere(&s.id) {
        return Err(tr!("{} 已在 {kind} 中运行,没有在这里再启动一份", "{} already runs in {kind}; not started here as well", s.id));
    }
    // Stopped since this runner last reported itself, and nobody asked to start it: Tern brought back a tab that was
    // closed (see the module's notes). Nothing to run, and nothing to bring back next time
    let was = runtime::load(&s.id);
    if !tern::spawn_left(&s.id) && stopped_since(&was.status, was.backend.as_ref()) {
        if let Some(t) = &token {
            let mut out = stdout();
            let _ = out.write_all(resume_clear(t, me, paths::now()).as_bytes());
            std::mem::forget(out);
        }
        eprintln!("{}", tr!("{} 已停止,没有再启动(aca start {})", "{} was stopped; not started again (aca start {})", s.id, s.id));
        return Ok(0);
    }
    // Another runner of this session still running in another block, or the agent adopted there: don't start it twice
    let here = |b: &BackendState| b.kind == tern::KIND && b.pane == block && b.server == server;
    let other = |b: &BackendState| !here(b) && b.runner_pid.or(b.agent_pid).is_some_and(|p| p != me && tern::alive(p));
    let (before, _) = runtime::update(&s.id, |r| {
        if !r.backend.as_ref().is_some_and(other) {
            r.backend = Some(BackendState { kind: tern::KIND.into(), pane: block.clone(), runner_pid: Some(me), agent_pid: None, server: server.clone() });
        }
    });
    if let Some(b) = before.backend.filter(other) {
        return Err(tr!("{} 已在另一个格子 {} 中运行", "{} already runs in another block, {}", s.id, b.pane));
    }
    let words = tern::runner_words(&crate::agent::self_exe(), &tern::runner_env(), &s.id);
    let report = |out: &mut std::fs::File| {
        if let Some(t) = &token {
            let _ = out.write_all(resume_report(t, me, paths::now(), &words).as_bytes());
        }
    };
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_usr1 as *const () as usize;
        libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut());
        sa.sa_sigaction = on_term as *const () as usize;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        sa.sa_sigaction = on_hup as *const () as usize;
        libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut());
    }
    let mut out = stdout();
    report(&mut out);
    tern::again::note_waits(&s.id, me);
    let cfg = config::load();
    // The tool's word before the agent's titles, for Tern to show its icon on the tab (see [`tern::tag`])
    let agent = crate::agent::of(&cfg, &s).ok().map(|(a, _)| a);
    let word = agent.as_ref().and_then(|a| tern::tag::word(a.name()));
    let mut term = Term::open(Mode::Pass);
    if let Some(w) = word {
        let tagged = tern::tag::Tagged::new(w);
        let _ = out.write_all(&tagged.start());
        term = term.retouched(Box::new(Tags(tagged)));
    }
    // Paused for a change in between and nothing came in time: ends as stopped
    let mut let_go = false;
    let (status, last_gen) = loop {
        let (mut sp, started) = match tern::take_spawn(&s.id) {
            Some(sp) => (sp, None),
            None => {
                let (dir, l, started) = crate::session::relaunch(&store, &cfg, id)?;
                (Spawned { dir, env: l.env, argv: l.argv }, Some(started))
            }
        };
        let run_gen =
            runtime::SourceGen::from_pairs(sp.env.iter().map(|(k, v)| (k.as_str(), v.as_str()))).unwrap_or(runtime::SourceGen::Legacy);
        if let Some(a) = &agent {
            a.tern_argv(&mut sp.argv, &|k| std::env::var(k).ok());
        }
        let ran = term.run_with_start(command(&sp), &s.id, Some(&AGAIN), || {
            if let Some(started) = started {
                started();
            }
        });
        if AGAIN.swap(false, Ordering::Relaxed) && !STOP.load(Ordering::Relaxed) {
            let _ = out.write_all(RESET.as_bytes());
            // Paused for a change in between (another account): wait here for the next command, or end as stopped
            if !tern::again::wait_here(&s.id, &block, me) {
                let_go = true;
                break (ran, run_gen);
            }
            if let Some(w) = word {
                let _ = out.write_all(&tern::tag::osc(w));
            }
            report(&mut out);
            continue;
        }
        break (ran, run_gen);
    };
    drop(term);
    // Ended by the person (/exit, aca stop): nothing to bring back after a restart. Hung up with the terminal (Tern
    // stopping), this process is gone before it gets here: the record stays, and so does this pid on it
    if let Some(t) = &token {
        let _ = out.write_all(resume_clear(t, me, paths::now()).as_bytes());
    }
    std::mem::forget(out);
    tern::again::unnote_waits(&s.id, me);
    runtime::update(&s.id, |r| {
        if let Some(b) = r.backend.as_mut().filter(|b| b.runner_pid == Some(me)) {
            b.runner_pid = None;
        }
    });
    let status = match status {
        Ran::Exited(st) => st,
        // Ran without the relay: nothing recorded for it to end
        Ran::Direct(st) => return Ok(st),
        Ran::NoStart(e) => return Err(tr!("无法启动 agent:{e}", "couldn't start the agent: {e}")),
        Ran::Broken => return Err(tr!("无法把新的终端交给 agent", "couldn't hand the new terminal to the agent")),
    };
    // A session inside a sandbox has no hook to say it ended
    crate::hook::reported_gen(&s.id, last_gen, "exited", "", "");
    Ok(exit_status(status, STOP.load(Ordering::Relaxed) || let_go))
}

/// The agent's titles through the relay, with its tool's word before them
struct Tags(tern::tag::Tagged);

impl crate::relay::Retouch for Tags {
    fn pass(&mut self, out: Vec<u8>) -> Vec<u8> {
        self.0.pass(&out)
    }

    fn quiet(&mut self) -> Vec<u8> {
        self.0.quiet()
    }
}

fn stdout() -> std::fs::File {
    use std::os::fd::FromRawFd;
    unsafe { std::fs::File::from_raw_fd(1) }
}

/// The agent's command as prepared: its own environment on top of ours, never the resume token
fn command(sp: &Spawned) -> Command {
    let (prog, args) = sp.argv.split_first().map_or(("false", &[][..]), |(p, a)| (p.as_str(), a));
    let mut c = Command::new(prog);
    c.args(args).envs(sp.env.iter().map(|(k, v)| (k, v))).env_remove(TOKEN);
    if !sp.dir.is_empty() {
        c.current_dir(&sp.dir);
    }
    c
}

/// An OSC 7577 report: Tern may run `words` to bring this process (`pid`) back
pub fn resume_report(token: &str, pid: u32, now: u64, words: &[String]) -> String {
    let argv = words.iter().map(|a| crate::rex_run::base64(a.as_bytes())).collect::<Vec<_>>().join(",");
    crate::rex_run::signed(token, &format!("pid={pid}:time={now}:argv={argv}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "dummy-token-replace-me";

    #[test]
    fn our_report_names_the_whole_command_that_brings_it_back() {
        let words = tern::runner_words("/opt/aca", &["ACA_BACKEND=tern".into(), "ACA_HOME=/tmp/lab".into()], "ab12cd34");
        let r = resume_report(SECRET, 42, 1795543200, &words);
        // /opt/aca, tern-run, ab12cd34, ACA_BACKEND=tern, ACA_HOME=/tmp/lab
        let argv = "L29wdC9hY2E=,dGVybi1ydW4=,YWIxMmNkMzQ=,QUNBX0JBQ0tFTkQ9dGVybg==,QUNBX0hPTUU9L3RtcC9sYWI=";
        assert!(r.starts_with(&format!("\x1b]7577;pid=42:time=1795543200:argv={argv}:mac=")), "{r:?}");
        assert!(r.ends_with("\x1b\\"));
        assert!(!r.contains(SECRET));
    }

    #[test]
    fn only_a_runner_that_took_itself_off_the_record_was_stopped() {
        let on = |pid| BackendState { kind: tern::KIND.into(), pane: "7".into(), runner_pid: pid, agent_pid: None, server: None };
        // aca stop, /exit: the runner cleared its pid on the way out
        assert!(stopped_since("ended", Some(&on(None))));
        // The terminal went away under it (Tern stopped): Claude's SessionEnd says ended, the runner's pid is still there
        assert!(!stopped_since("ended", Some(&on(Some(41)))));
        // Never said it ended: to be started
        assert!(!stopped_since("idle", Some(&on(None))));
        assert!(!stopped_since("done", Some(&on(Some(41)))));
        // Stopped under another backend, or never run: nothing to bring back here
        let rex = BackendState { kind: "rex".into(), runner_pid: Some(41), ..on(None) };
        assert!(stopped_since("ended", Some(&rex)));
        assert!(stopped_since("ended", None));
    }

    #[test]
    fn stopped_ends_well_and_failed_keeps_its_status() {
        assert_eq!((exit_status(0, false), exit_status(143, false), exit_status(1, true)), (0, 0, 0));
        // Its own failure, or killed some other way: the block stays to read
        assert_eq!((exit_status(7, false), exit_status(137, false), exit_status(129, false)), (7, 137, 129));
    }

    #[test]
    fn the_agent_never_gets_the_token() {
        let c = command(&Spawned { dir: "/tmp".into(), env: vec![("A".into(), "1".into())], argv: vec!["/bin/echo".into(), "x".into()] });
        let envs: Vec<_> =
            c.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        assert!(envs.contains(&("A".into(), Some("1".into()))));
        assert!(envs.contains(&(TOKEN.into(), None)), "{envs:?}");
        assert_eq!(c.get_current_dir().unwrap().to_str(), Some("/tmp"));
    }
}
