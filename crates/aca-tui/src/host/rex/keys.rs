//! The groups' letters for jumping in Rex (rex-aca's jump mode, see `aca_core::backend::rex::keys`): aca-core asks for them
//! through what `aca` hands in at its start ([`held`], given to `keys::on_groups`). They're the interface's own
//! ([`crate::ui::App::rex_group_letters`]: ⇧ and the same letter go to the same group there), worked out from the registry
//! alone: an interface made in memory on the registered sessions, none of them looked for in the backend or read from a
//! screen, with the workspaces, the trash and the scratch group as the interface has them. Nothing is written.

use std::collections::BTreeMap;

use aca_core::backend::rex::keys::Held;
use aca_core::runtime::Run;
use aca_core::store::Store;
use aca_core::t;

use crate::data::{self, Inputs};
use crate::reads::Reads;
use crate::spaces::Spaces;
use crate::trash::Trash;
use crate::ui::App;

/// The groups held in Rex sessions, with the interface's letters for them when asked for (`with_keys`)
pub fn held(with_keys: bool) -> Vec<Held> {
    let Ok(store) = Store::open_scoped() else { return vec![] };
    let recorded = store.groups_rex().unwrap_or_default();
    if recorded.is_empty() {
        return vec![];
    }
    let keys = if with_keys { letters(&store) } else { BTreeMap::new() };
    recorded.into_iter().map(|(group, held)| Held { key: keys.get(&group).copied(), group, held }).collect()
}

/// Every group's letter as the interface gives it: group → its capital
pub fn letters(store: &Store) -> BTreeMap<String, char> {
    let inputs = Inputs {
        now: aca_core::paths::now(),
        cfg: aca_core::config::load(),
        sessions: store.sessions(false).unwrap_or_default(),
        groups: store.groups().unwrap_or_default(),
        panes: vec![],
        pane_kinds: vec![],
        screens: vec![],
        captured: vec![],
        attached: Default::default(),
        kids: Default::default(),
    };
    let sessions = data::build(inputs, &|_| Run::default(), &|_, _| None);
    let mut app = App::new(String::new(), sessions)
        .with_marks(Reads::open(Reads::default_path()).detached(), Spaces::open(Spaces::default_path()).detached())
        .with_trash(Trash::open(Trash::default_path()).detached())
        .with_scratch(crate::config::scratch_dir, |_| Err(t!("这里不建分组", "no group is made here").into()));
    app.rex_group_letters()
}
