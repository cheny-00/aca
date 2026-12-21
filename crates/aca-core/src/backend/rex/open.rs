//! Ordinary Rex terminals. Managed agents still use Backend::create_in and rex-run.
use super::{KIND, Spot, World, call, runner_env, try_world};
use crate::backend::{Open, Place, Program, session_id_var, unsupported};
use crate::paths::Res;
use crate::tr;

/// A registered ACA session holds a window ID, while a raw Rex session is a
/// group of windows. Only full live IDs are valid here, never a title or suffix.
fn parent<'a>(world: &'a World, id: &str) -> Res<&'a str> {
    world
        .sessions
        .iter()
        .find(|s| !id.is_empty() && (s.session_id == id || s.windows.iter().any(|w| w.window_id == id)))
        .map(|s| s.session_id.as_str())
        .ok_or_else(|| tr!("Rex 分组或标签页不存在 {id}", "no such Rex session or window {id}"))
}

fn ratio(share: &str) -> Res<u8> {
    share
        .strip_suffix('%')
        .unwrap_or(share)
        .parse::<u8>()
        .ok()
        .filter(|n| (1..100).contains(n))
        .ok_or_else(|| tr!("Rex 分屏比例应为 1 到 99", "Rex split percentage must be between 1 and 99"))
}

fn label(name: &str) -> Res<String> {
    if name.trim().is_empty() || name.starts_with('-') {
        return Err(tr!("名称不能为空或以 - 开头", "a name cannot be empty or start with -"));
    }
    Ok(name.to_owned())
}

fn args(o: &Open, world: &World) -> Res<(Vec<String>, String, String)> {
    let mut session = String::new();
    let mut window = String::new();
    let mut argv = match &o.place {
        Place::Session { name } => vec!["new".into(), label(name)?],
        Place::Window { session: id, name } => {
            session = parent(world, id)?.to_owned();
            let mut a = vec!["window".into(), "new".into(), "-s".into(), session.clone()];
            if let Some(n) = name {
                a.push(label(n)?);
            }
            a
        }
        Place::Split { beside, side, share, .. } => {
            let at = super::resident::exact(world, beside)?;
            session = at.session;
            window = at.window;
            let direction = if *side { "right" } else { "below" };
            let mut a = vec!["split".into(), "-s".into(), session.clone(), "-b".into(), at.block, format!("--split={direction}")];
            if let Some(p) = share {
                a.push(format!("--ratio={}", ratio(p)?));
            }
            a
        }
        Place::Popup { .. } => return Err(unsupported(KIND)),
    };
    if !session.is_empty() {
        // The host decides when to show the new block and on which client.
        argv.push("--focus=false".into());
    }
    argv.push("--json".into());
    if !o.dir.is_empty() {
        argv.extend(["-c".into(), o.dir.into()]);
    }
    for binding in runner_env() {
        argv.extend(["--env".into(), binding]);
    }
    for (k, v) in o.env {
        if k.is_empty() || k.contains('=') {
            return Err(tr!("无效的环境变量名", "invalid environment variable name"));
        }
        if matches!(k.as_str(), "REX_BLOCK" | "REX_SERVER" | "ACA_BACKEND" | "ACA_REX_RESIDENT") || (o.own.is_some() && session_id_var(k)) {
            continue;
        }
        argv.extend(["--env".into(), format!("{k}={v}")]);
    }
    match &o.run {
        Program::Shell => {}
        Program::Argv(cmd) => {
            if cmd.first().is_none_or(|c| c.is_empty()) {
                return Err(tr!("缺少程序名", "missing program name"));
            }
            argv.push("--".into());
            argv.extend_from_slice(cmd);
        }
        Program::Line(line) => argv.extend(["--".into(), "/bin/sh".into(), "-c".into(), line.to_string()]),
    }
    Ok((argv, session, window))
}

/// Creation replies differ: a new session nests its first window, and a split
/// reports only the anchor and the *new* block, not the existing window ID.
fn result(out: &str, session: String, window: String) -> Option<Spot> {
    let v: serde_json::Value = serde_json::from_str(out).ok()?;
    let (session, w) = if session.is_empty() { (v["session_id"].as_str()?.to_owned(), &v["initial_windows"][0]) } else { (session, &v) };
    let window = if window.is_empty() { w["window_id"].as_str()?.to_owned() } else { window };
    let block = w["block_ids"][0].as_str()?.to_owned();
    (session.starts_with("session:") && window.starts_with("window:") && block.starts_with("block:")).then_some(Spot {
        session,
        window,
        block,
    })
}

pub fn open_terminal(o: &Open) -> Res<Spot> {
    let world = match o.place {
        Place::Session { .. } | Place::Popup { .. } => World::default(),
        _ => try_world()?,
    };
    let (argv, session, window) = args(o, &world)?;
    let spot = result(&call(&argv)?, session, window)
        .ok_or_else(|| tr!("Rex 未返回新终端的 ID，请检查后再试", "Rex did not return terminal IDs, check before retrying"))?;
    if matches!(o.place, Place::Split { zoom: true, .. }) {
        // Zoom is cosmetic. Never repeat creation when zooming a live block fails.
        let _ = call(&["zoom", &spot.block, "--on"]);
    }
    Ok(spot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        Want,
        rex::{RexBlock, RexSession, RexWindow},
    };

    fn fixture() -> World {
        let tab = RexWindow {
            window_id: "window:t".into(),
            label: "editor".into(),
            blocks: vec![RexBlock { block_id: "block:b".into(), ..Default::default() }],
            ..Default::default()
        };
        World {
            sessions: vec![RexSession {
                session_id: "session:s".into(),
                label: "project".into(),
                windows: vec![tab],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn aca_window_handles_resolve_to_their_rex_session_by_id() {
        let world = fixture();
        assert_eq!(parent(&world, "window:t").unwrap(), "session:s");
        assert_eq!(parent(&world, "session:s").unwrap(), "session:s");
        for stale in ["", "window:gone", "editor", "project"] {
            assert!(parent(&world, stale).is_err());
        }
        let o = Open {
            place: Place::Window { session: "window:t", name: Some("Tests") },
            dir: "/src/a b",
            env: &[],
            run: Program::Shell,
            want: Want::Pane,
            own: Some("window:t"),
        };
        let (argv, session, _) = args(&o, &world).unwrap();
        assert_eq!(session, "session:s");
        assert_eq!(&argv[..9], ["window", "new", "-s", "session:s", "Tests", "--focus=false", "--json", "-c", "/src/a b"]);
    }

    #[test]
    fn a_split_uses_the_new_block_and_keeps_argv_and_account_separate_from_agent_identity() {
        let cmd = ["/bin/echo", "--json", "a b", "$(false)"].map(String::from);
        let env =
            [("ACA_SESSION_ID".into(), "agent".into()), ("CODEX_HOME".into(), "/tmp/a b".into()), ("ACA_REX_RESIDENT".into(), "1".into())];
        let o = Open {
            place: Place::Split { beside: "block:b", side: true, share: Some("40%"), zoom: false },
            dir: "",
            env: &env,
            run: Program::Argv(&cmd),
            want: Want::Pane,
            own: Some("window:t"),
        };
        let (argv, session, window) = args(&o, &fixture()).unwrap();
        assert!(argv.iter().any(|s| s == "--ratio=40"));
        assert!(argv.iter().any(|s| s == "CODEX_HOME=/tmp/a b"));
        assert!(!argv.iter().any(|s| s.starts_with("ACA_SESSION_ID=") || s.starts_with("ACA_REX_RESIDENT=")));
        assert!(argv.ends_with(&cmd));
        let reply = r#"{"anchor_id":"block:b","block_ids":["block:new"]}"#;
        let spot = result(reply, session, window).unwrap();
        assert_eq!(spot, Spot { session: "session:s".into(), window: "window:t".into(), block: "block:new".into() });
        for bad in ["0", "100%", "-1", "xx"] {
            assert!(ratio(bad).is_err());
        }
    }
}
