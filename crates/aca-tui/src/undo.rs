//! `^Z` undo (anything that can be taken back is): one step at a time backwards, at most `KEEP` steps, only while this aca is
//! open, no redo. History entries outlive this stack.
//! Restart, sending a note, fork can't be taken back once done, so they aren't recorded; a closed pane / plain tmux session
//! whose processes are already killed is still recorded as a step (`Gone`), and `^Z` there only says it can't be undone,
//! so it doesn't skip past it to undo an earlier step.

use crate::data::State;
use crate::ops::Target;
use crate::reads::{ManualUndo, Mark};
use crate::spaces::Group;

/// At most this many steps are kept
pub const KEEP: usize = 10;

#[derive(Clone, Debug, PartialEq)]
pub enum Undo {
    /// Only successful moves, each with its previous running state and unique transition token.
    ToHistory {
        entries: Vec<(Target, bool, String)>,
    },
    GroupDelete(Box<crate::groups::Deleted>),
    NoteDelete {
        id: String,
        name: String,
        group: String,
    },
    /// A pane closed / plain tmux session deleted with d: can't be undone
    Gone { title: String },
    /// Stopped with D: undo = start again
    Stop { t: Target },
    /// The pane stopped with D (an extra window inside a session / a plain tmux session): undo = start again in place (see park.rs)
    Park { t: Target, p: crate::park::Pane },
    /// m: move back to from
    Move { t: Target, from: String, groups: Vec<String> },
    /// U: restore previous parent and (when notify changed) previous raw stored notify value
    Parent { t: Target, from_parent: String, from_notify: Option<String> },
    /// r: rename back to from; unlock: the title wasn't locked before (renaming locks it)
    Rename { t: Target, from: String, unlock: bool },
    GroupMounts { group: String, before: aca_core::store::GroupMounts, after: aca_core::store::GroupMounts },
    SessionMcpOff { session: String, server: String, was_off: bool },
    /// M: attach / detach the other way round
    Mcp { t: Target, dir: String, on: Vec<String>, off: Vec<String> },
    /// p: the position it was pinned at (None = it wasn't pinned). On undo the current row is found by key (`notes::key`)
    Pin { key: String, name: String, title: String, rank: Option<usize> },
    /// u: what the seen file recorded before, and the state before; what: what it was marked as then (seen / unread);
    /// deck_id + core: for a live registered session, the authoritative cursor captured inside `run/<id>.lock` before the change
    Read {
        key: String,
        name: String,
        deck_id: String,
        title: String,
        what: String,
        mark: Option<Mark>,
        state: State,
        core: Option<ManualUndo>,
    },
    /// Q: what the workspace file recorded before for these sessions / groups
    Space { what: String, sessions: Vec<(String, Option<char>)>, groups: Vec<(Group, Option<char>)> },
    /// e / ^G: the note before (empty = there was none)
    Note { key: String, title: String, text: String },
    /// r on a group: change it back (name, default folder), i.e. change it again the other way
    Group(crate::groups::Act),
    /// Done together after selecting with v (stop, move group, pin, mark seen / unread): all undone in one step. Deleted
    /// together is a single `ToHistory` step
    Many(Vec<Undo>),
}

impl Undo {
    /// The kinds that are undone in the background: which session the undo is for
    pub fn target(&self) -> Option<&Target> {
        match self {
            Undo::Stop { t, .. } | Undo::Move { t, .. } | Undo::Parent { t, .. } | Undo::Rename { t, .. } | Undo::Mcp { t, .. } => Some(t),
            _ => None,
        }
    }
}

/// The most recent is last; past KEEP steps the oldest is pushed out
pub fn push(stack: &mut Vec<Undo>, u: Undo) {
    stack.push(u);
    if stack.len() > KEEP {
        stack.remove(0);
    }
}
