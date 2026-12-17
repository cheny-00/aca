//! Rebuildable, session-local history cards. Only query results carry caller-specific tasks and notes.

mod card;
mod search;

pub use card::{Card, CardFingerprint, prune_orphans, refresh_card, remove_card};
pub use search::{Entry, Hit, Query, Scope, list, load_one, peek_list, search, search_loaded};

/// Read a visible History registration through the same attribution checks as its card.
pub fn record(
    store: &aca_core::store::Store,
    cfg: &aca_core::config::Config,
    id: &str,
) -> aca_core::paths::Res<(crate::agent::Agent, std::path::PathBuf)> {
    let s = store.get(id)?;
    if s.id != id || s.history == 0 || s.archived != 0 {
        return Err(aca_core::t!("会话已不在历史中", "session is no longer in History").into());
    }
    let run = aca_core::runtime::try_load(id)?;
    let (agent, _, path) = crate::transcript::session_record(cfg, &s, &run, &mut None)?;
    Ok((agent, path))
}

#[cfg(test)]
mod tests;
