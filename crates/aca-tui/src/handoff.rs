//! A handoff adds an instruction to a live reference. The new agent decides which turns to read.
//! Creating it never needs the vendor log, a second model call or a transcript export.
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crate::create::NewReq;
use crate::ops::Outcome;

mod text;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Source {
    pub id: String,
    pub title: String,
    /// A pre-existing draft and the purpose of this particular handoff stay separate.
    pub note: Option<String>,
    pub goal: String,
}

impl Source {
    /// Apply delivery to the latest drafts, consistently for the CLI and the background UI job.
    pub fn finish(&self, notes: &mut crate::notes::Notes, outcome: &mut Outcome) {
        let (id, msg, pending) = match outcome {
            Outcome::Made { id, msg } => (id.as_str(), msg, None),
            Outcome::Handed { id, msg, note } => (id.as_str(), msg, Some((id.as_str(), note.as_str()))),
            _ => return,
        };
        if let Err(e) = notes.handoff(&self.id, self.note.as_deref(), pending) {
            *msg = text::draft_error(id, pending.is_some(), &e);
        }
    }

    pub fn prompt(&self) -> String {
        let reference = crate::data::reference_text(&self.id, &self.title, false);
        let mut text = text::prompt(&reference);
        for (label, body) in [(text::DRAFT, self.note.as_deref().unwrap_or_default()), (text::GOAL, self.goal.as_str())] {
            let body = body.trim();
            if !body.is_empty() {
                let _ = write!(text, "\n\n{label}\n{body}");
            }
        }
        text
    }
}

/// Honour the caller's deadline (e.g. a Rex action). A failed send leaves an editable draft.
pub fn run_within(from: &Source, req: &NewReq, by: Option<Instant>) -> Outcome {
    let id = match crate::create::from_reference(req, &from.id) {
        Ok(made) => made.id,
        Err(e) => return Outcome::Failed(text::create_error(&e)),
    };
    let msg = from.prompt();
    let wait = by.map_or(Duration::from_secs(60), |t| t.saturating_duration_since(Instant::now()));
    let target = crate::create::resolved_backend(req.backend);
    let sent = aca_core::store::Store::open_scoped()
        .and_then(|store| aca_core::session::send_fresh_on(&store, &aca_core::config::load(), &id, &msg, wait, target));
    match sent {
        Ok(()) => Outcome::Made { msg: text::SENT.to_string(), id },
        Err(e) => Outcome::Handed { msg: text::send_error(&e), id, note: msg },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_uses_only_the_aca_reference_and_separates_the_goal_from_the_source_draft() {
        let mut src = Source { id: "123abc".into(), title: "修登录".into(), ..Default::default() };
        let text = src.prompt();
        assert!(text.contains("[aca:123abc 修登录]") && text.contains("aca output '123abc' --recent"));
        assert!(!text.contains("原便签") && !text.contains("接下来") && !text.contains(".jsonl"));
        assert!(!text.contains("read_ref"));
        src.note = Some("  保留原接口 ".into());
        src.goal = " 补并发测试 ".into();
        assert!(src.prompt().ends_with("\n\n原便签\n保留原接口\n\n接下来\n补并发测试"));
        let en = aca_core::i18n::with(aca_core::i18n::Lang::En, || src.prompt());
        assert!(en.starts_with("Continue the work from [aca:123abc 修登录] (aca output '123abc' --recent)."));
        assert!(en.ends_with("\n\nOriginal draft\n保留原接口\n\nNext step\n补并发测试"));
        for message in [text, en] {
            assert_eq!(message.matches("[aca:").count(), 1);
            assert!(!message.contains("{reference}"));
        }
    }
}
