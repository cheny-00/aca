//! Going into a session: switching a terminal that's already in tmux, or attaching this one. Each way of going in keeps the
//! tmux commands it always sent (see [`Viewer`])

use std::collections::HashSet;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;

use super::{attach_via, cmd, run, try_clients, try_pane, try_panes, try_server};
use crate::backend::route::{Location, Owner, Probe, SessionRef, Ticket, Viewport, locate};
use crate::backend::{Client, Going, Kind, Pane, Target, Unvisited, Viewer, Visit};
use crate::paths::Res;
use crate::runtime::{self, Run};
use crate::{t, tr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GoPlan<'a> {
    Switch(Option<&'a str>),
    Foreground,
}

fn plan_go<'a>(v: &Viewer<'a>, tmux_env: Option<&str>, server: Option<&str>) -> Res<GoPlan<'a>> {
    if v.stay {
        // Without a target client, never fall back to a bare switch-client that could move another terminal.
        let Some(cl) = v.client else {
            return Err(t!("未指定目标客户端", "no target client specified").into());
        };
        return Ok(GoPlan::Switch(Some(cl)));
    }
    if v.client.is_some() {
        return Ok(GoPlan::Switch(v.client));
    }
    if same_server(tmux_env, server) {
        return Ok(GoPlan::Switch(None));
    }
    Ok(GoPlan::Foreground)
}

pub(super) fn go(to: &Target, v: &Viewer) -> Res<Going> {
    let tmux_env = if v.stay || v.client.is_some() { None } else { std::env::var("TMUX").ok() };
    let server = if tmux_env_pid(tmux_env.as_deref()).is_some() { try_server().ok() } else { None };
    match plan_go(v, tmux_env.as_deref(), server.as_deref())? {
        GoPlan::Switch(client) => switch_client(client, to),
        GoPlan::Foreground => {
            if v.exec {
                return Ok(Going::Foreground(Box::new(Attach { name: to.session.into(), trail: None })));
            }
            let trail = v.trail.then(|| trail_to(to.session));
            Ok(Going::Foreground(Box::new(Attach { name: to.session.into(), trail })))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Origin {
    session: String,
    pane: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerifiedTarget {
    sid: String,
    pane: String,
    id: String,
    agent: bool,
    dead: bool,
    server: String,
}

impl VerifiedTarget {
    fn location(&self) -> Res<Location<'_>> {
        let key = if self.id.is_empty() { self.sid.as_str() } else { self.id.as_str() };
        let session = SessionRef::parse(key).ok_or_else(|| tr!("目标会话标识无效:{key}", "invalid target session identity: {key}"))?;
        Ok(Location { session, kind: Kind::Tmux, server: Some(&self.server), pane: &self.pane })
    }
}

struct Observed<'a> {
    server: &'a str,
    clients: &'a [Client],
    panes: &'a [Pane],
}

/// Resolve the requesting terminal before its pane changes, using the same rules for switching and read receipts.
pub fn switch_origin(client: Option<&str>) -> Res<(String, Client)> {
    let server = try_server()?;
    let clients = try_clients()?;
    let current = match client {
        Some(name) => resolve_explicit_client(&clients, name)?,
        None => {
            let tmux_env = std::env::var("TMUX").ok();
            let tmux_pane = std::env::var("TMUX_PANE").ok();
            resolve_implicit_client(&clients, &server, tmux_env.as_deref(), tmux_pane.as_deref())?
        }
    };
    Ok((server, current.clone()))
}

/// Verify the requested client and target on both sides of the switch.
fn switch_client(client: Option<&str>, to: &Target) -> Res<Going> {
    let (server, current) = switch_origin(client)?;
    let client_name = current.name;
    let origin = Origin { session: current.session, pane: current.pane };

    let panes = try_panes()?;
    let want_pane = to.pane.filter(|p| !p.is_empty());
    let active_pane = match want_pane {
        Some(_) => None,
        None => {
            if to.session.trim().is_empty() {
                return Err(t!("未指定目标会话", "no target session specified").into());
            }
            Some(try_pane(&session_target(to.session))?)
        }
    };
    let expected = resolve_target(to.session, want_pane, active_pane.as_ref(), &server, &panes, runtime::try_load)?;

    let mut view = Viewport::new(&client_name);
    let ticket = view.request(expected.location()?);
    let switch_to = if want_pane.is_some() { expected.pane.as_str() } else { expected.sid.as_str() };
    let switched = (|| -> Res<()> {
        run(&["switch-client", "-c", &client_name, "-t", switch_to]).map_err(|err| {
            if err.is_empty() { tr!("切换客户端 {client_name} 失败", "failed to switch client {client_name}") } else { err }
        })?;
        let (server_after, clients_after, panes_after) = (try_server()?, try_clients()?, try_panes()?);
        let after = Observed { server: &server_after, clients: &clients_after, panes: &panes_after };
        verify_arrival(&mut view, &ticket, &client_name, &expected, &after, runtime::try_load)
    })();
    if let Err(err) = switched {
        view.cancel(&ticket);
        restore_if_still_on_target(&client_name, &origin, &expected);
        return Err(err);
    }

    Ok(Going::Shown)
}

fn resolve_explicit_client<'a>(clients: &'a [Client], name: &str) -> Res<&'a Client> {
    if name.trim().is_empty() {
        return Err(t!("目标客户端为空", "target client is empty").into());
    }
    let matches: Vec<&Client> = clients.iter().filter(|c| c.name == name).collect();
    match matches.as_slice() {
        [] => Err(tr!("找不到 tmux 客户端 {name}", "tmux client {name} not found")),
        [c] if c.control => Err(tr!("客户端 {name} 是控制客户端,无法切换", "client {name} is a control client and can't be switched")),
        [c] => Ok(*c),
        _ => Err(tr!("tmux 客户端 {name} 不唯一", "tmux client {name} is ambiguous")),
    }
}

pub(super) fn tmux_env_pid(tmux_env: Option<&str>) -> Option<&str> {
    let raw = tmux_env?.trim();
    let (_, rest) = raw.split_once(',')?;
    let pid = rest.split(',').next()?.trim();
    (!pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit())).then_some(pid)
}

pub(super) fn same_server(tmux_env: Option<&str>, server: Option<&str>) -> bool {
    let Some(env_pid) = tmux_env_pid(tmux_env) else {
        return false;
    };
    let Some(server_pid) = server.and_then(|s| s.split(':').next()).filter(|p| !p.is_empty()) else {
        return false;
    };
    env_pid == server_pid
}

fn resolve_implicit_client<'a>(clients: &'a [Client], server: &str, tmux_env: Option<&str>, tmux_pane: Option<&str>) -> Res<&'a Client> {
    if !same_server(tmux_env, Some(server)) {
        return Err(
            t!("当前终端不在该 tmux 服务内,请用 --client 指定客户端", "this terminal isn't on this tmux server; specify --client").into()
        );
    }
    let Some(pane) = tmux_pane.map(str::trim).filter(|p| !p.is_empty()) else {
        return Err(t!("无法确定当前 tmux 客户端,请用 --client 指定", "can't identify the current tmux client; specify --client").into());
    };
    let matches: Vec<&Client> = clients.iter().filter(|c| !c.control && c.pane == pane).collect();
    match matches.as_slice() {
        [c] => Ok(*c),
        [] => Err(tr!(
            "当前窗格 {pane} 没有附着的客户端,拒绝切换其他终端",
            "no tmux client is viewing pane {pane}; refusing to switch another client"
        )),
        _ => Err(tr!("当前窗格 {pane} 有多个客户端,请用 --client 指定", "multiple tmux clients view pane {pane}; specify --client")),
    }
}

fn session_target(session: &str) -> String {
    if session.starts_with('$') || session.starts_with('=') { format!("{session}:") } else { format!("={session}:") }
}

fn session_matches(pane: &Pane, session: &str) -> bool {
    if session.is_empty() {
        return true;
    }
    let exact = session.strip_prefix('=').unwrap_or(session);
    pane.sid == session || pane.session == exact
}

fn owner_conflict(id: &str) -> String {
    tr!(
        "无法确认 {id} 的唯一 tmux 归属(可能存在重复窗格、服务不符或状态记录冲突),已拒绝切换",
        "can't verify unique tmux ownership for {id} (duplicate panes, server mismatch, or conflicting state); switch refused"
    )
}

fn verify_owner(pane: &Pane, server: &str, panes: &[Pane], load_run: &impl Fn(&str) -> Res<Run>) -> Res<()> {
    if pane.id.is_empty() {
        return Ok(());
    }
    let session = SessionRef::parse(&pane.id).ok_or_else(|| tr!("会话 id 无效:{}", "invalid session id: {}", pane.id))?;
    let run = load_run(&pane.id)?;
    let probe_server = match run.backend.as_ref() {
        Some(b) if b.kind == Kind::Tmux.as_str() && b.server.is_none() => None,
        _ => Some(server),
    };
    let probe = Probe { host: session.host, kind: Kind::Tmux.as_str(), server: probe_server, panes: Some(panes) };
    let owner = locate(session, run.backend.as_ref(), &[probe]);
    let ok = match (pane.agent, pane.dead, owner) {
        (true, false, Owner::Live(loc)) => loc.kind == Kind::Tmux && loc.pane == pane.pane,
        (true, true, Owner::Stopped) => panes.iter().filter(|p| p.id == pane.id && p.agent).count() == 1,
        (false, _, Owner::Live(_) | Owner::Stopped) => true,
        _ => false,
    };
    if ok { Ok(()) } else { Err(owner_conflict(&pane.id)) }
}

fn resolve_target(
    to_session: &str,
    want_pane: Option<&str>,
    active_pane: Option<&Pane>,
    server: &str,
    panes: &[Pane],
    load_run: impl Fn(&str) -> Res<Run>,
) -> Res<VerifiedTarget> {
    let pane_id = match (want_pane, active_pane) {
        (Some(p), _) => p,
        (None, Some(active)) => active.pane.as_str(),
        (None, None) => return Err(t!("无法确定目标窗格", "can't determine target pane").into()),
    };
    let matches: Vec<&Pane> = panes.iter().filter(|p| p.pane == pane_id).collect();
    let pane = match matches.as_slice() {
        [p] => *p,
        [] => return Err(tr!("目标窗格 {pane_id} 不存在", "target pane {pane_id} not found")),
        _ => return Err(tr!("目标窗格 {pane_id} 归属冲突", "target pane {pane_id} is ambiguous")),
    };
    if !session_matches(pane, to_session) {
        return Err(tr!("目标窗格 {pane_id} 不属于会话 {to_session}", "target pane {pane_id} does not belong to session {to_session}"));
    }
    if let Some(active) = active_pane
        && (pane.sid != active.sid || pane.id != active.id || pane.agent != active.agent || pane.dead != active.dead)
    {
        return Err(tr!("目标窗格 {pane_id} 状态不一致", "target pane {pane_id} changed during probe"));
    }
    verify_owner(pane, server, panes, &load_run)?;
    Ok(VerifiedTarget {
        sid: pane.sid.clone(),
        pane: pane.pane.clone(),
        id: pane.id.clone(),
        agent: pane.agent,
        dead: pane.dead,
        server: server.to_string(),
    })
}

fn verify_arrival(
    view: &mut Viewport,
    ticket: &Ticket,
    client_name: &str,
    expected: &VerifiedTarget,
    after: &Observed<'_>,
    load_run: impl Fn(&str) -> Res<Run>,
) -> Res<()> {
    if after.server != expected.server {
        return Err(t!("tmux 服务在切换过程中发生变化", "tmux server changed during switch").into());
    }
    let client = resolve_explicit_client(after.clients, client_name)?;
    if client.session != expected.sid || client.pane != expected.pane {
        return Err(tr!(
            "客户端 {client_name} 未切换到目标窗格 {} (当前在 {} {})",
            "client {client_name} did not arrive at target pane {} (still at {} {})",
            expected.pane,
            client.session,
            client.pane
        ));
    }
    let observed = resolve_target(&expected.sid, Some(&expected.pane), None, after.server, after.panes, load_run)?;
    if observed != *expected {
        return Err(tr!("目标窗格 {} 在切换过程中归属发生变化", "target pane {} changed ownership during switch", expected.pane));
    }
    let loc = observed.location()?;
    if !view.confirm(ticket, loc) {
        return Err(tr!("客户端 {client_name} 到达确认失败", "failed to confirm arrival for client {client_name}"));
    }
    Ok(())
}

fn restore_target<'a>(origin: &'a Origin, panes: &[Pane]) -> Option<&'a str> {
    if panes.iter().any(|p| p.pane == origin.pane && p.sid == origin.session) {
        Some(origin.pane.as_str())
    } else if panes.iter().any(|p| p.sid == origin.session) {
        Some(origin.session.as_str())
    } else {
        None
    }
}

/// Returns a restore target only when the same server and designated client are still on the failed target `expected`.
///
/// If the client already moved elsewhere (e.g., a newer manual switch to C), stayed at `origin`, or cannot be verified on
/// the same server, returns `None` so focus is never stolen back.
fn compensation_target<'a>(origin: &'a Origin, expected: &VerifiedTarget, client: &str, now: &Observed<'_>) -> Option<&'a str> {
    if (origin.session == expected.sid && origin.pane == expected.pane) || now.server != expected.server {
        return None;
    }
    let cur = resolve_explicit_client(now.clients, client).ok()?;
    if cur.session != expected.sid || cur.pane != expected.pane {
        return None;
    }
    restore_target(origin, now.panes)
}

/// Re-reads tmux state and restores `client` to `origin` only if it is still on the failed target `expected`.
fn restore_if_still_on_target(client: &str, origin: &Origin, expected: &VerifiedTarget) {
    if origin.session == expected.sid && origin.pane == expected.pane {
        return;
    }
    let Ok(server) = try_server() else { return };
    if server != expected.server {
        return;
    }
    let Ok(clients) = try_clients() else { return };
    let Ok(cur) = resolve_explicit_client(&clients, client) else { return };
    if cur.session != expected.sid || cur.pane != expected.pane {
        return;
    }
    let Ok(panes) = try_panes() else { return };
    let now = Observed { server: &server, clients: &clients, panes: &panes };
    if let Some(target) = compensation_target(origin, expected, client, &now) {
        let _ = run(&["switch-client", "-c", client, "-t", target]);
    }
}

/// Attaching this terminal
struct Attach {
    name: String,
    /// Remembering the way back: only the list does
    trail: Option<Trail>,
}

/// The one just left (if still there), and the sessions this terminal has been in
struct Trail {
    back: Option<String>,
    been: Vec<String>,
}

/// Builds a tmux attach command that can attach across distinct tmux servers without nested-session refusal.
fn attach_cmd() -> Command {
    let mut c = cmd();
    c.env_remove("TMUX").env_remove("TMUX_PANE");
    c
}

impl Visit for Attach {
    fn run(&self) -> Result<String, Unvisited> {
        match &self.trail {
            Some(t) => go_in(&self.name, t.back.as_deref()).ok_or(Unvisited::Refused),
            // The client draws on the terminal it's given as stdin: it has to be this one, not the null `cmd` sets
            None => match attach_cmd().args(["attach-session", "-t", &self.name]).stdin(Stdio::inherit()).status() {
                Ok(st) if st.success() => Ok(String::new()),
                Ok(_) => Err(Unvisited::Refused),
                Err(e) => Err(Unvisited::Failed(e.to_string())),
            },
        }
    }

    fn exec(&self) -> std::io::Error {
        attach_cmd().args(["attach-session", "-t", &self.name]).stdin(Stdio::inherit()).exec()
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
        let mut c = attach_cmd();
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
    use crate::runtime::BackendState;

    fn client(name: &str, session: &str, pane: &str, control: bool) -> Client {
        Client { name: name.into(), session: session.into(), pane: pane.into(), control, ..Client::default() }
    }

    fn pane(id: &str, agent: bool, sid: &str, session: &str, pane: &str) -> Pane {
        Pane { id: id.into(), agent, sid: sid.into(), session: session.into(), pane: pane.into(), ..Pane::default() }
    }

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

    #[test]
    fn explicit_and_implicit_client_resolution_never_borrows_another_terminal() {
        let clients = [
            client("/dev/ttys001", "$1", "%1", false),
            client("/dev/ttys002", "$2", "%2", false),
            client("/dev/ttys003", "$1", "%1", true),
        ];
        assert_eq!(resolve_explicit_client(&clients, "/dev/ttys001").unwrap().pane, "%1");
        assert!(resolve_explicit_client(&clients, "/dev/ttys999").is_err());
        assert!(resolve_explicit_client(&clients, " ").is_err());
        assert!(resolve_explicit_client(&clients, "/dev/ttys003").is_err());

        let env = Some("/tmp/tmux-501/inner,1234,0");
        assert_eq!(resolve_implicit_client(&clients, "1234:1700", env, Some("%1")).unwrap().name, "/dev/ttys001");
        assert!(resolve_implicit_client(&clients, "1234:1700", env, Some("%9")).is_err());
        assert!(resolve_implicit_client(&clients, "1234:1700", Some("/tmp/tmux-501/outer,9999,0"), Some("%1")).is_err());
        assert!(resolve_implicit_client(&clients, "1234:1700", env, None).is_err());

        let shared = [client("/dev/ttys001", "$1", "%1", false), client("/dev/ttys004", "$1", "%1", false)];
        assert!(resolve_implicit_client(&shared, "1234:1700", env, Some("%1")).is_err());
    }

    #[test]
    fn arrival_verification_rejects_unmoved_client_owner_change_and_server_mismatch() {
        let panes = [pane("a1", true, "$1", "probeA", "%1"), pane("b1", true, "$2", "probeB", "%2")];
        let clean = |_: &str| Ok(Run::default());
        let expected = resolve_target("$2", Some("%2"), None, "1234:1700", &panes, clean).unwrap();
        assert_eq!((expected.sid.as_str(), expected.pane.as_str(), expected.id.as_str()), ("$2", "%2", "b1"));
        assert!(resolve_target("probeB", Some("%2"), None, "1234:1700", &panes, clean).is_ok());

        let mut view = Viewport::new("/dev/ttys001");
        let ticket = view.request(expected.location().unwrap());

        // M1 counterexample: switch-client exited 0, but tty1 stayed on A while tty2 viewed B.
        let unmoved = [client("/dev/ttys001", "$1", "%1", false), client("/dev/ttys002", "$2", "%2", false)];
        let after = Observed { server: "1234:1700", clients: &unmoved, panes: &panes };
        assert!(verify_arrival(&mut view, &ticket, "/dev/ttys001", &expected, &after, clean).is_err());
        assert_eq!(view.current(), None);

        // Target changed owner during the switch.
        let moved = [client("/dev/ttys001", "$2", "%2", false), client("/dev/ttys002", "$2", "%2", false)];
        let stolen = [pane("a1", true, "$1", "probeA", "%1"), pane("c1", true, "$2", "probeB", "%2")];
        let after_stolen = Observed { server: "1234:1700", clients: &moved, panes: &stolen };
        assert!(verify_arrival(&mut view, &ticket, "/dev/ttys001", &expected, &after_stolen, clean).is_err());
        assert_eq!(view.current(), None);

        // Conflicting backend record rejects ownership.
        let conflict = |_: &str| {
            Ok(Run { backend: Some(BackendState { kind: "tern".into(), pane: "%2".into(), ..BackendState::default() }), ..Run::default() })
        };
        let after_moved = Observed { server: "1234:1700", clients: &moved, panes: &panes };
        assert!(verify_arrival(&mut view, &ticket, "/dev/ttys001", &expected, &after_moved, conflict).is_err());
        assert_eq!(view.current(), None);

        // Server identity changed.
        let wrong_server = Observed { server: "5678:1700", clients: &moved, panes: &panes };
        assert!(verify_arrival(&mut view, &ticket, "/dev/ttys001", &expected, &wrong_server, clean).is_err());
        assert_eq!(view.current(), None);

        // Verified arrival confirms once and rejects reuse of the same ticket.
        assert!(verify_arrival(&mut view, &ticket, "/dev/ttys001", &expected, &after_moved, clean).is_ok());
        assert_eq!(view.current(), Some(expected.location().unwrap()));
        assert!(verify_arrival(&mut view, &ticket, "/dev/ttys001", &expected, &after_moved, clean).is_err());
    }

    #[test]
    fn restore_target_prefers_original_pane_then_session() {
        let origin = Origin { session: "$1".into(), pane: "%1".into() };
        let with_pane = [pane("a1", true, "$1", "probeA", "%1"), pane("b1", true, "$2", "probeB", "%2")];
        assert_eq!(restore_target(&origin, &with_pane), Some("%1"));
        let session_only = [pane("a1", false, "$1", "probeA", "%9")];
        assert_eq!(restore_target(&origin, &session_only), Some("$1"));
        let gone = [pane("b1", true, "$2", "probeB", "%2")];
        assert_eq!(restore_target(&origin, &gone), None);
    }

    #[test]
    fn compensation_only_restores_when_same_client_is_still_on_failed_target() {
        let origin = Origin { session: "$1".into(), pane: "%1".into() };
        let expected =
            VerifiedTarget { sid: "$2".into(), pane: "%2".into(), id: "b1".into(), agent: true, dead: false, server: "1234:1700".into() };
        let panes =
            [pane("a1", true, "$1", "probeA", "%1"), pane("b1", true, "$2", "probeB", "%2"), pane("c1", true, "$3", "probeC", "%3")];
        // Late switch: client already moved on to C; never pull focus back to A.
        let at_c = [client("/dev/ttys001", "$3", "%3", false), client("/dev/ttys002", "$2", "%2", false)];
        let obs_c = Observed { server: "1234:1700", clients: &at_c, panes: &panes };
        assert_eq!(compensation_target(&origin, &expected, "/dev/ttys001", &obs_c), None);

        // Still at origin A: no compensation needed.
        let at_a = [client("/dev/ttys001", "$1", "%1", false), client("/dev/ttys002", "$2", "%2", false)];
        let obs_a = Observed { server: "1234:1700", clients: &at_a, panes: &panes };
        assert_eq!(compensation_target(&origin, &expected, "/dev/ttys001", &obs_a), None);

        // Wrong server or missing client: do nothing.
        let at_b = [client("/dev/ttys001", "$2", "%2", false), client("/dev/ttys002", "$2", "%2", false)];
        let wrong_server = Observed { server: "5678:1700", clients: &at_b, panes: &panes };
        assert_eq!(compensation_target(&origin, &expected, "/dev/ttys001", &wrong_server), None);
        let obs_b = Observed { server: "1234:1700", clients: &at_b, panes: &panes };
        assert_eq!(compensation_target(&origin, &expected, "/dev/ttys999", &obs_b), None);

        // Same server, same client, still stuck on failed target B: restore to origin pane A.
        assert_eq!(compensation_target(&origin, &expected, "/dev/ttys001", &obs_b), Some("%1"));
    }

    #[test]
    fn go_plans_foreground_attach_across_distinct_tmux_servers_and_keeps_explicit_or_stay_strict() {
        assert!(same_server(Some("/tmp/tmux-501/inner,1234,0"), Some("1234:1700")));
        assert!(!same_server(Some("/tmp/tmux-501/outer,9999,0"), Some("1234:1700")));
        assert!(!same_server(None, Some("1234:1700")));
        assert!(!same_server(Some("/tmp/tmux-501/inner,1234,0"), None));
        assert!(!same_server(Some("malformed"), Some("1234:1700")));
        assert!(!same_server(Some("/tmp/tmux-501/inner,1234,0"), Some(":1700")));

        let inner_env = Some("/tmp/tmux-501/inner,1234,0");
        let outer_env = Some("/tmp/tmux-501/outer,9999,0");
        let server = Some("1234:1700");

        // Implicit viewer: switch only on the same server; fall back to foreground attach across distinct servers or outside tmux.
        let implicit = Viewer::default();
        assert_eq!(plan_go(&implicit, inner_env, server).unwrap(), GoPlan::Switch(None));
        assert_eq!(plan_go(&implicit, outer_env, server).unwrap(), GoPlan::Foreground);
        assert_eq!(plan_go(&implicit, None, server).unwrap(), GoPlan::Foreground);
        assert_eq!(plan_go(&implicit, inner_env, None).unwrap(), GoPlan::Foreground);

        // Explicit --client and stay keep strict switch-client semantics regardless of outer $TMUX.
        let explicit = Viewer { client: Some("/dev/ttys001"), ..Viewer::default() };
        assert_eq!(plan_go(&explicit, outer_env, server).unwrap(), GoPlan::Switch(Some("/dev/ttys001")));
        let stay_with_client = Viewer { client: Some("/dev/ttys001"), stay: true, ..Viewer::default() };
        assert_eq!(plan_go(&stay_with_client, outer_env, server).unwrap(), GoPlan::Switch(Some("/dev/ttys001")));
        let stay_without_client = Viewer { stay: true, ..Viewer::default() };
        assert!(plan_go(&stay_without_client, inner_env, server).is_err());
        assert!(plan_go(&stay_without_client, outer_env, server).is_err());
    }

    #[test]
    fn attach_cmd_strips_outer_tmux_env_vars() {
        use std::ffi::OsStr;
        let cmd = attach_cmd();
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("TMUX"), None)), "{envs:?}");
        assert!(envs.contains(&(OsStr::new("TMUX_PANE"), None)), "{envs:?}");
    }
}
