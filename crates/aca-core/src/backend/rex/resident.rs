//! Rex primitives used by the resident UI. Never infer a destination from a label,
//! and never fall back to broadcasting a client action to every connected device.

use super::{Spot, World, call, created, go_args, lua, read_world, runner_env, server};
use crate::backend::Target;
use crate::paths::Res;
use crate::tr;
use serde_json::json;

/// Both forms are used by Rex (server.status returns a URI, the CLI also accepts a path).
pub fn endpoint() -> Option<String> {
    server().map(|s| normalize(&s))
}

pub(super) fn normalize(s: &str) -> String {
    crate::paths::real(s.strip_prefix("unix://").unwrap_or(s))
}

/// Older runners have no recorded socket. Require a live block on this
/// server before treating any such runner as local.
pub fn local_runner(b: &crate::runtime::BackendState, server: Option<&str>) -> bool {
    b.kind == super::KIND && b.server.as_deref().is_none_or(|s| Some(normalize(s).as_str()) == server)
}

/// A separate session keeps the project's active tab intact. Only the launcher
/// starts this command. Opening an arbitrary shell called "ACA" can't claim it.
pub fn launch(empty: Option<&str>) -> Res<String> {
    let mut args: Vec<_> = match empty {
        Some(id) => ["window", "new", "-s", id, "ACA", "--json"].map(String::from).to_vec(),
        None => ["new", "ACA 总览", "--window", "ACA", "--json"].map(String::from).to_vec(),
    };
    for value in runner_env().into_iter().chain(["ACA_REX_RESIDENT=1".to_string()]) {
        args.extend(["--env".into(), value]);
    }
    super::direct(&mut args, vec![crate::agent::self_exe(), "ui".into()]);
    created(&call(&args)?).map(|(_, pane)| pane).ok_or_else(|| tr!("Rex 未返回总览窗格", "no home block returned by Rex"))
}

/// An explicit block that disappeared must not resolve to its former tab's new occupant.
pub fn exact(world: &World, pane: &str) -> Res<Spot> {
    let spot = super::spot_of(world, &Target { session: "", pane: Some(pane) });
    spot.filter(|s| !pane.is_empty() && s.block == pane).ok_or_else(|| tr!("Rex 窗格已关闭，请刷新", "Rex block closed, refresh the list"))
}

/// Do not change shared session focus while a second device is watching it.
pub fn exclusive(world: &World, client: &str, session: &str) -> Res<()> {
    let mut found = false;
    for app in world.clients.iter().filter(|a| a.connection_state != "lost") {
        if app.client_id == client && !client.is_empty() && app.connection_state == "connected" {
            found = true;
        } else if app.session_ids.iter().any(|s| s == session) {
            return Err(tr!(
                "另一个客户端正在查看这个 Rex 会话，请手动切换",
                "another app is attached to this Rex session, switch manually"
            ));
        }
    }
    if !found {
        return Err(tr!("请从 Rex 按 Ctrl+Q 返回总览后重试", "return to the overview with Ctrl+Q in Rex and try again"));
    }
    Ok(())
}

/// Request the app switch first. A refusal must leave both sessions' selection intact.
/// The focus call is needed for a split within the destination tab.
const SHOW: &str = r#"
local a = rex.args
if where_is[a.block] ~= a.session then error("Rex block moved", 0) end
local list, e = rex.call("client.list", {kinds = {"app"}})
if e then error(tostring(e), 0) end
for _, app in ipairs(each(list.clients)) do
  if app.client_id ~= a.client and app.connection_state ~= "lost" then
    for _, id in ipairs(each(app.session_ids)) do
      if id == a.session then error("Shared Rex session", 0) end
    end
  end
end
if where_is[a.home] ~= a.session then
  local _, why = rex.call("client.perform", {client_id = a.client, action = "session.select",
    args = {session_id = a.session, window_id = a.window}, timeout_ms = 3000})
  if why then error(tostring(why), 0) end
end
local _, err = rex.call("session.focus_block", {session_id = a.session, block_id = a.block})
if err then error(tostring(err), 0) end
"#;

/// Acknowledgment requires both the app and the exact focused block. Multiple
/// attached sessions do not prove which one is visible. Leave those unread.
pub fn displayed(world: &World, client: &str, to: &Spot) -> bool {
    exclusive(world, client, &to.session).is_ok()
        && world
            .clients
            .iter()
            .any(|a| a.client_id == client && a.connection_state == "connected" && a.session_ids.as_slice() == [to.session.as_str()])
        && world.sessions.iter().any(|s| {
            s.session_id == to.session
                && s.active == to.window
                && s.windows
                    .iter()
                    .any(|w| w.window_id == to.window && w.focused == to.block && w.blocks.iter().any(|b| b.block_id == to.block))
        })
}

pub fn show(client: &str, home: &str, to: &Spot) -> Res<bool> {
    let mut args = go_args(to, &[]);
    args["client"] = json!(client);
    args["home"] = json!(home);
    lua(SHOW, &args).map_err(|e| {
        let why = super::rex_reason(&e);
        tr!(
            "Rex 切换失败，跨组需 Remote Control，也可用 ⌘K 手动进入。{why}",
            "Rex switch failed. Cross-session jumps need Remote Control. Use ⌘K to switch manually. {why}"
        )
    })?;
    Ok(displayed(&read_world(true)?, client, to))
}

#[cfg(test)]
mod tests {
    use super::super::{RexBlock, RexClient, RexSession, RexWindow};
    use super::*;

    fn world() -> World {
        let tab = RexWindow {
            window_id: "w".into(),
            focused: "b".into(),
            blocks: vec![RexBlock { block_id: "b".into(), ..Default::default() }],
            ..Default::default()
        };
        World {
            sessions: vec![RexSession { session_id: "s".into(), active: "w".into(), windows: vec![tab], ..Default::default() }],
            clients: vec![RexClient { client_id: "mac".into(), connection_state: "connected".into(), session_ids: vec!["s".into()] }],
            ..Default::default()
        }
    }

    #[test]
    fn receipt_requires_one_client_one_session_and_exact_focus() {
        let mut w = world();
        let to = exact(&w, "b").unwrap();
        assert!(displayed(&w, "mac", &to));
        assert!(!displayed(&w, "other", &to));
        w.clients[0].session_ids.push("other".into());
        assert!(!displayed(&w, "mac", &to));
        w.clients[0].session_ids.pop();
        w.sessions[0].active = "other".into();
        assert!(!displayed(&w, "mac", &to));
        w.sessions[0].active = "w".into();
        w.sessions[0].windows[0].focused = "split".into();
        assert!(!displayed(&w, "mac", &to));
        w.sessions[0].windows[0].blocks.clear();
        assert!(exact(&w, "b").is_err());
        assert!(exact(&w, "w").is_err());
    }

    #[test]
    fn shared_destinations_and_lost_requesters_cannot_switch() {
        let mut w = world();
        w.clients.push(RexClient { client_id: "phone".into(), ..w.clients[0].clone() });
        assert!(exclusive(&w, "mac", "s").is_err());
        w.clients[1].connection_state = "lost".into();
        assert!(exclusive(&w, "mac", "s").is_ok());
        assert!(exclusive(&w, "phone", "other").is_err());
    }

    #[test]
    fn another_rex_socket_is_not_here() {
        let b = crate::runtime::BackendState { kind: "rex".into(), server: Some("unix:///lab/first".into()), ..Default::default() };
        assert!(local_runner(&b, Some("/lab/first")));
        assert!(!local_runner(&b, Some("/lab/second")));
    }
}
