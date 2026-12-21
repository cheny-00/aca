use aca_core::i18n::{Lang, Tr, lang};
use aca_core::tr;

pub(super) const DRAFT: Tr = Tr::new("原便签", "Original draft");
pub(super) const GOAL: Tr = Tr::new("接下来", "Next step");
pub(super) const SENT: Tr = Tr::new("已发送交接说明", "handoff sent");

pub(super) fn prompt(reference: &str) -> String {
    let mut message = match lang() {
        Lang::Zh => format!(include_str!("zh.txt"), reference = reference),
        Lang::En => format!(include_str!("en.txt"), reference = reference),
    };
    message.truncate(message.trim_end().len());
    message
}

pub(super) fn create_error(e: &str) -> String {
    tr!("新建失败，{e}", "Could not create the session. {e}")
}

pub(super) fn send_error(e: &str) -> String {
    tr!("发送失败，{e}。已存入便签，按 s 发出", "Could not send the handoff. {e}. Press s to send the saved draft.")
}

pub(super) fn draft_error(id: &str, pending: bool, e: &std::io::Error) -> String {
    if pending {
        tr!("{id} 已新建，交接未发送，保存便签失败 · {e}", "{id} created, handoff unsent, draft save failed · {e}")
    } else {
        tr!("{id} 已接收交接，清除原便签失败 · {e}", "{id} received the handoff, original draft cleanup failed · {e}")
    }
}
