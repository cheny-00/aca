//! `aca rex-run <id>`: what runs in a session's Rex tab ([`crate::backend::rex`]), between Rex and the agent.
//!
//! - **Where it is**: on start it writes its block (`$REX_BLOCK`) and its own pid into `Run.backend`; the backend takes a
//!   pane's pid and liveness from that pid.
//! - **The agent's state**: the agent runs behind the relay in [`Mode::Pass`]: the program status query and reports go on to
//!   Rex untouched, and are recorded for aca on the side (see [`crate::relay`]).
//! - **Coming back after Rex restarts**: it reports itself over the program resume protocol (OSC 7577,
//!   <https://www.superlogical.com/rex/docs/build/program-resume>) as `aca rex-run <id>`, and keeps the token to itself (out
//!   of its own environment as soon as it's read), so the agent can't report a command of its own in its place. Brought back, it finds no command
//!   left for it and starts the agent as `aca start` would, resuming the conversation, under the session's own account.
//! - **What it runs**: the command [`crate::backend::Backend::create`] left for it, else the one worked out afresh
//!   ([`crate::session::relaunch`]).
//! - **Starting the agent again in place** (SIGUSR1): the agent is hung up; once it's gone the terminal is set back (its
//!   program status records cleared, the modes a full-screen program turns on turned off), and the agent starts again. With
//!   a hold file beside the signal it waits for the next command first (switching accounts in place, see
//!   [`crate::backend::rex::again`]).

use std::io::Write;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::backend::rex::{self, Spawned};
use crate::config;
use crate::paths::{self, Res};
use crate::relay::{Mode, Ran, Term};
use crate::runtime::{self, BackendState};
use crate::store::Store;
use crate::tr;

/// The environment variable with the program resume protocol's token
pub const TOKEN: &str = "OSC7577_TOKEN";

/// Raised by SIGUSR1: start the agent again in place
static AGAIN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_usr1(_: libc::c_int) {
    AGAIN.store(true, Ordering::Relaxed);
}

/// What sets the terminal back between two agents: its program status records cleared (Rex would otherwise keep showing the
/// last one's "working" — they're tied to the terminal's first process, which is this one), and the modes a full-screen
/// program turns on turned off: the alternate screen, mouse reporting, focus events, bracketed paste, the kitty keyboard
/// protocol, modifyOtherKeys; then a soft reset (DECSTR: cursor, SGR, margins, keypad). Not a full reset: the screen and
/// scrollback stay. Leaving the alternate screen restores the cursor saved on entering it, which when the agent never entered
/// it is the top left corner (the next agent would draw over the screen from there): the cursor is saved just before and
/// restored just after, which leaves it where it is in either case (checked in Rex 1.0.1)
pub const RESET: &str = concat!(
    "\x1b]7501;state=clear\x1b\\",
    "\x1b7\x1b[?1049l\x1b8",
    "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1015l",
    "\x1b[?1004l",
    "\x1b[?2004l",
    "\x1b[<99u",
    "\x1b[>4m",
    "\x1b[!p",
    "\x1b[?25h",
    "\r\n",
);

/// Runs session `id` in this Rex terminal; the agent's exit status (1 with a message when it can't)
pub fn run(id: &str) -> i32 {
    match go(id) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("aca rex-run: {e}");
            1
        }
    }
}

fn go(id: &str) -> Res<i32> {
    let token = std::env::var(TOKEN).ok().filter(|t| !t.is_empty());
    // Nothing this starts gets the token: not the agent, nor what aca starts beside it (trust-watch, hooks run from here)
    // SAFETY: read and removed before this process starts any thread
    unsafe { std::env::remove_var(TOKEN) };
    let block = std::env::var("REX_BLOCK").ok().filter(|b| !b.is_empty());
    let block = block.ok_or_else(|| tr!("只能在 Rex 的终端中运行(没有 REX_BLOCK)", "runs only in a Rex terminal (no REX_BLOCK)"))?;
    // The server this tab is on: the one in our environment (Rex's own, or what the tab was opened with), else the one recorded
    // when a runner of this session first ran: a tab Rex brings back after a restart of a server with its own --listen has
    // none. Put back for everything started from here (the agent, its hooks, trust-watch, aca run by the agent)
    let given = std::env::var("REX_SERVER").ok().filter(|v| !v.is_empty());
    let server = server_for(given.clone(), runtime::load(id).backend.and_then(|b| b.server));
    if given.is_none()
        && let Some(sv) = &server
    {
        // SAFETY: as above, before this process starts any thread
        unsafe { std::env::set_var("REX_SERVER", sv) };
    }
    let store = Store::open()?;
    let s = store.get(id)?;
    let me = std::process::id();
    // Another runner of this session still running elsewhere: don't start it twice
    let (before, _) = runtime::update(&s.id, |r| {
        let other = r.backend.as_ref().is_some_and(|b| b.pane != block && b.runner_pid.is_some_and(|p| p != me && rex::alive(p)));
        if !other {
            r.backend = Some(BackendState { kind: rex::KIND.into(), pane: block.clone(), runner_pid: Some(me), agent_pid: None, server: server.clone() });
        }
    });
    if let Some(b) = before.backend.filter(|b| b.pane != block && b.runner_pid.is_some_and(|p| p != me && rex::alive(p))) {
        return Err(tr!("{} 已在 Rex 的另一个格子 {} 中运行", "{} already runs in another Rex block, {}", s.id, b.pane));
    }
    let report = |out: &mut std::fs::File| {
        if let Some(t) = &token {
            let _ = out.write_all(resume_report(t, me, paths::now(), &argv0(), &s.id).as_bytes());
        }
    };
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_usr1 as *const () as usize;
        libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut());
    }
    let mut out = stdout();
    report(&mut out);
    let term = Term::open(Mode::Pass).retouched(Box::new(lettered(&s, &mut out)));
    let cfg = config::load();
    let (status, last_gen) = loop {
        let (sp, started) = match rex::take_spawn(&s.id) {
            Some(sp) => (sp, None),
            None => {
                let (dir, l, started) = crate::session::relaunch(&store, &cfg, id)?;
                (Spawned { dir, env: l.env, argv: l.argv }, Some(started))
            }
        };
        let run_gen =
            runtime::SourceGen::from_pairs(sp.env.iter().map(|(k, v)| (k.as_str(), v.as_str()))).unwrap_or(runtime::SourceGen::Legacy);
        let ran = term.run_with_start(command(&sp), &s.id, Some(&AGAIN), || {
            if let Some(started) = started {
                started();
            }
        });
        if AGAIN.swap(false, Ordering::Relaxed) {
            let _ = out.write_all(RESET.as_bytes());
            // Paused for a change in between (another account): wait here for the next command, or end as stopped
            if !rex::again::wait_here(&s.id, &block, me) {
                break (ran, run_gen);
            }
            report(&mut out);
            continue;
        }
        break (ran, run_gen);
    };
    drop(term);
    // Ended by the person (/exit, aca stop): nothing to bring back after a restart. Hung up with the terminal (Rex stopping),
    // this process is gone before it gets here and the record stays
    if let Some(t) = &token {
        let _ = out.write_all(resume_clear(t, me, paths::now()).as_bytes());
    }
    std::mem::forget(out);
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
    Ok(status)
}

/// The tab's title with the session's letter for jumping to it before it ([`rex::keys`]): the session's title to start with
/// (written now if it has its letter already), then each title the agent sets. A new tab's letter is settled against Rex
/// beside the agent starting, and shows as soon as it's there
fn lettered(s: &crate::store::Session, out: &mut std::fs::File) -> Lettered {
    let mut titles = rex::keys::Titles::new({
        let mut kept = rex::keys::Watch::new(&s.id);
        move || kept.key()
    });
    let _ = out.write_all(&titles.start(&crate::status::title(s, &runtime::load(&s.id))));
    let id = s.id.clone();
    std::thread::spawn(move || rex::keys::take(&id));
    Lettered(titles)
}

/// The tab's titles through the relay (see [`lettered`])
struct Lettered(rex::keys::Titles);

impl crate::relay::Retouch for Lettered {
    fn pass(&mut self, out: Vec<u8>) -> Vec<u8> {
        self.0.pass(&out)
    }

    fn quiet(&mut self) -> Vec<u8> {
        self.0.quiet()
    }
}

/// Which Rex server the runner is on: the one its environment names, else the one recorded for the session
pub fn server_for(given: Option<String>, recorded: Option<String>) -> Option<String> {
    given.filter(|v| !v.is_empty()).or(recorded.filter(|v| !v.is_empty()))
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

/// How the resume command names aca: plain `aca` when that's this program on PATH (an installed aca), else this program's
/// full path (a build run from elsewhere; a trust rule names that path)
fn argv0() -> String {
    let me = crate::agent::self_exe();
    let same = crate::agent::which("aca").is_some_and(|found| paths::real(&found) == paths::real(&me));
    if same { "aca".into() } else { me }
}

/// An OSC 7577 report: Rex may run `<argv0> rex-run <id>` to bring this process (`pid`) back
pub fn resume_report(token: &str, pid: u32, now: u64, argv0: &str, id: &str) -> String {
    let argv = [argv0, "rex-run", id].map(|a| base64(a.as_bytes())).join(",");
    signed(token, &format!("pid={pid}:time={now}:argv={argv}"))
}

/// An OSC 7577 report that nothing is to be brought back for `pid`
pub fn resume_clear(token: &str, pid: u32, now: u64) -> String {
    signed(token, &format!("pid={pid}:time={now}:clear=1"))
}

/// The report with its `mac`: SHA-256 of the body, `:` and the token
pub(crate) fn signed(token: &str, body: &str) -> String {
    let mac: String = sha256(format!("{body}:{token}").as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

/// Standard base64, padded
pub(crate) fn base64(data: &[u8]) -> String {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// SHA-256 (FIPS 180-4)
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be,
        0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa,
        0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85,
        0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3,
        0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f,
        0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            (hh, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";

    #[test]
    fn reports_match_the_examples_in_the_protocol() {
        // The examples on the protocol page carry their real mac for this token
        let body = "pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt";
        assert_eq!(
            signed(TOKEN, body),
            format!("\x1b]7577;{body}:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\")
        );
        assert!(
            resume_clear(TOKEN, 74877, 1795543200).ends_with(":mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\")
        );
        // resume-wrap ssh devbox, pid 90412: the arguments are encoded the same way
        let argv = ["resume-wrap", "ssh", "devbox"].map(|a| base64(a.as_bytes())).join(",");
        assert_eq!(argv, "cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94");
        assert!(
            signed(TOKEN, &format!("pid=90412:time=1795543200:argv={argv}"))
                .ends_with(":mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\")
        );
    }

    #[test]
    fn our_report_names_aca_rex_run_and_the_session() {
        let r = resume_report(TOKEN, 42, 1795543200, "aca", "ab12cd34");
        assert!(r.starts_with("\x1b]7577;pid=42:time=1795543200:argv=YWNh,cmV4LXJ1bg==,YWIxMmNkMzQ=:mac="), "{r:?}");
        assert!(!r.contains(TOKEN));
    }

    #[test]
    fn sha256_and_base64_known_answers() {
        let hex = |d: &[u8]| sha256(d).iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        // Two blocks
        assert_eq!(
            hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!((base64(b""), base64(b"f"), base64(b"fo"), base64(b"foo")), ("".into(), "Zg==".into(), "Zm8=".into(), "Zm9v".into()));
    }

    #[test]
    fn a_tab_brought_back_without_its_server_gets_the_recorded_one() {
        let lab = || Some("unix:///lab/rex.sock".to_string());
        let other = || Some("unix:///other.sock".to_string());
        // Brought back by a server with its own --listen: nothing in the environment, the recorded one
        assert_eq!(server_for(None, lab()), lab());
        assert_eq!(server_for(Some(String::new()), lab()), lab());
        // Rex (or the tab's opener) named one: that one, and it's what gets recorded
        assert_eq!(server_for(other(), lab()), other());
        assert_eq!(server_for(lab(), None), lab());
        // Neither: rex's default, as before
        assert_eq!(server_for(None, None), None);
        assert_eq!(server_for(None, Some(String::new())), None);
    }

    #[test]
    fn the_agent_never_gets_the_token() {
        let c = command(&Spawned { dir: "/tmp".into(), env: vec![("A".into(), "1".into())], argv: vec!["/bin/echo".into(), "x".into()] });
        let envs: Vec<_> =
            c.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        assert!(envs.contains(&("A".into(), Some("1".into()))));
        assert!(envs.contains(&(super::TOKEN.into(), None)), "{envs:?}");
        assert_eq!(c.get_current_dir().unwrap().to_str(), Some("/tmp"));
    }
}
