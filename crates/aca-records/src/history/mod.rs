//! Rebuildable, session-local history cards. Only query results carry caller-specific tasks and notes.

mod card;
mod search;

pub use card::{Card, CardFingerprint, prune_orphans, refresh_card, remove_card};
pub use search::{Entry, Hit, Query, Scope, list, search, search_loaded};

#[cfg(test)]
mod tests;
