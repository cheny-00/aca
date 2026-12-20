//! One dedicated home per (ACA state root, Rex server). No terminal contents or
//! client credentials are exchanged with the Lua binding, only Rex object IDs.

use std::{
    fs, io,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use aca_core::backend::{
    self, Kind,
    rex::{self, resident},
    route::{Location, SessionRef, Viewport},
};
use aca_core::{
    marks,
    paths::{self, Res},
    runtime,
    store::Store,
    t, tr,
};
use serde_json::{Value, json};

use crate::host::{
    HomeGuard, OpenEffects, OpenRequest,
    control::{self, ControlClient, ControlServer, EndpointKey, Message, Origin, Role},
};

pub(super) fn endpoint() -> EndpointKey {
    EndpointKey::new(Kind::Rex, resident::endpoint().as_deref(), None)
}

pub(super) fn file(key: &EndpointKey, name: &str) -> PathBuf {
    key.state_root.join("rex-tui").join(format!("{}-{name}.json", key.hash()))
}

fn register(pane: &str) -> io::Result<Option<ControlServer>> {
    let key = endpoint();
    ControlServer::bind(&key, pane, |instance| {
        let path = file(&key, "home");
        let rec = json!({"instance":instance, "pane":pane, "pid":std::process::id(), "phase":"ready"});
        paths::write_private(&path, &rec.to_string())?;
        Ok(path)
    })
}

pub(super) fn enter(temporary: bool) -> HomeGuard {
    if !temporary && super::in_rex_pane() && backend::current_kind() == Kind::Rex && std::env::var("ACA_REX_RESIDENT").as_deref() == Ok("1")
    {
        match register(&std::env::var("REX_BLOCK").unwrap_or_default()) {
            Ok(Some(server)) => return HomeGuard::resident(server),
            Ok(None) => (),
            Err(e) => eprintln!("aca rex: {e}"),
        }
    }
    HomeGuard::non_resident()
}

pub(super) fn read(key: &EndpointKey, name: &str) -> Option<Value> {
    serde_json::from_slice(&fs::read(file(key, name)).ok()?).ok()
}

fn connect(key: &EndpointKey, world: &rex::World) -> Res<(ControlClient, bool)> {
    match ControlClient::connect(key, Role::Ctl) {
        Ok(client) => return Ok((client, false)),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => (),
        Err(e) => return Err(e.to_string()),
    }
    // A slow startup or binary upgrade can temporarily leave the socket unavailable.
    let pending = read(key, "launch").filter(|p| p["ts"].as_u64().is_some_and(|ts| paths::now().saturating_sub(ts) < 20));
    let existing = read(key, "home").filter(|p| p["pid"].as_u64().is_some_and(|pid| rex::alive(pid as u32)));
    let pane = if let Some(record) = existing.or(pending)
        && let Some(id) = record["pane"].as_str()
        && resident::exact(world, id).is_ok()
    {
        id.to_owned()
    } else {
        // Rex may keep the session after its last window closes. Reuse only
        // the one we created, and only if nobody has repurposed it.
        let previous = read(key, "session").unwrap_or_default();
        let empty = world.sessions.iter().find(|s| previous["session"] == s.session_id && s.windows.is_empty() && s.label == "ACA 总览");
        let id = resident::launch(empty.map(|s| s.session_id.as_str()), aca_core::agent::self_exe())?;
        paths::write_private(&file(key, "launch"), &json!({"ts":paths::now(),"pane":id}).to_string()).map_err(|e| e.to_string())?;
        id
    };
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(6) {
        if let Ok(client) = ControlClient::connect(key, Role::Ctl) {
            let _ = fs::remove_file(file(key, "launch"));
            return Ok((client, true));
        }
        thread::sleep(Duration::from_millis(40));
    }
    Err(tr!("ACA 总览 {pane} 尚未就绪，请检查标签页", "ACA overview {pane} isn't ready, check its tab"))
}

/// The Rex action itself selects the returned session, so returning to the TUI
/// does not require enabling Remote Control.
fn home(from: &str, caller: &str) -> Res<Value> {
    if !Store::open_scoped()?.is_owner() {
        return Err(t!("只有所有者可以打开常驻界面", "only the owner can open the resident TUI").into());
    }
    fs::create_dir_all(paths::state_dir()).map_err(|e| e.to_string())?;
    let key = endpoint();
    let _guard = control::launch_lock(&key).map_err(|e| e.to_string())?;
    let before = rex::read_world(true)?;
    let source = resident::exact(&before, from)?;
    if !caller.is_empty() {
        resident::exclusive(&before, caller, &source.session)?;
    }
    let (mut ctl, created) = connect(&key, &before)?;
    let after = if created { rex::read_world(true)? } else { before };
    let spot = resident::exact(&after, &ctl.pane)?;
    if created {
        paths::write_private(&file(&key, "session"), &json!({"session":spot.session}).to_string()).map_err(|e| e.to_string())?;
    }
    if !caller.is_empty() {
        resident::exclusive(&after, caller, &spot.session)?;
        let viewer = json!({"client":caller, "instance":ctl.instance, "pane":ctl.pane});
        paths::write_private(&file(&key, "viewer"), &viewer.to_string()).map_err(|e| e.to_string())?;
    }
    let origin = (from != spot.block).then(|| Origin { kind: rex::KIND.into(), target: from.into() });
    ctl.send(&Message::Focus { seq: 1, active: true, return_id: Some(paths::short_id()), origin }).map_err(|e| e.to_string())?;
    Ok(json!({"session":spot.session, "window":spot.window, "pane":spot.block, "created":created}))
}

pub fn command(args: &[String]) -> Res<i32> {
    let usage = "aca rex tui --from BLOCK [--client CLIENT]";
    let value = match args {
        [verb, flag, from, opt, client] if verb == "tui" && flag == "--from" && opt == "--client" && !client.is_empty() => {
            home(from, client)?
        }
        [verb, flag, from] if verb == "tui" && flag == "--from" => home(from, "")?,
        [] => {
            println!("{usage}");
            return Ok(0);
        }
        [flag] if flag == "--help" => {
            println!("{usage}");
            return Ok(0);
        }
        _ => return Err(usage.into()),
    };
    println!("{value}");
    Ok(0)
}

pub(super) fn open(req: &OpenRequest<'_>, effects: &mut OpenEffects) -> Res<()> {
    if let Some(k) = req.target_backend.filter(|k| *k != Kind::Rex) {
        let name = k.as_str();
        return Err(tr!("请在 {name} 中进入这个会话", "open this session in {name}"));
    }
    let (client, home) = source()?;
    display(req, effects, &client, &home)
}

/// The Lua caller identifies the only app that may be switched from this home.
pub(super) fn source() -> Res<(String, String)> {
    let key = endpoint();
    let home = std::env::var("REX_BLOCK").unwrap_or_default();
    let viewer = read(&key, "viewer").unwrap_or_default();
    let marker = read(&key, "home").unwrap_or_default();
    let client = viewer["client"].as_str().unwrap_or("");
    if client.is_empty() || viewer["instance"] != marker["instance"] || viewer["pane"] != home || marker["pane"] != home {
        return Err(t!("请在 Rex 按 Ctrl+Q 关联当前窗口", "press Ctrl+Q in Rex to identify this window").into());
    }
    Ok((client.to_owned(), home))
}

/// A caller in another terminal has no Rex client id. Never broadcast a switch.
pub(crate) fn open_external(req: &OpenRequest<'_>, effects: &mut OpenEffects) -> Res<()> {
    let world = rex::read_world(true)?;
    let mut apps = world.clients.iter().filter(|a| a.connection_state == "connected");
    let app = apps.next().ok_or(t!("请先连接 Rex.app", "connect Rex.app first"))?;
    if apps.next().is_some() {
        return Err(t!("多个 Rex 客户端在线，请从目标窗口的总览进入", "multiple Rex clients connected, use the intended overview").into());
    }
    display(req, effects, &app.client_id, "")
}

fn display(req: &OpenRequest<'_>, effects: &mut OpenEffects, client: &str, home: &str) -> Res<()> {
    let world = rex::read_world(true)?;
    if !home.is_empty() {
        let here = resident::exact(&world, home)?;
        resident::exclusive(&world, client, &here.session)?;
    }
    let server = rex::manage::endpoint()?;
    let state = req.reg_id.map(runtime::try_load).transpose()?;
    let live = state.as_ref().and_then(|r| r.backend.as_ref());
    let block = req
        .focus
        .or(req.row_pane)
        .filter(|id| !id.is_empty())
        .or_else(|| live.map(|b| b.pane.as_str()))
        .ok_or_else(|| tr!("缺少 Rex 窗格，请刷新", "missing Rex block, refresh the list"))?;
    let to = resident::exact(&world, block)?;
    resident::exclusive(&world, client, &to.session)?;
    let mut viewport = Viewport::new(client);
    let pending = if let (Some(id), Some(run)) = (req.reg_id, &state) {
        let b = live
            .filter(|b| resident::local_runner(b, server.as_deref()) && b.runner_pid.or(b.agent_pid).is_some_and(rex::alive))
            .ok_or_else(|| tr!("会话运行位置已变化，请刷新", "session location changed, refresh the list"))?;
        let agent = resident::exact(&world, &b.pane)?;
        // T opens a separate shell tab in this Rex session. It must never
        // receive an agent's draft or acknowledge the parent's messages.
        let shell_tab = req.focus.is_some() && req.row_pane == Some(b.pane.as_str()) && req.fill.is_none() && agent.session == to.session;
        if (agent.window != to.window && !shell_tab) || (req.focus.is_none() && block != b.pane) {
            return Err(t!("目标窗格已变化，请刷新", "target block changed, refresh the list").into());
        }
        let session = SessionRef::parse(id).ok_or_else(|| tr!("无效会话", "invalid session"))?;
        let loc = Location { session, kind: Kind::Rex, server: server.as_deref(), pane: block };
        (block == b.pane).then(|| marks::request_from(&mut viewport, loc, run).map(|receipt| (receipt, loc))).transpose()?
    } else {
        None
    };
    if !resident::show(client, home, &to)? {
        effects.flash = Some(t!("无法确认显示状态，保留未读", "display unconfirmed, left unread").into());
        return Ok(());
    }
    if let Some((receipt, loc)) = pending {
        let now = runtime::try_load(loc.session.id)?;
        if now.backend.as_ref() != live || !marks::confirm(&mut viewport, &receipt, loc)? {
            return Err(t!("会话已变化，请刷新", "session changed, refresh the list").into());
        }
        effects.confirmed_id = Some(loc.session.id.to_owned());
    }
    if let Some((key, text)) = req.fill {
        crate::data::paste_into_on(Kind::Rex, block, text)?;
        effects.filled_key = Some(key.to_owned());
    }
    Ok(())
}
