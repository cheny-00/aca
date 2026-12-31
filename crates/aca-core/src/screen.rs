//! Reading the screen to tell the state: waiting for you (with the question it asks) or running (with seconds run so far).
//! Each tool's screen looks different, and how to read it lives in its own `agent/<name>.rs`; this file has the shared
//! result type, ANSI draft detection, the spinner character in the pane title, and the numbered-option prompts any tool can show ([`gate`]).
//!
//! Hooks know things more precisely, but there are two things Claude's hooks don't know: pressing Esc to interrupt sends
//! no event, and neither does approving a permission prompt. Both show on the screen, so the list goes by the screen, and
//! hooks fill in what the screen can't show (unread, error, conversation id).

use std::sync::LazyLock;

use regex::Regex;

use crate::key::Key;

/// The character that spins at the start of the pane title while an agent works (Claude and Codex both do this)
const SPINNER: &str = "⠁⠂⠄⡀⢀⠠⠐⠈⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";

#[derive(Clone, Debug, PartialEq)]
pub enum Seen {
    Ask(String),
    Running(u64),
    /// We can read this tool's screen, and it is neither asking nor running
    Quiet,
    /// Like Quiet, except the tail of the text has been changing these last seconds (see [`crate::status::look`]): while
    /// Claude 2.1.300 streams text there's no other mark on the screen. It only counts as running when the hook says so —
    /// the last few lines are also redrawn right when a turn ends
    Moving,
    /// We can't tell from this tool's screen whether it's running (no reader, or a declared tool without `busy`): the state
    /// follows the hook
    Unsure,
}

pub fn spinning(pane_title: &str) -> bool {
    pane_title.chars().next().is_some_and(|c| SPINNER.contains(c))
}

/// Whether the input box has unsent text of yours: find the last line starting with `mark` (that's the input box) and look
/// for non-gray (dim) text after the mark. Both tools' hints (`Try "…"`, `Ask Codex to do anything`) are gray (tested
/// 2026-10-08). None = no input box found on the screen
pub fn draft(mark: char, lines: &[String]) -> Option<bool> {
    let line = lines.iter().rev().find(|l| plain(l).trim_start().starts_with(mark))?;
    let mut dim = false;
    let mut seen_mark = false;
    let mut cs = line.chars().peekable();
    while let Some(c) = cs.next() {
        if c == '\x1b' {
            if cs.peek() == Some(&'[') {
                cs.next();
                let mut seq = String::new();
                for d in cs.by_ref() {
                    if d.is_ascii_alphabetic() {
                        if d == 'm' {
                            dim = sgr_dim(&seq, dim);
                        }
                        break;
                    }
                    seq.push(d);
                }
            }
            continue;
        }
        if !seen_mark {
            seen_mark = c == mark;
            continue;
        }
        if !c.is_whitespace() && !dim {
            return Some(true);
        }
    }
    Some(false)
}

/// Strips colors
pub(crate) fn plain(line: &str) -> String {
    let mut out = String::new();
    let mut cs = line.chars().peekable();
    while let Some(c) = cs.next() {
        if c == '\x1b' && cs.peek() == Some(&'[') {
            cs.next();
            for d in cs.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Whether it's still gray after one SGR (the part inside `ESC[…m`): 2 is gray, 0 / 22 / empty cancel it; what follows 38
/// or 48 is a color, skipped
fn sgr_dim(seq: &str, mut dim: bool) -> bool {
    let ps: Vec<&str> = seq.split(';').collect();
    let mut i = 0;
    while i < ps.len() {
        match ps[i] {
            "" | "0" | "22" => dim = false,
            "2" => dim = true,
            "38" | "48" | "58" => i += if ps.get(i + 1) == Some(&"5") { 2 } else { 4 },
            _ => {}
        }
        i += 1;
    }
    dim
}

/// Tracks ANSI SGR styling across a single or wrapped terminal prompt block.
/// Distinguishes SGR 2 (dim), SGR 90 (bright black / gray foreground), and extended
/// 256-color / 24-bit foreground (`38;5;n` / `38;2;r;g;b`) including combinations like `2;38;...`.
#[derive(Clone, Copy, Default)]
pub(crate) struct SgrMuted {
    dim: bool,
    gray_fg: bool,
    extended_fg: bool,
}

impl SgrMuted {
    pub(crate) fn is_muted(self, accept_styled: bool) -> bool {
        self.dim || (accept_styled && (self.gray_fg || self.extended_fg))
    }

    pub(crate) fn apply(&mut self, seq: &str) {
        let ps: Vec<&str> = seq.split(';').collect();
        let mut i = 0;
        while i < ps.len() {
            match ps[i] {
                "" | "0" => {
                    self.dim = false;
                    self.gray_fg = false;
                    self.extended_fg = false;
                }
                "2" => self.dim = true,
                "22" => self.dim = false,
                "90" => {
                    self.gray_fg = true;
                    self.extended_fg = false;
                }
                "39" | "30" | "31" | "32" | "33" | "34" | "35" | "36" | "37" | "91" | "92" | "93" | "94" | "95" | "96" | "97" => {
                    self.gray_fg = false;
                    self.extended_fg = false;
                }
                "38" => {
                    self.gray_fg = false;
                    self.extended_fg = true;
                    i += if ps.get(i + 1) == Some(&"5") { 2 } else { 4 };
                }
                "48" | "58" => i += if ps.get(i + 1) == Some(&"5") { 2 } else { 4 },
                _ => {}
            }
            i += 1;
        }
    }
}

/// Scan a single line (optionally requiring `mark` first) while updating `style` in place.
/// Returns `(has_non_muted_text, seen_any_text)`.
pub(crate) fn scan_muted_line(line: &str, mark: Option<char>, accept_styled: bool, style: &mut SgrMuted) -> (bool, bool) {
    let mut seen_mark = mark.is_none();
    let mut has_non_muted = false;
    let mut seen_text = false;
    let mut cs = line.chars().peekable();
    while let Some(c) = cs.next() {
        if c == '\x1b' {
            if cs.peek() == Some(&'[') {
                cs.next();
                let mut seq = String::new();
                for d in cs.by_ref() {
                    if d.is_ascii_alphabetic() {
                        if d == 'm' {
                            style.apply(&seq);
                        }
                        break;
                    }
                    seq.push(d);
                }
            }
            continue;
        }
        if !seen_mark {
            seen_mark = Some(c) == mark;
            continue;
        }
        if !c.is_whitespace() {
            seen_text = true;
            if !style.is_muted(accept_styled) {
                has_non_muted = true;
            }
        }
    }
    (has_non_muted, seen_mark && seen_text)
}

/// Whether every non-whitespace character after `mark` across a 1..N-line wrapped block is rendered in styled
/// placeholder ANSI (SGR 2, SGR 90, 256-color `38;5;n`, 24-bit `38;2;r;g;b`, or combined `2;38;...`),
/// carrying SGR state across wrapped terminal rows.
pub(crate) fn block_after_mark_is_all_styled(mark: char, block: &[String]) -> bool {
    let Some((first, rest)) = block.split_first() else { return false };
    let mut style = SgrMuted::default();
    let (bad, mut seen_text) = scan_muted_line(first, Some(mark), true, &mut style);
    if bad {
        return false;
    }
    for line in rest {
        let (bad_cont, seen_cont) = scan_muted_line(line, None, true, &mut style);
        if bad_cont {
            return false;
        }
        seen_text |= seen_cont;
    }
    seen_text
}

/// Whether a trimmed screen line cleanly separates prior conversation output from a live input box.
pub(crate) fn is_history_boundary(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return true;
    }
    // Only Unicode TUI box-drawing borders separate history from the composer; ASCII `---` / `___` can appear inside
    // Markdown or YAML multi-line drafts and must not terminate the draft walk.
    if trimmed.chars().count() >= 3
        && trimmed.chars().all(|c| {
            matches!(
                c,
                '─' | '━' | '═' | '┄' | '┈' | '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘' | '┬' | '┴' | '┼'
            )
        })
    {
        return true;
    }
    if let Some(first) = trimmed.chars().next() {
        if matches!(first, '•' | '●' | '⎿' | '⏺') {
            return true;
        }
        if matches!(first, '✓' | '✗' | '✕' | '✔' | '✖') {
            let rest = &trimmed[first.len_utf8()..];
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                return true;
            }
        }
    }
    false
}

/// A prompt recognized only from the screen (the gates at startup)
#[derive(Clone, Debug, PartialEq)]
pub struct Gate {
    /// The lines above the options ("Folder access · /p/api · Trust this folder? …")
    pub title: String,
    pub opts: Vec<String>,
    /// Which one is highlighted now (from 0)
    pub at: usize,
}

/// "› 1. Trust and continue", "  2. Quit": there may be a highlight mark in front
static OPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*([›❯>▶]\s*)?(\d)\.\s+(\S.*?)\s*$").unwrap());

/// The run of consecutive options at the very bottom of the screen, numbered in order from 1 (at least two), and the few
/// lines above it. None if it can't be recognized
pub fn gate(lines: &[String]) -> Option<Gate> {
    let rows: Vec<&str> = lines.iter().map(|l| l.as_str()).filter(|l| !l.trim().is_empty()).collect();
    let tail = &rows[rows.len().saturating_sub(16)..];
    let end = tail.iter().rposition(|l| OPT.is_match(l))? + 1;
    let mut start = end - 1;
    while start > 0 && OPT.is_match(tail[start - 1]) {
        start -= 1;
    }
    let (mut opts, mut at) = (vec![], 0);
    for (i, l) in tail[start..end].iter().enumerate() {
        let c = OPT.captures(l)?;
        if c[2].parse::<usize>().ok()? != i + 1 {
            return None;
        }
        if c.get(1).is_some() {
            at = i;
        }
        opts.push(c[3].to_string());
    }
    if opts.len() < 2 {
        return None;
    }
    let title: Vec<&str> = tail[start.saturating_sub(3)..start].iter().map(|l| l.trim()).collect();
    Some(Gate { title: title.join(" · "), opts, at })
}

/// Move to the nth (from 1), then press Enter
pub(crate) fn gate_keys(g: &Gate, n: usize) -> Vec<Key> {
    let to = n - 1;
    let mut keys = if to > g.at { vec![Key::Down; to - g.at] } else { vec![Key::Up; g.at - to] };
    keys.push(Key::Enter);
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sgr_turns_dim_on_and_off() {
        assert!(sgr_dim("2", false) && sgr_dim("1;2", false) && !sgr_dim("0", true) && !sgr_dim("22", true) && !sgr_dim("", true));
        assert!(!sgr_dim("38;5;2", false) && sgr_dim("38;5;8;2", false));
        assert_eq!(plain("\x1b[1m›\x1b[0m hi"), "› hi");
    }

    #[test]
    fn a_spinner_at_the_start_of_the_pane_title_means_working() {
        assert!(spinning("⠋ 修登录") && spinning("⠸ | api") && !spinning("✳ 修登录") && !spinning(""));
    }

    #[test]
    fn adjacent_prompts_of_other_tools_keep_the_dim_only_rule() {
        let l = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Codex adjacent prompts (no blank separator) preserve the dim-only rule.
        assert_eq!(draft('›', &l(&["› previous", "›"])), Some(false));
        assert_eq!(draft('›', &l(&["› previous", "› \x1b[2mAsk Codex to do anything\x1b[22m"])), Some(false));
        assert_eq!(draft('›', &l(&["› previous", "› \x1b[90mgray text not dim\x1b[39m"])), Some(true));
        assert_eq!(draft('›', &l(&["› previous", "› \x1b[38;2;78;101;86mpainted not dim\x1b[0m"])), Some(true));
        // Claude adjacent prompts (no blank separator) preserve the dim-only rule.
        assert_eq!(draft('❯', &l(&["❯ previous", "❯"])), Some(false));
        assert_eq!(draft('❯', &l(&["❯ previous", "❯ \x1b[2mTry \"fix\"\x1b[0m"])), Some(false));
        assert_eq!(draft('❯', &l(&["❯ previous", "❯ \x1b[90mgray text not dim\x1b[39m"])), Some(true));
        assert_eq!(draft('❯', &l(&["❯ previous", "❯ \x1b[38;5;42mpainted not dim\x1b[0m"])), Some(true));
        assert_eq!(draft('❯', &l(&["Loading…"])), None);
    }
}
