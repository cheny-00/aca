//! aca groups in Rex: a group's tabs are held in a Rex session of their own, labeled with the group. Which Rex session that
//! is is recorded with the group in the registry (`groups.rex_session`); the session layer reads and writes the record
//! (`session::held_for` and the functions beside it), this side only works with Rex. Nothing here happens on its own: it
//! follows what you do through aca.
//!
//! - **Opening a tab**: a session in a group opens in the group's Rex session ([`hold`]: the one recorded while Rex has it,
//!   else a new one labeled with the group); a session in no group opens as before (the Rex session of the terminal it was
//!   asked from, else the one labeled `aca`), see [`place_for`].
//! - **Asked from a Rex session** ([`holder`]): the Rex session of the terminal `aca new` runs in, for the group it holds
//!   (the "在这里开 Agent" (open an agent here) action). A Rex session holding no group gives none: no group is made for it.
//! - **Moving** (`aca move`): the tab goes to the Rex session of the group it moved to (the one labeled `aca` for no group),
//!   still running ([`regroup`]).
//! - **Renaming a group**: its Rex session takes the new name ([`rename`]); removing a group drops the record with the
//!   group's row. Dragging tabs between Rex sessions in Rex changes no group, and a group's Rex session is never closed by aca.

use serde_json::json;

use super::{HOME_SESSION, World, call, lua, marks, try_world};
use crate::paths::Res;
use crate::tr;

/// The Rex session recorded for a group, if Rex still has it
pub fn recorded_in(world: &World, recorded: &str) -> Option<String> {
    (!recorded.is_empty() && world.sessions.iter().any(|s| s.session_id == recorded)).then(|| recorded.to_string())
}

/// The Rex session holding this terminal block, and the window (tab) it's in
pub fn holder(world: &World, block: &str) -> Option<(String, String)> {
    world.sessions.iter().find_map(|s| {
        s.windows.iter().find(|w| w.blocks.iter().any(|b| b.block_id == block)).map(|w| (s.session_id.clone(), w.window_id.clone()))
    })
}

/// Where a new tab opens: in `held` (its group's Rex session) when it has one, else as before groups (the Rex session of
/// terminal `here`, else the one labeled `aca`; None = none yet, a new one is made). A `here` this server doesn't have is
/// an error either way: it means `REX_SERVER` names another server than the terminal's ([`super::home_session`])
pub fn place_for(world: &World, here: Option<&str>, held: Option<&str>) -> Res<Option<String>> {
    let home = super::home_session(world, here)?;
    Ok(held.map(String::from).or(home))
}

/// `rex` arguments moving tab `window` to Rex session `to`, still running, without making it the active one there
pub fn transfer_args(window: &str, to: &str) -> Vec<String> {
    ["window", "move", window, "--to", to].map(String::from).to_vec()
}

/// `rex` arguments giving Rex session `held` the group's new name
pub fn rename_args(held: &str, path: &str) -> Vec<String> {
    ["session", "rename", held, path].map(String::from).to_vec()
}

/// Makes a Rex session with no tabs yet, labeled `label`; its id
fn make(label: &str) -> Res<String> {
    const MAKE: &str = r#"
local r, e = rex.call("session.create", { label = rex.args.label })
if e then error(e, 0) end
return r.session_id
"#;
    let out = lua(MAKE, &json!({ "label": label }))?;
    serde_json::from_str::<String>(out.trim())
        .ok()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| tr!("rex 没有给出新会话:{}", "rex gave no new session: {}", out.trim()))
}

/// Group `group`'s Rex session: `recorded` while Rex has it, else a new one labeled with the group, with a shell tab in `dir`
/// when it's given (so there's a terminal in it to open agents from)
pub fn hold(group: &str, recorded: &str, dir: &str) -> Res<String> {
    if let Some(s) = recorded_in(&try_world()?, recorded) {
        return Ok(s);
    }
    let made = make(group)?;
    if !dir.is_empty() {
        call(&super::open_args(Some(&made), dir, &[]))?;
    }
    Ok(made)
}

/// The Rex session holding terminal `block`
pub fn held_at(block: &str) -> Option<String> {
    holder(&try_world().ok()?, block).map(|(s, _)| s)
}

/// Moves session `id`'s tab to Rex session `to` (None: the one labeled `aca`, made if need be). Not running in a tab Rex
/// has: nothing to move
pub fn regroup(id: &str, to: Option<&str>) -> Res<()> {
    let Some((_, at)) = marks().into_iter().find(|(m, _)| m == id) else { return Ok(()) };
    let world = try_world()?;
    let Some((from, window)) = holder(&world, &at.pane) else { return Ok(()) };
    let to = match to {
        Some(s) => s.to_string(),
        None => match super::home_session(&world, None)? {
            Some(s) => s,
            None => make(HOME_SESSION)?,
        },
    };
    if to == from {
        return Ok(());
    }
    call(&transfer_args(&window, &to)).map(drop)
}

/// Rex session `held` takes the name `path`, if Rex still has it
pub fn rename(held: &str, path: &str) -> Res<()> {
    if recorded_in(&try_world()?, held).is_none() {
        return Ok(());
    }
    call(&rename_args(held, path)).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    /// Three Rex sessions: `work` holding a shell (b1), `fun/aca` holding an agent's tab (b2), and `aca`
    const WORLD_JSON: &str = r#"{"sessions":[
      {"label":"work","session_id":"session:s1","windows":[
        {"window_id":"window:w1","label":"Window w1","index":0,"focused":"block:b1","blocks":[{"block_id":"block:b1"}]}]},
      {"label":"fun/aca","session_id":"session:s2","windows":[
        {"window_id":"window:w2","label":"Window w2","index":0,"focused":"block:b2","blocks":[{"block_id":"block:b2"}]}]},
      {"label":"aca","session_id":"session:s3","windows":{}}]}"#;

    fn world() -> World {
        serde_json::from_str(WORLD_JSON).unwrap()
    }

    /// The choice of a group's Rex session (recorded and there, none recorded, recorded but closed since), and where a tab
    /// opens with it or without one
    #[test]
    fn a_groups_tab_opens_in_its_recorded_rex_session_or_a_new_one() {
        let w = world();
        // Recorded and still there: that one; none recorded, or closed in Rex since: none (a new one is made and recorded)
        assert_eq!(recorded_in(&w, "session:s2"), Some("session:s2".into()));
        assert_eq!(recorded_in(&w, ""), None);
        assert_eq!(recorded_in(&w, "session:closed"), None);
        // With its group's Rex session: there, wherever it was asked from
        assert_eq!(place_for(&w, None, Some("session:s2")), Ok(Some("session:s2".into())));
        assert_eq!(place_for(&w, Some("block:b1"), Some("session:s2")), Ok(Some("session:s2".into())));
        // No group: as before groups. The terminal's session, else the aca one, else a new aca one (None)
        assert_eq!(place_for(&w, Some("block:b1"), None), Ok(Some("session:s1".into())));
        assert_eq!(place_for(&w, None, None), Ok(Some("session:s3".into())));
        let mut no_aca = world();
        no_aca.sessions.pop();
        assert_eq!(place_for(&no_aca, None, None), Ok(None));
        // A terminal this server doesn't have: an error, group or not
        assert!(place_for(&w, Some("block:elsewhere"), Some("session:s2")).unwrap_err().contains("block:elsewhere"));
        assert!(place_for(&w, Some("block:elsewhere"), None).is_err());
    }

    /// `REX_BLOCK` → the Rex session holding it → the group recorded with that session (what `session::group_here` does)
    #[test]
    fn a_terminals_rex_session_gives_the_group_it_holds() {
        let w = world();
        let st = Store::memory();
        st.group_set_rex("fun/aca", "session:s2").unwrap();
        let groups = st.groups().unwrap().len();
        let group_of = |st: &Store, block: &str| holder(&w, block).and_then(|(s, _)| st.group_of_rex(&s).unwrap());
        // b2 is in session s2, which holds fun/aca
        assert_eq!(holder(&w, "block:b2"), Some(("session:s2".into(), "window:w2".into())));
        assert_eq!(group_of(&st, "block:b2"), Some("fun/aca".into()));
        // b1's session holds no group: none (and none is made)
        assert_eq!(group_of(&st, "block:b1"), None);
        assert_eq!(st.groups().unwrap().len(), groups);
        // A terminal Rex doesn't have
        assert_eq!(group_of(&st, "block:nope"), None);
        // The group was renamed: the same Rex session gives the new name
        st.group_rename("fun", "play").unwrap();
        assert_eq!(group_of(&st, "block:b2"), Some("play/aca".into()));
        // The group was removed: nothing any more
        st.group_remove("play/aca").unwrap();
        assert_eq!(group_of(&st, "block:b2"), None);
    }

    #[test]
    fn moving_and_renaming_are_these_rex_commands() {
        assert_eq!(transfer_args("window:w2", "session:s1"), ["window", "move", "window:w2", "--to", "session:s1"]);
        assert_eq!(rename_args("session:s2", "play/aca"), ["session", "rename", "session:s2", "play/aca"]);
    }
}
