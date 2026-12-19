//! Only a full block ID can authorize closing a terminal. A window can hold unrelated splits.
use super::{Processes, alive, group, lua, marks, read_world, resident};
use crate::{paths::Res, tr};
use serde_json::json;

/// A caller outside Rex may use the default socket while the resident UI
/// records the same socket as an explicit unix:// URI.
pub(crate) fn on_server(m: &crate::runtime::BackendState) -> Res<bool> {
    let mut endpoint = resident::endpoint();
    if m.server.is_some() && endpoint.is_none() {
        let out = lua(
            r#"
for _, l in ipairs(each((rex.call("server.status") or {}).listeners)) do
  if l.primary and l.transport == "unix" then return l.endpoint end
end
"#,
            &json!({}),
        )?;
        endpoint = serde_json::from_str::<String>(&out).ok().map(|s| resident::normalize(&s));
    }
    Ok(resident::local_runner(m, endpoint.as_deref()))
}

fn close(session: &str, block: &str) -> Res<()> {
    lua(
        r#"
local a = rex.args
local _, err = rex.call("block.close", { session_id = a.session, block_id = a.block })
if err then error(tostring(err), 0) end
"#,
        &json!({"session":session, "block":block}),
    )
    .map(drop)
}

/// A pending TUI confirmation may outlive the row. Never close a block that
/// has since acquired a registered owner via the unregistered operation.
pub fn close_block(block: &str) -> Res<()> {
    let at = resident::exact(&read_world(false)?, block)?;
    if let Some((id, _)) = marks().into_iter().find(|(_, m)| m.pane == block) {
        return Err(tr!("请通过 ACA 会话 {id} 关闭此窗格", "close this block through ACA session {id}"));
    }
    close(&at.session, &at.block)
}

pub(crate) fn process<'a>(world: &'a super::World, block: &str) -> Option<&'a Processes> {
    world.sessions.iter().flat_map(|s| &s.windows).flat_map(|w| &w.blocks).find(|b| b.block_id == block).and_then(|b| b.process.as_ref())
}

// Before direct launch, the runner ran inside a login shell. Only reclaim
// that shell on an explicit close, never a program that started in its place.
pub(crate) fn idle(procs: &Processes) -> bool {
    match (&procs.child, &procs.foreground) {
        (None, None) => true,
        (Some(child), Some(fg)) => {
            (child.name == "login" || child.pid == fg.pid)
                && matches!(fg.name.trim_start_matches('-'), "zsh" | "bash" | "fish" | "sh" | "dash" | "ksh" | "nu")
        }
        _ => false,
    }
}

pub(super) fn release(id: &str, window: &str, block: &str) -> Res<()> {
    let world = read_world(false)?;
    let Some((session, actual)) = group::holder(&world, block) else { return Ok(()) };
    let owners = marks();
    let mut claims = owners.iter().filter(|(_, m)| m.pane == block);
    let valid = claims
        .next()
        .is_some_and(|(owner, m)| owner == id && on_server(m).unwrap_or(false) && !m.runner_pid.or(m.agent_pid).is_some_and(alive))
        && claims.next().is_none();
    if !valid || actual != window || !process(&world, block).is_some_and(idle) {
        return Err(tr!("无法确认 {id} 的 Rex 窗格已停止", "cannot verify that the Rex block for {id} has stopped"));
    }
    // Rex may remove an exited terminal between observation and close.
    if let Err(e) = close(&session, block)
        && group::holder(&read_world(false)?, block).is_some()
    {
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::Proc;
    use super::*;

    #[test]
    fn only_an_exited_block_or_idle_legacy_shell_can_be_reclaimed() {
        let proc = |pid, name: &str| Some(Proc { pid, name: name.into(), ..Proc::default() });
        assert!(idle(&Processes::default()));
        assert!(idle(&Processes { child: proc(1, "login"), foreground: proc(2, "zsh") }));
        assert!(idle(&Processes { child: proc(2, "bash"), foreground: proc(2, "bash") }));
        assert!(!idle(&Processes { child: proc(1, "login"), foreground: proc(2, "vim") }));
        assert!(!idle(&Processes { child: proc(1, "aca"), foreground: proc(1, "aca") }));
        assert!(!idle(&Processes { child: proc(1, "login"), foreground: None }));
    }
}
