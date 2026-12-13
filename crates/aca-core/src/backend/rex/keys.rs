//! Letters for jumping to aca's sessions and groups in Rex: rex-aca's jump mode, a key and then a letter. Only while the Rex
//! server's configuration has rex-aca's `aca_jump` action ([`super::World::jump`]): without it nothing has a letter and
//! nothing is written anywhere.
//!
//! - **A session's letter** (lowercase): every aca session with a tab in Rex has one, kept as long as that tab is there,
//!   whatever its title does and whoever else comes and goes. One without takes the first free letter of [`LOWER`]; past 26
//!   the rest have none (until one is freed). Kept in the state dir (`rex-letters.json`) and settled each time Rex is read
//!   for it ([`sessions`], [`sessions_in`]): the runner of a new tab, `aca ls --json`, `aca attach --key`.
//! - **Shown in the tab's title**: `aca rex-run` writes the letter before the title the agent sets ([`Titles`]): the agent's
//!   own title, as it changes, with the letter in front. Rex's window labels aren't touched. Read back (a pane's title) without
//!   it ([`bare_title`]).
//! - **A group's letter** (uppercase): the interface's own for the group (⇧ and that letter in its jump mode), written before
//!   the name of the group's Rex session ([`relabel`]) and read back without it ([`bare_label`]). The interface works the
//!   letters out; it hands in how with [`on_groups`]. A group's Rex session someone renamed in Rex is left as it is.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::{World, marks};
use crate::backend::Pane;
use crate::paths::{self, Res};
use crate::runtime::BackendState;

/// The letters sessions take, in the order they're given out: the aca interface's jump hints first (its single letters,
/// `JUMP_CHARS` in `aca_tui::ui::list`, the home row first), then the rest of a–z
pub const LOWER: &str = "sdfjklewcmpghabinoqrtuvxyz";

/// Between the letter and the title or name
const SEP: &str = "  ";

/// A tab's title with its session's letter before it
pub fn titled(key: Option<char>, title: &str) -> String {
    match key {
        Some(k) => format!("{k}{SEP}{title}"),
        None => title.to_string(),
    }
}

/// A Rex session's name with its group's letter before it
pub fn labeled(key: Option<char>, name: &str) -> String {
    titled(key.map(|k| k.to_ascii_uppercase()), name)
}

/// The title without a session's letter before it (one lowercase letter and two spaces)
pub fn bare_title(t: &str) -> &str {
    bare(t, false)
}

/// The name without a group's letter before it (one capital letter and two spaces)
pub fn bare_label(l: &str) -> &str {
    bare(l, true)
}

fn bare(s: &str, upper: bool) -> &str {
    let b = s.as_bytes();
    let letter = b.first().is_some_and(|c| if upper { c.is_ascii_uppercase() } else { c.is_ascii_lowercase() });
    match s.get(1..).and_then(|rest| rest.strip_prefix(SEP)) {
        Some(rest) if letter && !rest.starts_with(' ') => rest,
        _ => s,
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
struct Kept {
    /// Session id → its letter
    sessions: BTreeMap<String, char>,
}

fn file() -> PathBuf {
    paths::state_dir().join("rex-letters.json")
}

fn load() -> Kept {
    std::fs::read_to_string(file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// The letters after Rex was read: `holders` (the aca sessions with a tab, in the order their tabs come in Rex) keep theirs,
/// everyone else loses theirs, and a holder without one takes the first free letter of [`LOWER`] (none once all are taken).
/// `on` false (no jump mode configured): none at all
pub fn settle(kept: &BTreeMap<String, char>, holders: &[String], on: bool) -> BTreeMap<String, char> {
    if !on {
        return BTreeMap::new();
    }
    let mut out: BTreeMap<String, char> = kept.iter().filter(|(id, _)| holders.contains(id)).map(|(i, c)| (i.clone(), *c)).collect();
    for id in holders {
        if out.contains_key(id) {
            continue;
        }
        let used: HashSet<char> = out.values().copied().collect();
        if let Some(c) = LOWER.chars().find(|c| !used.contains(c)) {
            out.insert(id.clone(), c);
        }
    }
    out
}

/// The aca sessions with a tab in Rex, in the order Rex has the tabs: a session whose recorded block (`marks`) Rex has
pub fn holders(world: &World, marks: &[(String, BackendState)]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let blocks = world.sessions.iter().flat_map(|s| s.windows.iter().flat_map(|w| w.blocks.iter()));
    for b in blocks {
        if let Some((id, _)) = marks.iter().find(|(_, m)| m.pane == b.block_id)
            && !out.contains(id)
        {
            out.push(id.clone());
        }
    }
    out
}

/// The same, from the panes made of it ([`super::panes_in`]: an aca session's block is a pane with its id)
pub fn holders_in(panes: &[Pane]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for p in panes.iter().filter(|p| p.agent && !p.id.is_empty()) {
        if !out.contains(&p.id) {
            out.push(p.id.clone());
        }
    }
    out
}

/// Settles the letters (see [`settle`]) and records them, under a lock: two runners starting at once don't take the same one
fn record(holders: &[String], on: bool) -> BTreeMap<String, char> {
    let path = file();
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(&path));
    let lock = std::fs::OpenOptions::new().create(true).append(true).open(path.with_extension("lock"));
    if let Ok(l) = &lock {
        let _ = l.lock();
    }
    let before = load();
    let after = Kept { sessions: settle(&before.sessions, holders, on) };
    if after != before {
        let _ = paths::write_atomic(&path, &serde_json::to_string(&after).unwrap_or_default());
    }
    after.sessions
}

/// Each session's letter, settled against what Rex has now (`world`) and recorded: session id → letter
pub fn sessions(world: &World) -> BTreeMap<String, char> {
    record(&holders(world, &marks()), world.jump)
}

/// The same, from the panes this process read from Rex last
pub fn sessions_in(panes: &[Pane]) -> BTreeMap<String, char> {
    record(&holders_in(panes), super::last_world().is_some_and(|w| w.jump))
}

/// Session `id`'s letter, settled against Rex now; None when it has none or Rex can't be read
pub fn take(id: &str) -> Option<char> {
    let w = super::try_world().ok()?;
    sessions(&w).get(id).copied()
}

/// Session `id`'s letter as last recorded, read again only when the record changed: for the runner, which asks each time the
/// agent sets its title
pub struct Watch {
    id: String,
    at: Option<SystemTime>,
    key: Option<char>,
}

impl Watch {
    pub fn new(id: &str) -> Watch {
        Watch { id: id.to_string(), at: None, key: None }
    }

    pub fn key(&mut self) -> Option<char> {
        let at = std::fs::metadata(file()).and_then(|m| m.modified()).ok();
        if at != self.at {
            self.at = at;
            self.key = load().sessions.get(&self.id).copied();
        }
        self.key
    }
}

/// The terminal titles (OSC 0 and 2) in the agent's output, rewritten with the session's letter before them; every other
/// byte goes on as it came. A title cut between two pieces of output is held until its end comes. While the session has no
/// letter and none was written, titles go on untouched too
pub struct Titles {
    key: Box<dyn FnMut() -> Option<char> + Send>,
    held: Vec<u8>,
    /// The title as the agent last set it (or the one we started with), without a letter
    last: Option<String>,
    /// The letter the title on screen has from us
    shown: Option<char>,
}

/// A title longer than this isn't held for its end: it goes on as it is
const MAX: usize = 4096;

/// What starts at an ESC: a title sequence (`ESC ] 0 ;` or `ESC ] 2 ;`), not one, or too little yet to tell
enum Start {
    Title(u8),
    No,
    Partial,
}

fn start_of(b: &[u8]) -> Start {
    let want: [Option<&[u8]>; 3] = [Some(b"]"), Some(b"02"), Some(b";")];
    for (i, w) in want.iter().enumerate() {
        match b.get(i + 1) {
            None => return Start::Partial,
            Some(c) if w.is_some_and(|w| w.contains(c)) => {}
            Some(_) => return Start::No,
        }
    }
    Start::Title(b[2])
}

/// Where a title's text ends: (its length, how many terminator bytes follow). BEL or ST (`ESC \`); an ESC followed by
/// anything else cuts it off (a terminal drops such a title): terminator 0. None = not ended yet
fn end_of(body: &[u8]) -> Option<(usize, usize)> {
    let n = body.iter().position(|&b| b == 0x07 || b == 0x1b)?;
    match (body[n], body.get(n + 1)) {
        (0x07, _) => Some((n, 1)),
        (_, Some(b'\\')) => Some((n, 2)),
        (_, Some(_)) => Some((n, 0)),
        (_, None) => None,
    }
}

impl Titles {
    /// `key`: the session's letter now (asked at each title)
    pub fn new(key: impl FnMut() -> Option<char> + Send + 'static) -> Titles {
        Titles { key: Box::new(key), held: vec![], last: None, shown: None }
    }

    /// A title of our own to start with, before the agent sets one: written (with the letter) only when there's a letter
    pub fn start(&mut self, title: &str) -> Vec<u8> {
        self.last = Some(bare_title(title).to_string());
        self.quiet()
    }

    /// One piece of the agent's output, as it goes on
    pub fn pass(&mut self, data: &[u8]) -> Vec<u8> {
        if self.held.is_empty() && !data.contains(&0x1b) {
            return data.to_vec();
        }
        let mut buf = std::mem::take(&mut self.held);
        buf.extend_from_slice(data);
        let mut out = Vec::with_capacity(buf.len() + 8);
        let mut i = 0;
        while let Some(at) = buf[i..].iter().position(|&b| b == 0x1b).map(|p| i + p) {
            out.extend_from_slice(&buf[i..at]);
            let rest = &buf[at..];
            let n = match start_of(rest) {
                Start::Title(n) => n,
                Start::No => {
                    out.push(0x1b);
                    i = at + 1;
                    continue;
                }
                Start::Partial => {
                    self.held = rest.to_vec();
                    return out;
                }
            };
            let body = &rest[4..];
            match end_of(body) {
                Some((len, term)) => {
                    let whole = 4 + len + term;
                    match std::str::from_utf8(&body[..len]) {
                        // Cut off, or not text: as it came
                        Ok(text) if term > 0 => {
                            let bare = bare_title(text).to_string();
                            let k = (self.key)();
                            if k.is_some() || self.shown.is_some() {
                                out.extend_from_slice(&[0x1b, b']', n, b';']);
                                out.extend_from_slice(titled(k, &bare).as_bytes());
                                out.extend_from_slice(&body[len..len + term]);
                            } else {
                                out.extend_from_slice(&rest[..whole]);
                            }
                            self.shown = k;
                            self.last = Some(bare);
                        }
                        _ => out.extend_from_slice(&rest[..whole]),
                    }
                    i = at + whole;
                }
                None if body.len() > MAX => {
                    out.extend_from_slice(&rest[..4]);
                    i = at + 4;
                }
                None => {
                    self.held = rest.to_vec();
                    return out;
                }
            }
        }
        out.extend_from_slice(&buf[i..]);
        out
    }

    /// Nothing came for a while: what was held for the rest of a sequence goes on as it is (no more is coming for now), and
    /// the last title is written again when the letter changed since it was (given out later, or taken away)
    pub fn quiet(&mut self) -> Vec<u8> {
        let mut out = std::mem::take(&mut self.held);
        let k = (self.key)();
        if let Some(t) = &self.last
            && k != self.shown
        {
            self.shown = k;
            out.extend_from_slice(format!("\x1b]2;{}\x07", titled(k, t)).as_bytes());
        }
        out
    }
}

/// An aca group held in a Rex session ([`super::group`]), with its letter (None: it has none, or letters are off)
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    pub group: String,
    /// The Rex session holding it, as recorded
    pub held: String,
    pub key: Option<char>,
}

/// How the groups held in Rex sessions are listed, with their letters when asked (`true`)
pub type Groups = fn(bool) -> Vec<Held>;

static GROUPS: OnceLock<Groups> = OnceLock::new();

/// Hands in how the groups and their letters are found (the interface's, `aca_tui::rexkeys::held`; aca-core can't look at
/// the registry from here). Not handed in (unit tests, a program other than aca): groups get no letters and none are written
pub fn on_groups(f: Groups) {
    let _ = GROUPS.set(f);
}

/// The groups held in Rex sessions, with their letters while jump mode is configured
pub fn groups(world: &World) -> Vec<Held> {
    GROUPS.get().map(|f| f(world.jump)).unwrap_or_default()
}

/// What to rename to give each group's Rex session its letter (or take it away): (Rex session, its new name). A Rex session
/// Rex no longer has, or one named something other than its group (renamed in Rex by hand), is left as it is: a name with a
/// letter before it is still the group's name
pub fn relabels(world: &World, groups: &[Held]) -> Vec<(String, String)> {
    let mut out = vec![];
    for g in groups {
        let Some(s) = world.sessions.iter().find(|s| s.session_id == g.held) else { continue };
        if bare_label(&s.label) != g.group {
            continue;
        }
        let want = labeled(g.key, &g.group);
        if s.label != want {
            out.push((g.held.clone(), want));
        }
    }
    out
}

/// Gives each group's Rex session its letter as things are now ([`relabels`]); the groups, with their letters
pub fn relabel(world: &World) -> Res<Vec<Held>> {
    let gs = groups(world);
    for (held, name) in relabels(world, &gs) {
        super::call(&super::group::rename_args(&held, &name))?;
    }
    Ok(gs)
}

/// The Rex session of the group with letter `key` (a capital) among `groups`, if Rex has it: (group, Rex session)
pub fn group_of(world: &World, groups: &[Held], key: char) -> Option<(String, String)> {
    let g = groups.iter().find(|g| g.key == Some(key.to_ascii_uppercase()))?;
    world.sessions.iter().any(|s| s.session_id == g.held).then(|| (g.group.clone(), g.held.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::rex::{RexBlock, RexSession, RexWindow};

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// Letters stay with their sessions: another one coming or going, the order of the tabs changing, or the titles changing
    /// (they aren't looked at) moves none; a freed letter is the next one given out
    #[test]
    fn a_letter_stays_with_its_session_while_its_tab_is_there() {
        let one = settle(&BTreeMap::new(), &ids(&["a1", "b2", "c3"]), true);
        assert_eq!(one.values().collect::<String>(), "sdf");
        assert_eq!((one["a1"], one["b2"], one["c3"]), ('s', 'd', 'f'));
        // b2's tab is gone, d4 is new, the rest moved around
        let two = settle(&one, &ids(&["d4", "c3", "a1"]), true);
        assert_eq!((two["a1"], two["c3"], two["d4"]), ('s', 'f', 'd'));
        assert!(!two.contains_key("b2"));
        // Again with nothing changed: the same
        assert_eq!(settle(&two, &ids(&["a1", "c3", "d4"]), true), two);
        // Off: none at all
        assert!(settle(&two, &ids(&["a1"]), false).is_empty());
    }

    /// 26 letters: the 27th session has none, and takes the first one freed
    #[test]
    fn past_26_sessions_the_rest_have_no_letter_until_one_is_freed() {
        let many: Vec<String> = (0..30).map(|i| format!("s{i:02}")).collect();
        let got = settle(&BTreeMap::new(), &many, true);
        assert_eq!(got.len(), 26);
        assert_eq!(LOWER.len(), 26);
        assert_eq!(LOWER.chars().collect::<HashSet<_>>().len(), 26);
        assert!(LOWER.chars().all(|c| c.is_ascii_lowercase()));
        assert_eq!(got["s00"], 's');
        assert_eq!(got["s25"], 'z');
        assert!(!got.contains_key("s26"));
        // s03 goes: s26 takes its letter, s27 still none
        let fewer: Vec<String> = many.iter().filter(|s| *s != "s03").cloned().collect();
        let after = settle(&got, &fewer, true);
        assert_eq!(after["s26"], got["s03"]);
        assert!(!after.contains_key("s27"));
        assert!(got.iter().filter(|(id, _)| *id != "s03").all(|(id, c)| after[id] == *c));
    }

    #[test]
    fn letters_are_written_before_titles_and_names_and_read_back_without() {
        assert_eq!(titled(Some('b'), "迁移脚本"), "b  迁移脚本");
        assert_eq!(titled(None, "迁移脚本"), "迁移脚本");
        assert_eq!(labeled(Some('w'), "work"), "W  work");
        assert_eq!(bare_title("b  迁移脚本"), "迁移脚本");
        assert_eq!(bare_label("W  work"), "work");
        assert_eq!(bare_label("W  fun/aca"), "fun/aca");
        // Not a letter of ours: as it is
        for t in ["迁移脚本", "a b", "ab  c", "a   three", "B  upper", "  x", "a", ""] {
            assert_eq!(bare_title(t), t, "{t:?}");
        }
        for l in ["work", "w  lower", "WW  x", "W x", "W"] {
            assert_eq!(bare_label(l), l, "{l:?}");
        }
    }

    fn world() -> World {
        let block = |b: &str, title: &str| RexBlock { block_id: b.into(), title: title.into(), ..RexBlock::default() };
        let window = |w: &str, label: &str, b: Vec<RexBlock>| RexWindow {
            window_id: w.into(),
            label: label.into(),
            focused: b[0].block_id.clone(),
            blocks: b,
            ..RexWindow::default()
        };
        let session = |s: &str, label: &str, w: Vec<RexWindow>| RexSession {
            session_id: s.into(),
            label: label.into(),
            windows: w,
            ..RexSession::default()
        };
        World {
            sessions: vec![
                session("session:w", "W  work", vec![window("window:1", "Window 1", vec![block("block:1", "s  修登录页")])]),
                session("session:p", "personal", vec![window("window:2", "a1b2c3d4", vec![block("block:2", "d  迁移脚本")])]),
                session("session:x", "mine now", vec![]),
            ],
            jump: true,
            ..World::default()
        }
    }

    fn held(group: &str, held: &str, key: Option<char>) -> Held {
        Held { group: group.into(), held: held.into(), key }
    }

    /// A Rex session named with its group's letter is still the group's: it isn't taken for one renamed by hand, and it's
    /// left alone while its letter is right; one without a letter gets it; one renamed in Rex isn't touched; with letters off
    /// a letter is taken away
    #[test]
    fn a_groups_rex_session_with_its_letter_isnt_taken_for_one_renamed() {
        let w = world();
        let gs = [held("work", "session:w", Some('W')), held("personal", "session:p", Some('P')), held("x", "session:x", Some('X'))];
        assert_eq!(relabels(&w, &gs), [("session:p".to_string(), "P  personal".to_string())]);
        // The letter moved: the name follows
        assert_eq!(relabels(&w, &[held("work", "session:w", Some('O'))]), [("session:w".to_string(), "O  work".to_string())]);
        // Off: back to the bare name
        let off = [held("work", "session:w", None), held("personal", "session:p", None)];
        assert_eq!(relabels(&w, &off), [("session:w".to_string(), "work".to_string())]);
        // A Rex session Rex doesn't have: nothing
        assert!(relabels(&w, &[held("gone", "session:gone", Some('G'))]).is_empty());
    }

    /// The tabs a letter goes with: the aca sessions whose recorded block Rex has, in Rex's order
    #[test]
    fn the_holders_are_the_sessions_whose_block_rex_has() {
        let mark = |pane: &str| BackendState { kind: "rex".into(), pane: pane.into(), runner_pid: None, agent_pid: None, server: None };
        let marks = vec![("p".to_string(), mark("block:2")), ("gone".to_string(), mark("block:9")), ("w".to_string(), mark("block:1"))];
        assert_eq!(holders(&world(), &marks), ids(&["w", "p"]));
    }

    fn feed(t: &mut Titles, parts: &[&[u8]]) -> Vec<u8> {
        parts.iter().flat_map(|p| t.pass(p)).collect()
    }

    /// The agent sets its title again and again: each one gets the letter, cut across pieces of output or not, with BEL or ST;
    /// other sequences, the iTerm2 status one (OSC 21337) and the program status one (OSC 7501) included, go on as they came
    #[test]
    fn every_title_the_agent_sets_gets_the_letter() {
        let mut t = Titles::new(|| Some('b'));
        let out = feed(&mut t, &[b"hi \x1b]2;working 1\x07 there", b"\x1b]0;thinking 1\x1b\\", b"\x1b[31mred\x1b[0m"]);
        assert_eq!(out, b"hi \x1b]2;b  working 1\x07 there\x1b]0;b  thinking 1\x1b\\\x1b[31mred\x1b[0m");
        // Cut anywhere
        let whole: &[u8] = b"a\x1b]2;\xe8\xbf\x81\xe7\xa7\xbb\x07z";
        for cut in 1..whole.len() {
            let mut t = Titles::new(|| Some('b'));
            let got = feed(&mut t, &[&whole[..cut], &whole[cut..]]);
            assert_eq!(String::from_utf8(got).unwrap(), "a\x1b]2;b  迁移\x07z", "cut at {cut}");
        }
        let others: &[u8] = b"\x1b]7501;state=working\x1b\\\x1b]21337;x\x07\x1b]1;icon\x07\x1b]8;;http://x\x1b\\";
        assert_eq!(feed(&mut t, &[others]), others);
        // A title already with a letter (an agent repeating what it read) doesn't get a second one
        assert_eq!(feed(&mut t, &[b"\x1b]2;b  again\x07"]), b"\x1b]2;b  again\x07");
    }

    /// No letter: titles go on untouched; given one later, the last title is written again with it as soon as it's quiet; taken
    /// away, the last title goes back without it. Our own first title is written only with a letter
    #[test]
    fn a_letter_given_or_taken_later_shows_once_its_quiet() {
        let key = std::sync::Arc::new(std::sync::Mutex::new(None::<char>));
        let k = key.clone();
        let mut t = Titles::new(move || *k.lock().unwrap());
        assert!(t.start("修登录页").is_empty());
        assert_eq!(t.pass(b"\x1b]2;own\x07"), b"\x1b]2;own\x07");
        assert!(t.quiet().is_empty());
        *key.lock().unwrap() = Some('a');
        assert_eq!(t.quiet(), b"\x1b]2;a  own\x07");
        assert!(t.quiet().is_empty());
        assert_eq!(t.pass(b"\x1b]0;next\x07"), b"\x1b]0;a  next\x07");
        *key.lock().unwrap() = None;
        assert_eq!(t.pass(b"\x1b]0;later\x07"), b"\x1b]0;later\x07");
        assert!(t.quiet().is_empty());
        let mut fresh = Titles::new(|| Some('c'));
        assert_eq!(fresh.start("修登录页"), "\x1b]2;c  修登录页\x07".as_bytes());
    }

    /// A title that never ends isn't held forever, and one cut off by another sequence goes on as it came
    #[test]
    fn an_unended_or_cut_off_title_goes_on_as_it_came() {
        let mut t = Titles::new(|| Some('b'));
        let long = [b"\x1b]2;".as_slice(), &vec![b'x'; MAX + 10]].concat();
        let out = t.pass(&long);
        assert_eq!(out, long);
        let cut: &[u8] = b"\x1b]2;half\x1b[0m";
        assert_eq!(t.pass(cut), cut);
        // Held for its end, then quiet: it goes on as it is, and what comes after it too
        let mut t = Titles::new(|| Some('b'));
        assert!(t.pass(b"x\x1b]2;wai").starts_with(b"x"));
        assert_eq!(t.quiet(), b"\x1b]2;wai");
        assert_eq!(t.pass(b"t\x07"), b"t\x07");
    }
}
