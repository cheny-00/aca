//! Opening a pane for someone: a popup over their screen, a split beside a pane, a new window in a session

use std::process::Stdio;

use super::{arg, cmd, run};
use crate::backend::{Open, Opened, Place, Program, Size, Want};
use crate::paths::Res;
use crate::tr;

pub(super) fn open(o: &Open) -> Res<Opened> {
    let popup = matches!(o.place, Place::Popup { .. });
    let mut args: Vec<String> = match &o.place {
        Place::Session { .. } => return Err(crate::backend::unsupported("tmux")),
        Place::Popup { client, title, size } => {
            let mut a = vec!["display-popup".to_string(), "-E".into()];
            if let Some(t) = title {
                a.extend(["-T".into(), format!(" {t} ")]);
            }
            a.extend(size_args(size));
            if let Some(c) = client {
                a.extend(["-c".into(), c.to_string()]);
            }
            a
        }
        Place::Split { beside, side, share, zoom } => {
            let mut a = vec!["split-window".to_string(), if *side { "-h" } else { "-v" }.into()];
            if let Some(l) = share {
                a.extend(["-l".into(), l.to_string()]);
            }
            a.extend(["-t".into(), beside.to_string()]);
            if *zoom {
                // When the program exits the pane closes and the zoom goes with it
                a.push("-Z".into());
            }
            a
        }
        Place::Window { session, name } => {
            let mut a = vec!["new-window".to_string()];
            if let Some(n) = name {
                a.extend(["-n".into(), n.to_string()]);
            }
            a.extend(["-t".into(), format!("{session}:")]);
            a
        }
    };
    if o.want == Want::Pane {
        args.extend(["-P", "-F", "#{pane_id}"].map(String::from));
    }
    if !o.dir.is_empty() {
        // A popup's start directory is -d, a pane's -c
        args.extend([if popup { "-d" } else { "-c" }.to_string(), o.dir.to_string()]);
    }
    for (k, v) in o.env {
        args.extend(["-e".into(), format!("{k}={v}")]);
    }
    match (&o.run, o.own) {
        (Program::Argv(argv), None) => args.extend(argv.iter().map(|a| arg(a))),
        (Program::Line(line), None) => args.push(line.to_string()),
        (Program::Shell, None) => {}
        // Sessions made earlier still have their session id in the tmux environment (ACA_SESSION_ID, CLAUDE_SESSION_ID…), which
        // the new pane would inherit; the new pane is your own shell, not this session's agent (an `aca new` in it shouldn't hang
        // as its child, remote task results shouldn't be sent to it) → those are removed
        (program, Some(session)) => {
            let strip = strip_env(&run(&["show-environment", "-t", session]).unwrap_or_default());
            match program {
                Program::Line(line) => args.push(format!("exec env{strip} {line}")),
                Program::Shell if !strip.is_empty() => args.push(format!("exec env{strip} \"${{SHELL:-/bin/sh}}\" -l")),
                Program::Shell => {}
                Program::Argv(_) => return Err(tr!("自己的 shell 只能写成一行命令", "a shell of your own takes one command line")),
            }
        }
    }
    match o.want {
        Want::Code => {
            let st = cmd().args(&args).stdin(Stdio::inherit()).status().map_err(|err| tr!("无法启动 tmux:{err}", "can't run tmux: {err}"))?;
            Ok(Opened::Code(st.code().unwrap_or(1)))
        }
        Want::Pane => {
            let out = run(&args)?;
            let id = out.trim().to_string();
            if id.starts_with('%') { Ok(Opened::Pane(id)) } else { Err(id) }
        }
        Want::Done => run(&args).map(|_| Opened::Done),
    }
}

fn size_args(size: &Size) -> Vec<String> {
    let v: Vec<String> = match size {
        Size::Full => ["-B", "-w", "100%", "-h", "100%"].map(String::from).into(),
        Size::Right(cols) => vec!["-x".into(), "R".into(), "-y".into(), "0".into(), "-w".into(), cols.to_string(), "-h".into(), "100%".into()],
        Size::Of(w, h) => vec!["-w".into(), w.to_string(), "-h".into(), h.to_string()],
    };
    v
}

/// Each vendor's session id (ACA_SESSION_ID, CLAUDE_SESSION_ID, the old AGENTDECK_*): not carried into a newly opened shell
pub fn session_id_var(k: &str) -> bool {
    k.starts_with("AGENTDECK_") || k.ends_with("_SESSION_ID")
}

/// What to drop from show-environment: each vendor's session id. Joined as ` -u A -u B`
fn strip_env(env: &str) -> String {
    env.lines()
        .filter_map(|l| l.split_once('=').map(|(k, _)| k))
        .filter(|k| session_id_var(k))
        .filter(|k| k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .map(|k| format!(" -u {k}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_split_drops_the_session_ids_but_keeps_the_account() {
        let env = "ACA_SESSION_ID=ab12\nACA_TOOL=claude\nAGENTDECK_INSTANCE_ID=abc\nCLAUDE_CONFIG_DIR=/h/.ct\nCLAUDE_SESSION_ID=1-2\n-SSH_AGENT_PID\nDISPLAY=:0\n";
        assert_eq!(strip_env(env), " -u ACA_SESSION_ID -u AGENTDECK_INSTANCE_ID -u CLAUDE_SESSION_ID");
        assert_eq!(strip_env("DISPLAY=:0\n"), "");
        assert_eq!(strip_env("AGENTDECK_X;rm=1\n"), ""); // odd names aren't spliced into the command
    }
}
