//! A dedicated tmux client inside a Rex block. Never commandeer an arbitrary
//! interactive client or replace the resident overview's terminal.
use std::time::{Duration, Instant};
use aca_core::{
    backend::{
        self, Kind, Open, Place, Program, Target, Viewer, Want,
        rex::{self, resident},
        route::Viewport,
        tmux,
    },
    marks,
    paths::{self, Res},
    session, t,
};
use serde_json::json;
use super::home;
use crate::host::{OpenEffects, OpenRequest};

fn viewer_client<'a>(world: &rex::World, pane: &str, clients: &'a [tmux::LiveClient]) -> Option<&'a tmux::LiveClient> {
    let block = world.sessions.iter().flat_map(|s| &s.windows).flat_map(|w| &w.blocks).find(|b| b.block_id == pane)?;
    let pid = block.process.as_ref()?.child.as_ref()?.pid;
    let mut matches = clients.iter().filter(|c| c.pid == pid && pid > 1);
    let client = matches.next()?;
    matches.next().is_none().then_some(client)
}

pub(super) fn recorded() -> Option<String> {
    let saved = home::read(&home::endpoint(), "tmux-viewer")?;
    Some(saved["block"].as_str()?.to_owned())
}

fn attach(expected: &session::TmuxTarget, world: &rex::World, client: &str) -> Res<rex::Spot> {
    let clients = tmux::try_live_clients()?;
    if let Some(block) = recorded()
        && let Some(viewer) = viewer_client(world, &block, &clients)
        && !rex::marks().iter().any(|(_, m)| m.pane == block)
    {
        let spot = resident::exact(world, &block)?;
        resident::exclusive(world, client, &spot.session)?;
        let to = Target { session: &expected.sid, pane: Some(&expected.pane) };
        backend::of(Kind::Tmux).go(&to, &Viewer { client: Some(&viewer.name), ..Default::default() })?;
        return Ok(spot);
    }
    let cmd = tmux::attach_words(&expected.pane);
    let spot = rex::open_terminal(&Open {
        place: Place::Session { name: "ACA · tmux" },
        dir: "",
        env: &[],
        run: Program::Argv(&cmd),
        want: Want::Pane,
        own: None,
    })?;
    paths::write_private(&home::file(&home::endpoint(), "tmux-viewer"), &json!({"block":spot.block}).to_string())
        .map_err(|e| e.to_string())?;
    Ok(spot)
}

pub(super) fn open_tmux(req: &OpenRequest<'_>, id: &str, effects: &mut OpenEffects) -> Res<()> {
    let (client, home) = home::source()?;
    let world = rex::read_world(true)?;
    resident::exclusive(&world, &client, &resident::exact(&world, &home)?.session)?;
    let (expected, before) = session::verify_tmux(id)?;
    if req.row_pane != Some(expected.pane.as_str()) || req.target != expected.sid || req.focus.is_some_and(|p| p != expected.pane) {
        return Err(t!("tmux 窗格已变化", "tmux pane changed").into());
    }
    let mut view = Viewport::new(&client);
    let receipt = marks::request_from(&mut view, expected.location(id)?, &before)?;
    let spot = attach(&expected, &world, &client)?;
    let start = Instant::now();
    loop {
        let world = rex::read_world(true)?;
        let clients = tmux::try_live_clients()?;
        if viewer_client(&world, &spot.block, &clients).is_some_and(|c| c.session == expected.sid && c.pane == expected.pane) {
            break;
        }
        if start.elapsed() > Duration::from_secs(3) || backend::out_of_time() {
            return Err(t!("未能确认 tmux 已连接，保留未读", "tmux attachment unconfirmed, left unread").into());
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    let shown = resident::show(&client, &home, &spot)?;
    let (observed, _) = session::verify_tmux(id)?;
    let clients = tmux::try_live_clients()?;
    let world = rex::read_world(true)?;
    if !shown
        || expected != observed
        || !resident::displayed(&world, &client, &spot)
        || !viewer_client(&world, &spot.block, &clients).is_some_and(|c| c.session == observed.sid && c.pane == observed.pane)
        || !marks::confirm(&mut view, &receipt, observed.location(id)?)?
    {
        return Err(t!("无法确认显示状态，保留未读", "display unconfirmed, left unread").into());
    }
    effects.confirmed_id = Some(id.to_owned());
    if let Some((key, text)) = req.fill {
        crate::data::paste_into_on(Kind::Tmux, &observed.pane, text)?;
        effects.filled_key = Some(key.to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reuse_the_unique_tmux_client_running_as_the_recorded_blocks_child() {
        let world: rex::World = serde_json::from_value(json!({
            "sessions": [{"windows": [{"blocks": [
                {"block_id": "block:ours", "process": {"child": {"pid": 12}, "foreground": {"pid": 34}}},
                {"block_id": "block:other", "process": {"child": {"pid": 34}}}
            ]}]}]
        }))
        .unwrap();
        let client = |pid| tmux::LiveClient { pid, name: format!("tty{pid}"), session: "$1".into(), pane: "%2".into() };
        let clients = [client(34), client(12)];
        assert_eq!(viewer_client(&world, "block:ours", &clients).unwrap().pid, 12);
        assert!(viewer_client(&world, "block:missing", &clients).is_none());
        assert!(viewer_client(&world, "block:ours", &clients[..1]).is_none());
        assert!(viewer_client(&world, "block:ours", &[client(12), client(12)]).is_none());
    }
}
