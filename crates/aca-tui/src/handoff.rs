//! A handoff adds an instruction to a live reference. The new agent decides which turns to read.
//! Creating it never needs the vendor log, a second model call or a transcript export.
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crate::create::NewReq;
use crate::ops::Outcome;
use aca_core::{t, tr};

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
            *msg = if pending.is_some() {
                tr!("{id} 已新建，交接未发送，保存便签失败 · {e}", "{id} created, handoff unsent, draft save failed · {e}")
            } else {
                tr!("{id} 已接收交接，清除原便签失败 · {e}", "{id} received the handoff, original draft cleanup failed · {e}")
            };
        }
    }

    pub fn prompt(&self, native: bool) -> String {
        let reference = crate::data::reference_text(&self.id, &self.title, native);
        let mut text = tr!("接手 {reference} 的工作。\n", "Continue the work from {reference}.\n");
        text.push_str(if native {
            t!("用 read_ref 按需读取原会话。", "Read the source as needed with read_ref. ")
        } else {
            t!(
                "按需读取原会话（--first 3、--search 关键词、--turns 起..止、--files）。",
                "Read the source as needed (--first 3, --search TEXT, --turns START..END, --files). "
            )
        });
        text.push_str(t!(
            "核对当前工作区后继续。不要操作原会话。若仍有待用户决定的问题，先询问用户。",
            "Check the current workspace and continue. Leave the original session alone. Ask the user about any unresolved decision first."
        ));
        if let Some(note) = self.note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            let _ = write!(text, "\n\n{}\n{note}", t!("原便签", "Original draft"));
        }
        let goal = self.goal.trim();
        if !goal.is_empty() {
            let _ = write!(text, "\n\n{}\n{goal}", t!("接下来", "Next step"));
        }
        text
    }
}

/// Honour the caller's deadline (e.g. a Rex action). A failed send leaves an editable draft.
pub fn run_within(from: &Source, req: &NewReq, by: Option<Instant>) -> Outcome {
    let id = match crate::create::from_reference(req, &from.id) {
        Ok(made) => made.id,
        Err(e) => return Outcome::Failed(tr!("新建失败:{e}", "creating it failed: {e}")),
    };
    let msg = from.prompt(crate::data::can_read_ref(&id));
    let wait = by.map_or(Duration::from_secs(60), |t| t.saturating_duration_since(Instant::now()));
    let target = crate::create::resolved_backend(req.backend);
    let sent = aca_core::store::Store::open_scoped()
        .and_then(|store| aca_core::session::send_fresh_on(&store, &aca_core::config::load(), &id, &msg, wait, target));
    match sent {
        Ok(()) => Outcome::Made { msg: t!("已发送交接说明", "handoff sent").into(), id },
        Err(e) => Outcome::Handed {
            msg: tr!("发送失败:{e} · 交接说明已存入便签,s 回话发出", "not sent: {e} · the draft has it, s replies with it"),
            id,
            note: msg,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_uses_only_the_aca_reference_and_separates_the_goal_from_the_source_draft() {
        let mut src = Source { id: "123abc".into(), title: "修登录".into(), ..Default::default() };
        let text = src.prompt(false);
        assert!(text.contains("[aca:123abc 修登录]") && text.contains("aca output '123abc' --recent"));
        assert!(!text.contains("原便签") && !text.contains("接下来") && !text.contains(".jsonl"));
        let native = src.prompt(true);
        assert!(native.contains("[aca:123abc 修登录]") && native.contains("read_ref") && !native.contains("aca output"));
        src.note = Some("  保留原接口 ".into());
        src.goal = " 补并发测试 ".into();
        assert!(src.prompt(false).ends_with("\n\n原便签\n保留原接口\n\n接下来\n补并发测试"));
    }
}
