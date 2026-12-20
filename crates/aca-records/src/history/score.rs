//! One field schema for the compact in-memory index and detailed CLI hits.
//! Each distinct term contributes only its strongest field weight.

use std::cmp::Reverse;
use std::ops::ControlFlow;

use super::card::{Card, Record};
use super::search::{Entry, Hit};

pub(super) fn terms(text: &str) -> Vec<String> {
    let mut terms = text.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>();
    terms.sort_unstable();
    terms.dedup();
    terms
}

pub(super) fn recent(c: &Card) -> (Reverse<u64>, &str) {
    (Reverse(c.active_at.max(c.history_at)), &c.id)
}

// Keep detailed CLI matches and the compact UI index on one field schema.
// The index searches these groups in decreasing score order.
#[derive(Clone, Copy)]
pub(super) enum Weight {
    Title,
    Path,
    Label,
    Context,
    Reply,
}

pub(super) const WEIGHTS: [u32; 5] = [10, 6, 5, 4, 2];

pub(super) fn fields(entry: &Entry, mut field: impl FnMut(&'static str, Weight, &str)) {
    let c = &entry.card;
    field("title", Weight::Title, &c.title);
    for file in &c.files {
        field("files", Weight::Path, file);
    }
    field("branch", Weight::Path, &c.branch);
    field("dir", Weight::Path, &c.dir);
    field("group", Weight::Label, &c.group);
    field("tool", Weight::Label, &c.tool);
    field("account", Weight::Label, &c.account);
    field("host", Weight::Context, &c.host);
    for task in &entry.tasks {
        field("tasks", Weight::Label, task);
    }
    field("note", Weight::Label, &entry.note);
    field("first_prompt", Weight::Context, &c.first_prompt);
    field("last_reply", Weight::Reply, &c.last_reply);
}

// Each term scores once at its strongest field. A body can supply a
// missing term for one point, but cannot outscore any existing field.
const BODY: u32 = 1;

pub(super) struct CardScore {
    weights: Vec<u32>,
    matched_fields: Vec<&'static str>,
    snippet: String,
    full_turn: Option<usize>,
}

impl CardScore {
    pub(super) fn new(entry: &Entry, terms: &[String]) -> Self {
        let mut score = Self { weights: vec![0; terms.len()], matched_fields: Vec::new(), snippet: String::new(), full_turn: None };
        fields(entry, |name, weight, text| {
            if text.is_empty() || terms.is_empty() {
                return;
            }
            let lower = text.to_lowercase();
            for (term, best) in terms.iter().zip(&mut score.weights) {
                if let Some(i) = lower.find(term) {
                    *best = (*best).max(WEIGHTS[weight as usize]);
                    if score.matched_fields.last() != Some(&name) {
                        score.matched_fields.push(name);
                    }
                    if score.snippet.is_empty() {
                        score.snippet = excerpt(text, &lower[..i]);
                    }
                }
            }
        });
        score
    }

    pub(super) fn missing(&self) -> bool {
        self.weights.contains(&0)
    }

    /// The exact final score if all remaining terms are found in the body.
    pub(super) fn score_if_complete(&self) -> u32 {
        self.weights.iter().map(|w| (*w).max(BODY)).sum()
    }

    pub(super) fn check_body(&mut self, record: &Record, terms: &[String]) {
        // Discard partial matches if a damaged tail prevents a complete match.
        let mut found = self.weights.clone();
        let mut passage = None;
        let result = record.stream(|turn| {
            for text in [&turn.prompt, &turn.reply] {
                let lower = text.to_lowercase();
                for (term, best) in terms.iter().zip(&mut found) {
                    if let Some(i) = lower.find(term) {
                        if *best == 0 || passage.is_none() {
                            passage = Some((turn.number, excerpt(text, &lower[..i])));
                        }
                        *best = (*best).max(BODY);
                    }
                }
                if passage.is_some() && !found.contains(&0) {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        });
        if result.is_some()
            && let Some((n, text)) = passage
        {
            self.weights = found;
            self.matched_fields.push("transcript");
            self.full_turn = Some(n);
            self.snippet = text;
        }
    }

    pub(super) fn hit(self, entry: Entry) -> Hit {
        Hit {
            card: entry.card,
            tasks: entry.tasks,
            note: entry.note,
            score: self.weights.iter().sum(),
            matched_fields: self.matched_fields,
            snippet: self.snippet,
            full_turn: self.full_turn,
        }
    }
}

fn excerpt(text: &str, prefix: &str) -> String {
    let start = prefix.chars().count().saturating_sub(48);
    let window: String = text.chars().skip(start).take(160).collect();
    window.split_whitespace().collect::<Vec<_>>().join(" ")
}
