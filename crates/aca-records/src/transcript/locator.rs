//! Batch-local candidate discovery. A directory listing is only a hint: each
//! candidate still goes through the harness's path and attribution checks.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::agent::Agent;

type Account = (Agent, PathBuf);
type Listing = Arc<RwLock<Snapshot>>;

#[derive(Default)]
enum Snapshot {
    #[default]
    Empty,
    Indexed(Names),
    // An unusual tree should pay for at most one failed indexing attempt.
    Direct,
}

/// Create one per history query or UI refresh. Workers share directory listings
/// within that operation, never headers, dialog text or authorization decisions.
#[derive(Default)]
pub struct RecordLocator {
    accounts: Mutex<HashMap<Account, Listing>>,
}

impl RecordLocator {
    /// None means this tree needs the original, targeted lookup (for example a
    /// linked directory or one that permits traversal but not enumeration).
    pub(super) fn candidates(&self, agent: Agent, root: &Path, name: &str) -> Option<Vec<PathBuf>> {
        let listing = {
            let mut accounts = self.accounts.lock().unwrap();
            Arc::clone(accounts.entry((agent, root.to_owned())).or_default())
        };
        // Do not serialize different accounts or hold a lock over a body read.
        {
            let guard = listing.read().unwrap();
            match &*guard {
                Snapshot::Direct => return None,
                Snapshot::Indexed(names) if names.current() => return Some(names.find(agent, name)),
                _ => {}
            }
        }
        let mut guard = listing.write().unwrap();
        match &*guard {
            Snapshot::Direct => return None,
            Snapshot::Indexed(names) if names.current() => return Some(names.find(agent, name)),
            _ => {}
        }
        let Some(names) = Names::scan(agent, root) else {
            *guard = Snapshot::Direct;
            return None;
        };
        let paths = names.find(agent, name);
        *guard = Snapshot::Indexed(names);
        Some(paths)
    }
}

#[derive(Default)]
struct Names {
    dirs: Vec<(PathBuf, Stamp)>,
    files: HashMap<String, Vec<PathBuf>>,
}

type Stamp = (u64, u64, i64, i64);

fn stamp(dir: &Path) -> Option<Stamp> {
    let m = fs::symlink_metadata(dir).ok()?;
    m.is_dir().then(|| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

impl Names {
    fn scan(agent: Agent, root: &Path) -> Option<Self> {
        let mut names = Self::default();
        let depth = match agent {
            Agent::Claude => 2,
            Agent::Codex => 4,
            _ => return None,
        };
        names.walk(agent, root, depth)?;
        names.current().then_some(names)
    }

    fn current(&self) -> bool {
        // A new same-name file in a sibling project/day can make a previous
        // unique match ambiguous even if the selected file itself didn't change.
        self.dirs.iter().all(|(path, old)| stamp(path).as_ref() == Some(old))
    }

    fn walk(&mut self, agent: Agent, dir: &Path, depth: usize) -> Option<()> {
        self.dirs.push((dir.to_owned(), stamp(dir)?));
        for item in fs::read_dir(dir).ok()? {
            let item = item.ok()?;
            let kind = item.file_type().ok()?;
            if kind.is_symlink() {
                // Delegate unusual layouts to the original bounded walker.
                return None;
            }
            if kind.is_dir() && depth > 1 {
                self.walk(agent, &item.path(), depth - 1)?;
            } else if (agent == Agent::Claude && depth == 1) || (agent == Agent::Codex && !kind.is_dir()) {
                let name = item.file_name();
                let Some(name) = name.to_str().filter(|n| n.ends_with(".jsonl")) else { continue };
                self.files.entry(key(agent, name).to_owned()).or_default().push(item.path());
            }
        }
        Some(())
    }

    fn find(&self, agent: Agent, name: &str) -> Vec<PathBuf> {
        self.files
            .get(key(agent, name))
            .into_iter()
            .flatten()
            .filter(|path| {
                path.file_name().and_then(|n| n.to_str()).is_some_and(|n| match agent {
                    Agent::Codex => n.ends_with(name),
                    _ => n == name,
                })
            })
            .cloned()
            .collect()
    }
}

// Codex accepts arbitrary ids including hyphens. Bucket on the final component,
// then check the entire requested suffix so colliding ids remain distinct.
fn key(agent: Agent, name: &str) -> &str {
    if agent == Agent::Codex { name.rsplit('-').next().unwrap() } else { name }
}
