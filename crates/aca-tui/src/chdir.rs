//! Changing a registered session's working directory (`C` in the main list):
//! typed modal state, path-box editing/completion matching `Draft`, and fzf picker request.
//! All business-rule gates remain in `aca_core::session::chdir`; this module does no gate checks.

use std::path::Path;

use aca_core::{t, tr};
use aca_records::words::tilde;

use crate::create::expand;
use crate::data::{Session, State};
use crate::ops::Target;

/// Pending fzf directory picker request triggered by `Down` / `^F` inside `C`.
#[derive(Clone, Debug, PartialEq)]
pub struct ChdirPick {
    pub what: String,
    pub query: String,
}

/// Typed modal state for `C` (held directly on `App`, never behind `dyn Overlay`).
#[derive(Clone, Debug, PartialEq)]
pub struct ChdirDraft {
    pub t: Target,
    /// Currently registered directory of the session.
    pub old_dir: String,
    /// True when the registered directory no longer exists on disk (still allowed to submit).
    pub old_gone: bool,
    /// New directory text in the input box.
    pub text: String,
    /// Toggle: false = keep conversation, true = start fresh (`--fresh`).
    pub fresh: bool,
    /// Non-empty when interrupting a running or asking session requires confirmation (same wording as `R`).
    pub why: String,
    /// Hint / core error shown below the input box.
    pub hint: String,
    /// Tab-completion directory candidates (cleared on edit).
    pub menu: Vec<String>,
    menu_head: String,
    pub sel: Option<usize>,
}

fn home() -> String {
    std::env::var("HOME").ok().filter(|v| !v.is_empty()).unwrap_or_default()
}

fn dirs_like(base: &str, prefix: &str) -> Vec<String> {
    let lower = prefix.to_lowercase();
    let mut names: Vec<String> = std::fs::read_dir(base)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.to_lowercase().starts_with(&lower) && (prefix.starts_with('.') || !n.starts_with('.')))
                .collect()
        })
        .unwrap_or_default();
    names.sort_by_key(|n| n.to_lowercase());
    names
}

fn common_prefix(many: &[String]) -> String {
    let first: Vec<char> = many[0].chars().collect();
    let n = many
        .iter()
        .skip(1)
        .fold(first.len(), |n, m| first.iter().zip(m.chars()).take(n).take_while(|(a, b)| **a == *b).count());
    first[..n].iter().collect()
}

pub fn interrupt_reason(state: State) -> String {
    match state {
        State::Running => t!("正在运行,将被中断", "it's running; this interrupts it"),
        State::Ask => t!("正在等待回应,将被中断", "it's waiting for your choice; this interrupts it"),
        _ => "",
    }
    .into()
}

impl ChdirDraft {
    pub fn new(t: Target, s: &Session) -> Self {
        let old_dir = s.dir.clone();
        let old_gone = old_dir.is_empty() || !Path::new(&old_dir).is_dir();
        let text = if old_dir.is_empty() { "~/".into() } else { tilde(&old_dir) };
        let why = interrupt_reason(s.state);
        Self {
            t,
            old_dir,
            old_gone,
            text,
            fresh: false,
            why,
            hint: String::new(),
            menu: vec![],
            menu_head: String::new(),
            sel: None,
        }
    }

    pub fn expanded_dir(&self) -> Result<String, String> {
        if self.text.trim().is_empty() {
            return Err(t!("路径不能为空", "the path is empty").into());
        }
        Ok(expand(&self.text))
    }

    pub fn pick_request(&self) -> ChdirPick {
        let query = if !self.old_dir.is_empty() && expand(&self.old_dir) == expand(&self.text) {
            String::new()
        } else {
            let t = tilde(&expand(&self.text));
            t.trim_start_matches('~').split('/').filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
        };
        ChdirPick { what: self.t.title.clone(), query }
    }

    fn edited(&mut self) {
        self.hint.clear();
        self.menu.clear();
        self.sel = None;
    }

    pub fn push(&mut self, c: char) {
        let accept = c == '/' && self.sel.is_some() && self.text.ends_with('/');
        if !accept {
            self.text.push(c);
        }
        self.edited();
    }

    pub fn backspace(&mut self) {
        self.text.pop();
        self.edited();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.edited();
    }

    pub fn accept(&mut self) {
        self.menu.clear();
        self.sel = None;
    }

    pub fn toggle_fresh(&mut self) {
        self.fresh = !self.fresh;
        self.hint.clear();
    }

    /// Fill from fzf `→` (keep typing under the picked directory).
    pub fn set_dir(&mut self, dir: &str) {
        self.text = format!("{}/", dir.trim_end_matches('/'));
        self.edited();
    }

    /// Fill from fzf `⏎` (exact picked directory).
    pub fn set_dir_exact(&mut self, dir: &str) {
        self.text = dir.to_string();
        self.edited();
    }

    pub fn kill_segment(&mut self) {
        let t = self.text.trim_end_matches('/');
        self.text = match t.rfind('/') {
            Some(i) => t[..=i].to_string(),
            None => String::new(),
        };
        self.edited();
    }

    pub fn complete(&mut self) {
        if !self.cycle(1) {
            self.complete_fresh();
        }
    }

    pub fn complete_back(&mut self) {
        if !self.cycle(-1) {
            self.complete_fresh();
        }
    }

    fn cycle(&mut self, step: isize) -> bool {
        if self.menu.is_empty() {
            return false;
        }
        let n = self.menu.len() as isize;
        let i = match self.sel {
            None if step > 0 => 0,
            None => n - 1,
            Some(i) => (i as isize + step).rem_euclid(n),
        } as usize;
        self.sel = Some(i);
        self.text = format!("{}{}/", self.menu_head, self.menu[i]);
        true
    }

    fn complete_fresh(&mut self) {
        self.edited();
        if self.text == "~" {
            self.text.push('/');
            return;
        }
        let (head, prefix) = match self.text.rfind('/') {
            Some(i) => (self.text[..=i].to_string(), self.text[i + 1..].to_string()),
            None => (String::new(), self.text.clone()),
        };
        let base = if head.is_empty() { home() } else { expand(&head) };
        let names = dirs_like(&base, &prefix);
        match names.as_slice() {
            [] => self.hint = tr!("{} 下没有以 {prefix} 开头的目录", "no directory starting with {prefix}… under {}", tilde(&base)),
            [one] => self.text = format!("{head}{one}/"),
            many => {
                let common = common_prefix(many);
                if common.chars().count() >= prefix.chars().count() {
                    self.text = format!("{head}{common}");
                }
                self.menu = many.to_vec();
                self.menu_head = head;
            }
        }
    }
}
