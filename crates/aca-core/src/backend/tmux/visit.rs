//! Going into a session: switching a terminal that's already in tmux, or attaching this one. Each way of going in keeps the
//! tmux commands it always sent (see [`Viewer`])

use std::collections::HashSet;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;

use super::{attach_via, cmd, run};
use crate::backend::{Going, Target, Unvisited, Viewer, Visit};
use crate::paths::Res;

pub(super) fn go(to: &Target, v: &Viewer) -> Res<Going> {
    let inside = std::env::var_os("TMUX").is_some();
    if v.stay {
        // Without a client it does nothing: a bare switch-client might switch another terminal
        if let Some(cl) = v.client {
            follow(cl, to.session, to.pane.unwrap_or_default());
        }
        return Ok(Going::Shown);
    }
    if v.exec {
        return Ok(Going::Foreground(Box::new(Attach { name: to.session.into(), trail: None, inside })));
    }
    if v.client.is_some() || inside {
        // Already in tmux: switch that client to it (no nested attach), landing on the pane when there is one
        let mut a = vec!["switch-client"];
        if let Some(c) = v.client {
            a.extend(["-c", c]);
        }
        a.extend(["-t", to.pane.unwrap_or(to.session)]);
        if v.quiet {
            cmd().args(&a).stdin(Stdio::inherit()).status().map_err(|e| e.to_string())?;
        } else {
            run(&a)?;
        }
        return Ok(Going::Shown);
    }
    let trail = v.trail.then(|| trail_to(to.session));
    Ok(Going::Foreground(Box::new(Attach { name: to.session.into(), trail, inside })))
}

/// Follow: take this client to that session's pane without the caller quitting — a popup belongs to the client and stays
/// when the session switches. Done in one tmux command (switch to the pane first, then the session)
fn follow(client: &str, session: &str, pane: &str) {
    let mut c = cmd();
    if !pane.is_empty() {
        c.args(["select-window", "-t", pane, ";", "select-pane", "-t", pane, ";"]);
    }
    let _ = c.args(["switch-client", "-c", client, "-t", session]).stdin(Stdio::inherit()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Attaching this terminal
struct Attach {
    name: String,
    /// Remembering the way back: only the list does
    trail: Option<Trail>,
    /// Run inside tmux (only `exec` gets here then: it switches instead of attaching)
    inside: bool,
}

/// The one just left (if still there), and the sessions this terminal has been in
struct Trail {
    back: Option<String>,
    been: Vec<String>,
}

impl Visit for Attach {
    fn run(&self) -> Result<String, Unvisited> {
        match &self.trail {
            Some(t) => go_in(&self.name, t.back.as_deref()).ok_or(Unvisited::Refused),
            // The client draws on the terminal it's given as stdin: it has to be this one, not the null `cmd` sets
            None => match cmd().args(["attach-session", "-t", &self.name]).stdin(Stdio::inherit()).status() {
                Ok(st) if st.success() => Ok(String::new()),
                Ok(_) => Err(Unvisited::Refused),
                Err(e) => Err(Unvisited::Failed(e.to_string())),
            },
        }
    }

    fn exec(&self) -> std::io::Error {
        let verb = if self.inside { "switch-client" } else { "attach-session" };
        cmd().args([verb, "-t", &self.name]).stdin(Stdio::inherit()).exec()
    }

    fn back(&self, left: &str) {
        if let Some(t) = &self.trail {
            remember(if left.is_empty() { &self.name } else { left }, &self.name, &t.been);
        }
    }
}

/// Every attach is a new tmux client, and tmux doesn't know where this terminal just was, so ^` / prefix L can't go back:
/// so the one just left is found first (here, while the list is still on screen), and going in passes through it
fn trail_to(name: &str) -> Trail {
    let (been, live) = thread::scope(|s| {
        let live = s.spawn(live_sessions);
        (been(), live.join().unwrap_or_default())
    });
    let back = been.iter().find(|s| *s != name && live.contains(*s)).filter(|_| live.contains(name)).cloned();
    Trail { back, been }
}

/// Attach; on detach returns which session it ended in (session id; it may have switched inside, e.g. a clicked notification;
/// empty if tmux didn't say or it's gone).
/// None = didn't get in.
/// If there's one just left, pass through it first (so ^` can go back once inside); passing through doesn't count as seen
/// (see `attach_via`). The first frame is drawn only after both commands finish, so the first one never shows.
/// stdout isn't printed to the terminal: on detach the tmux client prints "[detached (from session …)]" to stdout, landing on
/// the terminal's main screen, and after a few round trips a string of them shows once the interface exits; here it's read
/// to learn which session it ended in. The tmux server writes the picture to the terminal fd on stdin, unaffected; errors go
/// to stderr, kept as is
fn go_in(name: &str, back: Option<&str>) -> Option<String> {
    let run = |back: Option<&str>| {
        let mut c = cmd();
        match back {
            Some(b) => c.args(attach_via(b, name)),
            None => c.args(["attach-session", "-t", name]),
        };
        c.stdin(Stdio::inherit()).stdout(Stdio::piped()).stderr(Stdio::inherit()).output().ok()
    };
    let mut out = run(back);
    // The one just left vanished at this very moment: didn't connect (nothing printed), try again without it
    if back.is_some() && out.as_ref().is_none_or(|o| !o.status.success() && o.stdout.is_empty()) {
        out = run(None);
    }
    let o = out.filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&o.stdout);
    // tmux gives the session name (= title, changes); turn it into the session id
    let left = text.lines().find_map(|l| l.strip_prefix("[detached (from session ")?.strip_suffix(")]")).unwrap_or_default();
    Some((!left.is_empty()).then(|| session_id(left)).flatten().unwrap_or_default())
}

/// Session name → session id (`$3`)
fn session_id(name: &str) -> Option<String> {
    run(&["list-sessions", "-F", "#{session_id}\t#{session_name}"])
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.split_once('\t').filter(|x| x.1 == name).map(|x| x.0.to_string()))
}

/// Which tmux server option records the sessions (session ids) this terminal has been in (@aca_been_ttys000):
/// survives ^L restarts and quitting and reopening the interface; phone and desktop are different terminals, each with its
/// own. Not recorded if there's no tty
fn been_opt() -> Option<&'static str> {
    static OPT: OnceLock<Option<String>> = OnceLock::new();
    OPT.get_or_init(|| {
        let o = Command::new("tty").stdin(Stdio::inherit()).stderr(Stdio::null()).output().ok().filter(|o| o.status.success())?;
        let tty = String::from_utf8_lossy(&o.stdout).trim().trim_start_matches("/dev/").replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        (!tty.is_empty()).then(|| format!("@aca_been_{tty}"))
    })
    .as_deref()
}

/// Sessions this terminal has been in, newest first
fn been() -> Vec<String> {
    let Some(opt) = been_opt() else { return vec![] };
    run(&["show-options", "-gqv", opt])
        .unwrap_or_default()
        .trim_end_matches('\n')
        .split('\t')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Entered name, finally came out of left: both move to the front (left first), keep the latest 8
fn remember(left: &str, name: &str, been: &[String]) {
    let Some(opt) = been_opt() else { return };
    let v = been_after(left, name, been);
    let _ = cmd().args(["set-option", "-gq", opt, &v.join("\t")]).stdin(Stdio::inherit()).status();
}

fn been_after<'a>(left: &'a str, name: &'a str, been: &'a [String]) -> Vec<&'a str> {
    let mut v: Vec<&str> = vec![];
    for s in [left, name].into_iter().chain(been.iter().map(String::as_str)) {
        if !v.contains(&s) {
            v.push(s);
        }
    }
    v.truncate(8);
    v
}

/// Sessions now in tmux: both session ids and session names are in it (one command, no has-session one by one)
fn live_sessions() -> HashSet<String> {
    run(&["list-sessions", "-F", "#{session_id}\t#{session_name}"])
        .unwrap_or_default()
        .lines()
        .flat_map(|l| l.split('\t'))
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_left_last_comes_first_then_the_one_entered() {
        let been: Vec<String> = ["乙", "甲", "丙"].map(String::from).into();
        // Entered 甲, switched to 丁 inside, came out of 丁: 丁 newest, 甲 next, older ones move back, no duplicates
        assert_eq!(been_after("丁", "甲", &been), ["丁", "甲", "乙", "丙"]);
        // Came out of the same one it entered
        assert_eq!(been_after("丙", "丙", &been), ["丙", "乙", "甲"]);
        let many: Vec<String> = (0..10).map(|i| i.to_string()).collect();
        assert_eq!(been_after("x", "y", &many).len(), 8);
    }
}
