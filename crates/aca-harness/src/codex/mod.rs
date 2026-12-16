//! Pure Codex adapter helpers: launch arguments, hook flags, turn-end parsing, and rollout decoding.

mod dialog;
mod launch;
mod turn;
mod usage;

pub use dialog::{DialogEntry, DialogRole, FileChange, parse_dialog_line};
pub use launch::{HOOK_EVENTS, LaunchPlan, StartMode, hook_flag, launch_argv, mcp_flag};
pub use turn::{last_reply, last_turn_end};
pub use usage::{UsageLine, XCredits, XInfo, XRate, XUsage, XWin, parse_rate_line, parse_usage_line};
