//! One viewer's searchable snapshot. Only immutable rows cross into a view. The
//! complete hit set stays here, independent of UI filters, limits and selection.

use std::cell::{OnceCell, RefCell};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;

use super::score::{WEIGHTS, fields, recent, terms};
use super::search::Entry;

/// Do not persist this index. It includes the caller's private annotations.
#[derive(Default)]
pub struct SearchIndex {
    rows: Vec<Arc<Entry>>,
    by_id: HashMap<String, usize>,
    text: OnceCell<Vec<SearchText>>,
    previous: RefCell<Option<Matches>>,
}

impl PartialEq for SearchIndex {
    fn eq(&self, other: &Self) -> bool {
        self.rows == other.rows
    }
}

impl From<Vec<Entry>> for SearchIndex {
    fn from(entries: Vec<Entry>) -> Self {
        let mut index = Self::default();
        index.rows.reserve(entries.len());
        index.by_id.reserve(entries.len());
        for entry in entries {
            index.push(entry);
        }
        index
    }
}

struct Matches {
    terms: Vec<String>,
    hits: Vec<(usize, u32)>,
}

/// A cheap handle into the snapshot. The caller decides which matches to display.
#[derive(Clone, Copy)]
pub struct Match<'a> {
    pub row: &'a Arc<Entry>,
    pub score: u32,
}

impl<'a> Match<'a> {
    pub fn rank(&self) -> (Reverse<u32>, (Reverse<u64>, &'a str)) {
        (Reverse(self.score), recent(&self.row.card))
    }
}

impl SearchIndex {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn rows(&self) -> &[Arc<Entry>] {
        &self.rows
    }

    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.by_id.get(id).map(|&i| self.rows[i].as_ref())
    }

    pub fn push(&mut self, entry: Entry) {
        if self.by_id.contains_key(&entry.card.id) {
            return;
        }
        self.by_id.insert(entry.card.id.clone(), self.rows.len());
        if let Some(text) = self.text.get_mut() {
            text.push(SearchText::new(&entry));
        }
        self.rows.push(Arc::new(entry));
        *self.previous.get_mut() = None;
    }

    /// A late patch must never resurrect a registration removed from this snapshot.
    pub fn replace(&mut self, entry: Entry) -> bool {
        let Some(&pos) = self.by_id.get(&entry.card.id) else { return false };
        if *self.rows[pos] == entry {
            return false;
        }
        if let Some(text) = self.text.get_mut() {
            text[pos] = SearchText::new(&entry);
        }
        self.rows[pos] = Arc::new(entry);
        *self.previous.get_mut() = None;
        true
    }

    pub fn remove(&mut self, id: &str) {
        let Some(pos) = self.by_id.remove(id) else { return };
        self.rows.swap_remove(pos);
        if let Some(row) = self.rows.get(pos) {
            self.by_id.insert(row.card.id.clone(), pos);
        }
        if let Some(text) = self.text.get_mut() {
            text.swap_remove(pos);
        }
        *self.previous.get_mut() = None;
    }

    /// Unsorted so several sources can be combined before ranking. The first
    /// query builds the normalized fields. Ordinary browsing pays no text cost.
    pub fn matches(&self, query: &str) -> Vec<Match<'_>> {
        let words = terms(query);
        if words.is_empty() {
            return self.rows.iter().map(|row| Match { row, score: 0 }).collect();
        }
        let docs = self.text.get_or_init(|| SearchText::build(&self.rows));
        let mut cache = self.previous.borrow_mut();
        if cache.as_ref().is_none_or(|c| c.terms != words) {
            // Test normalized terms, not raw byte prefixes. Appending a character
            // can change Unicode lowercasing, and new words may reorder the query.
            let hits = if let Some(old) = cache.take()
                && old.terms.iter().all(|term| words.iter().any(|w| w.contains(term)))
            {
                let mut hits = old.hits;
                hits.retain_mut(|(i, points)| {
                    let Some(score) = docs[*i].score(&words) else { return false };
                    *points = score;
                    true
                });
                hits
            } else {
                docs.iter().enumerate().filter_map(|(i, doc)| Some((i, doc.score(&words)?))).collect()
            };
            *cache = Some(Matches { terms: words, hits });
        }
        cache.as_ref().unwrap().hits.iter().map(|&(i, score)| Match { row: &self.rows[i], score }).collect()
    }
}

// Terms never contain whitespace. A space between fields prevents a substring
// spanning two paths or messages. Lowercase each field independently.
#[derive(Default)]
struct SearchText([String; WEIGHTS.len()]);

impl SearchText {
    fn build(rows: &[Arc<Entry>]) -> Vec<Self> {
        let build = |chunk: &[Arc<Entry>]| chunk.iter().map(|e| Self::new(e)).collect::<Vec<_>>();
        // Avoid thread startup for small snapshots. Join in row order so
        // normalized fields and the by-id table share the same positions.
        if rows.len() < 4096 {
            return build(rows);
        }
        let size = rows.len().div_ceil(super::MAX_SEARCH_WORKERS);
        std::thread::scope(|scope| {
            let (first, rest) = rows.split_at(size);
            let jobs: Vec<_> = rest.chunks(size).map(|chunk| scope.spawn(move || build(chunk))).collect();
            let mut docs = build(first);
            docs.reserve(rest.len());
            for job in jobs {
                docs.extend(job.join().unwrap());
            }
            docs
        })
    }

    fn new(entry: &Entry) -> Self {
        let mut doc = Self::default();
        fields(entry, |_, weight, text| {
            if !text.is_empty() {
                let group = &mut doc.0[weight as usize];
                if group.is_empty() {
                    *group = text.to_lowercase();
                } else {
                    group.push(' ');
                    group.push_str(&text.to_lowercase());
                }
            }
        });
        doc
    }

    fn score(&self, terms: &[String]) -> Option<u32> {
        terms.iter().map(|term| self.0.iter().position(|group| group.contains(term)).map(|i| WEIGHTS[i])).sum()
    }
}
