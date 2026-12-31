//! Antigravity CLI 1.5.16 (macOS). A command in the per-launch settings receives JSON on
//! stdin whenever any title field changes. Its stdout becomes the pane title. A new conversation
//! gets its ID after startup; a resumed one does not emit SessionStart. Denial, Esc and a finished
//! `/compact` all return to idle without a Stop hook. Only the transcript in antigravity-cli/brain
//! has the reply, and the checkpoint that tells a compaction from an interrupt.
//! agy 1.6+ loads session-scoped MCP plugins from `--add-dir` (`cache/peer-agy`) without
//! changing the project `pwd`.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{Agent, ComposerCheck, Events, How, Live, lifecycle};
use crate::config::Tool;
use crate::key::Key;
use crate::paths::{self, Res};
use crate::runtime::{AgyTitle, Run};
use crate::screen::Seen;
use crate::store::Session;

mod readonly;

pub struct Agy;

/// Subscription windows from a title redraw, independent of its lifecycle fields.
pub struct Limits {
    pub plan: String,
    pub windows: Vec<(&'static str, f64, i64)>,
}

impl Limits {
    pub fn from_title(v: &Value) -> Option<Self> {
        let quota = v.get("quota")?.as_object()?;
        let mut windows = vec![];
        for (key, label) in [("gemini-5h", "5h"), ("gemini-weekly", "7d"), ("3p-5h", "3p 5h"), ("3p-weekly", "3p 7d")] {
            let Some(w) = quota.get(key) else { continue };
            // Newer agy versions omit reset_time on unused buckets (older builds emitted 1970-01-01).
            let Some(reset) = w.get("reset_time").and_then(Value::as_str).filter(|r| !r.is_empty()) else {
                continue;
            };
            if key.starts_with("3p-") && reset.starts_with("1970-") {
                continue;
            }
            let Some(remaining) = w.get("remaining_fraction").and_then(Value::as_f64).filter(|n| (0.0..=1.0).contains(n)) else {
                continue;
            };
            let Some(reset_ts) = paths::iso(reset) else {
                continue;
            };
            windows.push((label, (1.0 - remaining) * 100.0, reset_ts as i64));
        }
        (!windows.is_empty()).then(|| Self { plan: v["plan_tier"].as_str().unwrap_or_default().into(), windows })
    }

    pub(crate) fn fingerprint(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        self.plan.hash(&mut hash);
        for (label, used, reset) in &self.windows {
            (label, used.to_bits(), reset).hash(&mut hash);
        }
        hash.finish()
    }
}

fn transcript(home: &Path, id: &str) -> Option<PathBuf> {
    (Path::new(id).file_name()?.to_str()? == id)
        .then(|| home.join(".gemini/antigravity-cli/brain").join(id).join(".system_generated/logs/transcript_full.jsonl"))
}

/// Where conversation `id`'s full record is (it needn't exist yet); None for an id that isn't a plain name
pub fn transcript_of(id: &str) -> Option<PathBuf> {
    transcript(&paths::home(), id)
}

fn title_in(home: &Path, r: &Run) -> Option<String> {
    if let Some(title) = Agy.live_title(r, "") {
        return Some(title);
    }
    let id = r.agy.as_ref().map(|s| &s.conversation_id).filter(|id| !id.is_empty()).unwrap_or(&r.conv);
    if id.is_empty() {
        return None;
    }
    readonly::title(&home.join(".gemini/antigravity-cli/conversation_summaries.db"), id)
}

/// The newest user input and what came after it.
#[derive(Debug, PartialEq)]
struct Turn {
    prompt: String,
    reply: Option<String>,
    /// A `/compact` whose checkpoint was written: it finished compacting, and has no reply.
    compacted: bool,
}

/// Stop at the newest user input even if this turn has no assistant text yet.
fn last_turn(path: &Path) -> Option<Turn> {
    let len = path.metadata().ok()?.len();
    let mut bytes = 64 * 1024;
    loop {
        let tail = super::tail(path.to_str()?, bytes)?;
        let (mut reply, mut checkpoint) = (None, false);
        for line in tail.lines().rev() {
            let Ok(step) = serde_json::from_str::<Value>(line) else { continue };
            let content = step["content"].as_str().unwrap_or("");
            match step["type"].as_str() {
                Some("USER_INPUT") => {
                    let prompt = content.split_once("<USER_REQUEST>").and_then(|(_, t)| t.split_once("</USER_REQUEST>"));
                    let prompt = prompt.map_or("", |(p, _)| p.trim());
                    // Compacting on its own mid-turn writes a checkpoint too, then carries on with a reply.
                    let compact = prompt.strip_prefix("/compact").is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace));
                    return Some(Turn { prompt: prompt.into(), compacted: compact && checkpoint && reply.is_none(), reply });
                }
                Some("PLANNER_RESPONSE") if reply.is_none() && !content.trim().is_empty() => reply = Some(content.to_string()),
                Some("CHECKPOINT") => checkpoint = true,
                _ => {}
            }
        }
        if bytes >= len {
            return None;
        }
        bytes = bytes.saturating_mul(2).min(len);
    }
}

impl AgyTitle {
    pub(crate) fn pane_title(&self, r: &Run) -> String {
        let title = if r.locked {
            &r.named
        } else if let Some(title) = self.conversation_title.as_deref().filter(|s| !s.trim().is_empty()) {
            title
        } else if !r.auto_title.is_empty() {
            &r.auto_title
        } else {
            &r.named
        };
        title.chars().filter(|c| !c.is_control()).collect()
    }

    /// Keep each translated payload alongside its events: the hook runner also needs it for inbox delivery.
    pub(crate) fn apply(self, r: &mut Run, home: &Path, now: u64) -> Vec<(Value, Events)> {
        self.hooks(r, home)
            .into_iter()
            .map(|v| {
                let events = lifecycle::apply(r, &v, now);
                (v, events)
            })
            .collect()
    }

    fn hooks(self, r: &mut Run, home: &Path) -> Vec<Value> {
        let mut hooks = Vec::new();
        if r.agy.as_ref() == Some(&self) {
            return hooks;
        }
        let prev = r.agy.take().unwrap_or_default();
        let id = &self.conversation_id;
        let path = transcript(home, id);
        let turn = std::cell::LazyCell::new(|| path.as_deref().and_then(last_turn));
        let running = |s: &str| matches!(s, "working" | "tool_use" | "reviewing");
        let changed = !id.is_empty() && id != &prev.conversation_id;
        let same_turn = running(&prev.agent_state) && !(changed && !prev.conversation_id.is_empty());
        // The first working redraw can precede both the ID and the USER_INPUT write.
        if same_turn
            && r.prompt.is_empty()
            && let Some(t) = turn.as_ref()
        {
            r.prompt = crate::runtime::clip(&t.prompt, 400);
        }
        if changed {
            let mut start = json!({"hook_event_name":"SessionStart", "session_id":id, "transcript_path":path});
            // The first ID can arrive after the first working redraw. Keep that turn open.
            if same_turn {
                start["source"] = json!("compact");
            }
            hooks.push(start);
        }
        let state = self.agent_state.as_str();
        if matches!(state, "working" | "tool_use") && !same_turn {
            r.agy_previous_command = 0;
            hooks.push(json!({"hook_event_name":"UserPromptSubmit", "prompt":turn.as_ref().map(|t| t.prompt.as_str()).unwrap_or_default()}));
        }
        if self.tool_confirmation_pending == Some(true) && (prev.tool_confirmation_pending != Some(true) || !same_turn) {
            r.agy_confirmation += 1;
            hooks.push(json!({"hook_event_name":"PermissionRequest"}));
        } else if state == "working" && (prev.tool_confirmation_pending == Some(true) || prev.agent_state == "reviewing") {
            hooks.push(json!({"hook_event_name":"PostToolUse"}));
        }
        if state != prev.agent_state {
            match state {
                // These states were documented but absent from the 1.5.16 captures; infer no reason or keys.
                "reviewing" => hooks.push(json!({"hook_event_name":"Notification", "notification_type":"elicitation_dialog"})),
                "error" => hooks.push(json!({"hook_event_name":"StopFailure"})),
                "idle" if same_turn && r.status != "idle" => {
                    hooks.push(match turn.as_ref() {
                        Some(Turn { reply: Some(reply), .. }) => json!({"hook_event_name":"Stop", "last_assistant_message":reply}),
                        // Its end lets through the messages held while it compacted, as Claude's does.
                        Some(Turn { compacted: true, .. }) => json!({"hook_event_name":"PostCompact", "trigger":"manual"}),
                        _ => json!({"hook_event_name":"Interrupt"}),
                    });
                }
                _ => {}
            }
        }
        if self.conversation_title != prev.conversation_title
            && let Some(title) = &self.conversation_title
        {
            if hooks.is_empty() {
                hooks.push(json!({"hook_event_name":"Notification"}));
            }
            hooks[0]["title"] = json!(title);
        }
        r.agy = Some(self);
        hooks
    }
}

const RESUME: &[&str] = &["--conversation", "-r", "--resume"];
const VALUED: &[&str] = &[
    "--add-dir",
    "--agent",
    "--effort",
    "--log-file",
    "--mode",
    "--model",
    "--project",
    "--settings",
    "--json-schema",
    "--print-timeout",
    "--input-format",
    "--output-format",
];

fn strip_valued_flag(args: &mut Vec<String>, flag: &str) {
    let prefix = format!("{flag}=");
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            i += if i + 1 < args.len() && !args[i + 1].starts_with('-') { 2 } else { 1 };
            continue;
        }
        if args[i].starts_with(&prefix) {
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    *args = out;
}

/// Applies `[router]` model and effort overrides for an Antigravity (`agy`) router session,
/// replacing any worker-level `--model` / `--effort` inherited from `[tools.agy]`.
pub(crate) fn configure_router(tool: &mut Tool, cfg: &crate::config::Router) {
    if let Some(model) = cfg.raw_model() {
        strip_valued_flag(&mut tool.args, "--model");
        tool.args.extend(["--model".into(), model.to_string()]);
    }
    if let Some(effort) = cfg.raw_effort() {
        strip_valued_flag(&mut tool.args, "--effort");
        tool.args.extend(["--effort".into(), effort.to_string()]);
    }
}

fn live_agy_allow(home: &Path) -> Vec<Value> {
    let path = home.join(".gemini/antigravity-cli/settings.json");
    let Ok(text) = std::fs::read_to_string(path) else { return vec![] };
    let Ok(val) = serde_json::from_str::<Value>(&text) else { return vec![] };
    val.pointer("/permissions/allow").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn ensure_peer_agy_plugin_dir(peer_bin: &Path) -> Res<std::path::PathBuf> {
    let root = paths::peer_agy_cache_dir();
    if std::fs::symlink_metadata(&root).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(crate::t!("peer-agy 缓存目录不能是符号链接", "peer-agy cache directory cannot be a symlink").into());
    }
    let mut cur = root.clone();
    for seg in [".agents", "plugins", "aca-peer"] {
        cur = cur.join(seg);
        if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(crate::t!("peer-agy 插件目录不能是符号链接", "peer-agy plugin directory cannot be a symlink").into());
        }
    }
    let plugin_json = json!({
        "name": "aca-peer",
        "version": env!("CARGO_PKG_VERSION"),
    });
    let mcp_json = json!({
        "mcpServers": {
            "aca_peer": {
                "command": peer_bin.to_string_lossy(),
                "args": ["mcp"],
            }
        }
    });
    paths::write_atomic(&cur.join("plugin.json"), &serde_json::to_string_pretty(&plugin_json).unwrap())
        .map_err(|e| e.to_string())?;
    paths::write_atomic(&cur.join("mcp_config.json"), &serde_json::to_string_pretty(&mcp_json).unwrap())
        .map_err(|e| e.to_string())?;
    Ok(root)
}

pub(crate) fn agy_argv_with_home(tool: &Tool, s: &Session, how: &How, aca: &str, home: &Path) -> Res<Vec<String>> {
    let mut argv = super::base(tool, "agy");
    if let How::Resume(id) = how {
        argv.extend(["--conversation".into(), id.clone()]);
    }
    let mut extra = super::extra(tool, s);
    let mut settings = serde_json::Map::new();
    for value in super::settings_args(&mut extra) {
        let next = super::settings_object(&value, &s.dir)?;
        if let (Some(previous), Some(new)) = (settings.get("permissions"), next.get("permissions"))
            && previous != new
        {
            return Err(crate::t!("权限设置冲突", "conflicting permission settings").into());
        }
        settings.extend(next);
    }
    if extra.iter().any(|a| a == "--settings") {
        return Err(crate::t!("--settings 后面需要一个值", "--settings needs a value").into());
    }
    settings.insert("title".into(), json!({"type":"command", "command": super::soft_hook_cmd(aca, "hook-title agy")}));
    let user_set_permissions = settings.contains_key("permissions");
    let mut peer_add_dir = None;
    if !tool.bare && !s.id.is_empty() {
        let perms = settings.entry("permissions").or_insert_with(|| json!({}));
        if let Some(perms_obj) = perms.as_object_mut() {
            let allow = perms_obj.entry("allow").or_insert_with(|| json!([]));
            if let Some(allow_arr) = allow.as_array_mut() {
                let mut push_unique = |val: Value| {
                    if !allow_arr.contains(&val) {
                        allow_arr.push(val);
                    }
                };
                // Only merge live user allow rules when the caller did not pass explicit --settings permissions;
                // an explicit permissions block may intentionally narrow a single launch.
                if !user_set_permissions {
                    for existing in live_agy_allow(home) {
                        push_unique(existing);
                    }
                }
                push_unique(json!(format!("read_file({})", paths::notice_dir(&s.id).display())));
                if tool.bindings.peer_enabled {
                    for rule in [
                        "mcp(aca-peer_aca_peer/peer_submit)".to_string(),
                        "mcp(aca-peer_aca_peer/peer_read)".to_string(),
                        "mcp(aca-peer_aca_peer/peer_ack)".to_string(),
                        "mcp(aca-peer_aca_peer/peer_reply)".to_string(),
                        format!("read_file({})", paths::peer_cap_file(&s.id).display()),
                    ] {
                        push_unique(json!(rule));
                    }
                }
            }
            if tool.bindings.peer_enabled {
                let deny = perms_obj.entry("deny").or_insert_with(|| json!([]));
                if let Some(deny_arr) = deny.as_array_mut() {
                    let rule = json!("command(aca)");
                    if !deny_arr.contains(&rule) {
                        deny_arr.push(rule);
                    }
                }
            }
        }
        if tool.bindings.peer_enabled {
            let peer_bin = crate::paths::peer_bin_path()
                .or_else(|| Path::new(aca).parent().map(|p| p.join("aca-peer")))
                .unwrap_or_else(|| std::path::PathBuf::from("aca-peer"));
            peer_add_dir = Some(ensure_peer_agy_plugin_dir(&peer_bin)?);
        }
    }
    argv.extend(["--settings".into(), Value::Object(settings).to_string()]);
    if let Some(dir) = peer_add_dir {
        argv.extend(["--add-dir".into(), dir.to_string_lossy().into_owned()]);
    }
    argv.extend(extra);
    Ok(argv)
}

impl Agent for Agy {
    fn name(&self) -> &str {
        "agy"
    }

    fn argv(&self, tool: &Tool, s: &Session, how: &How, aca: &str) -> Res<Vec<String>> {
        agy_argv_with_home(tool, s, how, aca, &paths::home())
    }

    fn resume(&self, conv: &str, _: &Run) -> How {
        if conv.is_empty() { How::Fresh } else { How::Resume(conv.into()) }
    }

    fn on_hook(&self, r: &mut Run, v: &Value, now: u64) -> Events {
        if v.get("hook_event_name").is_some() {
            return lifecycle::apply(r, v, now);
        }
        let Ok(title) = serde_json::from_value::<AgyTitle>(v.clone()) else { return vec![] };
        title.apply(r, &paths::home(), now).into_iter().flat_map(|(_, events)| events).collect()
    }

    fn title(&self, r: &Run, _: &str) -> Option<String> {
        title_in(&paths::home(), r)
    }

    fn live_title(&self, r: &Run, _: &str) -> Option<String> {
        (!r.hook_title.is_empty()).then(|| r.hook_title.clone())
    }

    fn opening(&self, text: &str) -> Option<Vec<String>> {
        // Flag-like and multiline arguments are unverified; use the normal paste path for those.
        (!text.starts_with('-') && !text.contains(['\n', '\r'])).then(|| vec!["-i".into()])
    }

    fn trust_keys(&self, lines: &[String]) -> Option<Vec<Key>> {
        let tail: Vec<_> = lines.iter().rev().map(|l| l.trim()).filter(|l| !l.is_empty()).take(14).collect();
        let selected = tail.iter().position(|l| *l == "> Yes, I trust this folder")?;
        tail[selected + 1..].contains(&"Do you trust the contents of this project?").then(|| vec![Key::Enter])
    }

    fn permission_keys(&self) -> Option<(Key, Key)> {
        Some((Key::Char('1'), Key::Char('4')))
    }

    fn interrupt_keys(&self) -> Option<&'static [Key]> {
        Some(&[Key::Escape])
    }

    fn prompt_mark(&self) -> Option<char> {
        Some('>')
    }

    fn composer_visible(&self, lines: &[String]) -> bool {
        check_composer(lines) == ComposerCheck::Ready
    }

    fn composer_draft(&self, lines: &[String]) -> Option<bool> {
        match check_composer_ansi(lines) {
            ComposerCheck::Ready => Some(false),
            ComposerCheck::Draft => Some(true),
            _ => agy_composer_draft(lines),
        }
    }

    fn composer_check_ansi(&self, ansi_lines: &[String]) -> ComposerCheck {
        check_composer_ansi(ansi_lines)
    }

    fn validate_adoption(&self, tool: &Tool, s: &Session, live: &Live, argv: &[String]) -> Res<()> {
        let mut original = argv.to_vec();
        let settings = super::settings_args(&mut original);
        if original.iter().any(|x| x == "--settings")
            || !settings.is_empty() && (live.args.is_none() || settings != super::settings_args(&mut super::extra(tool, s)))
        {
            return Err(crate::t!("无法保留原有权限设置", "cannot preserve original settings").into());
        }
        self.argv(tool, s, &How::Fresh, "aca").map(drop)
    }

    fn screen(&self, lines: &[String]) -> Seen {
        let rows: Vec<_> = lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
        // Only the command dialog's options have been observed. File and plan dialogs may differ.
        if let Some(end) = rows.iter().rposition(|l| *l == "Run this command?")
            && let Some(start) = rows[..end].iter().rposition(|l| *l == "Requesting permission for:")
            && rows.get(end + 1).is_some_and(|l| l.trim_start_matches("> ") == "1. Yes, run command")
            && rows[end + 1..].iter().any(|l| l.trim_start_matches("> ") == "4. No, cancel")
            && rows.iter().rev().take(2).any(|l| l.starts_with("↑/↓ Navigate"))
        {
            return Seen::Ask(rows[start + 1..end].join("\n"));
        }
        if rows.iter().rev().take(7).any(|l| l.trim_start_matches('⎿').trim() == "Interrupted · What should Antigravity CLI do instead?")
            && !rows.iter().rev().take(2).any(|l| l.contains("esc to cancel"))
        {
            return Seen::Quiet;
        }
        Seen::Unsure
    }

    fn live(&self, _: u32, _: Option<&str>, argv: &[String], _: &dyn Fn(&str) -> bool) -> Live {
        let mut conv = String::new();
        let args = super::carry_valued(argv, VALUED, |rest| {
            if matches!(rest[0].as_str(), "-c" | "--continue") {
                return 1;
            }
            let n = super::optional(rest, RESUME);
            match n {
                2 => conv.clone_from(&rest[1]),
                1 => {
                    conv = rest[0].split_once('=').map_or("", |(_, id)| id).into();
                }
                _ => return super::valued(rest, &["-i", "--prompt-interactive"]),
            }
            n
        });
        let transcript = transcript(&paths::home(), &conv).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        Live { conv, transcript, args, ..Default::default() }
    }

    fn last_reply(&self, r: &Run) -> Option<String> {
        last_turn(&transcript(&paths::home(), &r.conv)?)?.reply
    }
}

const FOOTER_PREFIX: &str = "? for shortcuts";

const SPINNERS: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏', '○', '◐', '◓', '◑', '◒', '●'];

fn is_spinner_busy_line(line: &str) -> bool {
    // Longest-prefix first so multi-word activity labels match before shorter prefixes.
    const VERBS: &[&str] = &[
        "searching internal docs",
        "listing directory",
        "generating image",
        "checking command",
        "reading terminal",
        "calling mcp tool",
        "running command",
        "code searching",
        "authenticating",
        "searching web",
        "editing files",
        "finding files",
        "using browser",
        "sending input",
        "reading page",
        "reading file",
        "delegating",
        "compacting",
        "connecting",
        "searching",
        "thinking",
        "running",
        "working",
        "loading",
    ];
    let Some(first) = line.chars().next() else {
        return false;
    };
    if !SPINNERS.contains(&first) {
        return false;
    }
    let rest = line[first.len_utf8()..].trim_start().to_ascii_lowercase();
    for &verb in VERBS {
        if let Some(after) = rest.strip_prefix(verb) {
            if !after.is_empty() && !after.starts_with(|c: char| c.is_whitespace() || matches!(c, '…' | '.' | '(')) {
                continue;
            }
            let tail = after.trim();
            if tail.is_empty()
                || tail.starts_with('…')
                || tail.starts_with("...")
                || (tail.starts_with('(') && tail.ends_with(')'))
            {
                return true;
            }
        }
    }
    false
}

fn is_compacting_context_phrase(lower: &str) -> bool {
    if let Some(after) = lower.strip_prefix("compacting context")
        && (after.is_empty() || after.starts_with(|c: char| c.is_whitespace() || matches!(c, '…' | '.' | '(')))
    {
        let tail = after.trim();
        return tail.is_empty()
            || tail.starts_with('…')
            || tail.starts_with("...")
            || (tail.starts_with('(') && tail.ends_with(')'));
    }
    false
}

fn is_standalone_or_paren_busy_status(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    let is_busy_seg = |seg: &str| matches!(seg, "esc to cancel" | "esc to interrupt") || is_compacting_context_phrase(seg);
    if lower.split('·').map(str::trim).any(is_busy_seg) {
        return true;
    }
    if let Some(no_close) = lower.strip_suffix(')')
        && let Some((_, inner)) = no_close.rsplit_once('(')
        && inner.split('·').map(str::trim).any(is_busy_seg)
    {
        return true;
    }
    let body = match trimmed.chars().next() {
        Some(first) if SPINNERS.contains(&first) => trimmed[first.len_utf8()..].trim_start().to_ascii_lowercase(),
        _ => lower,
    };
    is_compacting_context_phrase(&body)
}

fn is_busy_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains("esc to cancel") || lower.contains("esc to interrupt") || lower.contains("compacting context") {
        return true;
    }
    is_spinner_busy_line(line)
}

fn is_auth_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "waiting for authentication",
        "authentication required",
        "select an authentication",
        "select authentication",
        "select login method:",
        "choose login method",
        "you are currently not signed in.",
        "sign in to ",
        "sign in with ",
        "log in to ",
        "enter your api key",
        "press enter to sign in",
        "login required",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

fn is_numbered_menu_item(text: &str) -> bool {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && text.as_bytes().get(digits) == Some(&b'.')
        && text.as_bytes().get(digits + 1).is_none_or(u8::is_ascii_whitespace)
}

fn is_dialog_control_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if [
        "requesting permission for:",
        "do you trust the contents of this project?",
        "↑/↓ navigate",
        "↑/↓ to navigate",
        "↑/↓ select",
        "tab amend",
        "enter to confirm",
        "enter to select",
        "enter to continue",
        "enter to submit",
        "enter confirm",
        "esc to close",
        "esc to go back",
        "esc to dismiss",
        "select a model",
        "select model",
        "choose a model",
        "[y/n]",
        "(y/n)",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        return true;
    }
    if let Some(rest) = line.strip_prefix("> ") {
        let rest = rest.trim_start();
        if rest.starts_with("Yes,") || rest.starts_with("No,") || is_numbered_menu_item(rest) {
            return true;
        }
    }
    false
}

const TOOL_PERMISSION_TITLES: &[&str] = &[
    "allow access to this file?",
    "allow access to this url?",
    "allow calling this tool?",
    "grant requested permission?",
    "do you want to proceed?",
    "accept this file edit?",
    "allow sandbox bypass for command execution?",
    "run this command?",
    "allow administrator elevation?",
    "allow creation of this file?",
];

fn is_tool_permission_title(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    TOOL_PERMISSION_TITLES.iter().any(|p| lower.contains(p))
}

fn is_exact_tool_permission_title(trimmed: &str) -> bool {
    let cleaned = trimmed.trim_start_matches('🔓').trim().to_ascii_lowercase();
    TOOL_PERMISSION_TITLES.contains(&cleaned.as_str())
}

fn is_modal_line(line: &str) -> bool {
    is_dialog_control_line(line) || is_tool_permission_title(line)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

fn contains_ascii_word(haystack_lower: &str, word: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let wlen = word.len();
    let mut start = 0;
    while let Some(rel) = haystack_lower[start..].find(word) {
        let pos = start + rel;
        let end = pos + wlen;
        let left_ok = pos == 0 || !is_ident_byte(bytes[pos - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn is_forbidden_footer_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    is_busy_line(text)
        || is_auth_line(text)
        || is_modal_line(text)
        || ["ctrl+", "shift+", "alt+", "esc to ", "↑/↓", "shortcuts:", "enter to ", "press enter", "select "]
            .iter()
            .any(|p| lower.contains(p))
        || ["navigate", "confirm", "approve", "deny", "cancel", "dismiss", "abort", "dialog"]
            .iter()
            .any(|w| contains_ascii_word(&lower, w))
}

/// Strip only proven agy 1.6.4 right-hand status slash tokens (`/agents`, `/tasks`, and `(/credits to add more)`)
/// at strict boundaries before checking for dialog/menu footer markers.
fn strip_known_slash_status_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let rem = &text[i..];
        let prev_char = text[..i].chars().next_back();
        let left_ok_space_or_dot = prev_char.is_none_or(|c| c.is_whitespace() || c == '·');
        let left_ok_space = prev_char.is_none_or(char::is_whitespace);
        let matched = if left_ok_space
            && let Some(after) = rem.strip_prefix("(/credits to add more)")
            && after.chars().next().is_none_or(|c| c.is_whitespace() || c == '·')
        {
            Some("(/credits to add more)".len())
        } else if left_ok_space_or_dot
            && let Some(after) = rem.strip_prefix("/agents")
            && after.chars().next().is_none_or(|c| c.is_whitespace() || c == '·')
        {
            Some("/agents".len())
        } else if left_ok_space_or_dot
            && let Some(after) = rem.strip_prefix("/tasks")
            && after.chars().next().is_none_or(|c| c.is_whitespace() || c == '·')
        {
            Some("/tasks".len())
        } else {
            None
        };
        if let Some(len) = matched {
            i += len;
        } else {
            let c = rem.chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

fn has_hard_dialog_footer_marker(text: &str) -> bool {
    text.starts_with('>') || text.contains(['[', ']', '↑', '↓', '❯', '›'])
}

fn has_dialog_footer_marker(text: &str) -> bool {
    if has_hard_dialog_footer_marker(text) {
        return true;
    }
    let cleaned = strip_known_slash_status_tokens(text);
    cleaned.contains('/')
}

/// Strip flush-left built-in agy footer prefixes (`-- INSERT/VISUAL/V-LINE --`, `memory off · `,
/// and `⚑ <pos-int> needs? you[ · <key> agents]`) and match `? for shortcuts` at column 0.
fn strip_footer_prefix<'a>(raw_line: &str, trimmed: &'a str) -> Option<&'a str> {
    if raw_line.starts_with(char::is_whitespace) {
        return None;
    }
    let mut s = trimmed;
    for vim in ["-- INSERT --", "-- VISUAL --", "-- V-LINE --"] {
        if let Some(after) = s.strip_prefix(vim)
            && after.starts_with(char::is_whitespace)
        {
            s = after.trim_start();
            if let Some(after_dot) = s.strip_prefix('·')
                && after_dot.starts_with(char::is_whitespace)
            {
                s = after_dot.trim_start();
            }
            break;
        }
    }
    if let Some(after) = s.strip_prefix("memory off")
        && let Some(after_dot) = after.trim_start().strip_prefix('·')
        && after_dot.starts_with(char::is_whitespace)
    {
        s = after_dot.trim_start();
    }
    if let Some(after_flag) = s.strip_prefix("⚑ ") {
        let digits_len = after_flag.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len > 0 && digits_len <= 9 && after_flag[..digits_len].parse::<u32>().is_ok_and(|n| n >= 1) {
            let after_num = &after_flag[digits_len..];
            if let Some(mut rest) = after_num.strip_prefix(" needs you").or_else(|| after_num.strip_prefix(" need you")) {
                if let Some(after_dot) = rest.trim_start().strip_prefix('·')
                    && after_dot.starts_with(char::is_whitespace)
                {
                    let cand = after_dot.trim_start();
                    if let Some((key, after_key)) = cand.split_once(" agents")
                        && (1..=16).contains(&key.len())
                        && key.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'/' | b'[' | b']'))
                        && (after_key.is_empty() || after_key.starts_with(char::is_whitespace) || after_key.starts_with('·'))
                    {
                        rest = after_key;
                    }
                }
                if let Some(after_dot) = rest.trim_start().strip_prefix('·')
                    && after_dot.starts_with(char::is_whitespace)
                {
                    s = after_dot.trim_start();
                } else if rest.starts_with(char::is_whitespace) {
                    s = rest.trim_start();
                }
            }
        }
    }
    let rest = s.strip_prefix(FOOTER_PREFIX)?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest)
}

/// Validate compact quota reset duration tags rendered by agy (e.g. `5d`, `4d`, `5h`, `30m`, `1d 2h`, `2h 30m`).
/// Rejects arbitrary parenthesized text such as `(OK/Cancel)`, `(y/n)`, `(error)`, `()`, or bare numbers.
fn is_quota_reset_tag(inner: &str) -> bool {
    let bytes = inner.as_bytes();
    if bytes.is_empty() || bytes.len() > 16 {
        return false;
    }
    let mut i = 0;
    let mut prev_rank = 4u8;
    let mut atoms = 0u8;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let digits = i - start;
        if digits == 0 || digits > 3 || i >= bytes.len() {
            return false;
        }
        let rank = match bytes[i] {
            b'd' => 3,
            b'h' => 2,
            b'm' => 1,
            b's' => 0,
            _ => return false,
        };
        if rank >= prev_rank {
            return false;
        }
        prev_rank = rank;
        i += 1;
        atoms += 1;
        if i < bytes.len() && bytes[i] != b' ' && !bytes[i].is_ascii_digit() {
            return false;
        }
    }
    atoms > 0 && atoms <= 3
}

fn is_quota_segment(seg: &str) -> bool {
    let rest = match seg.chars().next() {
        Some(c) if matches!(c, '▁'..='█') => seg[c.len_utf8()..].trim_start(),
        _ => seg,
    };
    let pct_part = if let Some(no_close) = rest.strip_suffix(')') {
        let Some((before, inner)) = no_close.rsplit_once('(') else { return false };
        if !is_quota_reset_tag(inner) {
            return false;
        }
        before
    } else {
        rest
    };
    let Some(num) = pct_part.strip_suffix('%') else { return false };
    !num.is_empty() && num.len() <= 3 && num.bytes().all(|b| b.is_ascii_digit()) && num.parse::<u16>().is_ok_and(|v| v <= 100)
}

fn is_known_mode_segment(seg: &str) -> bool {
    let norm = seg.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "auto"
            | "plan"
            | "accept-edits"
            | "accept edits"
            | "best-of-n"
            | "review"
            | "safe"
            | "yolo"
            | "ask"
            | "default"
            | "agent"
            | "chat"
    )
}

fn is_known_effort_segment(seg: &str) -> bool {
    matches!(seg.to_ascii_lowercase().as_str(), "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
}

fn is_valid_status_segment_chars(seg: &str) -> bool {
    !seg.is_empty()
        && seg.chars().count() <= 40
        && seg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '+' | '%' | '▁'..='█'))
}

fn is_known_model_segment(seg: &str) -> bool {
    let norm = seg.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    if matches!(
        norm.as_str(),
        "gemini neon"
            | "gemini carbon"
            | "gemini hydrogen"
            | "gemini argon"
            | "gemini orchestrator"
            | "gemini pro"
            | "gemini flash"
            | "gemini flash-lite"
            | "gemini flash lite"
            | "gemini ultra"
            | "gemini 3.1 pro (high)"
            | "gemini 3.1 pro (low)"
            | "orchestrator"
            | "claude sonnet"
            | "claude opus"
            | "claude haiku"
    ) {
        return true;
    }
    if !is_valid_status_segment_chars(seg) || seg.contains('%') || seg.chars().any(|c| matches!(c, '▁'..='█')) {
        return false;
    }
    let suffix = if let Some(rest) = norm.strip_prefix("gemini") {
        if rest.starts_with([' ', '-']) || rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
            rest
        } else {
            return false;
        }
    } else if let Some(rest) = norm.strip_prefix("claude") {
        if rest.starts_with([' ', '-']) {
            rest
        } else {
            return false;
        }
    } else if let Some(rest) = norm.strip_prefix("gpt") {
        if rest.starts_with([' ', '-']) || rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
            rest
        } else {
            return false;
        }
    } else {
        return false;
    };
    let suffix = suffix.trim();
    !suffix.is_empty() && suffix.bytes().any(|b| b.is_ascii_digit())
}

fn is_orchestrator_default_pair(first: &str, second: &str) -> bool {
    let a = first.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    let b = second.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    a == "orchestrator" && b == "default (gemini pro)"
}

/// Split `status` on top-level `·` separators (ignoring `·` inside balanced parentheses).
fn split_status_segments(status: &str) -> Option<Vec<&str>> {
    let mut segs = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in status.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            '·' if depth == 0 => {
                let seg = status[start..idx].trim();
                if seg.is_empty() {
                    return None;
                }
                segs.push(seg);
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    let last = status[start..].trim();
    if last.is_empty() {
        return None;
    }
    segs.push(last);
    Some(segs)
}

fn is_valid_agent_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Validate the four agy 1.6.4 `--agent` status templates:
/// `<agent_id> (initializing...)`, `<agent_id> (<known_model>[ · <known_effort>])[  /agents]`, or `<agent_id>  /agents`.
fn is_agent_status_segment(seg: &str) -> bool {
    let (core, has_agents_slash) = if let Some(prefix) = seg.strip_suffix("/agents")
        && prefix.ends_with(char::is_whitespace)
    {
        (prefix.trim_end(), true)
    } else {
        (seg, false)
    };
    if let Some((id_part, rest)) = core.split_once(char::is_whitespace) {
        if !is_valid_agent_id(id_part) {
            return false;
        }
        let paren = rest.trim();
        let Some(inner) = paren.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
            return false;
        };
        let inner = inner.trim();
        if inner.eq_ignore_ascii_case("initializing...") || inner.eq_ignore_ascii_case("initializing…") {
            return true;
        }
        let Some(parts) = split_status_segments(inner) else {
            return false;
        };
        return match parts.as_slice() {
            [m] => is_known_model_segment(m),
            [m, e] => is_orchestrator_default_pair(m, e) || (is_known_model_segment(m) && is_known_effort_segment(e)),
            [m1, m2, e] => is_orchestrator_default_pair(m1, m2) && is_known_effort_segment(e),
            _ => false,
        };
    }
    has_agents_slash && is_valid_agent_id(core)
}

fn is_tasks_segment(seg: &str) -> bool {
    seg.strip_suffix(" task(s)")
        .is_some_and(|n| !n.is_empty() && n.len() <= 6 && n.bytes().all(|b| b.is_ascii_digit()))
}

fn is_subagents_segment(seg: &str) -> bool {
    seg == "1 subagent"
        || seg
            .strip_suffix(" subagents")
            .is_some_and(|n| !n.is_empty() && n.len() <= 6 && n.bytes().all(|b| b.is_ascii_digit()))
}

fn is_credits_segment(seg: &str) -> bool {
    if let Some(rest) = seg.strip_prefix("AI: ")
        && let Some(num) = rest.strip_suffix(" (/credits to add more)")
    {
        return !num.is_empty() && num.len() <= 9 && num.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(num) = seg.strip_prefix("AI Credits: ") {
        return !num.is_empty() && num.len() <= 9 && num.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn is_resets_segment(seg: &str) -> bool {
    seg.strip_prefix("resets ").is_some_and(is_quota_reset_tag)
}

/// Strict positional validation for borderless or wrapped right-hand agy status text after `? for shortcuts`:
/// `[mode · ](<agent template> | <known model>[ · effort])[ · tasks/subagents/credits/quota/resets/remote]`
fn is_valid_agy_status_text(status: &str) -> bool {
    let status = status.trim();
    if status.is_empty() || is_forbidden_footer_text(status) || has_dialog_footer_marker(status) {
        return false;
    }
    let Some(segs) = split_status_segments(status) else {
        return false;
    };
    let mut rest: &[&str] = &segs;

    let has_mode = rest.first().is_some_and(|s| is_known_mode_segment(s));
    if has_mode {
        rest = &rest[1..];
    }
    if rest.is_empty() {
        return false;
    }

    let has_agent;
    if is_agent_status_segment(rest[0]) {
        has_agent = true;
        rest = &rest[1..];
    } else if rest.len() >= 2 && is_orchestrator_default_pair(rest[0], rest[1]) {
        has_agent = false;
        rest = &rest[2..];
    } else if is_known_model_segment(rest[0]) {
        has_agent = false;
        rest = &rest[1..];
    } else {
        return false;
    }

    let mut has_effort = false;
    if !has_agent && rest.first().is_some_and(|s| is_known_effort_segment(s)) {
        has_effort = true;
        rest = &rest[1..];
    }

    let mut has_tasks = false;
    let mut has_subagents = false;
    let mut has_credits = false;
    let mut has_quota = false;
    let mut has_remote = false;
    while !rest.is_empty() {
        if !has_tasks && rest.len() >= 2 && is_tasks_segment(rest[0]) && rest[1] == "/tasks" {
            has_tasks = true;
            rest = &rest[2..];
        } else if !has_subagents && is_subagents_segment(rest[0]) {
            has_subagents = true;
            rest = if rest.get(1) == Some(&"/agents") { &rest[2..] } else { &rest[1..] };
        } else if !has_credits && is_credits_segment(rest[0]) {
            has_credits = true;
            rest = &rest[1..];
        } else if !has_quota && (is_quota_segment(rest[0]) || is_resets_segment(rest[0])) {
            has_quota = true;
            rest = &rest[1..];
        } else if !has_remote && rest[0] == "remote" {
            has_remote = true;
            rest = &rest[1..];
        } else {
            return false;
        }
    }

    has_agent || has_quota || has_credits || has_tasks || has_subagents || has_remote || (has_mode && has_effort)
}

fn is_slash_menu_item_line(trimmed: &str) -> bool {
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if !matches!(first, '>' | '❯' | '›') {
        return false;
    }
    let rest = trimmed[first.len_utf8()..].trim_start();
    rest.strip_prefix('/').is_some_and(|cmd| cmd.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric()))
}

fn is_active_item_overflow_row(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("↑ ").or_else(|| trimmed.strip_prefix("↓ ")) else {
        return false;
    };
    let Some(num) = rest.strip_suffix(" more") else {
        return false;
    };
    !num.is_empty() && num.len() <= 6 && num.bytes().all(|b| b.is_ascii_digit()) && num.parse::<u32>().is_ok_and(|n| n >= 1)
}

/// Strict whitelist for indented `ActiveItemsModel` rows rendered between the composer bottom border and footer:
/// either an exact overflow row (`↑ <N> more` / `↓ <N> more`) or a bullet/spinner item row free of UI/busy cues.
fn is_active_item_row(raw: &str, trimmed: &str) -> bool {
    if !raw.starts_with(char::is_whitespace) || trimmed.is_empty() {
        return false;
    }
    if is_active_item_overflow_row(trimmed) {
        return true;
    }
    if trimmed.starts_with(['>', '/']) || is_modal_line(trimmed) || is_auth_line(trimmed) || is_busy_line(trimmed) {
        return false;
    }
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if !(SPINNERS.contains(&first) || matches!(first, '•' | '◦' | '✓' | '✔' | '✗' | '✘')) {
        return false;
    }
    let rest = &trimmed[first.len_utf8()..];
    rest.starts_with(char::is_whitespace) && !rest.trim().is_empty()
}

/// Whether a trimmed screen line is agy's input-card bottom border:
/// either a Unicode box-drawing rule (`────...`, len >= 8) or one embedding `ctx <0..=100>%`.
fn is_card_bottom_border(trimmed: &str) -> bool {
    let lead = trimmed.chars().take_while(|&c| matches!(c, '─' | '━')).count();
    let trail = trimmed.chars().rev().take_while(|&c| matches!(c, '─' | '━')).count();
    if lead < 4 || trail < 1 {
        return false;
    }
    let inner = trimmed.trim_start_matches(['─', '━']).trim_end_matches(['─', '━']).trim();
    if inner.is_empty() {
        return trimmed.chars().count() >= 8;
    }
    let Some(pct) = inner.strip_prefix("ctx ").and_then(|s| s.strip_suffix('%')) else {
        return false;
    };
    !pct.is_empty() && pct.len() <= 3 && pct.bytes().all(|b| b.is_ascii_digit()) && pct.parse::<u16>().is_ok_and(|v| v <= 100)
}

/// Whether `text` matches one of the four known agy startup mode placeholder hints (full, whitespace-wrapped,
/// or narrow-pane truncated with `…` / `...`).
fn is_agy_placeholder_hint(text: &str) -> bool {
    let t = text.trim();
    const FULL: &[&str] = &[
        "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)",
        "Plan mode: research & plan only (shift+tab to cycle)",
        "Accept-edits mode: file edits auto-approved (shift+tab to cycle)",
        "Best-of-N mode: parallel arms, /model to pick models (shift+tab to cycle)",
    ];
    if FULL.contains(&t) {
        return true;
    }
    let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    if FULL.iter().any(|f| {
        let fc: String = f.chars().filter(|c| !c.is_whitespace()).collect();
        compact == fc
    }) {
        return true;
    }
    if let Some(stem) = t.strip_suffix('…').or_else(|| t.strip_suffix("..."))
        && stem.len() >= 10
        && FULL.iter().any(|f| f.starts_with(stem))
    {
        return true;
    }
    false
}

/// Draft detection for agy's composer: requires a column-0 `>` prompt, checks upward within the contiguous
/// composer block (stopping at history boundaries), strips agy's card bottom border before `? for shortcuts`,
/// and accepts styled placeholder hints (SGR 2, SGR 90, 256-color, 24-bit, or mixed `2;38;...`, carried across
/// wrapped rows) only when the full text matches [`is_agy_placeholder_hint`].
fn agy_composer_draft(lines: &[String]) -> Option<bool> {
    let prompt_idx = lines.iter().rposition(|l| crate::screen::plain(l).starts_with('>'))?;
    let mut carry_style = crate::screen::SgrMuted::default();
    let (prompt_has_non_muted, prompt_has_text) = crate::screen::scan_muted_line(&lines[prompt_idx], Some('>'), true, &mut carry_style);
    if prompt_has_non_muted {
        return Some(true);
    }
    let mut cur = prompt_idx;
    while cur > 0 {
        cur -= 1;
        let p = crate::screen::plain(&lines[cur]);
        let trimmed = p.trim();
        if is_non_strict_horizontal_divider(trimmed) {
            if is_flush_history_rule(&p, trimmed) {
                break;
            }
            continue;
        }
        if crate::screen::is_history_boundary(trimmed) {
            break;
        }
        if trimmed.starts_with('>') {
            return Some(true);
        }
    }
    let mut non_empty_between: Vec<(usize, &str, String)> = Vec::new();
    let mut saw_footer = false;
    for (offset, line) in lines.iter().enumerate().skip(prompt_idx + 1) {
        let p = crate::screen::plain(line);
        let trimmed = p.trim();
        if strip_footer_prefix(&p, trimmed).is_some() {
            saw_footer = true;
            break;
        }
        if !trimmed.is_empty() {
            non_empty_between.push((offset, line.as_str(), p));
        }
    }
    let mut end = non_empty_between.len();
    if !saw_footer && end > 0 && is_valid_agy_status_text(non_empty_between[end - 1].2.trim()) {
        end -= 1;
    }
    if saw_footer {
        let mut active_start = end;
        while active_start > 0 {
            let p = &non_empty_between[active_start - 1].2;
            if is_active_item_row(p, p.trim()) {
                active_start -= 1;
            } else {
                break;
            }
        }
        if active_start < end
            && active_start > 0
            && !non_empty_between[active_start - 1].2.starts_with(char::is_whitespace)
            && is_card_bottom_border(non_empty_between[active_start - 1].2.trim())
        {
            end = active_start;
        }
    }
    if end > 0 {
        let last_plain = &non_empty_between[end - 1].2;
        let last_trimmed = last_plain.trim();
        if !last_plain.starts_with(char::is_whitespace) && is_card_bottom_border(last_trimmed) {
            end -= 1;
            if end > 0 && last_trimmed.contains("ctx ") {
                let prev_plain = &non_empty_between[end - 1].2;
                let prev_trimmed = prev_plain.trim();
                if !prev_plain.starts_with(char::is_whitespace)
                    && prev_trimmed.chars().count() >= 20
                    && prev_trimmed.chars().all(|c| matches!(c, '─' | '━'))
                {
                    end -= 1;
                }
            }
        }
    }
    let body = &non_empty_between[..end];
    if !prompt_has_text {
        if saw_footer {
            return Some(!body.is_empty());
        }
        return Some(body.iter().any(|(_, _, p)| p.starts_with(char::is_whitespace)));
    }
    if body.len() > 2 {
        return Some(true);
    }
    let mut prev_raw = prompt_idx;
    let first_plain = crate::screen::plain(&lines[prompt_idx]);
    let first_after = first_plain.strip_prefix('>').unwrap_or("").trim();
    let mut joined_nospace = first_after.to_string();
    let mut joined_spaced = first_after.to_string();
    for &(raw_idx, raw_line, ref p) in body {
        if raw_idx != prev_raw + 1 {
            return Some(true);
        }
        prev_raw = raw_idx;
        let (has_non_muted, _) = crate::screen::scan_muted_line(raw_line, None, true, &mut carry_style);
        if has_non_muted {
            return Some(true);
        }
        let t = p.trim();
        joined_nospace.push_str(t);
        joined_spaced.push(' ');
        joined_spaced.push_str(t);
    }
    let known_hint = is_agy_placeholder_hint(&joined_nospace) || is_agy_placeholder_hint(&joined_spaced);
    Some(!known_hint)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FooterStatus {
    Valid,
    Modal,
    Unknown,
}

fn is_known_slash_wrap_start(line: &str) -> bool {
    for token in ["/agents", "/tasks", "(/credits to add more)"] {
        if let Some(after) = line.strip_prefix(token)
            && (after.is_empty() || after.starts_with(char::is_whitespace) || after.starts_with('·'))
        {
            return true;
        }
    }
    false
}

fn is_hard_bad_wrap_continuation_start(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if line.starts_with(['>', '•', '[', '↑', '↓', '?', '❯', '›'])
        || line.starts_with("- ")
        || line.starts_with("* ")
        || is_numbered_menu_item(line)
    {
        return true;
    }
    ["ctrl+", "shift+", "alt+", "esc", "tab", "enter"].iter().any(|p| lower.starts_with(p))
}

fn is_bad_wrap_continuation_start(line: &str) -> bool {
    if is_known_slash_wrap_start(line) {
        return false;
    }
    is_hard_bad_wrap_continuation_start(line) || line.starts_with('/')
}

/// Build all per-junction join combinations (`""` vs `" "`) across `1..=2` wrapped continuation lines
/// (at most `2^2 = 4` candidates) so mixed mid-word and word-boundary wraps validate uniformly.
fn wrap_join_candidates(inline_status: &str, conts: &[&str]) -> Vec<String> {
    let mut pieces: Vec<&str> = Vec::with_capacity(conts.len() + 1);
    if !inline_status.is_empty() {
        pieces.push(inline_status);
    }
    pieces.extend_from_slice(conts);
    if pieces.is_empty() {
        return vec![String::new()];
    }
    let junctions = pieces.len() - 1;
    let mut out = Vec::with_capacity(1usize << junctions);
    for mask in 0..(1usize << junctions) {
        let mut s = pieces[0].to_string();
        for (j, piece) in pieces[1..].iter().enumerate() {
            if (mask & (1 << j)) != 0 {
                s.push(' ');
            }
            s.push_str(piece);
        }
        out.push(s);
    }
    out
}

/// Locate flush-left (column 0) `? for shortcuts` at the bottom of the screen, allowing built-in left prefixes,
/// same-row status, and up to 2 immediately adjacent wrapped status lines in narrow panes.
fn find_composer_footer(lines: &[String], non_empty: &[(usize, &str)]) -> Option<(usize, FooterStatus)> {
    let n = non_empty.len();
    for tail_len in 0..=2.min(n.saturating_sub(1)) {
        let footer_pos = n - 1 - tail_len;
        let (footer_raw_idx, footer_line) = non_empty[footer_pos];
        let Some(rest) = strip_footer_prefix(&lines[footer_raw_idx], footer_line) else {
            continue;
        };
        let inline_status = rest.trim();
        if tail_len == 0 {
            if inline_status.is_empty() {
                return Some((footer_pos, FooterStatus::Valid));
            }
            if is_forbidden_footer_text(inline_status) || has_dialog_footer_marker(inline_status) {
                return Some((footer_pos, FooterStatus::Modal));
            }
            if is_valid_agy_status_text(inline_status) {
                return Some((footer_pos, FooterStatus::Valid));
            }
            return Some((footer_pos, FooterStatus::Unknown));
        }
        let mut prev_raw = footer_raw_idx;
        let mut adjacent = true;
        let mut hard_bad_cont = false;
        let mut conts: Vec<&str> = Vec::with_capacity(tail_len);
        for &(raw_idx, cont) in &non_empty[footer_pos + 1..] {
            if raw_idx != prev_raw + 1 {
                adjacent = false;
                break;
            }
            prev_raw = raw_idx;
            if is_hard_bad_wrap_continuation_start(cont) || has_hard_dialog_footer_marker(cont) {
                hard_bad_cont = true;
                break;
            }
            conts.push(cont);
        }
        if !adjacent {
            continue;
        }
        if hard_bad_cont || has_hard_dialog_footer_marker(inline_status) {
            return Some((footer_pos, FooterStatus::Modal));
        }
        let first_cont = conts[0];
        let last_seg = inline_status.rsplit('·').next().map(str::trim).unwrap_or("");
        let quota_wrap_blocked = (is_quota_segment(last_seg) && last_seg.ends_with(')'))
            || (inline_status.ends_with('%') && !first_cont.starts_with('('));
        let candidates = wrap_join_candidates(inline_status, &conts);
        if !quota_wrap_blocked && candidates.iter().any(|c| is_valid_agy_status_text(c)) {
            return Some((footer_pos, FooterStatus::Valid));
        }
        if has_dialog_footer_marker(inline_status)
            || is_forbidden_footer_text(inline_status)
            || conts.iter().any(|&c| is_bad_wrap_continuation_start(c) || has_dialog_footer_marker(c) || is_forbidden_footer_text(c))
            || candidates.iter().any(|c| is_forbidden_footer_text(c) || has_dialog_footer_marker(c))
        {
            return Some((footer_pos, FooterStatus::Modal));
        }
        return Some((footer_pos, FooterStatus::Unknown));
    }
    None
}

fn check_composer(lines: &[String]) -> ComposerCheck {
    check_composer_impl(lines, None)
}

fn check_composer_ansi(ansi_lines: &[String]) -> ComposerCheck {
    let plain_lines: Vec<String> = ansi_lines.iter().map(|l| crate::screen::plain(l)).collect();
    check_composer_impl(&plain_lines, Some(ansi_lines))
}

/// Real agy input-card top border: flush-left single/heavy horizontal rule (`─` or `━`, excluding `═`),
/// length >= 20 (holds on 30-col narrow panes while excluding short internal modal/markdown dividers).
fn is_card_top_border(raw_line: &str, trimmed: &str) -> bool {
    !raw_line.starts_with(char::is_whitespace)
        && trimmed.chars().count() >= 20
        && trimmed.chars().all(|c| matches!(c, '─' | '━'))
}

/// Framed top border width accepted for compact bordered composers (len >= 8, matching `is_card_bottom_border`).
fn is_framed_top_border(raw_line: &str, trimmed: &str) -> bool {
    !raw_line.starts_with(char::is_whitespace)
        && trimmed.chars().count() >= 8
        && trimmed.chars().all(|c| matches!(c, '─' | '━'))
}

/// Horizontal box-drawing rule (`─`/`━`/`═`, box-framed divider, or titled top box edge `╭─ … ──╮` / `┌─ … ──┐`,
/// flush-left, len >= 8) used to detect double-bordered modal/auth/busy boxes enclosing keywords above a card top border.
fn is_horizontal_border_line(raw_line: &str, trimmed: &str) -> bool {
    if raw_line.starts_with(char::is_whitespace) || trimmed.chars().count() < 8 {
        return false;
    }
    if trimmed.chars().all(|c| matches!(c, '─' | '━' | '═' | '┌' | '┐' | '╭' | '╮' | '├' | '┤')) {
        return true;
    }
    let framed = (trimmed.starts_with('┌') && trimmed.ends_with('┐')) || (trimmed.starts_with('╭') && trimmed.ends_with('╮'));
    framed && trimmed.chars().filter(|&c| matches!(c, '─' | '━')).count() >= 4
}

fn is_non_strict_horizontal_divider(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed.chars().all(|c| {
            matches!(
                c,
                '─' | '━' | '═' | '┄' | '┈' | '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘' | '┬' | '┴' | '┼' | '├' | '┤'
            )
        })
}

/// Flush-left single/heavy Unicode horizontal rule (`─` or `━`, len >= 16) that separates
/// prior conversation history prompts from the live composer without blocking menu checks above it.
fn is_flush_history_rule(raw_line: &str, trimmed: &str) -> bool {
    !raw_line.starts_with(char::is_whitespace)
        && trimmed.chars().count() >= 16
        && trimmed.chars().all(|c| matches!(c, '─' | '━'))
}

fn is_non_strict_divider_line(raw_line: &str, trimmed: &str) -> bool {
    !raw_line.starts_with(char::is_whitespace)
        && !is_card_top_border(raw_line, trimmed)
        && (is_non_strict_horizontal_divider(trimmed) || is_horizontal_border_line(raw_line, trimmed))
}

/// Menu-only guard for blank rows below an indented horizontal rule (`len >= 8`): detects numbered menu
/// items above the rule without treating indented box-drawing text as a UI divider for draft walks.
fn has_menu_above_indented_rule(lines: &[String], blank_idx: usize) -> bool {
    let Some(rule_idx) = (0..blank_idx).rev().find(|&i| !lines[i].trim().is_empty()) else {
        return false;
    };
    let rule_raw = &lines[rule_idx];
    let rule_trimmed = rule_raw.trim();
    if !rule_raw.starts_with(char::is_whitespace)
        || rule_trimmed.chars().count() < 8
        || !is_non_strict_horizontal_divider(rule_trimmed)
    {
        return false;
    }
    let Some(above_idx) = (0..rule_idx).rev().find(|&i| !lines[i].trim().is_empty()) else {
        return false;
    };
    is_numbered_menu_item(lines[above_idx].trim())
}

/// History boundary for agy upward composer/menu walks: horizontal box-drawing lines never terminate
/// backtracking unless they satisfy the strict flush-left input-card top border invariant.
fn is_agy_history_boundary(raw_line: &str, trimmed: &str) -> bool {
    if is_card_top_border(raw_line, trimmed) {
        return true;
    }
    if is_non_strict_horizontal_divider(trimmed) {
        return false;
    }
    crate::screen::is_history_boundary(trimmed)
}

fn classify_ui_lines(slice: &[(usize, &str)]) -> Option<ComposerCheck> {
    if slice.iter().any(|(_, l)| is_auth_line(l)) {
        return Some(ComposerCheck::Auth);
    }
    if slice.iter().any(|(_, l)| is_modal_line(l)) {
        return Some(ComposerCheck::Modal);
    }
    if slice.iter().any(|(_, l)| is_busy_line(l)) {
        return Some(ComposerCheck::Busy);
    }
    None
}

/// Whether a plain screen line starts a historical user prompt (`> <text>` at column 0),
/// excluding bare `>` and cursor-selected modal option rows (`> Yes,`, `> No,`, `> 1. ...`).
fn is_history_prompt_start(raw_line: &str) -> bool {
    let Some(rest) = raw_line.strip_prefix("> ") else {
        return false;
    };
    let rest_trimmed = rest.trim_start();
    !rest_trimmed.is_empty()
        && !rest_trimmed.starts_with("Yes,")
        && !rest_trimmed.starts_with("No,")
        && !is_numbered_menu_item(rest_trimmed)
}

/// Narrow-pane (10..=21 cols) history rule rendered above a historical prompt (`clamp(width - 2, 0, 60)`).
fn is_narrow_above_history_rule(raw_line: &str, trimmed: &str, top_width: usize) -> bool {
    if top_width > 21 || raw_line.starts_with(char::is_whitespace) || !trimmed.chars().all(|c| matches!(c, '─' | '━')) {
        return false;
    }
    let sep_width = trimmed.chars().count();
    sep_width >= 8 && sep_width + 2 == top_width
}

/// Whether `lines[raw_k]` is a flush-left single/heavy horizontal rule that agy draws next to a historical
/// user prompt: directly below it (1.6.1) or directly above it (1.6.4), rather than a dialog edge.
fn is_history_prompt_divider(lines: &[String], raw_k: usize, trimmed_k: &str, top_width: usize) -> bool {
    if is_card_top_border(&lines[raw_k], trimmed_k) {
        is_rule_below_history_prompt(lines, raw_k, top_width) || is_rule_above_history_prompt(lines, raw_k)
    } else if is_narrow_above_history_rule(&lines[raw_k], trimmed_k, top_width) {
        is_rule_above_history_prompt(lines, raw_k)
    } else {
        false
    }
}

/// agy 1.6.4 layout: the row right below the rule starts a historical prompt. The rule may be the first captured
/// row, and the prompt may have any length. A dialog control hint in the rows attached to the prompt means it is
/// really the selected option of a dialog.
fn is_rule_above_history_prompt(lines: &[String], raw_k: usize) -> bool {
    lines.get(raw_k + 1).is_some_and(|l| is_history_prompt_start(l))
        && !lines[raw_k + 2..]
            .iter()
            .take_while(|l| !l.trim().is_empty() && !is_horizontal_border_line(l, l.trim()))
            .any(|l| is_dialog_control_line(l.trim()))
}

/// agy 1.6.1 layout: the rule closes a historical prompt (single-line or wrapped multi-line, with no intervening
/// blank line, divider, history boundary, or UI/menu line). A prompt that already has its own 1.6.4 rule above
/// has none below, so the rule under it is a dialog edge.
fn is_rule_below_history_prompt(lines: &[String], raw_k: usize, top_width: usize) -> bool {
    const MAX_HISTORY_PROMPT_LINES: usize = 16;
    let start = raw_k.saturating_sub(MAX_HISTORY_PROMPT_LINES);
    for idx in (start..raw_k).rev() {
        let raw = &lines[idx];
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return false;
        }
        if is_history_prompt_start(raw) {
            let has_own_rule_above = idx > 0
                && (is_card_top_border(&lines[idx - 1], lines[idx - 1].trim())
                    || is_narrow_above_history_rule(&lines[idx - 1], lines[idx - 1].trim(), top_width))
                && !is_rule_below_history_prompt(lines, idx - 1, top_width);
            return !has_own_rule_above;
        }
        if raw.starts_with('>')
            || trimmed == ">"
            || is_non_strict_horizontal_divider(trimmed)
            || is_horizontal_border_line(raw, trimmed)
            || crate::screen::is_history_boundary(trimmed)
            || is_busy_line(trimmed)
            || is_auth_line(trimmed)
            || is_modal_line(trimmed)
            || is_numbered_menu_item(trimmed)
        {
            return false;
        }
    }
    false
}

/// Check for a double-bordered modal/auth/busy dialog above `top_pos` across the full captured terminal screen height:
/// if any outer horizontal box-drawing border sits above `top_pos` and encloses auth/modal/busy/numbered-menu lines,
/// classify and block, while a single top border with normal conversation history above it — including the
/// single/heavy dividers agy draws directly beneath (1.6.1) or above (1.6.4) historical user prompts — stays Ready.
fn check_sandwich_above_top_border(lines: &[String], non_empty: &[(usize, &str)], top_pos: usize) -> Option<ComposerCheck> {
    if top_pos == 0 {
        return None;
    }
    let top_width = non_empty[top_pos].1.chars().count();
    for k in (0..top_pos).rev() {
        let (raw_k, line_k) = non_empty[k];
        if !is_horizontal_border_line(&lines[raw_k], line_k) || is_history_prompt_divider(lines, raw_k, line_k, top_width) {
            continue;
        }
        let sandwich = &non_empty[k + 1..top_pos];
        if sandwich.is_empty() {
            continue;
        }
        if let Some(ui) = classify_ui_lines(sandwich) {
            return Some(ui);
        }
        if sandwich.iter().any(|(_, l)| is_numbered_menu_item(l)) {
            return Some(ComposerCheck::Modal);
        }
    }
    None
}

fn is_col0_vbar(raw: &str) -> bool {
    !raw.starts_with(char::is_whitespace) && raw.starts_with(['│', '┃'])
}

fn is_tree_vbar_branch(raw: &str) -> bool {
    raw.trim_start_matches(['│', '┃', ' ']).starts_with(['├', '└'])
}

fn is_tree_vbar_row(raw: &str) -> bool {
    let rest = raw.trim_start_matches(['│', '┃', ' ']);
    rest.is_empty() || rest.starts_with(['├', '└'])
}

/// Detect column-0 left-border cards rendered directly above the composer top border (at most 1 blank row gap),
/// peeling only leading tree rows directly connected to a col-0 `├` row with zero blank rows and failing closed
/// to `Modal` on any trailing non-tree card rows.
fn check_above_input_card(lines: &[String], non_empty: &[(usize, &str)], top_pos: usize) -> Option<ComposerCheck> {
    if top_pos == 0 {
        return None;
    }
    let top_raw = non_empty[top_pos].0;
    let end_raw = non_empty[top_pos - 1].0;
    if top_raw > end_raw + 2 || !is_col0_vbar(&lines[end_raw]) {
        return None;
    }
    let mut start_pos = top_pos - 1;
    while start_pos > 0 {
        let prev_raw = non_empty[start_pos - 1].0;
        let cur_raw = non_empty[start_pos].0;
        if cur_raw != prev_raw + 1 || !is_col0_vbar(&lines[prev_raw]) {
            break;
        }
        start_pos -= 1;
    }
    let mut card_start = start_pos;
    let connected_to_tree_above = start_pos > 0
        && non_empty[start_pos].0 == non_empty[start_pos - 1].0 + 1
        && {
            let prev = &lines[non_empty[start_pos - 1].0];
            !prev.starts_with(char::is_whitespace) && prev.starts_with('├')
        };
    if connected_to_tree_above {
        let mut scan = start_pos;
        let mut last_branch_end = start_pos;
        while scan < top_pos && is_tree_vbar_row(&lines[non_empty[scan].0]) {
            if is_tree_vbar_branch(&lines[non_empty[scan].0]) {
                last_branch_end = scan + 1;
            }
            scan += 1;
        }
        card_start = last_branch_end;
    }
    let card_block = &non_empty[card_start..top_pos];
    if card_block.is_empty() {
        return None;
    }
    let stripped: Vec<(usize, &str)> = card_block
        .iter()
        .map(|&(raw_i, _)| {
            let s = lines[raw_i]
                .strip_prefix('│')
                .or_else(|| lines[raw_i].strip_prefix('┃'))
                .unwrap_or(&lines[raw_i])
                .trim();
            (raw_i, s)
        })
        .collect();
    Some(classify_ui_lines(&stripped).unwrap_or(ComposerCheck::Modal))
}

fn is_attached_to_history_prompt(lines: &[String], raw_idx: usize) -> bool {
    if !lines[raw_idx].starts_with(char::is_whitespace) {
        return false;
    }
    let start = raw_idx.saturating_sub(16);
    for idx in (start..raw_idx).rev() {
        let raw = &lines[idx];
        let trimmed = raw.trim();
        if trimmed.is_empty() || is_horizontal_border_line(raw, trimmed) || is_non_strict_horizontal_divider(trimmed) {
            return false;
        }
        if is_history_prompt_start(raw) {
            return true;
        }
        if !raw.starts_with(char::is_whitespace) {
            return false;
        }
    }
    false
}

fn is_exact_auth_prompt_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "select login method:"
            | "you are currently not signed in."
            | "welcome back! you are currently not signed in."
            | "waiting for authentication"
            | "waiting for authentication..."
            | "waiting for authentication…"
            | "authentication required"
            | "authentication required."
            | "authentication required:"
            | "select an authentication method"
            | "select an authentication method:"
            | "select authentication method"
            | "select authentication method:"
            | "choose login method"
            | "choose login method:"
            | "enter your api key"
            | "enter your api key:"
            | "press enter to sign in"
            | "press enter to sign in."
    )
}

/// Block a standalone auth prompt or tool-permission title directly above the composer top border (at most 1 blank
/// row gap) — or either title paired with dialog control/option rows just above the top border (up to 10 non-empty
/// lines) — in both main and framed-fallback paths, without blocking inline history prose or wrapped prompts.
fn check_permission_or_auth_above_top_border(lines: &[String], non_empty: &[(usize, &str)], top_pos: usize) -> Option<ComposerCheck> {
    if top_pos == 0 {
        return None;
    }
    let top_raw = non_empty[top_pos].0;
    let (prev_raw, prev_trimmed) = non_empty[top_pos - 1];
    if top_raw <= prev_raw + 2 && !is_attached_to_history_prompt(lines, prev_raw) {
        if is_exact_auth_prompt_line(prev_trimmed) {
            return Some(ComposerCheck::Auth);
        }
        if is_exact_tool_permission_title(prev_trimmed) {
            return Some(ComposerCheck::Modal);
        }
    }
    let mut saw_dialog_control = false;
    for &(raw_i, trimmed) in non_empty[..top_pos].iter().rev().take(10) {
        if is_horizontal_border_line(&lines[raw_i], trimmed)
            || is_non_strict_horizontal_divider(trimmed)
            || is_history_prompt_start(&lines[raw_i])
        {
            break;
        }
        if saw_dialog_control && !is_attached_to_history_prompt(lines, raw_i) {
            if is_exact_auth_prompt_line(trimmed) {
                return Some(ComposerCheck::Auth);
            }
            if is_exact_tool_permission_title(trimmed) {
                return Some(ComposerCheck::Modal);
            }
        }
        if is_dialog_control_line(trimmed) {
            saw_dialog_control = true;
        }
    }
    None
}

/// Detect live borderless activity/busy status lines directly above the composer top border (scanning at most 4
/// non-empty lines and stopping at any horizontal rule or historical prompt).
fn is_live_busy_above_top_border(lines: &[String], non_empty: &[(usize, &str)], top_pos: usize) -> bool {
    for &(raw_i, trimmed) in non_empty[..top_pos].iter().rev().take(4) {
        if is_horizontal_border_line(&lines[raw_i], trimmed)
            || is_non_strict_horizontal_divider(trimmed)
            || is_history_prompt_start(&lines[raw_i])
        {
            break;
        }
        if is_spinner_busy_line(trimmed) || is_standalone_or_paren_busy_status(trimmed) {
            return true;
        }
    }
    false
}

/// Verify that a plain horizontal rule at `bpos` closes a framed composer box above it
/// (`<top border>` immediately above `>` prompt, matching bottom border width, with no intervening borders).
fn has_framed_composer_above(lines: &[String], non_empty: &[(usize, &str)], bpos: usize) -> bool {
    if bpos < 2 {
        return false;
    }
    let bottom_width = non_empty[bpos].1.chars().count();
    for p in (0..bpos).rev() {
        let (raw_p, line_p) = non_empty[p];
        if !lines[raw_p].starts_with(char::is_whitespace) && line_p.starts_with('>') {
            return p > 0
                && non_empty[p].0 == non_empty[p - 1].0 + 1
                && is_framed_top_border(&lines[non_empty[p - 1].0], non_empty[p - 1].1)
                && non_empty[p - 1].1.chars().count() == bottom_width;
        }
        if is_horizontal_border_line(&lines[raw_p], line_p) || is_non_strict_horizontal_divider(line_p) {
            return false;
        }
    }
    false
}

enum BottomBorderScan {
    Direct(usize),
    AfterActiveItems(usize),
    Overlay(ComposerCheck),
    None,
}

/// Locate the card bottom border above `footer_pos`, inspecting any intervening rows (`between`) without
/// arbitrary line-count caps: UI cues return their exact class, slash-menu items return `Modal`, and
/// strictly whitelisted `ActiveItemsModel` rows are skipped to reach the bottom border.
fn scan_bottom_border_before_footer(lines: &[String], non_empty: &[(usize, &str)], footer_pos: usize) -> BottomBorderScan {
    if footer_pos == 0 {
        return BottomBorderScan::None;
    }
    let footer_raw = non_empty[footer_pos].0;
    let (direct_raw, direct_line) = non_empty[footer_pos - 1];
    if footer_pos >= 2
        && footer_raw.saturating_sub(direct_raw) <= 2
        && !lines[direct_raw].starts_with(char::is_whitespace)
        && is_card_bottom_border(direct_line)
    {
        return BottomBorderScan::Direct(footer_pos - 1);
    }
    if footer_pos < 2 || (!lines[direct_raw].starts_with(char::is_whitespace) && direct_line == ">") {
        return BottomBorderScan::None;
    }
    let mut found_bottom = None;
    for cand_pos in (0..footer_pos - 1).rev() {
        let (raw_i, line_i) = non_empty[cand_pos];
        if !lines[raw_i].starts_with(char::is_whitespace) && line_i == ">" {
            break;
        }
        if !lines[raw_i].starts_with(char::is_whitespace) && is_card_bottom_border(line_i) {
            found_bottom = Some(cand_pos);
            break;
        }
    }
    let Some(bpos) = found_bottom else {
        return BottomBorderScan::None;
    };
    let between = &non_empty[bpos + 1..footer_pos];
    let (braw, bline) = non_empty[bpos];
    if !(bline.contains("ctx ") || has_framed_composer_above(lines, non_empty, bpos)) {
        return BottomBorderScan::None;
    }
    if let Some(ui) = classify_ui_lines(between) {
        return BottomBorderScan::Overlay(ui);
    }
    if between.iter().any(|(_, l)| is_slash_menu_item_line(l)) {
        return BottomBorderScan::Overlay(ComposerCheck::Modal);
    }
    if bpos > 0
        && footer_raw.saturating_sub(non_empty[footer_pos - 1].0) <= 2
        && non_empty[bpos + 1].0.saturating_sub(braw) <= 2
        && between.iter().all(|&(r, l)| is_active_item_row(&lines[r], l))
    {
        return BottomBorderScan::AfterActiveItems(bpos);
    }
    BottomBorderScan::None
}

/// Framed fallback must only accept simple short/unlisted model footers (such as `auto · Gemini` or
/// `auto · Mystery Model · xhigh · ▂ 15%(1d)`), never rescuing malformed slash-token or parenthesized
/// status text that failed strict validation.
fn is_safe_framed_fallback_status(status: &str) -> bool {
    if status.contains('/') {
        return false;
    }
    status.split('·').map(str::trim).all(|seg| !seg.contains(['(', ')']) || is_quota_segment(seg))
}

/// Bordered composer classification for framed screens whose right-hand footer uses a short or newer
/// model name outside the borderless status whitelist (e.g. `auto · Gemini`, `plan · Gemini`, or a new model),
/// or compact 8..19-col frames whose footer was already validated by `find_composer_footer`, while enforcing
/// flush-left footer, zero blank lines inside the frame, sandwich/above-card/permission/auth/busy guards,
/// styled-only 1..=3 line mode placeholders, and full framed multi-line draft detection.
fn check_framed_composer_fallback(
    lines: &[String],
    ansi_lines: Option<&[String]>,
    non_empty: &[(usize, &str)],
    footer_pos: usize,
    footer_valid: bool,
) -> Option<ComposerCheck> {
    if footer_pos < 3 {
        return None;
    }
    let (footer_raw, footer_trimmed) = non_empty[footer_pos];
    if !footer_valid {
        if footer_pos + 1 != non_empty.len() {
            return None;
        }
        let rest = strip_footer_prefix(&lines[footer_raw], footer_trimmed)?;
        let status = rest.trim();
        if is_forbidden_footer_text(status) || has_dialog_footer_marker(status) || !is_safe_framed_fallback_status(status) {
            return None;
        }
    }

    let bottom_pos = match scan_bottom_border_before_footer(lines, non_empty, footer_pos) {
        BottomBorderScan::Direct(bpos) => {
            if footer_raw != non_empty[bpos].0 + 1 {
                return None;
            }
            bpos
        }
        BottomBorderScan::AfterActiveItems(bpos) => bpos,
        BottomBorderScan::Overlay(ui) => return Some(ui),
        BottomBorderScan::None => return None,
    };
    if bottom_pos < 2 {
        return None;
    }
    let bottom_raw = non_empty[bottom_pos].0;
    let prompt_end_pos = bottom_pos - 1;
    let prompt_end_raw = non_empty[prompt_end_pos].0;
    if bottom_raw != prompt_end_raw + 1 {
        return None;
    }

    // Find the contiguous 1..=3 line prompt block directly enclosed by a flush-left top border (the only path that can return Ready).
    for back in 0..=2.min(prompt_end_pos.saturating_sub(1)) {
        let prompt_start_pos = prompt_end_pos - back;
        let top_pos = prompt_start_pos - 1;
        let (prompt_start_raw, prompt_start_trimmed) = non_empty[prompt_start_pos];
        let (top_raw, top_trimmed) = non_empty[top_pos];
        if lines[prompt_start_raw].starts_with(char::is_whitespace) || !prompt_start_trimmed.starts_with('>') {
            continue;
        }
        if prompt_start_raw != top_raw + 1 || !is_framed_top_border(&lines[top_raw], top_trimmed) {
            continue;
        }
        let mut contiguous = true;
        for k in prompt_start_pos..prompt_end_pos {
            if non_empty[k + 1].0 != non_empty[k].0 + 1 {
                contiguous = false;
                break;
            }
        }
        if !contiguous {
            continue;
        }
        if let Some(ui) = check_sandwich_above_top_border(lines, non_empty, top_pos) {
            return Some(ui);
        }
        if let Some(ui) = check_above_input_card(lines, non_empty, top_pos) {
            return Some(ui);
        }
        if let Some(ui) = check_permission_or_auth_above_top_border(lines, non_empty, top_pos) {
            return Some(ui);
        }
        if is_live_busy_above_top_border(lines, non_empty, top_pos) {
            return Some(ComposerCheck::Busy);
        }
        if back == 0 && prompt_start_trimmed == ">" {
            return Some(ComposerCheck::Ready);
        }
        let first_after = prompt_start_trimmed.strip_prefix('>').unwrap_or("").trim();
        if let Some(ansi) = ansi_lines
            && !first_after.is_empty()
            && crate::screen::block_after_mark_is_all_styled('>', &ansi[prompt_start_raw..=prompt_end_raw])
        {
            let mut joined_nospace = first_after.to_string();
            let mut joined_spaced = first_after.to_string();
            for &(_, pl) in &non_empty[prompt_start_pos + 1..=prompt_end_pos] {
                joined_nospace.push_str(pl);
                joined_spaced.push(' ');
                joined_spaced.push_str(pl);
            }
            if is_agy_placeholder_hint(&joined_nospace) || is_agy_placeholder_hint(&joined_spaced) {
                return Some(ComposerCheck::Ready);
            }
        }
        return Some(ComposerCheck::Draft);
    }

    // Longer (4+ line) or multi-paragraph framed drafts enclosed by a flush-left top border: never returns Ready.
    for prompt_start_pos in (1..=prompt_end_pos).rev() {
        let (raw_p, line_p) = non_empty[prompt_start_pos];
        if !lines[raw_p].starts_with(char::is_whitespace) && line_p.starts_with('>') {
            let top_pos = prompt_start_pos - 1;
            let (top_raw, top_trimmed) = non_empty[top_pos];
            if raw_p == top_raw + 1 && is_framed_top_border(&lines[top_raw], top_trimmed) {
                if let Some(ui) = classify_ui_lines(&non_empty[prompt_start_pos..=prompt_end_pos]) {
                    return Some(ui);
                }
                return Some(ComposerCheck::Draft);
            }
            break;
        }
        if is_horizontal_border_line(&lines[raw_p], line_p) || is_non_strict_horizontal_divider(line_p) {
            break;
        }
    }
    None
}

fn check_composer_impl(lines: &[String], ansi_lines: Option<&[String]>) -> ComposerCheck {
    let non_empty: Vec<(usize, &str)> = lines.iter().enumerate().map(|(i, l)| (i, l.trim())).filter(|(_, l)| !l.is_empty()).collect();
    if non_empty.is_empty() {
        return ComposerCheck::Unknown;
    }
    let Some((footer_pos, footer_status)) = find_composer_footer(lines, &non_empty) else {
        return classify_ui_lines(&non_empty).unwrap_or(ComposerCheck::Unknown);
    };
    match footer_status {
        FooterStatus::Valid => {}
        FooterStatus::Modal => return ComposerCheck::Modal,
        FooterStatus::Unknown => {
            return check_framed_composer_fallback(lines, ansi_lines, &non_empty, footer_pos, false)
                .unwrap_or(ComposerCheck::Unknown);
        }
    }
    if footer_pos == 0 {
        return ComposerCheck::Unknown;
    }

    // agy renders a single card bottom border (`────... ctx N% ──` or `────...`) above `? for shortcuts`,
    // optionally with slash-completion rows or `ActiveItemsModel` rows in between.
    let mut prompt_pos = footer_pos - 1;
    let mut has_bottom_border = false;
    let mut bottom_raw = non_empty[prompt_pos].0;
    match scan_bottom_border_before_footer(lines, &non_empty, footer_pos) {
        BottomBorderScan::Direct(bpos) | BottomBorderScan::AfterActiveItems(bpos) => {
            has_bottom_border = true;
            bottom_raw = non_empty[bpos].0;
            prompt_pos = bpos - 1;
            let (prev_raw, prev_line) = non_empty[prompt_pos];
            if prompt_pos > 0
                && bottom_raw == prev_raw + 1
                && non_empty[bpos].1.contains("ctx ")
                && !lines[prev_raw].starts_with(char::is_whitespace)
                && prev_line.chars().count() >= 20
                && prev_line.chars().all(|c| matches!(c, '─' | '━'))
            {
                bottom_raw = prev_raw;
                prompt_pos -= 1;
            }
        }
        BottomBorderScan::Overlay(ui) => return ui,
        BottomBorderScan::None => {}
    }

    let (mut prompt_raw_idx, prompt_line) = non_empty[prompt_pos];
    let mut prompt_start_pos = prompt_pos;
    let mut accepted_empty_prompt = false;

    if prompt_line == ">" && !lines[prompt_raw_idx].starts_with(char::is_whitespace) {
        accepted_empty_prompt = true;
    } else if let Some(ansi) = ansi_lines {
        for back in 0..=2.min(prompt_pos) {
            let start_pos = prompt_pos - back;
            let (start_raw, start_plain) = non_empty[start_pos];
            if lines[start_raw].starts_with(char::is_whitespace) || !start_plain.starts_with('>') {
                continue;
            }
            let mut adjacent = true;
            for k in start_pos..prompt_pos {
                if non_empty[k + 1].0 != non_empty[k].0 + 1 {
                    adjacent = false;
                    break;
                }
            }
            if !adjacent {
                continue;
            }
            let first_after = start_plain.strip_prefix('>').unwrap_or("").trim();
            if first_after.is_empty() || !crate::screen::block_after_mark_is_all_styled('>', &ansi[start_raw..=prompt_raw_idx]) {
                continue;
            }
            let mut joined_nospace = first_after.to_string();
            let mut joined_spaced = first_after.to_string();
            for &(_, pl) in &non_empty[start_pos + 1..=prompt_pos] {
                joined_nospace.push_str(pl);
                joined_spaced.push(' ');
                joined_spaced.push_str(pl);
            }
            if is_agy_placeholder_hint(&joined_nospace) || is_agy_placeholder_hint(&joined_spaced) {
                prompt_raw_idx = start_raw;
                prompt_start_pos = start_pos;
                accepted_empty_prompt = true;
                break;
            }
        }
    }

    if !accepted_empty_prompt {
        let mut ctx_start = prompt_pos + 1;
        let mut idx = prompt_pos + 1;
        while idx > 0 {
            idx -= 1;
            let (raw_i, line) = non_empty[idx];
            if is_card_top_border(&lines[raw_i], line) {
                break;
            }
            ctx_start = idx;
        }
        if let Some(ui) = classify_ui_lines(&non_empty[ctx_start..=prompt_pos]) {
            return ui;
        }
        if prompt_line.starts_with('>') || non_empty[ctx_start..=prompt_pos].iter().any(|(_, l)| l.starts_with('>')) {
            return ComposerCheck::Draft;
        }
        return ComposerCheck::Unknown;
    }

    // Reject blank rows inside a bordered card between prompt and bottom border.
    if has_bottom_border && bottom_raw > non_empty[prompt_pos].0 + 1 {
        return ComposerCheck::Unknown;
    }

    if prompt_start_pos == 0 {
        return ComposerCheck::Ready;
    }

    // If a strict card top border sits directly above `prompt_start_pos`, scan across the full terminal
    // screen height for any double-bordered modal/auth/busy/menu sandwich above it; otherwise single-border
    // history above it is cleanly isolated.
    let (above_raw, above_line) = non_empty[prompt_start_pos - 1];
    if is_card_top_border(&lines[above_raw], above_line) {
        if let Some(ui) = check_sandwich_above_top_border(lines, &non_empty, prompt_start_pos - 1) {
            return ui;
        }
        if let Some(ui) = check_above_input_card(lines, &non_empty, prompt_start_pos - 1) {
            return ui;
        }
        if let Some(ui) = check_permission_or_auth_above_top_border(lines, &non_empty, prompt_start_pos - 1) {
            return ui;
        }
        if is_live_busy_above_top_border(lines, &non_empty, prompt_start_pos - 1) {
            return ComposerCheck::Busy;
        }
        return ComposerCheck::Ready;
    }

    // Compact 8..19-col framed composer with valid empty or strict (possibly wrapped) status footer.
    if has_bottom_border
        && is_framed_top_border(&lines[above_raw], above_line)
        && let Some(framed) = check_framed_composer_fallback(lines, ansi_lines, &non_empty, footer_pos, true)
    {
        return framed;
    }

    let higher_top = (0..prompt_start_pos - 1).rev().find(|&p| {
        let (raw_i, line) = non_empty[p];
        is_card_top_border(&lines[raw_i], line)
    });

    // Whenever a card bottom border or card top border is present, no menu/text lines may sit between
    // the card top border and `>` (zero-noise card body).
    if has_bottom_border || higher_top.is_some() {
        let scan_start = higher_top.map(|p| p + 1).unwrap_or(0);
        let card_body = &non_empty[scan_start..prompt_start_pos];
        if let Some(ui) = classify_ui_lines(card_body) {
            return ui;
        }
        if card_body.iter().any(|(_, l)| is_numbered_menu_item(l)) {
            return ComposerCheck::Modal;
        }
        let mut cur = prompt_raw_idx;
        while cur > 0 {
            cur -= 1;
            let trimmed = lines[cur].trim();
            if is_agy_history_boundary(&lines[cur], trimmed) || is_flush_history_rule(&lines[cur], trimmed) {
                break;
            }
            if trimmed.starts_with('>') {
                return ComposerCheck::Draft;
            }
        }
        return ComposerCheck::Unknown;
    }

    // Borderless screen: scan full screen height for auth/modal/busy, and walk upward above `prompt_raw_idx`
    // without letting non-strict short/double horizontal rules or blank lines adjacent to them terminate
    // backtracking prematurely; divider-free blank lines still terminate so borderless history stays Ready.
    let context = &non_empty[0..prompt_start_pos];
    if let Some(ui) = classify_ui_lines(context) {
        return ui;
    }
    let mut cur = prompt_raw_idx;
    let mut contiguous_lines = 0usize;
    let mut saw_numbered_item = false;
    let mut consecutive_numbered = 0usize;
    let mut crossed_non_strict_divider = false;
    let mut crossed_flush_history_rule = false;
    let mut just_crossed_divider = false;
    while cur > 0 {
        cur -= 1;
        let raw = &lines[cur];
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            let next_non_empty = (0..cur).rev().find(|&i| !lines[i].trim().is_empty());
            let next_is_divider = next_non_empty.is_some_and(|i| is_non_strict_divider_line(&lines[i], lines[i].trim()));
            let next_is_menu_after_divider =
                crossed_non_strict_divider && next_non_empty.is_some_and(|i| is_numbered_menu_item(lines[i].trim()));
            if just_crossed_divider || next_is_divider || next_is_menu_after_divider {
                continue;
            }
            if has_menu_above_indented_rule(lines, cur) {
                return ComposerCheck::Modal;
            }
            break;
        }
        if is_agy_history_boundary(raw, trimmed) {
            break;
        }
        if is_non_strict_divider_line(raw, trimmed) {
            crossed_non_strict_divider = true;
            if is_flush_history_rule(raw, trimmed) {
                crossed_flush_history_rule = true;
            }
            just_crossed_divider = true;
            continue;
        }
        if trimmed.starts_with('>') && !crossed_flush_history_rule {
            return ComposerCheck::Draft;
        }
        contiguous_lines += 1;
        if is_numbered_menu_item(trimmed) {
            if just_crossed_divider {
                return ComposerCheck::Modal;
            }
            saw_numbered_item = true;
            consecutive_numbered += 1;
        } else {
            consecutive_numbered = 0;
        }
        just_crossed_divider = false;
        if consecutive_numbered >= 2 {
            return ComposerCheck::Modal;
        }
        if contiguous_lines >= 9 {
            if saw_numbered_item {
                return ComposerCheck::Modal;
            }
            if !crossed_flush_history_rule {
                return ComposerCheck::Unknown;
            }
        }
    }
    ComposerCheck::Ready
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn titles_prefer_the_hook_then_look_up_only_the_current_conversation() {
        let home = std::env::temp_dir().join(format!("agy ?#% {}", paths::short_id()));
        let dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("conversation_summaries.db");
        let mut r = Run { conv: "fallback".into(), ..Default::default() };
        assert_eq!(title_in(&home, &r), None);
        assert!(!path.exists());
        let db = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(title_in(&home, &r), None);
        db.execute_batch(
            "CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT NOT NULL);
             INSERT INTO conversation_summaries VALUES ('fallback','Old'), ('current','New'), ('empty','');",
        )
        .unwrap();
        assert_eq!(title_in(&home, &r).as_deref(), Some("Old"));
        for (id, expected) in [("", Some("Old")), ("current", Some("New")), ("empty", None), ("missing", None)] {
            r.agy = Some(AgyTitle { conversation_id: id.into(), ..Default::default() });
            assert_eq!(title_in(&home, &r).as_deref(), expected);
            assert_eq!(Agy.live_title(&r, "pane"), None);
        }
        r.agy = None;
        r.hook_title = "From hook".into();
        assert_eq!(title_in(&home, &r).as_deref(), Some("From hook"));
        assert_eq!(Agy.live_title(&r, "pane").as_deref(), Some("From hook"));
        drop(db);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn reading_a_wal_database_never_creates_missing_sidecars() {
        let home = std::env::temp_dir().join(format!("agy wal ?#% {}", paths::short_id()));
        let dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("conversation_summaries.db");
        let wal = path.with_extension("db-wal");
        let shm = path.with_extension("db-shm");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT);")
            .unwrap();
        db.execute("INSERT INTO conversation_summaries VALUES ('c', 'In WAL')", []).unwrap();
        let r = Run { conv: "c".into(), ..Default::default() };
        assert_eq!(title_in(&home, &r).as_deref(), Some("In WAL"));
        // An empty title in the live WAL supersedes the one in the checkpoint.
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); UPDATE conversation_summaries SET title = '';").unwrap();
        assert_eq!(title_in(&home, &r), None);
        db.execute("UPDATE conversation_summaries SET title = 'In WAL'", []).unwrap();
        drop(db);
        assert!(!wal.exists() && !shm.exists());
        assert_eq!(title_in(&home, &r).as_deref(), Some("In WAL"));
        assert!(!wal.exists() && !shm.exists());
        fs::write(&wal, []).unwrap();
        assert_eq!(title_in(&home, &r).as_deref(), Some("In WAL"));
        assert_eq!(wal.metadata().unwrap().len(), 0);
        assert!(!shm.exists());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn pane_titles_respect_the_lock_and_fall_back_to_the_session_name() {
        let mut frame = AgyTitle { conversation_title: Some("From stream".into()), ..Default::default() };
        let mut r = Run { named: "My name".into(), auto_title: "From database".into(), locked: true, ..Default::default() };
        assert_eq!(frame.pane_title(&r), "My name");
        r.locked = false;
        assert_eq!(frame.pane_title(&r), "From stream");
        frame.conversation_title = None;
        assert_eq!(frame.pane_title(&r), "From database");
        r.auto_title.clear();
        assert_eq!(frame.pane_title(&r), "My name");
    }

    #[test]
    fn launch_merges_settings_files_and_json_and_preserves_argument_boundaries() {
        let dir = std::env::temp_dir().join(paths::short_id());
        fs::create_dir(&dir).unwrap();
        let original = r#"{"permissions":{"allow":[],"deny":["*"]},"colorScheme":"light","agentMode":"","title":{"type":"static"}}"#;
        fs::write(dir.join("my settings.json"), original).unwrap();
        let tool = Tool {
            cmd: strings(&["wrapper", "agy"]),
            args: strings(&["--settings", "my settings.json", "--model", "Gemini"]),
            ..Default::default()
        };
        let s =
            Session { dir: dir.to_string_lossy().into_owned(), args: strings(&["--settings={\"x\":1}", "--foo"]), ..Default::default() };
        let args = Agy.argv(&tool, &s, &Agy.resume("c1", &Run::default()), "/it's aca").unwrap();
        assert_eq!(args[..5], ["wrapper", "agy", "--conversation", "c1", "--settings"]);
        assert_eq!(args[6..], ["--model", "Gemini", "--foo"]);

        // Router overrides replace inherited worker model/effort without dropping other tool flags.
        let mut rtool = Tool {
            args: strings(&["--dangerously-skip-permissions", "--effort", "xhigh", "--model=old"]),
            ..Default::default()
        };
        let rcfg = crate::config::parse("[router]\ntool='agy'\nmodel='gemini-4-hydrogen-high'\neffort='high'").router;
        configure_router(&mut rtool, &rcfg);
        assert_eq!(
            rtool.args,
            strings(&["--dangerously-skip-permissions", "--model", "gemini-4-hydrogen-high", "--effort", "high"])
        );
        let settings: Value = serde_json::from_str(&args[5]).unwrap();
        assert_eq!(
            settings,
            json!({"permissions":{"allow":[],"deny":["*"]},"colorScheme":"light", "agentMode":"", "x":1,
            "title":{"type":"command", "command":r#"[ -x '/it'\''s aca' ] || exit 0; exec '/it'\''s aca' hook-title agy"#}})
        );
        assert_eq!(fs::read_to_string(dir.join("my settings.json")).unwrap(), original);
        let conflicting = Session { args: strings(&[r#"--settings={"permissions":{"allow":["*"]}}"#]), ..s.clone() };
        assert!(Agy.argv(&tool, &conflicting, &How::Fresh, "aca").is_err());
        let fresh = Agy.argv(&Tool::default(), &Session::default(), &Agy.resume("", &Run::default()), "aca").unwrap();
        assert_eq!(fresh[..2], ["agy", "--settings"]);
        assert_eq!(serde_json::from_str::<Value>(&fresh[2]).unwrap().as_object().unwrap().len(), 1);
        for bad in ["--settings", "--settings=absent.json", "--settings={broken"] {
            assert!(Agy.argv(&Tool::default(), &Session { args: strings(&[bad]), ..s.clone() }, &How::Fresh, "aca").is_err());
        }
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(Agy.opening("hello"), Some(strings(&["-i"])));
        assert_eq!((Agy.opening("-v"), Agy.opening("a\nb")), (None, None));
        assert!(!Agy.can_fork() && Agy.home_var().is_none());
    }

    #[test]
    fn adopting_carries_flags_but_never_replays_an_opening() {
        for (flags, id) in [
            (vec!["--conversation", "abc"], "abc"),
            (vec!["--conversation=abc"], "abc"),
            (vec!["-r", "abc"], "abc"),
            (vec!["--resume", "abc"], "abc"),
            (vec!["--resume"], ""),
            (vec!["-c"], ""),
            (vec!["--continue"], ""),
        ] {
            let mut args = strings(&["agy", "-i", "hello"]);
            args.extend(strings(&flags));
            args.extend(strings(&["--model", "m"]));
            let live = Agy.live(0, None, &args, &|_| false);
            assert_eq!(live.conv, id);
            assert_eq!(live.args, Some(strings(&["--model", "m"])));
        }
        assert_eq!(crate::agent::by_comm("agy"), Some("agy"));
    }

    #[test]
    fn adopt_keeps_valued_options_with_spaces_and_separates_the_opening() {
        let settings = r#"{"trustedWorkspaces":["/tmp/my project"]}"#;
        let mut argv = strings(&["agy", "--conversation=c1", "--settings", settings, "--model", "Gemini 4 Neon (High)"]);
        let mut expected = argv[2..].to_vec();
        for flag in [
            "--add-dir",
            "--agent",
            "--effort",
            "--log-file",
            "--mode",
            "--model",
            "--project",
            "--settings",
            "--json-schema",
            "--print-timeout",
            "--input-format",
            "--output-format",
        ] {
            for option in [strings(&[flag, "two words"]), vec![format!("{flag}=two words")]] {
                argv.extend_from_slice(&option);
                expected.extend(option);
            }
        }
        argv.extend(strings(&["-i", "hello there", "--prompt-interactive=hello again", "--continue"]));
        let live = Agy.live(0, None, &argv, &|_| false);
        assert_eq!((live.conv.as_str(), live.args), ("c1", Some(expected)));
        for tail in [&["positional prompt"][..], &["--", "--model=literal"], &["--settings"]] {
            let mut args = argv.clone();
            args.extend(strings(tail));
            assert!(Agy.live(0, None, &args, &|_| false).args.is_none());
        }
    }

    // Trimmed 1.5.16 steps, including a planner tool call without any reply text.
    const TURN: &str = r#"{"step_index":5,"type":"USER_INPUT","content":"<USER_REQUEST>\nReply with the single word: ok\n</USER_REQUEST>\n<ADDITIONAL_METADATA>…</ADDITIONAL_METADATA>"}
{"step_index":6,"type":"SYSTEM_MESSAGE","content":"[Notice] All your subagents and background tasks have been stopped due to server restart."}
{"step_index":8,"type":"PLANNER_RESPONSE","content":"ok"}"#;
    const NO_REPLY: &str = r#"{"type":"USER_INPUT","content":"<USER_REQUEST>\nFirst run `pwd`, then run `rm notes.txt`, as two separate commands. Reply with the pwd output only.\n</USER_REQUEST>"}
{"type":"PLANNER_RESPONSE","tool_calls":[{"name":"run_command","args":{"CommandLine":"rm notes.txt"}}]}
{"type":"GENERIC","status":"ERROR","error":"permission check failed","content":"user denied permission to run command"}"#;

    #[test]
    fn only_planner_text_after_the_latest_user_input_is_a_reply() {
        let f = std::env::temp_dir().join(paths::short_id());
        fs::write(&f, format!("{TURN}\n{}\n{NO_REPLY}", json!({"type":"GENERIC","content":"x".repeat(70000)}))).unwrap();
        let turn = last_turn(&f).unwrap();
        assert!(turn.prompt.starts_with("First run `pwd`"));
        assert_eq!((turn.reply, turn.compacted), (None, false));
        fs::write(&f, format!("{TURN}\n{}", json!({"type":"GENERIC","content":"x".repeat(70000)}))).unwrap();
        let ok = Turn { prompt: "Reply with the single word: ok".into(), reply: Some("ok".into()), compacted: false };
        assert_eq!(last_turn(&f), Some(ok));
        fs::remove_file(f).unwrap();
        assert!(transcript(Path::new("/test"), "../elsewhere").is_none());
    }

    fn redraw(r: &mut Run, home: &Path, json: &str) -> super::super::Events {
        let title: AgyTitle = serde_json::from_str(json).unwrap();
        title.apply(r, home, 123).into_iter().flat_map(|(_, events)| events).collect()
    }

    #[test]
    fn late_first_user_input_fills_the_open_or_closing_turn_without_a_second_start() {
        for (later, steps, terminal) in
            [("tool_use", TURN, "turn.done"), ("idle", TURN, "turn.done"), ("idle", NO_REPLY, "turn.interrupted")]
        {
            let home = std::env::temp_dir().join(paths::short_id());
            let file = transcript(&home, "new").unwrap();
            let mut r = Run::default();
            let mut v = json!({"agent_state":"working", "conversation_id":""});
            assert_eq!(redraw(&mut r, &home, &v.to_string()), [("turn.started", json!({"prompt":""}))]);
            v["conversation_id"] = json!("new");
            assert!(redraw(&mut r, &home, &v.to_string()).is_empty());
            assert!(r.prompt.is_empty());
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, steps).unwrap();
            v["agent_state"] = json!(later);
            let mut events = redraw(&mut r, &home, &v.to_string());
            let prompt = if steps == TURN { "Reply with the single word: ok" } else { "First run `pwd`" };
            assert!(r.prompt.starts_with(prompt), "{}", r.prompt);
            if later != "idle" {
                assert!(events.is_empty());
                v["agent_state"] = json!("idle");
                events = redraw(&mut r, &home, &v.to_string());
            }
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].0, terminal);
            if terminal == "turn.done" {
                assert_eq!(events[0].1, json!({"last":"ok", "secs":0, "bg":0}));
            }
            fs::remove_dir_all(home).unwrap();
        }
    }

    // Trimmed 1.5.20 steps of a manual compaction: the checkpoint follows the command, and nothing replies.
    const COMPACT: &str = r#"{"step_index":994,"type":"USER_INPUT","content":"<USER_REQUEST>\n/compact\n</USER_REQUEST>\n<ADDITIONAL_METADATA>…</ADDITIONAL_METADATA>"}"#;
    const CHECKPOINT: &str = r##"{"step_index":995,"type":"CHECKPOINT","source":"SYSTEM","content":"# Resuming from a compaction\n\nYou are continuing work on the task described above"}"##;

    #[test]
    fn a_finished_compact_lets_held_messages_through_and_is_not_an_interrupt() {
        let home = std::env::temp_dir().join(paths::short_id());
        let file = transcript(&home, "c1").unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let working = r#"{"agent_state":"working","conversation_id":"c1"}"#;
        let idle = working.replace("working", "idle");
        let ends = |r: &mut Run, steps: String| {
            fs::write(&file, steps).unwrap();
            redraw(r, &home, working);
            let title: AgyTitle = serde_json::from_str(&idle).unwrap();
            let out = title.apply(r, &home, 456);
            (out[0].0["hook_event_name"].as_str().unwrap().to_string(), out[0].1.iter().map(|e| e.0).collect::<Vec<_>>())
        };
        let mut r = Run { agy: Some(serde_json::from_str(&idle).unwrap()), status: "done".into(), ..Default::default() };
        let mut steps = format!("{TURN}\n{COMPACT}\n{CHECKPOINT}");
        assert_eq!(ends(&mut r, steps.clone()), ("PostCompact".into(), vec![]));
        assert_eq!((r.status.as_str(), r.compacted, r.compacting), ("done", 456, 0));
        assert_eq!(last_turn(&file).unwrap().reply, None);
        // A conversation that compacts on its own mid-turn goes on to reply
        steps.push_str("\n{\"type\":\"PLANNER_RESPONSE\",\"content\":\"carried on\"}");
        assert_eq!(ends(&mut r, steps).0, "Stop");
        for (steps, ended) in [
            // Esc before the checkpoint was written
            (format!("{TURN}\n{COMPACT}"), "Interrupt"),
            // Esc after compacting on its own, before any reply
            (format!("{TURN}\n{}\n{CHECKPOINT}", TURN.lines().next().unwrap()), "Interrupt"),
            (format!("{TURN}\n{}\n{CHECKPOINT}", COMPACT.replace("/compact", "/compact keep the plan")), "PostCompact"),
            (format!("{TURN}\n{}\n{CHECKPOINT}", COMPACT.replace("/compact", "/compactify")), "Interrupt"),
        ] {
            r.status = "done".into();
            assert_eq!(ends(&mut r, steps).0, ended);
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn captured_title_sequence_reports_approval_reply_denial_and_interrupt_once() {
        let home = std::env::temp_dir().join(paths::short_id());
        let file = transcript(&home, "93b602da-528f-41ac-bad3-7cf6c67af176").unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, TURN).unwrap();
        let working = r#"{"agent_state":"working","conversation_id":"93b602da-528f-41ac-bad3-7cf6c67af176"}"#;
        let asking = working.replace("working\"", "tool_use\",\"tool_confirmation_pending\":true");
        let idle = working.replace("working", "idle");
        let mut r = Run::default();
        assert!(redraw(&mut r, &home, r#"{"agent_state":"authenticating","conversation_id":""}"#).is_empty());
        assert!(redraw(&mut r, &home, r#"{"agent_state":"idle","conversation_id":""}"#).is_empty());
        assert_eq!(redraw(&mut r, &home, working), [("turn.started", json!({"prompt":"Reply with the single word: ok"}))]);
        assert_eq!(r.transcript, file.to_string_lossy());
        assert_eq!(redraw(&mut r, &home, &asking)[0].0, "agent.waiting");
        assert_eq!(r.status, "waiting");
        assert!(redraw(&mut r, &home, &asking).is_empty());
        assert!(redraw(&mut r, &home, working).is_empty());
        assert_eq!(r.status, "running");
        assert_eq!(redraw(&mut r, &home, &idle), [("turn.done", json!({"last":"ok","bg":0,"secs":0}))]);
        assert_eq!(r.status, "done");
        fs::write(&file, format!("{TURN}\n{NO_REPLY}")).unwrap();
        redraw(&mut r, &home, working);
        redraw(&mut r, &home, &asking);
        assert_eq!(redraw(&mut r, &home, &idle)[0].0, "turn.interrupted");
        assert_eq!(r.status, "idle");
        redraw(&mut r, &home, working);
        r.status = "idle".into(); // aca interrupt recorded Esc before the redraw.
        assert!(redraw(&mut r, &home, &idle).is_empty());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn late_id_title_review_and_failure_preserve_turn_boundaries() {
        let home = std::env::temp_dir().join(paths::short_id());
        let mut r = Run::default();
        let mut state = json!({"agent_state":"working","conversation_id":""});
        assert_eq!(Agy.on_hook(&mut r, &state, 123)[0].0, "turn.started");
        state["conversation_id"] = json!("c1");
        state["conversation_title"] = json!("Run Pwd And Sleep Commands");
        assert!(redraw(&mut r, &home, &state.to_string()).is_empty());
        assert_eq!((r.status.as_str(), r.hook_title.as_str()), ("running", "Run Pwd And Sleep Commands"));
        state["agent_state"] = json!("reviewing");
        assert_eq!(redraw(&mut r, &home, &state.to_string())[0].0, "agent.waiting");
        state["agent_state"] = json!("working");
        assert!(redraw(&mut r, &home, &state.to_string()).is_empty());
        assert_eq!(r.status, "running");
        state["agent_state"] = json!("error");
        assert_eq!(redraw(&mut r, &home, &state.to_string())[0].0, "turn.failed");
        assert!(redraw(&mut r, &home, &state.to_string()).is_empty());
        state["conversation_id"] = json!("c2");
        state["agent_state"] = json!("idle");
        assert_eq!(redraw(&mut r, &home, &state.to_string())[0].0, "conversation.changed");
    }

    #[test]
    fn agy_accepts_only_an_idle_frame_and_a_blank_or_painted_mode_hint() {
        let visible = |rows: &[&str]| Agy.composer_visible(&strings(rows));
        let bar = "──────────────────";
        let footer = "? for shortcuts   auto · Gemini";
        assert!(visible(&[bar, ">", bar, footer, ""]));
        assert!(!visible(&[">", bar, footer]));
        assert!(!visible(&[bar, ">", "", bar, footer]));
        assert!(!visible(&[bar, ">", bar, "? for shortcutsXYZ"]));
        assert!(!visible(&[bar, ">", bar, footer, "menu"]));
        assert!(!visible(&["Run this command?", bar, ">", bar, footer]));
        assert!(!visible(&[bar, ">", bar, "? for shortcuts   esc to interrupt"]));

        let draft = |prompt: &str| Agy.composer_draft(&strings(&[bar, prompt, bar, footer]));
        let hint = "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
        assert_eq!(draft(">"), Some(false));
        assert_eq!(draft(&format!(">\x1b[m \x1b[0;38;2;78;101;86m{hint}\x1b[m")), Some(false));
        assert_eq!(draft(&format!(">\x1b[m {hint}")), Some(true));
        assert_eq!(draft(&format!("> \x1b[38;5;42m{hint}\x1b[m!")), Some(true));
        assert_eq!(draft("> \x1b[2munsent\x1b[m"), Some(true));
    }

    #[test]
    fn only_the_captured_command_dialog_can_be_answered_with_digits() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let ask = "Requesting permission for:\n   pwd\n\nRun this command?\n> 1. Yes, run command\n  \
            2. Yes, and always allow in this conversation for commands that start with 'pwd'\n  \
            3. Yes, and always allow for commands that start with 'pwd' (Persist to settings.json)\n  4. No, cancel\n\n  \
            ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\nesc to cancel";
        let screen = lines(ask);
        assert_eq!(Agy.screen(&screen), Seen::Ask("pwd".into()));
        assert_eq!(Agy.permission_keys(), Some((Key::Char('1'), Key::Char('4'))));
        assert_eq!(Agy.interrupt_keys(), Some([Key::Escape].as_slice()));
        assert!(!Agy.reports_interrupt());
        let waiting = Run { agy: Some(AgyTitle::default()), status: "waiting".into(), ask_kind: "permission".into(), ..Default::default() };
        assert_eq!(crate::answer::asking(&waiting, &screen).ask, "pwd");
        let unknown = lines("Allow creation of this file?\n> 1. Yes\n  2. Always allow");
        assert_eq!(Agy.screen(&unknown), Seen::Unsure);
        assert!(crate::answer::asking(&waiting, &unknown).kind.is_empty());
        assert_eq!(Agy.screen(&lines("⎿  Interrupted · What should Antigravity CLI do instead?")), Seen::Quiet);
        assert_eq!(Agy.screen(&lines("○ Running (sleep 30)\nesc to cancel")), Seen::Unsure);
        assert_eq!(Agy.screen(&lines("? for shortcuts")), Seen::Unsure);
        let trust = "Do you trust the contents of this project?\n> Yes, I trust this folder";
        assert_eq!(Agy.trust_keys(&lines(trust)), Some(vec![Key::Enter]));
        assert_eq!(Agy.trust_keys(&lines(&trust.replace("> Yes", "Yes"))), None);
        assert_eq!(Agy.trust_keys(&screen), None);
    }

    #[test]
    fn from_title_skips_unused_buckets_without_reset_time() {
        let v = json!({
            "quota": {
                "3p-5h": {"remaining_fraction": 1},
                "3p-weekly": {"remaining_fraction": 1},
                "gemini-5h": {"remaining_fraction": 0.94, "reset_time": "2026-12-15T16:37:56Z"},
                "gemini-weekly": {"remaining_fraction": 0.80, "reset_time": "2026-12-20T14:17:27Z"}
            }
        });
        let limits = Limits::from_title(&v).expect("valid gemini buckets should be preserved");
        assert_eq!(limits.windows.len(), 2);
        assert_eq!(limits.windows[0].0, "5h");
        assert!((limits.windows[0].1 - 6.0).abs() < 1e-6);
        assert_eq!(limits.windows[1].0, "7d");
        assert!((limits.windows[1].1 - 20.0).abs() < 1e-6);
    }

    #[test]
    fn composer_recognizes_empty_short_status_and_wrapped_footers_while_blocking_unsafe_screens() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let long = "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%";

        // Positive: empty prompt with short footer, same-row status footer, narrow wrapped 2-line and 3-line footers.
        for ok in [
            "ready\n> \n? for shortcuts\n",
            &format!("ready\n> \n{long}\n"),
            "1. First item\n2. Second item\n\n> \n? for shortcuts      plan · Claude Opus 4.6 · 92%\n",
            "ready\n> \n? for shortcuts      plan · Claude Sonnet 5.5 · high · ▅ 42%\n",
            "ready\n> \n? for shortcuts      Gemini 4 Neon · xhigh · ▇ 84%\n",
            "ready\n> \n? for shortcuts      Gemini 4 Neon · ▇ 84%\n",
            "ready\n> \n? for shortcuts      auto · Gemini 4 Neon · xhigh\n",
            "ready\n> \n? for shortcuts      auto · Gemini 4 Neo\nn · xhigh · ▇ 84%\n",
            "ready\n> \n? for shortcuts\nauto · Gemini 4 Neon · x\nhigh · ▇ 84%\n",
            "ready\n> \n? for shortcuts      auto · Claude Opus\n4.6 · 84%\n",
            "ready\n> \n? for shortcuts      au\nto · Gemini\n4 Neon · xhigh · ▇ 84%\n",
        ] {
            assert_eq!(check_composer(&lines(ok)), ComposerCheck::Ready, "{ok}");
            assert!(Agy.composer_visible(&lines(ok)), "{ok}");
        }

        // Negative: single-line and multiline drafts with both short and status footers.
        for draft in [
            "ready\n> unfinished\n? for shortcuts\n",
            &format!("ready\n> unfinished\n{long}\n"),
            &format!("ready\n> line one\nline two\n{long}\n"),
            "ready\n> line one\n  indented line two\n? for shortcuts\n",
            &format!("ready\n> \n  second line only\n{long}\n"),
            &format!("ready\n> first draft line\n> \n{long}\n"),
            &format!("ready\n> first draft line\n\n{long}\n"),
        ] {
            assert_eq!(check_composer(&lines(draft)), ComposerCheck::Draft, "{draft}");
            assert!(!Agy.composer_visible(&lines(draft)), "{draft}");
        }

        // Negative: menus, shortcuts overlay, permission prompts, trust gate.
        for modal in [
            "ready\n> \n? for shortcuts\nctrl+c exit · ctrl+l clear\n",
            "ready\n> \n? for shortcuts\n> 1. Gemini 4 Neon\n  2. Gemini 4 Flash\n",
            "Select a model\n↑/↓ Navigate · Enter to select\n> \n? for shortcuts      auto · Gemini 4 Neon · 84%\n",
            "Requesting permission for:\npwd\nRun this command?\n> 1. Yes, run command\n4. No, cancel\n↑/↓ Navigate",
            "Do you trust the contents of this project?\n> Yes, I trust this folder\n",
            "Allow creation of this file?\n> 1. Yes\n  2. Always allow\n",
            "ready\n> \n? for shortcuts   ↑/↓ Navigate · Enter to select\n",
        ] {
            assert_eq!(check_composer(&lines(modal)), ComposerCheck::Modal, "{modal}");
            assert!(!Agy.composer_visible(&lines(modal)), "{modal}");
        }

        // Negative: login / authentication screens.
        for auth in [
            "Sign in to Antigravity\n> 1. Google\n  2. API key\n",
            &format!("Waiting for authentication...\n> \n{long}\n"),
            "Authentication required\n> \n? for shortcuts\n",
        ] {
            assert_eq!(check_composer(&lines(auth)), ComposerCheck::Auth, "{auth}");
            assert!(!Agy.composer_visible(&lines(auth)), "{auth}");
        }

        // Negative: busy / running / compacting screens.
        for busy in [
            "Working esc to cancel\n>\n? for shortcuts\n",
            &format!("○ Running (sleep 30)\nesc to cancel\n> \n{long}\n"),
            &format!("⠋ Thinking...\n> \n{long}\n"),
            &format!("● Compacting context (4s)\n> \n{long}\n"),
        ] {
            assert_eq!(check_composer(&lines(busy)), ComposerCheck::Busy, "{busy}");
            assert!(!Agy.composer_visible(&lines(busy)), "{busy}");
        }

        // Negative: unknown / blank / trailing text after blank line, plus unknown-label & misordered borderless footers.
        for unknown in [
            "",
            "unknown screen",
            "Loading...",
            "ready\n> \n? for shortcuts\n\nSome unrelated line below",
            ">\n? for shortcuts   UNKNOWN_UI_STATE\n",
            &format!(">\n{long}\nPress any key\n"),
            ">\n? for shortcuts   Yes · No\n",
            ">\n? for shortcuts   UNKNOWN · 84%\n",
            ">\n? for shortcuts\nUNKNOWN · 84%\n",
            ">\n? for shortcuts   UNK\nNOWN · 84%\n",
            ">\n? for shortcuts   84% · auto · high\n",
            ">\n? for shortcuts\n84% · auto · high\n",
            ">\n? for shortcuts   84% · auto\n· high\n",
            ">\n? for shortcuts   84% · auto · Gemini 4 Neon · high\n",
            ">\n? for shortcuts   auto · 84% · Gemini 4 Neon\n",
            ">\n? for shortcuts   auto · UNKNOWN · 84%\n",
            ">\n? for shortcuts   auto · high · 84%\n",
            ">\n? for shortcuts   auto · xhigh · Gemini 4 Neon · 84%\n",
            ">\n? for shortcuts   Gemini 4 Neon · auto · 84%\n",
            ">\n? for shortcuts   auto · Claude Code · 84%\n",
            ">\n? for shortcuts   auto · Gemini 4 Neon · 50% · 84%\n",
            ">\n? for shortcuts   auto · Gemini 4 Neon\n",
        ] {
            assert_eq!(check_composer(&lines(unknown)), ComposerCheck::Unknown, "{unknown}");
            assert!(!Agy.composer_visible(&lines(unknown)), "{unknown}");
        }

        // Multi-line drafts (with and without trailing `>`), dialog footers, and separated history.
        for ml_draft in [
            "> first line\nsecond line\n>\n? for shortcuts\n",
            &format!("> draft\n  continuation\n>\n{long}\n"),
            "> line 1\n---\nline 3\n>\n? for shortcuts\n",
            "> line 1\n────────\n>\n? for shortcuts\n",
            "> line 1\nline 2\nline 3\nline 4\n>\n? for shortcuts\n",
            "> para1\n\npara2\n? for shortcuts\n",
            &format!("> draft\n• list item\n{long}\n"),
            &format!("> draft\n─────\n{long}\n"),
        ] {
            assert_eq!(check_composer(&lines(ml_draft)), ComposerCheck::Draft, "{ml_draft}");
            assert!(!Agy.composer_visible(&lines(ml_draft)), "{ml_draft}");
        }
        for dlg_footer in [
            ">\n? for shortcuts   [OK/Cancel]\n",
            &format!(">\n{long}\n[OK/Cancel]\n"),
            ">\n? for shortcuts   OK · Cancel\n",
        ] {
            assert_eq!(check_composer(&lines(dlg_footer)), ComposerCheck::Modal, "{dlg_footer}");
            assert!(!Agy.composer_visible(&lines(dlg_footer)), "{dlg_footer}");
        }
        for history_ok in [
            &format!("> previous user prompt\n\nAssistant reply paragraph\n\n> \n{long}\n"),
            &format!("> previous user prompt\n\nReply line 1\nReply line 2\n> \n{long}\n"),
            &format!("> previous user prompt\n• Assistant reply line\n> \n{long}\n"),
            &format!("> previous user prompt\n● Assistant reply\ncontinuation\n> \n{long}\n"),
            &format!("> previous user prompt\n────────────────────────\n> \n{long}\n"),
            &format!("> previous user prompt\n⎿  Interrupted · What should Antigravity CLI do instead?\n> \n{long}\n"),
        ] {
            assert_eq!(check_composer(&lines(history_ok)), ComposerCheck::Ready, "{history_ok}");
            assert!(Agy.composer_visible(&lines(history_ok)), "{history_ok}");
        }

        // Captured 1.5.31 UI cards with ctx bottom borders, SGR 90 startup hints, and quota reset tags.
        let top = "\x1b[90m────────────────────────────────────────────────────────────────────────────────";
        let sep_ctx6 = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m6%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──";
        let sep_ctx0 = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──";
        let foot_5d = "? for shortcuts\x1b[39m\t\t\t\t\x1b[33mauto\x1b[2m\x1b[39m · Gemini 4 Neon · xhigh · \x1b[0m\x1b[32m▇ 81%(5d)";
        let prompt_empty = "\x1b[94m>\x1b[39m";
        let prompt_hint = "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m";
        let prompt_literal = "\x1b[94m>\x1b[39m Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";

        for card_ok in [
            format!("{top}\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"),
            format!("{top}\n{prompt_hint}\n{sep_ctx0}\n{foot_5d}\n"),
            format!("{prompt_empty}\n{foot_5d}\n"),
            format!("{prompt_empty}\n{sep_ctx6}\n{long}\n"),
            format!("{prompt_hint}\n{long}\n"),
            "ready\n>\n? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 78%(4d)\n".to_string(),
            "ready\n>\n? for shortcuts      plan · Claude Opus 4.6 · 92%(5h)\n".to_string(),
            "ready\n>\n? for shortcuts      auto · Gemini 4 Neon · 50%(1d 2h)\n".to_string(),
            "ready\n>\n? for shortcuts      auto · Gemini 4 Neon · 50%(30m)\n".to_string(),
            "ready\n>\n? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 81%\n(5d)\n".to_string(),
            "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe comm\x1b[39m\n\
             \x1b[90mands auto-approved (shift+tab\x1b[39m\n\
             \x1b[90mto cycle)\x1b[39m\n\
             ──────────────────── ctx 0% ──\n\
             ? for shortcuts   auto · Gemin\ni 4 Neon · xhigh · ▇ 80%(5d)\n"
                .to_string(),
        ] {
            assert_eq!(Agy.composer_check_ansi(&lines(&card_ok)), ComposerCheck::Ready, "{card_ok}");
        }

        for card_draft in [
            format!("{top}\n{prompt_literal}\n{sep_ctx0}\n{foot_5d}\n"),
            format!("{prompt_literal}\n{long}\n"),
            format!("{top}\n\x1b[94m>\x1b[39m \x1b[90mmy custom gray draft\x1b[39m\n{sep_ctx0}\n{foot_5d}\n"),
            format!("{top}\n{prompt_hint} x\n{sep_ctx0}\n{foot_5d}\n"),
            format!("{top}\n\x1b[94m>\x1b[39m draft items\n  • list item\n  >\n{sep_ctx0}\n{foot_5d}\n"),
            format!("{top}\n\x1b[94m>\x1b[39m draft body\n  ─────\n{sep_ctx0}\n{foot_5d}\n"),
            format!("{top}\n\x1b[94m>\x1b[39m draft body\n{sep_ctx0}\n{foot_5d}\n"),
        ] {
            assert_eq!(Agy.composer_check_ansi(&lines(&card_draft)), ComposerCheck::Draft, "{card_draft}");
        }

        for card_bad in [
            ">\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(bad)\n",
            ">\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%()\n",
            ">\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(2h 5d)\n",
            ">\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(5d 2d)\n",
            ">\n? for shortcuts   auto · Gemini 4 Neon (preview) · xhigh · ▇ 81%(5d)\n",
            ">\n? for shortcuts   UNKNOWN · 81%(5d)\n",
            ">\n? for shortcuts   81%(5d) · auto · high\n",
            ">\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(5d)\nPress any key\n",
            ">\n────────── ctx 105% ──\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(5d)\n",
            ">\n────────── Error ──\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(5d)\n",
            &format!("{top}\n\x1b[94m>\x1b[39m draft para1\n\n  para2\n{sep_ctx0}\n                                        auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)\n"),
            &format!("{top}\n\x1b[94m>\x1b[39m draft body\n  • list item\n{sep_ctx0}\n                                        auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)\n"),
            &format!("{top}\n\x1b[94m>\x1b[39m draft body\n  ─────\n{sep_ctx0}\n                                        auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)\n"),
            &format!("{top}\n\x1b[94m>\x1b[39m draft items\n  • list item\n  >\n{sep_ctx0}\n                                        auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)\n"),
        ] {
            assert_ne!(Agy.composer_check_ansi(&lines(card_bad)), ComposerCheck::Ready, "{card_bad}");
        }
        assert_eq!(
            Agy.composer_check_ansi(&lines(">\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(OK/Cancel)\n")),
            ComposerCheck::Modal
        );

        // Prior conversation output above a single flush-left input-card top border stays Ready.
        for history_above_top_ok in [
            format!("Confirm with [y/n] if prompted.\n{top}\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"),
            format!("Run select model to switch.\n{top}\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"),
            format!("> 1. Yes, allow once\n{top}\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"),
            format!("Error: login required when token expires.\n{top}\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"),
            format!("Tip: press esc to cancel a long command.\n{top}\n{prompt_hint}\n{sep_ctx0}\n{foot_5d}\n"),
            format!("Reply [y/n] or select model\n> 1. First option\nlogin required\n{top}\n{prompt_empty}\n{foot_5d}\n"),
        ] {
            assert_eq!(Agy.composer_check_ansi(&lines(&history_above_top_ok)), ComposerCheck::Ready, "{history_above_top_ok}");
        }
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("{top}\nAllow command? [y/n]\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"))),
            ComposerCheck::Modal
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("{top}\nSelect model\n> 1. Gemini 4 Neon\n{sep_ctx6}\n{foot_5d}\n"))),
            ComposerCheck::Modal
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("{top}\nLogin required\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"))),
            ComposerCheck::Auth
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("{top}\n○ Running (esc to cancel)\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"))),
            ComposerCheck::Busy
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("Allow command? [y/n]\n  ────────────────\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"))),
            ComposerCheck::Modal
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("Allow command? [y/n]\n{prompt_empty}\n{foot_5d}\n"))),
            ComposerCheck::Modal
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("Login required\n{prompt_empty}\n{foot_5d}\n"))),
            ComposerCheck::Auth
        );

        // Indented `? for shortcuts` inside a multi-line draft must not be mistaken for a column-0 footer.
        assert_ne!(
            Agy.composer_check_ansi(&lines(&format!(
                "{top}\n{prompt_empty}\n  ? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(5d)\n"
            ))),
            ComposerCheck::Ready
        );
        assert_ne!(
            Agy.composer_check_ansi(&lines(&format!("{top}\n{prompt_empty}\n  ? for shortcuts\n"))),
            ComposerCheck::Ready
        );

        // Short (<20) or double-line (`═`) dividers, and double-bordered sandwiches directly above `>`.
        let short_rule = "────────";
        let dbl_rule = "════════════════════════════════════════";
        let long_rule = "────────────────────────────";
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("Allow command? [y/n]\n{short_rule}\n{prompt_empty}\n{foot_5d}\n"))),
            ComposerCheck::Modal
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("Allow command? [y/n]\n{dbl_rule}\n{prompt_empty}\n{foot_5d}\n"))),
            ComposerCheck::Modal
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("{long_rule}\nRun this command?\n{long_rule}\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"))),
            ComposerCheck::Modal
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("{long_rule}\nAllow execution? [y/n]\n{long_rule}\n{prompt_empty}\n{foot_5d}\n"))),
            ComposerCheck::Modal
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("{dbl_rule}\nLogin required\n{long_rule}\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"))),
            ComposerCheck::Auth
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("{long_rule}\n○ Running (esc to cancel)\n{long_rule}\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"))),
            ComposerCheck::Busy
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("{long_rule}\nAll unit tests passed.\n{long_rule}\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"))),
            ComposerCheck::Ready
        );

        // Zero-noise card body invariant and scrolled-off numbered menus.
        let long_card_menu = format!(
            "{top}\nSelect model\n1. A\n2. B\n3. C\n4. D\n5. E\n6. F\n7. G\n8. H\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"
        );
        assert_eq!(Agy.composer_check_ansi(&lines(&long_card_menu)), ComposerCheck::Modal);
        let card_noise_unknown = format!("{top}\nSome dialog header\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n");
        assert_eq!(Agy.composer_check_ansi(&lines(&card_noise_unknown)), ComposerCheck::Unknown);
        let scrolled_menu = format!(
            "Select a model\n1. A\n2. B\n3. C\n4. D\n5. E\n6. F\n7. G\n8. H\n9. I\n10. J\n{prompt_empty}\n{foot_5d}\n"
        );
        assert_eq!(Agy.composer_check_ansi(&lines(&scrolled_menu)), ComposerCheck::Modal);

        // Double-bordered dialogs of 9, 15, 25, and 65 lines (with internal dividers) always return Modal,
        // while a single top border with 9..65 lines of conversation history stays Ready.
        for body_rows in [9usize, 15, 25, 65] {
            let mut run_cmd_lines = vec![long_rule.to_string(), "Requesting permission for:".to_string(), "Run this command?".to_string()];
            while run_cmd_lines.len() - 1 < body_rows {
                if run_cmd_lines.len() == 6 {
                    run_cmd_lines.push(short_rule.to_string());
                } else {
                    run_cmd_lines.push(format!("  echo payload line {}", run_cmd_lines.len()));
                }
            }
            assert_eq!(run_cmd_lines.len() - 1, body_rows);
            run_cmd_lines.extend([long_rule.to_string(), prompt_empty.to_string(), sep_ctx6.to_string(), foot_5d.to_string()]);
            assert_eq!(
                Agy.composer_check_ansi(&run_cmd_lines),
                ComposerCheck::Modal,
                "double-bordered Run this command? ({body_rows} lines) must be Modal"
            );

            let mut model_lines = vec![long_rule.to_string(), "Select model".to_string()];
            let mut idx = 1usize;
            while model_lines.len() - 1 < body_rows {
                model_lines.push(format!("{idx}. Gemini Model Variant {idx}"));
                idx += 1;
            }
            assert_eq!(model_lines.len() - 1, body_rows);
            model_lines.extend([long_rule.to_string(), prompt_empty.to_string(), sep_ctx6.to_string(), foot_5d.to_string()]);
            assert_eq!(
                Agy.composer_check_ansi(&model_lines),
                ComposerCheck::Modal,
                "double-bordered Select model ({body_rows} lines) must be Modal"
            );

            let mut hist_lines = vec![
                "Confirm with [y/n] if asked.".to_string(),
                "You can also run select model.".to_string(),
                "> 1. Historical quoted option".to_string(),
            ];
            while hist_lines.len() < body_rows {
                hist_lines.push(format!("Assistant output line {}", hist_lines.len()));
            }
            hist_lines.extend([top.to_string(), prompt_empty.to_string(), sep_ctx6.to_string(), foot_5d.to_string()]);
            assert_eq!(
                Agy.composer_check_ansi(&hist_lines),
                ComposerCheck::Ready,
                "single-top-border {body_rows}-line conversation history must stay Ready"
            );
        }

        // Short horizontal line (`────────`) below 10..25-item menus must not stop backtracking and must return Modal.
        for item_count in [10usize, 15, 25] {
            let items = (1..=item_count).map(|i| format!("{i}. Model Option {i}")).collect::<Vec<_>>().join("\n");
            let with_header = format!("Select model\n{items}\n{short_rule}\n{prompt_empty}\n{foot_5d}\n");
            assert_eq!(
                Agy.composer_check_ansi(&lines(&with_header)),
                ComposerCheck::Modal,
                "short rule + {item_count}-item Select model must be Modal"
            );
            let scrolled_header = format!("{items}\n{short_rule}\n{prompt_empty}\n{foot_5d}\n");
            assert_eq!(
                Agy.composer_check_ansi(&lines(&scrolled_header)),
                ComposerCheck::Modal,
                "short rule + {item_count}-item scrolled menu must be Modal"
            );
        }

        // Blank lines adjacent to a non-strict horizontal divider below a borderless numbered menu must return Modal,
        // while strict top-border history and divider-free borderless history remain Ready.
        let items_12 = (1..=12).map(|i| format!("{i}. Model {i}")).collect::<Vec<_>>().join("\n");
        for (label, screen) in [
            ("no-blank", format!("{items_12}\n{short_rule}\n{prompt_empty}\n{foot_5d}\n")),
            ("blank-above-1", format!("{items_12}\n\n{short_rule}\n{prompt_empty}\n{foot_5d}\n")),
            ("blank-above-3", format!("{items_12}\n\n\n\n{short_rule}\n{prompt_empty}\n{foot_5d}\n")),
            ("blank-below-1", format!("{items_12}\n{short_rule}\n\n{prompt_empty}\n{foot_5d}\n")),
            ("blank-below-3", format!("{items_12}\n{short_rule}\n\n\n\n{prompt_empty}\n{foot_5d}\n")),
            ("blank-both-1", format!("{items_12}\n\n{short_rule}\n\n{prompt_empty}\n{foot_5d}\n")),
            ("blank-both-multi", format!("{items_12}\n\n\n{short_rule}\n\n\n{prompt_empty}\n{foot_5d}\n")),
            ("header-plus-blanks", format!("Select model\n\n{items_12}\n\n{short_rule}\n\n{prompt_empty}\n{foot_5d}\n")),
            ("dbl-rule-blanks", format!("{items_12}\n\n{dbl_rule}\n\n{prompt_empty}\n{foot_5d}\n")),
            ("indented-short-blanks", format!("{items_12}\n\n  {short_rule}\n\n{prompt_empty}\n{foot_5d}\n")),
            ("single-item-above-div", format!("12. Model 12\n\n{short_rule}\n\n{prompt_empty}\n{foot_5d}\n")),
            ("spaced-items-above-div", format!("1. Model 1\n\n2. Model 2\n\n{short_rule}\n\n{prompt_empty}\n{foot_5d}\n")),
        ] {
            assert_eq!(Agy.composer_check_ansi(&lines(&screen)), ComposerCheck::Modal, "divider {label} must be Modal");
        }
        let strict_top_history = format!(
            "Select model docs:\n{items_12}\n\nConfirm with [y/n] if asked.\n{top}\n{prompt_empty}\n{sep_ctx6}\n{foot_5d}\n"
        );
        assert_eq!(Agy.composer_check_ansi(&lines(&strict_top_history)), ComposerCheck::Ready, "strict top history control");
        for legacy_ok in [
            "1. First item\n2. Second item\n\n> \n? for shortcuts      plan · Claude Opus 4.6 · 92%\n",
            "1. First item\n2. Second item\n\n\n> \n? for shortcuts\n",
        ] {
            assert_eq!(check_composer(&lines(legacy_ok)), ComposerCheck::Ready, "borderless history control: {legacy_ok}");
            assert!(Agy.composer_visible(&lines(legacy_ok)), "borderless history visible: {legacy_ok}");
        }

        // Real 1.6.0 cards: digitless model names, accept-edits + none effort, and 40-col ASCII `...` hint truncation.
        let wide_top = "\x1b[90m──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────";
        let wide_hint = "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m";
        let wide_empty = "\x1b[94m>\x1b[39m";
        let wide_ctx0 = "\x1b[90m────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\u{001b}[90m──";
        let wide_ctx3 = "\x1b[90m────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m3%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──";
        let wide_neon_15 = "? for shortcuts\x1b[39m                                                                             \x1b[33mauto\x1b[2m\x1b[39m · Gemini Neon · xhigh · \x1b[0;1m\x1b[31m▂ 15%(1d)";
        let wide_neon_14 = "? for shortcuts\x1b[39m                                                                             \x1b[33mauto\x1b[2m\x1b[39m · Gemini Neon · xhigh · \x1b[0;1m\x1b[31m▂ 14%(1d)";

        let g3_ready = vec![wide_top.into(), wide_hint.into(), wide_ctx0.into(), wide_neon_15.into()];
        let g4_history = vec!["  Select model [y/n]".into(), String::new(), wide_top.into(), wide_hint.into(), wide_ctx3.into(), wide_neon_14.into()];
        let g1_final = vec![wide_top.into(), wide_empty.into(), wide_ctx3.into(), wide_neon_14.into()];
        let g6_full = vec![wide_top.into(), wide_empty.into(), wide_ctx3.into(), wide_neon_15.into()];
        for (lbl, card) in [("g3-ready", &g3_ready), ("g4-history", &g4_history), ("g1-final", &g1_final), ("g6-full", &g6_full)] {
            assert_eq!(Agy.composer_check_ansi(card), ComposerCheck::Ready, "captured card {lbl} must be Ready");
        }

        let cols40_card = vec![
            "\x1b[90m────────────────────────────────────────".into(),
            "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands a...\x1b[39m".into(),
            "\x1b[90m──────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m3%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──".into(),
            "? for shortcuts\x1b[39m".into(),
        ];
        assert_eq!(Agy.composer_check_ansi(&cols40_card), ComposerCheck::Ready, "40-col truncated card must be Ready");
        assert!(is_agy_placeholder_hint("Auto mode: edits & safe commands a..."));
        assert!(is_agy_placeholder_hint("Plan mode:..."));
        assert!(!is_agy_placeholder_hint("foo..."));
        assert!(!is_agy_placeholder_hint("Auto mode..."));
        assert!(!is_agy_placeholder_hint("Auto mode: user wrote something..."));

        let draft_card = vec![
            "\x1b[1m\x1b[34m  END SAMPLE-TOKEN-ALPHA\x1b[0m".into(),
            String::new(),
            "  LONG SAMPLE-TOKEN-ALPHA".into(),
            String::new(),
            wide_top.into(),
            "\x1b[94m>\x1b[39m No tools. Reply only SHORT SAMPLE-TOKEN-BETA".into(),
            "\x1b[90m────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m7%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──".into(),
            "\x1b[39m                                                                                           \x1b[33mauto\x1b[2m\x1b[39m · Claude Sonnet 5.5 · low · \x1b[0m\x1b[32m█ 100%".into(),
        ];
        assert_ne!(Agy.composer_check_ansi(&draft_card), ComposerCheck::Ready, "real draft card must stay blocked");

        for model in [
            "Gemini Neon",
            "Gemini  Neon",
            "Gemini Carbon",
            "Gemini Hydrogen",
            "Gemini Argon",
            "Gemini Orchestrator",
            "Gemini Pro",
            "Gemini Flash",
            "Gemini Flash-Lite",
            "Gemini Flash Lite",
            "Gemini Ultra",
            "Orchestrator",
            "Claude Sonnet",
            "Claude Opus",
            "Claude Haiku",
        ] {
            assert!(is_valid_agy_status_text(&format!("auto · {model} · xhigh · ▂ 15%(1d)")), "{model}");
            assert!(is_valid_agy_status_text(&format!("accept-edits · {model} · none")), "{model} accept-edits/none");
            assert!(is_valid_agy_status_text(&format!("accept edits · {model} · none · ▇ 90%(5h)")), "{model} accept edits/none");
        }
        for bad in [
            "auto · Claude Code · 84%",
            "auto · Gemini Unknown · xhigh · ▂ 15%(1d)",
            "auto · Mystery Model · xhigh · ▂ 15%(1d)",
            "auto · Gemini Neon",
            "auto · Gemini Neon · xhigh · [y/n]",
        ] {
            assert!(!is_valid_agy_status_text(bad), "borderless bad status must be rejected: {bad}");
        }
    }

    #[test]
    fn composer_accepts_every_painted_mode_hint_and_blocks_the_same_text_unpainted() {
        let bar18 = "──────────────────";
        let bar22 = "──────────────────────";
        let ctx10 = "──────────── ctx 10% ──";
        let hints = [
            "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)",
            "Plan mode: research & plan only (shift+tab to cycle)",
            "Accept-edits mode: file edits auto-approved (shift+tab to cycle)",
            "Best-of-N mode: parallel arms, /model to pick models (shift+tab to cycle)",
        ];
        let styles = [
            ("sgr2", "\x1b[2m", "\x1b[0m"),
            ("sgr90", "\x1b[90m", "\x1b[39m"),
            ("256c", "\x1b[38;5;242m", "\x1b[m"),
            ("24bit", "\x1b[0;38;2;78;101;86m", "\x1b[m"),
            ("dim+24bit", "\x1b[2;38;2;78;101;86m", "\x1b[0m"),
            ("dim+256c", "\x1b[2;38;5;42m", "\x1b[0m"),
        ];

        // 1. 18-col compact frame with short `auto · Gemini` footer: empty prompt & 24-bit painted hint.
        let compact_empty = strings(&[bar18, ">", bar18, "? for shortcuts   auto · Gemini", ""]);
        assert_eq!(Agy.composer_check_ansi(&compact_empty), ComposerCheck::Ready);
        assert_eq!(Agy.composer_draft(&compact_empty), Some(false));
        let compact_painted = strings(&[
            bar18,
            &format!(">\x1b[m \x1b[0;38;2;78;101;86m{}\x1b[m", hints[0]),
            bar18,
            "? for shortcuts   auto · Gemini",
        ]);
        assert_eq!(Agy.composer_check_ansi(&compact_painted), ComposerCheck::Ready);
        assert_eq!(Agy.composer_draft(&compact_painted), Some(false));

        // 2. 22-col frame with `ctx 10%` bottom border & short footer (e2e Plan & Tern Auto captures replayed).
        let e2e_plan_frame = strings(&[
            "readythree",
            bar22,
            &format!("\x1b[0;38;2;126;86;12m>\x1b[m \x1b[0;38;2;78;101;86m{}\x1b[m", hints[1]),
            ctx10,
            "? for shortcuts        plan · Gemini",
        ]);
        assert_eq!(Agy.composer_check_ansi(&e2e_plan_frame), ComposerCheck::Ready);
        assert_eq!(Agy.composer_draft(&e2e_plan_frame), Some(false));
        let tern_auto_frame = strings(&[
            bar22,
            &format!("\x1b[0;38;2;126;86;12m>\x1b[m \x1b[0;38;2;78;101;86m{}\x1b[m", hints[0]),
            ctx10,
            "? for shortcuts        auto · Gemini",
        ]);
        assert_eq!(Agy.composer_check_ansi(&tern_auto_frame), ComposerCheck::Ready);
        assert_eq!(Agy.composer_draft(&tern_auto_frame), Some(false));

        // 3. All four mode hints across SGR 2, SGR 90, 256-color, 24-bit, and combined `2;38;...` styles -> Ready.
        for hint in hints {
            for (tag, open, close) in styles {
                let prompt = format!("\x1b[0;38;2;126;86;12m>\x1b[m {open}{hint}{close}");
                for (frame_lbl, frame) in [
                    ("short-footer", strings(&[bar22, &prompt, ctx10, "? for shortcuts        auto · Gemini"])),
                    (
                        "full-footer",
                        strings(&[
                            bar22,
                            &prompt,
                            ctx10,
                            "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 81%(5d)",
                        ]),
                    ),
                ] {
                    assert_eq!(
                        Agy.composer_check_ansi(&frame),
                        ComposerCheck::Ready,
                        "{frame_lbl}/{tag}/{hint} must be Ready"
                    );
                    assert_eq!(Agy.composer_draft(&frame), Some(false), "{frame_lbl}/{tag}/{hint} must not be a draft");
                }
            }

            // 4. Same hint text unpainted, or painted hint followed by an extra character -> Draft.
            let unpainted = strings(&[bar22, &format!(">\x1b[m {hint}"), ctx10, "? for shortcuts        auto · Gemini"]);
            assert_eq!(Agy.composer_check_ansi(&unpainted), ComposerCheck::Draft, "unpainted {hint}");
            assert_eq!(Agy.composer_draft(&unpainted), Some(true), "unpainted draft {hint}");

            let extra_char = strings(&[
                bar22,
                &format!("> \x1b[38;5;42m{hint}\x1b[m!"),
                ctx10,
                "? for shortcuts        auto · Gemini",
            ]);
            assert_eq!(Agy.composer_check_ansi(&extra_char), ComposerCheck::Draft, "extra char {hint}");
            assert_eq!(Agy.composer_draft(&extra_char), Some(true), "extra char draft {hint}");
        }

        // Non-hint muted / painted text -> Draft.
        for non_hint in [
            "> \x1b[2munsent\x1b[m",
            "> \x1b[90munsent gray\x1b[39m",
            "> \x1b[38;2;78;101;86munsent painted\x1b[m",
            "> \x1b[2;38;5;242munsent mixed\x1b[0m",
        ] {
            let frame = strings(&[bar22, non_hint, ctx10, "? for shortcuts        auto · Gemini"]);
            assert_eq!(Agy.composer_check_ansi(&frame), ComposerCheck::Draft, "{non_hint}");
            assert_eq!(Agy.composer_draft(&frame), Some(true), "{non_hint}");
        }

        // 5. All six upstream negative cases remain blocked (non-Ready).
        let footer = "? for shortcuts   auto · Gemini";
        for neg in [
            vec![">", bar18, footer],
            vec![bar18, ">", "", bar18, footer],
            vec![bar18, ">", bar18, "? for shortcutsXYZ"],
            vec![bar18, ">", bar18, footer, "menu"],
            vec!["Run this command?", bar18, ">", bar18, footer],
            vec![bar18, ">", bar18, "? for shortcuts   esc to interrupt"],
        ] {
            let screen = strings(&neg);
            assert_ne!(Agy.composer_check_ansi(&screen), ComposerCheck::Ready, "{neg:?}");
            assert!(!Agy.composer_visible(&screen), "{neg:?}");
        }

        // Framed composer with an unlisted future model name is Ready, while borderless stays Unknown.
        let framed_new_model = strings(&[
            bar22,
            "\x1b[94m>\x1b[39m",
            ctx10,
            "? for shortcuts      auto · Mystery Model · xhigh · ▂ 15%(1d)",
        ]);
        assert_eq!(Agy.composer_check_ansi(&framed_new_model), ComposerCheck::Ready);
        let borderless_new_model = strings(&[
            "\x1b[94m>\x1b[39m",
            "? for shortcuts      auto · Mystery Model · xhigh · ▂ 15%(1d)",
        ]);
        assert_eq!(Agy.composer_check_ansi(&borderless_new_model), ComposerCheck::Unknown);
    }

    #[test]
    fn agy_draft_rules_cover_wrapped_hints_and_multiline_text() {
        let l = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Multi-line drafts with trailing `>` must be caught, while blank/marker-separated history stays empty.
        assert_eq!(Agy.composer_draft(&l(&["> first line", "second line", ">", "? for shortcuts"])), Some(true));
        assert_eq!(
            Agy.composer_draft(&l(&["> draft", "  continuation", ">", "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%"])),
            Some(true)
        );
        assert_eq!(Agy.composer_draft(&l(&["> line 1", "---", "line 3", ">", "? for shortcuts"])), Some(true));
        assert_eq!(Agy.composer_draft(&l(&["ready", ">", "  second line only", "? for shortcuts"])), Some(true));
        assert_eq!(Agy.composer_draft(&l(&["> previous prompt", "", "Assistant reply", "", "> ", "? for shortcuts"])), Some(false));
        assert_eq!(Agy.composer_draft(&l(&["> previous prompt", "• Assistant reply", "> ", "? for shortcuts"])), Some(false));
        assert_eq!(Agy.composer_draft(&l(&["> previous prompt", "────────────────", "> ", "? for shortcuts"])), Some(false));

        // SGR 90 / 24-bit startup placeholder & `ctx N%` card bottom border vs unmuted literal draft.
        assert_eq!(
            Agy.composer_draft(&l(&[
                "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m",
                "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──",
                "? for shortcuts\t\t\t\tauto · Gemini 4 Neon · xhigh · ▇ 80%(5d)",
            ])),
            Some(false)
        );
        assert_eq!(
            Agy.composer_draft(&l(&[
                "\x1b[94m>\x1b[39m Auto mode: edits & safe commands auto-approved (shift+tab to cycle)",
                "? for shortcuts",
            ])),
            Some(true)
        );
        assert_eq!(
            Agy.composer_draft(&l(&[
                "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m x",
                "? for shortcuts",
            ])),
            Some(true)
        );
        assert_eq!(
            Agy.composer_draft(&l(&[
                "\x1b[94m>\x1b[39m draft items",
                "  • list item",
                "  >",
                "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──",
                "? for shortcuts\t\t\t\tauto · Gemini 4 Neon · xhigh · ▇ 80%(5d)",
            ])),
            Some(true)
        );
        assert_eq!(
            Agy.composer_draft(&l(&[
                "\x1b[94m>\x1b[39m draft items",
                "  • list item",
                "  >",
                "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──",
                "                                        auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)",
            ])),
            Some(true)
        );

        // Styled non-hint (SGR 90 / SGR 2 / 24-bit) must be treated as Draft (`Some(true)`).
        assert_eq!(
            Agy.composer_draft(&l(&[
                "\x1b[94m>\x1b[39m \x1b[90mmy custom gray draft\x1b[39m",
                "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──",
                "? for shortcuts\t\t\t\tauto · Gemini 4 Neon · xhigh · ▇ 80%(5d)",
            ])),
            Some(true)
        );
        assert_eq!(Agy.composer_draft(&l(&["\x1b[94m>\x1b[39m \x1b[90mmy custom gray draft\x1b[39m"])), Some(true));
        assert_eq!(Agy.composer_draft(&l(&["\x1b[94m>\x1b[39m \x1b[2mmy custom dim draft\x1b[0m", "? for shortcuts"])), Some(true));

        // Wrapped multi-row styled placeholder hint (carried across rows).
        assert_eq!(
            Agy.composer_draft(&l(&[
                "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-",
                "approved (shift+tab to cycle)\x1b[39m",
                "\x1b[90m──────────────────────────── ctx 0% ──",
                "? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)",
            ])),
            Some(false)
        );
        assert_eq!(
            Agy.composer_draft(&l(&[
                "\x1b[0;38;2;126;86;12m>\x1b[m \x1b[2;38;2;78;101;86mBest-of-N mode: parallel arms,",
                "/model to pick models (shift+tab to cycle)\x1b[0m",
                "\x1b[90m──────────────────────────── ctx 0% ──",
                "? for shortcuts   auto · Gemini",
            ])),
            Some(false)
        );

        // Indented `? for shortcuts`, empty `>` followed by indented continuation without footer,
        // and extra draft line after a matched startup hint without footer must all return `Some(true)`.
        assert_eq!(Agy.composer_draft(&l(&[">", "  ? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)"])), Some(true));
        assert_eq!(Agy.composer_draft(&l(&[">", "  DRAFT"])), Some(true));
        assert_eq!(
            Agy.composer_draft(&l(&[
                "\x1b[94m>\x1b[39m",
                "  DRAFT",
                "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──",
                "                                        auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)",
            ])),
            Some(true)
        );
        assert_eq!(
            Agy.composer_draft(&l(&[
                "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m",
                "  extra draft line",
            ])),
            Some(true)
        );
        assert_eq!(Agy.composer_draft(&l(&["Loading…"])), None);

        // Dual-path consistency: flush-left 16-char horizontal history rule isolates a prior `> previous prompt`
        // in both `composer_draft` and `composer_check_ansi`, while a menu above that rule is still Modal,
        // and an indented box-drawing rule inside a multi-line draft is caught as Draft in both paths.
        let flush16_short = l(&["> previous prompt", "────────────────", "> ", "? for shortcuts"]);
        assert_eq!(Agy.composer_draft(&flush16_short), Some(false));
        assert_eq!(Agy.composer_check_ansi(&flush16_short), ComposerCheck::Ready);

        let flush16_status = l(&[
            "> previous prompt",
            "────────────────",
            "> ",
            "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%",
        ]);
        assert_eq!(Agy.composer_draft(&flush16_status), Some(false));
        assert_eq!(Agy.composer_check_ansi(&flush16_status), ComposerCheck::Ready);

        let flush16_menu = l(&[
            "1. Model A",
            "2. Model B",
            "────────────────",
            "> ",
            "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%",
        ]);
        assert_eq!(Agy.composer_check_ansi(&flush16_menu), ComposerCheck::Modal);

        for indented_rule_draft in [
            l(&["> draft line 1", "  ────", ">", "? for shortcuts"]),
            l(&[
                "> draft line 1",
                "  ────────────────",
                ">",
                "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%",
            ]),
            l(&["> line 1", "────────", ">", "? for shortcuts"]),
        ] {
            assert_eq!(Agy.composer_draft(&indented_rule_draft), Some(true), "{indented_rule_draft:?}");
            assert_eq!(Agy.composer_check_ansi(&indented_rule_draft), ComposerCheck::Draft, "{indented_rule_draft:?}");
        }

        // Dual-path consistency: compact 16-col and 8-col framed composers with bottom borders and prior
        // `> old` history agree across both paths as `(Some(false), Ready)`, while indented rules separated
        // by a blank line do not bridge history and contiguous indented rules remain `(Some(true), Draft)`.
        for compact_framed in [
            l(&["> old", "────────────────", ">", "────────────────", "? for shortcuts"]),
            l(&[
                "> old",
                "────────────────",
                ">",
                "────────────────",
                "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%",
            ]),
            l(&["> old", "────────", ">", "────────", "? for shortcuts"]),
        ] {
            assert_eq!(
                (Agy.composer_draft(&compact_framed), Agy.composer_check_ansi(&compact_framed)),
                (Some(false), ComposerCheck::Ready),
                "{compact_framed:?}"
            );
        }

        for blank_separated_indented_rule in [
            l(&["> draft line 1", "  ────", "", ">", "? for shortcuts"]),
            l(&["> draft line 1", "  ────────────────", "", ">", "? for shortcuts"]),
        ] {
            assert_eq!(
                (
                    Agy.composer_draft(&blank_separated_indented_rule),
                    Agy.composer_check_ansi(&blank_separated_indented_rule)
                ),
                (Some(false), ComposerCheck::Ready),
                "{blank_separated_indented_rule:?}"
            );
        }

        let short_divider_menu = l(&[
            "1. Model A",
            "2. Model B",
            "────────",
            ">",
            "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%",
        ]);
        assert_eq!(Agy.composer_check_ansi(&short_divider_menu), ComposerCheck::Modal);

        let indented_divider_menu = l(&[
            "1. Model A",
            "2. Model B",
            "",
            "  ────────",
            "",
            ">",
            "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%",
        ]);
        assert_eq!(Agy.composer_check_ansi(&indented_divider_menu), ComposerCheck::Modal);

        // Long multi-line draft (>10 blank rows after empty `>` before indented draft text + bottom border + footer)
        // must be blocked as Draft in both `composer_draft` and `composer_check_ansi`.
        let top = "\x1b[90m────────────────────────────────────────────────────────────────────────────────";
        let ctx0 = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──";
        let footer = "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)";
        let mut long_blank_draft = vec![top.to_string(), "\x1b[94m>\x1b[39m".to_string()];
        long_blank_draft.extend(std::iter::repeat_n(String::new(), 11));
        long_blank_draft.push("  indented draft on line 12".to_string());
        long_blank_draft.push(ctx0.to_string());
        long_blank_draft.push(footer.to_string());
        assert_eq!(Agy.composer_draft(&long_blank_draft), Some(true));
        assert_eq!(Agy.composer_check_ansi(&long_blank_draft), ComposerCheck::Draft);

        let mut long_nonempty_draft = vec![top.to_string(), "\x1b[94m>\x1b[39m".to_string()];
        for i in 1..=12 {
            long_nonempty_draft.push(format!("  draft line {i}"));
        }
        long_nonempty_draft.push(ctx0.to_string());
        long_nonempty_draft.push(footer.to_string());
        assert_eq!(Agy.composer_draft(&long_nonempty_draft), Some(true));
        assert_eq!(Agy.composer_check_ansi(&long_nonempty_draft), ComposerCheck::Draft);
    }

    #[test]
    fn composer_ignores_history_prompt_dividers_while_blocking_real_double_bordered_dialogs() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let hist_rule_plain = "─".repeat(178);
        let hist_rule_ansi = format!("\x1b[90m{hist_rule_plain}\x1b[39m");
        let top_plain = "─".repeat(179);
        let top_ansi = format!("\x1b[38;2;90;110;200m{top_plain}\x1b[39m");
        let bottom_plain = format!("{} ctx 23% ──", "─".repeat(168));
        let bottom_ansi = format!("\x1b[90m{}\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m23%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──", "─".repeat(168));
        let footer_plain =
            "? for shortcuts                                                                                                                              auto · Gemini Neon · xhigh · ▅ 58%(4d)";
        let footer_ansi =
            "? for shortcuts\x1b[39m                                                                                                                              \x1b[33mauto\x1b[2m\x1b[39m · Gemini Neon · xhigh · \x1b[0m\x1b[32m▅ 58%(4d)";
        let prompt_plain = ">";
        let prompt_ansi = "\x1b[94m>\x1b[39m";

        // Captured 33-line agy 1.6.1 screen with scroll indicator: historical user prompt + full-width gray
        // rule + assistant reply containing numbered lists and scroll indicator, followed by an idle empty composer.
        let mut captured_agy_scroll_indicator_plain: Vec<String> = vec![
            "> [aca] from session a1b2c3d4 \"app\" shell: Please inspect /workspace/app/src/lib.rs and prepare a read-only summary before editing.".into(),
            hist_rule_plain.clone(),
            "  • Request arrived from session a1b2c3d4 \"app\" shell; read-only verification completed for /workspace/app/src/lib.rs.".into(),
            "  • This turn only inspects the target module and drafts a concise change proposal without modifying any repository".into(),
            "  files or running build commands; edits wait for explicit confirmation before proceeding.".into(),
            "  ──────".into(),
            "  Summary of Read-Only Checks".into(),
            String::new(),
            "  1. Workspace and branch: /workspace/app is on branch fix/sample-cleanup at HEAD 11223344556677889900aabbccddeeff00112233 (aligned with".into(),
            "  origin/main), working tree clean.".into(),
            "  2. Target implementation: /workspace/app/src/lib.rs:41-79 (PathFilter::is_excluded) tail lines 75-78 currently read:".into(),
            "    if matches_sensitive && !(is_shared_temp(&literal_path) && is_shared_temp(&resolved_path)) {".into(),
            "        return true;".into(),
            "    }".into(),
            "    false".into(),
            "  Replacing with a single expression matches_sensitive && !(is_shared_temp(&literal_path) && is_shared_temp(&resolved_path)) preserves".into(),
            "  identical semantics and stays within the 140-column rustfmt.toml line limit.".into(),
            "  3. File and test coverage checks:".into(),
            "      • /workspace/app/src/lib.rs contains no other trailing if ... { return true; } false blocks; remaining early returns are guard".into(),
            "      clauses at the top of the helper.".into(),
            "      • Existing unit tests in /workspace/app/src/lib.rs:210-390 already cover shared temporary directories, excluded roots, and nested".into(),
            "      symlink topologies.".into(),
            "      • Out-of-scope note (untouched): /workspace/app/src/ui/panel.rs:98-101 has a separate early-return branch that is outside this".into(),
            "      task and will not be modified.".into(),
            "  4. Local toolchain checks:".into(),
            "      • /usr/local/bin/rustc and /usr/local/bin/cargo are available in PATH for isolated lint and unit-test verification.".into(),
            "      • Build flags and lockfile checks match the workspace Cargo.toml and Cargo.lock configuration.".into(),
            "      • Verification scripts are present and no temporary lock files exist in the workspace.".into(),
            "                                                                                                                                                                         ↓ 33 lines".into(),
            top_plain.clone(),
            prompt_plain.into(),
            bottom_plain.clone(),
            footer_plain.into(),
        ];
        assert_eq!(captured_agy_scroll_indicator_plain.len(), 33);
        assert_eq!(check_composer(&captured_agy_scroll_indicator_plain), ComposerCheck::Ready);
        assert!(Agy.composer_visible(&captured_agy_scroll_indicator_plain));
        assert_eq!(Agy.composer_check_ansi(&captured_agy_scroll_indicator_plain), ComposerCheck::Ready);
        assert_eq!(Agy.composer_draft(&captured_agy_scroll_indicator_plain), Some(false));

        let mut captured_agy_scroll_indicator_ansi = captured_agy_scroll_indicator_plain.clone();
        captured_agy_scroll_indicator_ansi[0] = format!("\x1b[1m\x1b[34m{}\x1b[0m", captured_agy_scroll_indicator_plain[0]);
        captured_agy_scroll_indicator_ansi[1] = hist_rule_ansi.clone();
        captured_agy_scroll_indicator_ansi[29] = top_ansi.clone();
        captured_agy_scroll_indicator_ansi[30] = prompt_ansi.into();
        captured_agy_scroll_indicator_ansi[31] = bottom_ansi.clone();
        captured_agy_scroll_indicator_ansi[32] = footer_ansi.into();
        assert_eq!(Agy.composer_check_ansi(&captured_agy_scroll_indicator_ansi), ComposerCheck::Ready);
        assert_eq!(Agy.composer_draft(&captured_agy_scroll_indicator_ansi), Some(false));

        // Unsent draft on the exact same screen must still be blocked as Draft.
        captured_agy_scroll_indicator_plain[30] = "> unfinished reply".into();
        captured_agy_scroll_indicator_ansi[30] = "\x1b[94m>\x1b[39m unfinished reply".into();
        assert_eq!(check_composer(&captured_agy_scroll_indicator_plain), ComposerCheck::Draft);
        assert_eq!(Agy.composer_draft(&captured_agy_scroll_indicator_plain), Some(true));
        assert_eq!(Agy.composer_check_ansi(&captured_agy_scroll_indicator_ansi), ComposerCheck::Draft);
        assert_eq!(Agy.composer_draft(&captured_agy_scroll_indicator_ansi), Some(true));

        let rule = "────────────────────────────────────────";
        let ctx = "────────────────────────────── ctx 12% ──";
        let foot = "? for shortcuts      auto · Gemini Neon · xhigh · ▅ 58%(4d)";
        let short_foot = "? for shortcuts   auto · Gemini";

        // Single-line, wrapped (indented & column-0 soft-wrap), multi-turn, UI-keyword replies, and short-footer fallback.
        for (label, screen) in [
            (
                "single-line-numbered-and-keywords",
                format!(
                    "> 請說明 Run this command? 與 Select model 的行為\n{rule}\n  1. Run this command? 用於工具確認\n2. Select model 用於切換模型\n  3. Confirm with [y/n] 或 Login required\n  4. 按 esc to cancel 中斷\n{rule}\n>\n{ctx}\n{foot}\n"
                ),
            ),
            (
                "wrapped-indented-prompt-plain",
                format!(
                    "> 第一行很長的使用者提問內容\n  第二行縮排續行內容\n  第三行結尾\n{rule}\n  1. 第一步\n  2. 第二步\n{rule}\n>\n{ctx}\n{foot}\n"
                ),
            ),
            (
                "wrapped-indented-prompt-ansi",
                format!(
                    "\x1b[1m\x1b[34m> 第一行很長的使用者提問內容\x1b[0m\n\x1b[1m\x1b[34m  第二行縮排續行內容\x1b[0m\n\x1b[90m{rule}\x1b[39m\n  1. 第一步\n  2. 第二步\n\x1b[90m{rule}\x1b[39m\n\x1b[94m>\x1b[39m\n{ctx}\n{foot}\n"
                ),
            ),
            (
                "wrapped-col0-softwrap-prompt",
                format!("> first line of a long prompt that wraps\nat column zero without indentation\n{rule}\n1. Item one\n2. Item two\n{rule}\n>\n{ctx}\n{foot}\n"),
            ),
            (
                "two-history-turns",
                format!(
                    "> 第一輪提問\n{rule}\n  1. 第一輪清單一\n  2. 第一輪清單二\n> 第二輪提問\n{rule}\n  1. 第二輪清單一\n  2. 第二輪清單二\n{rule}\n>\n{ctx}\n{foot}\n"
                ),
            ),
            (
                "short-footer-framed-fallback",
                format!("> summarize changes\n{rule}\n  1. Added helper\n  2. Added tests\n{rule}\n>\n{ctx}\n{short_foot}\n"),
            ),
        ] {
            let s = lines(&screen);
            assert_eq!(Agy.composer_check_ansi(&s), ComposerCheck::Ready, "{label} must be Ready (ansi)");
            assert_eq!(Agy.composer_draft(&s), Some(false), "{label} must not be draft");
            if !screen.contains('\x1b') {
                assert_eq!(check_composer(&s), ComposerCheck::Ready, "{label} must be Ready (plain)");
                assert!(Agy.composer_visible(&s), "{label} must be visible");
            }
        }

        // Bounded upward walk: 16-row wrapped historical prompt stays Ready, while 17-row stays fail-closed Modal.
        let make_wrapped_prompt = |total_rows: usize| {
            let mut v = vec!["> wrapped historical prompt row 1".to_string()];
            for i in 2..=total_rows {
                v.push(format!("  wrapped continuation row {i}"));
            }
            v.extend([rule.into(), "  1. Reply item".into(), rule.into(), ">".into(), ctx.into(), foot.into()]);
            v
        };
        assert_eq!(check_composer(&make_wrapped_prompt(16)), ComposerCheck::Ready);
        assert_eq!(check_composer(&make_wrapped_prompt(17)), ComposerCheck::Modal);

        // Negative: a real double-bordered dialog below a historical prompt + divider MUST still be blocked
        // across all layouts (after assistant reply, after blank line, or directly beneath the history divider).
        for (label, screen, expected) in [
            (
                "history-then-reply-then-modal-command",
                format!(
                    "> run command\n{rule}\n  • Preparing execution\n{rule}\nRequesting permission for:\n  ls\nRun this command?\n> 1. Yes, run command\n{rule}\n>\n{ctx}\n{foot}\n"
                ),
                ComposerCheck::Modal,
            ),
            (
                "history-then-plain-reply-then-modal-select",
                format!(
                    "> switch model\n{rule}\n  Opening model picker:\n{rule}\nSelect model\n1. Gemini Neon\n2. Gemini Flash\n{rule}\n>\n{ctx}\n{foot}\n"
                ),
                ComposerCheck::Modal,
            ),
            (
                "history-then-blank-then-numbered-menu",
                format!("> pick option\n{rule}\n\n{rule}\n1. Option A\n2. Option B\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "history-divider-adjacent-dialog-top",
                format!("> run command\n{rule}\n{rule}\nRun this command?\n> 1. Yes, run command\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "history-then-auth-dialog",
                format!("> check quota\n{rule}\n  • Checking session\n{rule}\nLogin required\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Auth,
            ),
            (
                "history-then-busy-dialog",
                format!("> run tests\n{rule}\n  • Starting runner\n{rule}\n○ Running (esc to cancel)\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Busy,
            ),
            (
                "history-then-ansi-modal",
                format!(
                    "\x1b[1m\x1b[34m> run command\x1b[0m\n\x1b[90m{rule}\x1b[39m\n  • Working\n\x1b[90m{rule}\x1b[39m\nRun this command?\n> 1. Yes, run command\n\x1b[90m{rule}\x1b[39m\n\x1b[94m>\x1b[39m\n{ctx}\n{foot}\n"
                ),
                ComposerCheck::Modal,
            ),
            (
                "blank-between-prompt-and-border",
                format!("> ask something\n\n{rule}\n1. Option A\n2. Option B\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "double-line-border-below-prompt",
                format!(
                    "> ask something\n════════════════════════════════════════\n1. Option A\n2. Option B\n{rule}\n>\n{ctx}\n{foot}\n"
                ),
                ComposerCheck::Modal,
            ),
            (
                "box-corner-titled-border-below-prompt",
                format!(
                    "> ask something\n╭──── Select model ────╮\n1. Gemini Neon\n2. Gemini Flash\n{rule}\n>\n{ctx}\n{foot}\n"
                ),
                ComposerCheck::Modal,
            ),
            (
                "square-box-border-below-prompt",
                format!("> ask something\n┌──────────────────────┐\nRun this command?\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "short-border-under-20-below-prompt",
                format!("> ask something\n────────────────\n1. Option A\n2. Option B\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "menu-cursor-numbered-above-border",
                format!("> 1. Yes, run command\n{rule}\n2. No, cancel\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "menu-cursor-yes-above-border",
                format!("> Yes, I trust this folder\n{rule}\n1. Confirm\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "menu-cursor-no-above-border",
                format!("> No, cancel\n{rule}\n1. Confirm\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "bare-prompt-above-border",
                format!(">\n{rule}\nRun this command?\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "history-boundary-blocks-penetration",
                format!("> old prompt\n• Assistant reply\n{rule}\nRun this command?\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "modal-line-blocks-penetration",
                format!("> old prompt\nRequesting permission for:\n{rule}\nRun this command?\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "busy-line-blocks-penetration",
                format!("> old prompt\n○ Running (sleep 5)\n{rule}\n1. Option A\n{rule}\n>\n{ctx}\n{foot}\n"),
                ComposerCheck::Modal,
            ),
            (
                "short-footer-fallback-still-blocks-real-dialog",
                format!("> run command\n{rule}\n  • Preparing\n{rule}\nSelect model\n1. Gemini\n{rule}\n>\n{ctx}\n{short_foot}\n"),
                ComposerCheck::Modal,
            ),
        ] {
            let s = lines(&screen);
            assert_eq!(Agy.composer_check_ansi(&s), expected, "{label} must be {expected:?} (ansi)");
            if !screen.contains('\x1b') {
                assert_eq!(check_composer(&s), expected, "{label} must be {expected:?} (plain)");
                assert!(!Agy.composer_visible(&s), "{label} must not be visible");
            }
        }
    }

    #[test]
    fn composer_ignores_history_rules_drawn_above_prompts_while_blocking_real_dialogs() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        // agy 1.6.4 draws a 60-column rule directly above each historical prompt; the composer rule spans the pane.
        let hist = "─".repeat(60);
        let top = "─".repeat(120);
        let ctx = format!("{} ctx 12% ──", "─".repeat(109));
        let foot = "? for shortcuts      auto · Gemini Neon · xhigh · ▅ 58%(4d)";
        let short_foot = "? for shortcuts   auto · Gemini";
        let card = format!("{top}\n>\n{ctx}\n{foot}\n");
        let reply = "▸ Thought for 7s, 1.2k tokens\n\n  Two items are still open:\n\n  1. First item\n  2. Second item\n";
        let long_prompt = (2..=40).map(|i| format!("  prompt row {i}\n")).collect::<String>();

        for (label, screen) in [
            ("rule-after-banner", format!("Welcome banner\n\n{hist}\n> /review-notes\n\n{reply}\n{card}")),
            ("rule-on-first-row", format!("{hist}\n> /review-notes\n\n{reply}\n{card}")),
            (
                "reply-quotes-ui-text",
                format!("\n{hist}\n> explain the dialogs\n\n  1. Run this command? asks first\n  2. Login required\n{card}"),
            ),
            ("wrapped-prompt", format!("\n{hist}\n> first row\n  second row\n  1. quoted item\n\n{reply}{card}")),
            ("prompt-with-blank-rows", format!("\n{hist}\n> first paragraph\n\n  second paragraph\n\n{reply}{card}")),
            ("prompt-over-16-rows", format!("\n{hist}\n> prompt row 1\n{long_prompt}\n{reply}{card}")),
            ("two-turns", format!("\n{hist}\n> first turn\n\n{reply}\n{hist}\n> second turn\n\n{reply}{card}")),
            ("adjacent-prompts", format!("\n{hist}\n> first turn\n{hist}\n> second turn\n\n{reply}{card}")),
            ("short-footer", format!("\n{hist}\n> summarize\n\n{reply}{top}\n>\n{ctx}\n{short_foot}\n")),
            (
                "ansi",
                format!(
                    "\n\x1b[90m{hist}\x1b[39m\n\x1b[1m\x1b[34m> summarize\x1b[0m\n\n{reply}\x1b[90m{top}\x1b[39m\n\x1b[94m>\x1b[39m\n{ctx}\n{foot}\n"
                ),
            ),
            // agy 1.6.1 layout (rule below each prompt), including a prompt that directly follows the previous rule.
            ("legacy-consecutive-prompts", format!("> first turn\n{top}\n> second turn\n{top}\n{reply}{card}")),
        ] {
            let s = lines(&screen);
            assert_eq!(Agy.composer_check_ansi(&s), ComposerCheck::Ready, "{label} must be Ready");
            assert_eq!(Agy.composer_draft(&s), Some(false), "{label} must not be draft");
        }

        let draft = format!("{hist}\n> /review-notes\n\n{reply}{top}\n> unfinished reply\n{ctx}\n{foot}\n");
        assert_eq!(Agy.composer_check_ansi(&lines(&draft)), ComposerCheck::Draft);
        assert_eq!(Agy.composer_draft(&lines(&draft)), Some(true));

        let turn = format!("{hist}\n> run the checks\n\n{reply}");
        for (label, screen, expected) in [
            (
                "command-dialog",
                format!("{turn}{top}\nRequesting permission for:\n  ls\nRun this command?\n> 1. Yes, run command\n{card}"),
                ComposerCheck::Modal,
            ),
            ("model-menu", format!("{turn}{top}\nSelect model\n1. Gemini Neon\n2. Gemini Flash\n{card}"), ComposerCheck::Modal),
            ("numbered-menu", format!("{turn}{top}\n1. Option A\n2. Option B\n{card}"), ComposerCheck::Modal),
            ("rounded-box", format!("{turn}╭──── Options ────╮\n1. Option A\n2. Option B\n{card}"), ComposerCheck::Modal),
            ("auth-dialog", format!("{turn}{top}\nLogin required\n{card}"), ComposerCheck::Auth),
            ("busy-dialog", format!("{turn}{top}\n○ Running (esc to cancel)\n{card}"), ComposerCheck::Busy),
            // The rule under a prompt that already has its own rule above is a dialog edge, not history.
            ("dialog-touching-prompt", format!("{hist}\n> pick one\n{top}\n1. Option A\n2. Option B\n{card}"), ComposerCheck::Modal),
            (
                "dialog-touching-adjacent-prompts",
                format!("{hist}\n> first\n{hist}\n> second\n{top}\n1. Option A\n2. Option B\n{card}"),
                ComposerCheck::Modal,
            ),
            (
                "cursor-on-unnumbered-option",
                format!("{top}\n> Option A\n  Option B\n↑/↓ Navigate · Enter to select\n{card}"),
                ComposerCheck::Modal,
            ),
            ("cursor-on-numbered-option", format!("{top}\n> 1. Option A\n  2. Option B\n{card}"), ComposerCheck::Modal),
            ("bare-prompt-under-rule", format!("{hist}\n>\n1. Option A\n2. Option B\n{card}"), ComposerCheck::Modal),
        ] {
            let s = lines(&screen);
            assert_eq!(Agy.composer_check_ansi(&s), expected, "{label} must be {expected:?}");
            assert!(!Agy.composer_visible(&s), "{label} must not be visible");
        }
    }

    #[test]
    fn agy_argv_skips_live_allow_merge_when_user_sets_explicit_permissions() {
        let dir = std::env::temp_dir().join(format!("aca-agy-perms-{}", paths::uuid4()));
        let home = dir.join("home");
        let gemini_settings = home.join(".gemini/antigravity-cli/settings.json");
        std::fs::create_dir_all(gemini_settings.parent().unwrap()).unwrap();
        std::fs::write(&gemini_settings, r#"{"permissions":{"allow":["command(echo)"]}}"#).unwrap();
        let s = Session { id: "agyp001".into(), dir: dir.to_string_lossy().into_owned(), ..Default::default() };

        // Default launch without explicit permissions merges live allow rules.
        let argv_default = agy_argv_with_home(&Tool::default(), &s, &How::Fresh, "/bin/aca", &home).unwrap();
        let settings_default: Value = serde_json::from_str(&argv_default[2]).unwrap();
        let allow_default = settings_default["permissions"]["allow"].as_array().unwrap();
        assert!(allow_default.iter().any(|v| v == "command(echo)"));
        assert!(allow_default.iter().any(|v| v.as_str().is_some_and(|x| x.contains("notices/agyp001"))));

        // Explicit --settings permissions keeps the narrowed base and does not widen with live allow rules.
        let tool = Tool {
            args: vec!["--settings".into(), r#"{"permissions":{"allow":["read_file(/only)"],"deny":["*"]}}"#.into()],
            ..Default::default()
        };
        let argv_narrow = agy_argv_with_home(&tool, &s, &How::Fresh, "/bin/aca", &home).unwrap();
        let settings_narrow: Value = serde_json::from_str(&argv_narrow[2]).unwrap();
        let allow_narrow = settings_narrow["permissions"]["allow"].as_array().unwrap();
        assert!(!allow_narrow.iter().any(|v| v == "command(echo)"));
        assert!(allow_narrow.iter().any(|v| v == "read_file(/only)"));
        assert!(allow_narrow.iter().any(|v| v.as_str().is_some_and(|x| x.contains("notices/agyp001"))));
        assert!(settings_narrow["permissions"]["deny"].as_array().unwrap().iter().any(|v| v == "*"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy164_guard_blocks_col0_above_input_cards_and_allows_indented_pipe_and_trees() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let top = format!("\x1b[90m{}\x1b[39m", "─".repeat(120));
        let ctx = format!("\x1b[90m{}\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m52%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──", "─".repeat(109));
        let pe = "\x1b[94m>\x1b[39m";
        let foot = "? for shortcuts   auto · Gemini Neon · xhigh · ▆ 69%(8m)";
        let short_foot = "? for shortcuts   auto · Gemini";
        let agent_init_foot = "? for shortcuts   auto · custom-agent (initializing...) · ▆ 69%(8m)";
        let agent_slash_foot = "? for shortcuts   auto · custom-agent (Gemini Neon · xhigh)  /agents · ▆ 69%(8m)";

        let quota_menu = "\
│ Quota reached · 1 banked reset available (4d)
│ 1. Use banked reset & retry  (uses 1 of 1)
│ 2. Switch model (/model)
│ 3. Dismiss
│ ↑/↓ navigate";
        let quota_confirm = "\
│ Confirm banked quota reset?
│ [y] Yes, reset & retry
│ [n] Cancel
│ y/enter confirm · esc dismiss";
        let quota_redeeming = "│ Redeeming banked reset...";
        let btw_card = "│ /btw quick answer\n│ Press Enter/Esc to dismiss";
        let perms_card = "│ Computer permissions required\n│ Allow desktop control";
        let nux_card = "│ Workspace tip\n│ Press Enter to dismiss";
        let unknown_card = "│ Unlisted future banner line";
        let heavy_bar_card = "┃ Heavy left border card";

        for (label, card) in [
            ("quota-menu", quota_menu),
            ("quota-confirm", quota_confirm),
            ("quota-redeeming", quota_redeeming),
            ("btw", btw_card),
            ("computer-permissions", perms_card),
            ("nux", nux_card),
            ("unknown-copy", unknown_card),
            ("heavy-bar", heavy_bar_card),
        ] {
            for (flabel, footer) in [
                ("main", foot),
                ("short-fallback", short_foot),
                ("agent-init", agent_init_foot),
                ("agent-slash", agent_slash_foot),
            ] {
                let tight = format!("{card}\n{top}\n{pe}\n{ctx}\n{footer}");
                assert_eq!(
                    Agy.composer_check_ansi(&lines(&tight)),
                    ComposerCheck::Modal,
                    "{label}/{flabel} tight must be Modal"
                );
            }
            let one_blank = format!("{card}\n\n{top}\n{pe}\n{ctx}\n{foot}");
            assert_eq!(
                Agy.composer_check_ansi(&lines(&one_blank)),
                ComposerCheck::Modal,
                "{label} 1-blank gap must be Modal"
            );
        }

        // Auth / Busy content inside a col-0 left-border card preserves its specific UI class.
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("│ Select login method:\n{top}\n{pe}\n{ctx}\n{foot}"))),
            ComposerCheck::Auth
        );
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("│ ● Running command… (4s · esc to cancel)\n{top}\n{pe}\n{ctx}\n{foot}"))),
            ComposerCheck::Busy
        );

        // Tree terminal line or contiguous multi-level tree tail immediately above a col-0 card must NOT exempt the card.
        for (label, prefix) in [
            ("tree-end-tight", "└─ README.md\n"),
            ("tree-end-blank", "└─ README.md\n\n"),
            ("done-tight", "Done.\n"),
            ("branch-tight", "├─ README.md\n"),
            ("tree-tail-contiguous", "├─ crates/\n│  └─ aca-core/\n"),
        ] {
            for (clabel, card) in [
                ("quota-redeeming", quota_redeeming),
                ("quota-confirm", quota_confirm),
                ("unknown-copy", unknown_card),
            ] {
                for (flabel, footer) in [
                    ("main", foot),
                    ("short-fallback", short_foot),
                    ("agent-init", agent_init_foot),
                    ("agent-slash", agent_slash_foot),
                ] {
                    let screen = format!("{prefix}{card}\n{top}\n{pe}\n{ctx}\n{footer}");
                    assert_eq!(
                        Agy.composer_check_ansi(&lines(&screen)),
                        ComposerCheck::Modal,
                        "{label} + {clabel} ({flabel}) must be Modal"
                    );
                }
            }
        }
        assert_eq!(
            Agy.composer_check_ansi(&lines(&format!("├─ crates/\n│  └─ aca-core/\n│ Select login method:\n{top}\n{pe}\n{ctx}\n{foot}"))),
            ComposerCheck::Auth
        );

        // Positive controls: indented vertical bar quotes, ASCII Markdown pipes, and genuine multi-level trees stay Ready.
        for (label, above) in [
            ("indented-quote", "  │ 1. First note\n  │ Press Enter to dismiss"),
            ("markdown-pipe", "| Col A | Col B |\n| --- | --- |\n| one | two |"),
            ("real-tree", "├─ crates/\n│  ├─ aca-core/\n│  └─ aca-tui/"),
            ("deep-tree", "├─ crates/\n│  ├─ aca-core/\n│  │  └─ src/\n│  └─ aca-tui/"),
            ("tree-with-spacer", "├─ crates/\n│  ├─ aca-core/\n│\n│  └─ aca-tui/"),
        ] {
            for (flabel, footer) in [("main", foot), ("short-fallback", short_foot)] {
                let screen = format!("{above}\n{top}\n{pe}\n{ctx}\n{footer}");
                assert_eq!(Agy.composer_check_ansi(&lines(&screen)), ComposerCheck::Ready, "{label}/{flabel} must stay Ready");
            }
        }
    }

    #[test]
    fn agy164_guard_covers_all_ten_permission_titles_without_expanding_screen_answers() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let hist = "─".repeat(60);
        let top = "─".repeat(120);
        let ctx = format!("{} ctx 12% ──", "─".repeat(109));
        let foot = "? for shortcuts      auto · Gemini Neon · xhigh · ▅ 58%(4d)";

        let titles = [
            "Allow access to this file?",
            "Allow access to this URL?",
            "Allow calling this tool?",
            "Grant requested permission?",
            "Do you want to proceed?",
            "Accept this file edit?",
            "🔓 Allow sandbox bypass for command execution?",
            "Run this command?",
            "Allow administrator elevation?",
            "Allow creation of this file?",
        ];
        let waiting = Run { agy: Some(AgyTitle::default()), status: "waiting".into(), ask_kind: "permission".into(), ..Default::default() };

        for title in titles {
            // Standalone, directly above top border (both main & fallback footers), and double-bordered dialogs must be Modal.
            let standalone = format!("{title}\n  target-item\n");
            assert_eq!(Agy.composer_check_ansi(&lines(&standalone)), ComposerCheck::Modal, "standalone {title}");
            let boxed = format!("{top}\n{title}\n{top}\n>\n{ctx}\n{foot}");
            assert_eq!(Agy.composer_check_ansi(&lines(&boxed)), ComposerCheck::Modal, "boxed {title}");
            for (flabel, footer) in [("main", foot), ("short-fallback", "? for shortcuts   auto · Gemini")] {
                let above_top = format!("{title}\n{top}\n>\n{ctx}\n{footer}");
                assert_eq!(
                    Agy.composer_check_ansi(&lines(&above_top)),
                    ComposerCheck::Modal,
                    "above-top {flabel} {title}"
                );
            }

            // Agy::screen() remains intentionally restricted to the captured `Run this command?` dialog only.
            if title != "Run this command?" {
                let fake_dialog = format!(
                    "Requesting permission for:\n  target-item\n\n{title}\n> 1. Yes, allow\n  4. No, cancel\n\n  ↑/↓ Navigate"
                );
                let s = lines(&fake_dialog);
                assert_eq!(Agy.screen(&s), Seen::Unsure, "screen() must stay Unsure for {title}");
                assert!(crate::answer::asking(&waiting, &s).kind.is_empty(), "answer::asking must stay empty for {title}");
            }
        }

        // A historical prompt whose second line happens to be `Do you want to proceed?` (with or without reply rows)
        // and inline history prose mentioning `Run this command?` stay Ready on BOTH main and short-fallback footers.
        for (flabel, footer) in [("main", foot), ("short-fallback", "? for shortcuts   auto · Gemini")] {
            for (label, screen) in [
                (
                    "hist-prompt-with-reply",
                    format!("{hist}\n> Review this change carefully.\n  Do you want to proceed?\n\n  1. First item\n  2. Second item\n{top}\n>\n{ctx}\n{footer}\n"),
                ),
                (
                    "hist-prompt-directly-above-top",
                    format!("{hist}\n> Review this change carefully.\n  Do you want to proceed?\n{top}\n>\n{ctx}\n{footer}\n"),
                ),
                (
                    "prose-mentioning-run-command",
                    format!("{hist}\n> explain\n\n  Tip: Run this command? asks before execution.\n{top}\n>\n{ctx}\n{footer}\n"),
                ),
            ] {
                let s = lines(&screen);
                assert_eq!(Agy.composer_check_ansi(&s), ComposerCheck::Ready, "{label}/{flabel} must be Ready");
                assert_eq!(Agy.composer_draft(&s), Some(false), "{label}/{flabel} must not be draft");
            }
            // A real permission title paired with 1 or 4 option rows + nav + esc above top border stays Modal on both paths.
            let live_cmd = format!("Run this command?\n> 1. Yes, run command\n{top}\n>\n{ctx}\n{footer}\n");
            assert_eq!(Agy.composer_check_ansi(&lines(&live_cmd)), ComposerCheck::Modal, "live-cmd/{flabel} must be Modal");
            let full_cmd = format!(
                "Run this command?\n> 1. Yes, run command\n  2. Yes, always\n  3. Yes, persist\n  4. No, cancel\n  ↑/↓ Navigate · tab Amend\nesc to cancel\n{top}\n>\n{ctx}\n{footer}\n"
            );
            assert_eq!(Agy.composer_check_ansi(&lines(&full_cmd)), ComposerCheck::Modal, "full-cmd/{flabel} must be Modal");
        }

        // Real dialog control lines attached under a horizontal rule still block as Modal.
        let dialog_under_rule = format!("{top}\n> Option A\n  Do you want to proceed?\n  ↑/↓ Navigate · Enter to select\n{top}\n>\n{ctx}\n{foot}\n");
        assert_eq!(Agy.composer_check_ansi(&lines(&dialog_under_rule)), ComposerCheck::Modal);
    }

    #[test]
    fn agy164_guard_classifies_agy164_login_screens_as_auth() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let hist = "─".repeat(60);
        let top = "─".repeat(120);
        let ctx = format!("{} ctx 52% ──", "─".repeat(109));
        let foot = "? for shortcuts   auto · Gemini Neon · xhigh · ▆ 69%(8m)";
        let short_foot = "? for shortcuts   auto · Gemini";
        let agent_init_foot = "? for shortcuts   auto · custom-agent (initializing...) · ▆ 69%(8m)";
        let select_login_full =
            "Welcome back! You are currently not signed in.\n\nSelect login method:\n> 1. Continue with Google\n  2. Continue with Google Cloud";
        for (label, screen) in [
            ("select-login-full", select_login_full),
            ("select-login-only", "Select login method:\n> 1. Continue with Google\n  2. Continue with Google Cloud"),
            ("not-signed-in-only", "You are currently not signed in.\n>\n? for shortcuts"),
        ] {
            assert_eq!(Agy.composer_check_ansi(&lines(screen)), ComposerCheck::Auth, "{label} must be Auth");
            assert!(!Agy.composer_visible(&lines(screen)), "{label} must not be visible");
        }

        // Full login menu (title + option rows) and standalone auth prompts sitting above top border must be Auth
        // across main, short-fallback, and agent-init footers, while inline history prose and wrapped prompts stay Ready.
        for (flabel, footer) in [("main", foot), ("short-fallback", short_foot), ("agent-init", agent_init_foot)] {
            let menu_above = format!("{select_login_full}\n{top}\n>\n{ctx}\n{footer}");
            assert_eq!(
                Agy.composer_check_ansi(&lines(&menu_above)),
                ComposerCheck::Auth,
                "select-login-full above top ({flabel}) must be Auth"
            );
        }
        for auth_line in [
            "Select login method:",
            "You are currently not signed in.",
            "Welcome back! You are currently not signed in.",
            "Waiting for authentication...",
            "Authentication required",
        ] {
            for (flabel, footer) in [("main", foot), ("short-fallback", short_foot), ("agent-init", agent_init_foot)] {
                let screen = format!("{auth_line}\n{top}\n>\n{ctx}\n{footer}");
                assert_eq!(
                    Agy.composer_check_ansi(&lines(&screen)),
                    ComposerCheck::Auth,
                    "above-top {flabel} `{auth_line}` must be Auth"
                );
            }
        }
        for prose in [
            format!("{hist}\n> explain auth\n\n  1. Select login method: appears when signed out.\n{top}\n>\n{ctx}\n{foot}"),
            format!("{hist}\n> explain auth\n\n  Tip: You are currently not signed in. means refresh login.\n{top}\n>\n{ctx}\n{short_foot}"),
            format!("{hist}\n> check auth\n  Select login method:\n{top}\n>\n{ctx}\n{foot}"),
        ] {
            assert_eq!(Agy.composer_check_ansi(&lines(&prose)), ComposerCheck::Ready, "auth prose must stay Ready: {prose}");
        }
    }

    #[test]
    fn agy164_guard_allows_narrow_history_dividers_and_keeps_wide_short_rules_blocked() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();

        // Narrow panes width=10, 18, 21: history rule above prompt has width `clamp(width - 2, 0, 60)` = 8, 16, 19.
        for (width, bottom) in [
            (10usize, "──────────"),
            (18usize, "────── ctx 52% ──"),
            (21usize, "───────── ctx 52% ──"),
        ] {
            let sep = "─".repeat(width - 2);
            let top = "─".repeat(width);
            let screen = format!("{sep}\n> ask\n\n  1. One\n  2. Two\n{top}\n\x1b[94m>\x1b[39m\n{bottom}\n? for shortcuts");
            let s = lines(&screen);
            assert_eq!(Agy.composer_check_ansi(&s), ComposerCheck::Ready, "width={width} must be Ready");
            assert_eq!(Agy.composer_draft(&s), Some(false), "width={width} must not be draft");
        }

        // Narrow pane dialog-touching-prompt (width=20, sep=18 above prompt, 20-col dialog border under prompt) stays Modal.
        let narrow_dialog_touching = format!(
            "{}\n> pick one\n{}\n1. Option A\n2. Option B\n{}\n>\n──────── ctx 52% ──\n? for shortcuts",
            "─".repeat(18),
            "─".repeat(20),
            "─".repeat(20)
        );
        assert_eq!(Agy.composer_check_ansi(&lines(&narrow_dialog_touching)), ComposerCheck::Modal);

        // Narrow pane with mismatched separator width (width=18, sep=14 != 16) stays Modal.
        let narrow_mismatch = format!(
            "{}\n> ask\n\n  1. One\n  2. Two\n{}\n>\n────── ctx 52% ──\n? for shortcuts",
            "─".repeat(14),
            "─".repeat(18)
        );
        assert_eq!(Agy.composer_check_ansi(&lines(&narrow_mismatch)), ComposerCheck::Modal);

        // Wide 40-col pane with 16-col short rule stays Modal.
        let wide_short = format!(
            "> ask\n{}\n1. Option A\n2. Option B\n{}\n>\n────────────────────────────── ctx 12% ──\n? for shortcuts      auto · Gemini Neon · xhigh · ▅ 58%(4d)",
            "─".repeat(16),
            "─".repeat(40)
        );
        assert_eq!(Agy.composer_check_ansi(&lines(&wide_short)), ComposerCheck::Modal);
    }

    #[test]
    fn agy164_guard_detects_live_busy_verbs_above_top_border_and_ignores_prose() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let hist = "─".repeat(60);
        let top = format!("\x1b[90m{}\x1b[39m", "─".repeat(120));
        let ctx = format!("\x1b[90m{}\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m52%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──", "─".repeat(109));
        let pe = "\x1b[94m>\x1b[39m";
        let foot = "? for shortcuts   auto · Gemini Neon · xhigh · ▆ 69%(8m)";
        let short_foot = "? for shortcuts   auto · Gemini";

        let verbs = [
            "Code searching",
            "Reading page",
            "Listing directory",
            "Searching internal docs",
            "Delegating",
            "Searching web",
            "Reading terminal",
            "Editing files",
            "Checking command",
            "Generating image",
            "Finding files",
            "Using browser",
            "Reading file",
            "Calling MCP tool",
            "Running command",
            "Searching",
            "Sending input",
        ];

        for verb in verbs {
            for sample in [format!("● {verb}… (2s)"), format!("⠋ {verb}..."), format!("○ {verb} (12s)"), format!("● {verb}")] {
                for (flabel, footer) in [("main", foot), ("short-fallback", short_foot)] {
                    let framed = format!("{hist}\n> run\n\n{sample}\n{top}\n{pe}\n{ctx}\n{footer}");
                    assert_eq!(
                        Agy.composer_check_ansi(&lines(&framed)),
                        ComposerCheck::Busy,
                        "{flabel} framed {sample} must be Busy"
                    );
                }
                let borderless = format!("{sample}\n>\n? for shortcuts");
                assert_eq!(
                    Agy.composer_check_ansi(&lines(&borderless)),
                    ComposerCheck::Busy,
                    "borderless {sample} must be Busy"
                );
            }
        }

        // Standalone / parenthesized live busy status lines above top border.
        for status_line in [
            "● Running command… (4s · esc to cancel)",
            "esc to cancel",
            "esc to interrupt",
            "(4s · esc to cancel)",
            "4s · esc to interrupt",
            "(compacting context)",
            "(4s · compacting context)",
            "(compacting context…)",
            "Compacting context…",
            "● Compacting context (4s)",
        ] {
            for (flabel, footer) in [("main", foot), ("short-fallback", short_foot)] {
                let framed = format!("{hist}\n> run\n\n{status_line}\n{top}\n{pe}\n{ctx}\n{footer}");
                assert_eq!(
                    Agy.composer_check_ansi(&lines(&framed)),
                    ComposerCheck::Busy,
                    "{flabel} {status_line} must be Busy"
                );
            }
        }

        // Spinner prose sentences containing busy verbs or parenthesized words followed by prose must remain Ready
        // in both framed and borderless layouts.
        for prose in [
            "● Searching the code shows one caller.",
            "● Running the suite is optional.",
            "● Running (CI) is optional.",
            "● Searching (case sensitive) returns two rows.",
        ] {
            let framed = format!("{hist}\n> explain\n\n{prose}\n{top}\n{pe}\n{ctx}\n{foot}");
            assert_eq!(Agy.composer_check_ansi(&lines(&framed)), ComposerCheck::Ready, "framed prose `{prose}` must stay Ready");
            let borderless = format!("{prose}\n>\n? for shortcuts");
            assert_eq!(
                Agy.composer_check_ansi(&lines(&borderless)),
                ComposerCheck::Ready,
                "borderless prose `{prose}` must stay Ready"
            );
        }
        // Framed history prose mentioning cancel/compacting keywords stays Ready above top border.
        for framed_prose in [
            "Tip: press esc to cancel a long command.",
            "  4. 按 esc to cancel 中斷",
            "Compacting context is automatic when full.",
            "Note (compacting context is automatic).",
            "Note (compacting context frees memory)",
        ] {
            let framed = format!("{hist}\n> explain\n\n{framed_prose}\n{top}\n{pe}\n{ctx}\n{foot}");
            assert_eq!(
                Agy.composer_check_ansi(&lines(&framed)),
                ComposerCheck::Ready,
                "framed prose `{framed_prose}` must stay Ready"
            );
        }

        // A horizontal rule or historical prompt stops the live-busy lookback above top border.
        let isolated = format!("● Running command… (4s)\n{hist}\n> next question\n\n  All done.\n{top}\n{pe}\n{ctx}\n{foot}");
        assert_eq!(Agy.composer_check_ansi(&lines(&isolated)), ComposerCheck::Ready);
    }

    #[test]
    fn agy164_footer_supports_agent_templates_modes_wrapping_and_word_boundary_keywords() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let slice_cols = |s: &str, w: usize| -> Vec<String> {
            let chars: Vec<char> = s.chars().collect();
            chars.chunks(w).map(|c| c.iter().collect()).collect()
        };
        let top = format!("\x1b[90m{}\x1b[39m", "─".repeat(120));
        let narrow = "─".repeat(18);
        let ctx = format!("\x1b[90m{}\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m52%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──", "─".repeat(109));
        let pe = "\x1b[94m>\x1b[39m";
        let ph = "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m";

        // Cross-product matrix: all 4 --agent templates x all 5 modes x empty prompt (Ready) and unsent draft (Draft).
        let modes = ["", "auto · ", "plan · ", "accept-edits · ", "best-of-n · "];
        let templates = [
            ("init", "custom-agent (initializing...) · ▆ 69%(8m)"),
            ("model-effort-slash", "custom-agent (Gemini Neon · xhigh)  /agents · ▆ 69%(8m)"),
            ("model-only-slash", "custom-agent (Gemini Neon)  /agents"),
            ("id-only-slash", "custom-agent  /agents"),
        ];
        for mode in modes {
            for (tlabel, tmpl) in templates {
                let footer = format!("? for shortcuts   {mode}{tmpl}");
                let ready_framed = format!("{top}\n{pe}\n{ctx}\n{footer}");
                assert_eq!(
                    Agy.composer_check_ansi(&lines(&ready_framed)),
                    ComposerCheck::Ready,
                    "matrix {mode}/{tlabel} framed Ready"
                );
                assert_eq!(Agy.composer_draft(&lines(&ready_framed)), Some(false));
                let ready_borderless = format!(">\n{footer}");
                assert_eq!(
                    Agy.composer_check_ansi(&lines(&ready_borderless)),
                    ComposerCheck::Ready,
                    "matrix {mode}/{tlabel} borderless Ready"
                );
                let draft_framed = format!("{top}\n{pe} unsent draft\n{ctx}\n{footer}");
                assert_eq!(
                    Agy.composer_check_ansi(&lines(&draft_framed)),
                    ComposerCheck::Draft,
                    "matrix {mode}/{tlabel} framed Draft"
                );
                assert_eq!(Agy.composer_draft(&lines(&draft_framed)), Some(true));
            }
        }

        // Mechanical column-wrap sweep across every width 27..=80 (explicitly covering w=30, 31..=33, 37, 38)
        // for both empty prompt (Ready) and unsent draft (Draft).
        let full_agent_footer = "? for shortcuts   auto · custom-agent (Gemini Neon · xhigh)  /agents · ▆ 69%(8m)";
        for w in 27..=80 {
            let rule = "─".repeat(w);
            let mut ready_screen = vec![rule.clone(), ">".to_string(), rule.clone()];
            ready_screen.extend(slice_cols(full_agent_footer, w));
            assert_eq!(Agy.composer_check_ansi(&ready_screen), ComposerCheck::Ready, "col-wrap w={w} must be Ready");
            assert_eq!(Agy.composer_draft(&ready_screen), Some(false), "col-wrap w={w} must not be draft");

            let mut draft_screen = vec![rule.clone(), "> unsent".to_string(), rule];
            draft_screen.extend(slice_cols(full_agent_footer, w));
            assert_eq!(Agy.composer_check_ansi(&draft_screen), ComposerCheck::Draft, "col-wrap w={w} draft must be Draft");
            assert_eq!(Agy.composer_draft(&draft_screen), Some(true), "col-wrap w={w} draft must be Some(true)");
        }

        // Wrapping across single-line, before `/agents`, mid-model, split hyphenated ID (`approve\n-bot`), and 3-line mixed wrap.
        for (label, footer) in [
            ("wrap-before-slash", "? for shortcuts   auto · custom-agent (Gemini Neon · xhigh)\n/agents · ▆ 69%(8m)"),
            ("wrap-mid-model", "? for shortcuts   auto · custom-agent (Gemini\nNeon · xhigh)  /agents · ▆ 69%(8m)"),
            ("wrap-mid-no-slash", "? for shortcuts   auto · custom-agent (Gemini\nNeon · xhigh) · ▆ 69%(8m)"),
            ("wrap-mid-id", "? for shortcuts   auto · custom-\nagent (Gemini Neon · xhigh)  /agents · ▆ 69%(8m)"),
            ("approve-bot", "? for shortcuts   auto · approve-bot (Gemini Neon · xhigh) · ▆ 69%(8m)"),
            ("approve-bot-slash", "? for shortcuts   auto · approve-bot (Gemini Neon · xhigh)  /agents · ▆ 69%(8m)"),
            ("approve-bot-split-wrap", "? for shortcuts   auto · approve\n-bot (Gemini Neon · xhigh)  /agents"),
            ("approve-bot-3line-wrap", "? for shortcuts   auto · approve\n-bot (Gemini\nNeon · xhigh)  /agents"),
            ("underscore-confirm", "? for shortcuts   auto · confirm_helper (Gemini Neon · xhigh)  /agents"),
            ("hyphen-cancel", "? for shortcuts   auto · cancel-guard (Gemini Neon · high)  /agents"),
            ("agent-gem31", "? for shortcuts   auto · code-helper (Gemini 3.1 Pro (High))  /agents · ▆ 69%(8m)"),
        ] {
            let screen = format!("{top}\n{pe}\n{ctx}\n{footer}");
            assert_eq!(Agy.composer_check_ansi(&lines(&screen)), ComposerCheck::Ready, "{label} framed must be Ready");
            assert_eq!(Agy.composer_draft(&lines(&screen)), Some(false), "{label} must not be draft");
            let draft = format!("{top}\n{pe} unsent\n{ctx}\n{footer}");
            assert_eq!(Agy.composer_check_ansi(&lines(&draft)), ComposerCheck::Draft, "{label} draft must be Draft");
        }

        // Compact 18-col framed composer with wrapped valid --agent footer + narrow wrapped history prose.
        let narrow_wrapped_agent = format!("{narrow}\n>\n{narrow}\n? for shortcuts\ncustom-agent\n/agents");
        assert_eq!(Agy.composer_check_ansi(&lines(&narrow_wrapped_agent)), ComposerCheck::Ready);
        assert_eq!(Agy.composer_draft(&lines(&narrow_wrapped_agent)), Some(false));
        let narrow_wrapped_draft = format!("{narrow}\n> unsent\n{narrow}\n? for shortcuts\ncustom-agent\n/agents");
        assert_eq!(Agy.composer_check_ansi(&lines(&narrow_wrapped_draft)), ComposerCheck::Draft);
        let narrow_wrapped_prose = format!(
            "{}\n> explain\n\n  Tip: Run this command? asks first.\n{narrow}\n>\n{narrow}\n? for shortcuts\ncustom-agent\n/agents",
            "─".repeat(16)
        );
        assert_eq!(Agy.composer_check_ansi(&lines(&narrow_wrapped_prose)), ComposerCheck::Ready);

        // ANSI painted hint with --agent footer stays Ready.
        let ansi_hint_agent = format!(
            "{top}\n{ph}\n{ctx}\n? for shortcuts   auto · custom-agent (Gemini Neon · xhigh)  /agents · ▆ 69%(8m)"
        );
        assert_eq!(Agy.composer_check_ansi(&lines(&ansi_hint_agent)), ComposerCheck::Ready);
        assert_eq!(Agy.composer_draft(&lines(&ansi_hint_agent)), Some(false));

        // Standalone forbidden keywords (single-line or wrapped, including 30/37-col wrapped bad slash/keyword) remain Modal.
        for modal_footer in [
            "? for shortcuts   OK · Cancel",
            "? for shortcuts   [OK/Cancel]",
            "? for shortcuts   auto · approve (Gemini Neon · xhigh) · ▆ 69%(8m)",
            "? for shortcuts   auto · approve\n(Gemini Neon · xhigh)  /agents",
            "? for shortcuts   auto · Gemini Neon · xhigh\nOK · Cancel",
            "? for shortcuts   auto · custo\nm-agent (Gemini Neon · xhigh)\n/foo · ▆ 69%(8m)",
            "? for shortcuts   auto · custom-agent\n(Gemini Neon · xhigh)  /agents · ▆ 69\n%(OK/Cancel)",
        ] {
            assert_eq!(
                Agy.composer_check_ansi(&lines(&format!(">\n{modal_footer}"))),
                ComposerCheck::Modal,
                "borderless {modal_footer} must be Modal"
            );
            assert_eq!(
                Agy.composer_check_ansi(&lines(&format!("{top}\n{pe}\n{ctx}\n{modal_footer}"))),
                ComposerCheck::Modal,
                "framed {modal_footer} must be Modal"
            );
        }

        // Invalid `(preview)` or malformed slash/agent footers MUST be rejected on BOTH borderless and framed screens.
        for bad_footer in [
            "? for shortcuts   auto · Gemini 4 Neon (preview) · xhigh · ▇ 81%(5d)",
            "? for shortcuts   auto · custom-agent (preview)  /agents · ▆ 69%(8m)",
            "? for shortcuts   /agents Manage and switch agents",
            "? for shortcuts   auto · Gemini Neon · xhigh · /tasks",
            "? for shortcuts   not valid (/credits to add more)",
        ] {
            assert_ne!(
                Agy.composer_check_ansi(&lines(&format!(">\n{bad_footer}"))),
                ComposerCheck::Ready,
                "borderless {bad_footer} must not be Ready"
            );
            assert_ne!(
                Agy.composer_check_ansi(&lines(&format!("{top}\n{pe}\n{ctx}\n{bad_footer}"))),
                ComposerCheck::Ready,
                "framed {bad_footer} must not be Ready"
            );
        }
    }

    #[test]
    fn agy164_footer_supports_tasks_subagents_credits_wrapped_variants_and_quota_guard() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let top = format!("\x1b[90m{}\x1b[39m", "─".repeat(120));
        let ctx = format!("\x1b[90m{}\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m52%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──", "─".repeat(109));
        let pe = "\x1b[94m>\x1b[39m";

        for (label, footer) in [
            ("tasks-slash", "? for shortcuts   auto · Gemini Neon · xhigh · 1 task(s) · /tasks · ▆ 69%(8m)"),
            ("tasks-wrap", "? for shortcuts   auto · Gemini Neon · xhigh · 2 task(s) ·\n/tasks · ▆ 69%(8m)"),
            ("tasks-split-mid", "? for shortcuts   auto · Gemin\ni Neon · xhigh · 1 task(s) · /\ntasks · ▆ 69%(8m)"),
            ("subagent-one", "? for shortcuts   auto · Gemini Neon · xhigh · 1 subagent · /agents · ▆ 69%(8m)"),
            ("subagents-many", "? for shortcuts   auto · Gemini Neon · xhigh · 2 subagents · /agents · ▆ 69%(8m)"),
            ("credits-slash", "? for shortcuts   auto · Gemini Neon · xhigh · AI: 0 (/credits to add more)"),
            ("credits-slash-wrap", "? for shortcuts   auto · Gemini Neon · xhigh · AI: 0\n(/credits to add more)"),
            ("credits-split-mid", "? for shortcuts   auto · Gemin\ni Neon · xhigh · AI: 0 (/credi\nts to add more)"),
            ("credits-plain", "? for shortcuts   auto · Gemini Neon · xhigh · AI Credits: 250"),
            ("gem31-high-wrap", "? for shortcuts   auto · Gemini 3.1 Pro\n(High) · ▆ 69%(8m)"),
            ("gem31-low-wrap", "? for shortcuts   auto · Gemini 3.1 Pro\n(Low) · ▆ 69%(8m)"),
            ("orchestrator-default-wrap", "? for shortcuts   auto · Orchestrator · Default\n(Gemini Pro) · ▆ 69%(8m)"),
            ("resets-only-wrap", "? for shortcuts   auto · Gemini Neon · xhigh\n· resets 4d"),
            ("remote-wrap", "? for shortcuts   auto · Gemini Neon · xhigh\n· remote"),
        ] {
            let screen = format!("{top}\n{pe}\n{ctx}\n{footer}");
            assert_eq!(Agy.composer_check_ansi(&lines(&screen)), ComposerCheck::Ready, "{label} framed must be Ready");
            let borderless = format!(">\n{footer}");
            assert_eq!(Agy.composer_check_ansi(&lines(&borderless)), ComposerCheck::Ready, "{label} borderless must be Ready");
        }

        // Quota-ending `)` wrap guard stays Unknown for trailing unrelated lines, while agent `)` + `/agents` passes.
        for (label, screen) in [
            ("quota-paren-then-press-key", ">\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(5d)\nPress any key"),
            ("quota-pct-then-press-key", ">\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%\nPress any key"),
            ("resets-bad-tag", ">\n? for shortcuts   auto · Gemini Neon · xhigh · resets bad"),
            ("bare-tasks-slash", ">\n? for shortcuts   auto · Gemini Neon · xhigh · /tasks"),
        ] {
            assert_eq!(Agy.composer_check_ansi(&lines(screen)), ComposerCheck::Unknown, "{label} must be Unknown");
        }
    }

    #[test]
    fn agy164_footer_strips_builtin_left_prefixes_and_rejects_indented_footers() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let top = format!("\x1b[90m{}\x1b[39m", "─".repeat(120));
        let ctx = format!("\x1b[90m{}\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m52%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──", "─".repeat(109));
        let pe = "\x1b[94m>\x1b[39m";
        let tail = "auto · Gemini Neon · xhigh · ▆ 69%(8m)";

        for (label, footer) in [
            ("vim-insert", format!("-- INSERT -- ? for shortcuts   {tail}")),
            ("vim-visual", format!("-- VISUAL -- ? for shortcuts   {tail}")),
            ("vim-vline", format!("-- V-LINE -- ? for shortcuts   {tail}")),
            ("vim-short-fallback", "-- INSERT -- ? for shortcuts   auto · Gemini".to_string()),
            ("memory-off", format!("memory off · ? for shortcuts   {tail}")),
            ("needs-you-1", format!("⚑ 1 needs you · ? for shortcuts   {tail}")),
            ("needs-you-2", format!("⚑ 2 need you · ? for shortcuts   {tail}")),
            ("needs-you-agents-key", format!("⚑ 2 need you · g agents · ? for shortcuts   {tail}")),
            ("needs-you-space-sep", format!("⚑ 1 needs you   ? for shortcuts   {tail}")),
            ("combined-all-prefixes", format!("-- INSERT -- memory off · ⚑ 2 need you · g agents · ? for shortcuts   {tail}")),
        ] {
            let screen = format!("{top}\n{pe}\n{ctx}\n{footer}");
            let s = lines(&screen);
            assert_eq!(Agy.composer_check_ansi(&s), ComposerCheck::Ready, "{label} must be Ready");
            assert_eq!(Agy.composer_draft(&s), Some(false), "{label} must not be draft");
            assert_eq!(agy_composer_draft(&s), Some(false), "{label} direct draft helper must agree");
        }

        // Indented left prefixes, invalid counts/keys, and custom multi-line status remain non-Ready.
        for (label, footer) in [
            ("indented-vim", format!("  -- INSERT -- ? for shortcuts   {tail}")),
            ("indented-memory-off", format!("  memory off · ? for shortcuts   {tail}")),
            ("indented-needs-you", format!("  ⚑ 1 needs you · ? for shortcuts   {tail}")),
            ("zero-needs-you", format!("⚑ 0 needs you · ? for shortcuts   {tail}")),
            ("bad-key-slash", format!("⚑ 2 need you · bad/key agents · ? for shortcuts   {tail}")),
            ("custom-multiline", "? for shortcuts   my-custom-widget\nsecond custom status line".to_string()),
        ] {
            let screen = format!("{top}\n{pe}\n{ctx}\n{footer}");
            assert_ne!(Agy.composer_check_ansi(&lines(&screen)), ComposerCheck::Ready, "{label} must not be Ready");
        }
    }

    #[test]
    fn agy164_footer_isolates_slash_menus_bad_continuations_and_agent_above_cards() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let top = format!("\x1b[90m{}\x1b[39m", "─".repeat(120));
        let plain_bot = "─".repeat(120);
        let ctx = format!("\x1b[90m{}\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m52%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──", "─".repeat(109));
        let pe = "\x1b[94m>\x1b[39m";
        let nf = "? for shortcuts   auto · Gemini Neon · xhigh · ▆ 69%(8m)";
        let agent_foot = "? for shortcuts   auto · custom-agent (Gemini Neon · xhigh)  /agents · ▆ 69%(8m)";
        let agent_wrap_foot = "? for shortcuts   auto · custom-agent (Gemini Neon · xhigh)\n/agents · ▆ 69%(8m)";
        let workers_18 = std::iter::repeat_n("  ● worker", 18).collect::<Vec<_>>().join("\n");

        // Slash menus between bottom border and footer (with or without ↑/↓ Navigate, even with long drafts or many active rows) must be Modal.
        for (label, screen) in [
            (
                "slash-menu-with-nav",
                format!("{top}\n{pe} /ag\n{ctx}\n> /agents       Manage and switch agents\n  ↑/↓ Navigate · enter Select · tab Complete\n{nf}"),
            ),
            (
                "slash-menu-no-nav-ctx",
                format!("{top}\n{pe} /ag\n{ctx}\n> /agents       Manage and switch agents\n{nf}"),
            ),
            (
                "slash-menu-no-nav-plain-border",
                format!("{top}\n{pe} /ag\n{plain_bot}\n> /agents       Manage and switch agents\n{nf}"),
            ),
            (
                "slash-menu-7line-draft-plain-border",
                format!("{top}\n{pe} /ag\nl1\nl2\nl3\nl4\nl5\nl6\n{plain_bot}\n> /agents Manage and switch agents\n{agent_foot}"),
            ),
            (
                "slash-menu-above-18-active-rows",
                format!("{top}\n{pe} /ag\n{ctx}\n> /agents Manage and switch agents\n{workers_18}\n{agent_foot}"),
            ),
            (
                "slash-menu-chevron",
                format!("{top}\n{pe} /t\n{ctx}\n❯ /tasks        List background tasks\n{nf}"),
            ),
            (
                "slash-menu-angle",
                format!("{top}\n{pe} /m\n{ctx}\n› /model        Switch model\n{nf}"),
            ),
            (
                "dialog-ok-cancel-brackets",
                ">\n? for shortcuts   [OK/Cancel]".to_string(),
            ),
            (
                "quota-ok-cancel",
                ">\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(OK/Cancel)".to_string(),
            ),
            (
                "bad-slash-cont-foo",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · Gemini Neon · xhigh\n/foo · ▆ 69%(8m)"),
            ),
            (
                "bad-slash-cont-agents-suffix",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · custom-agent (Gemini Neon · xhigh)\n/agents-extra · ▆ 69%(8m)"),
            ),
        ] {
            assert_eq!(Agy.composer_check_ansi(&lines(&screen)), ComposerCheck::Modal, "{label} must be Modal");
        }

        // Plain `> /ag` draft inside composer with NO menu below bottom border stays Draft (not Modal).
        let slash_draft_only = format!("{top}\n{pe} /ag\n{ctx}\n{nf}");
        assert_eq!(Agy.composer_check_ansi(&lines(&slash_draft_only)), ComposerCheck::Draft);

        // With --agent footer (single-line or wrapped before `/agents`), all three quotaResetCard states,
        // tree-tail-contiguous cards, standalone permission prompts, and standalone auth prompts remain blocked.
        for (label, above) in [
            (
                "quota-menu",
                "│ Quota reached · 1 banked reset available (4d)\n│ 1. Use banked reset & retry\n│ ↑/↓ navigate",
            ),
            (
                "quota-confirm",
                "│ Confirm banked quota reset?\n│ [y] Yes, reset & retry\n│ y/enter confirm · esc dismiss",
            ),
            ("quota-redeeming", "│ Redeeming banked reset..."),
            ("tree-tail-then-redeeming", "├─ crates/\n│  └─ aca-core/\n│ Redeeming banked reset..."),
            ("tree-tail-then-confirm", "├─ crates/\n│  └─ aca-core/\n│ Confirm banked quota reset?\n│ y/enter confirm · esc dismiss"),
            ("tree-tail-then-unknown", "├─ crates/\n│  └─ aca-core/\n│ Unlisted future banner line"),
            ("standalone-run-command", "Run this command?"),
        ] {
            for (flabel, footer) in [("agent", agent_foot), ("agent-wrap", agent_wrap_foot)] {
                let screen = format!("{above}\n{top}\n{pe}\n{ctx}\n{footer}");
                assert_eq!(
                    Agy.composer_check_ansi(&lines(&screen)),
                    ComposerCheck::Modal,
                    "{label}/{flabel} must stay Modal"
                );
            }
        }
        let short_foot = "? for shortcuts   auto · Gemini";
        let select_login_full =
            "Welcome back! You are currently not signed in.\n\nSelect login method:\n> 1. Continue with Google\n  2. Continue with Google Cloud";
        for (flabel, footer) in [
            ("main", nf),
            ("short-fallback", short_foot),
            ("agent", agent_foot),
            ("agent-wrap", agent_wrap_foot),
        ] {
            let auth_screen = format!("Select login method:\n{top}\n{pe}\n{ctx}\n{footer}");
            assert_eq!(Agy.composer_check_ansi(&lines(&auth_screen)), ComposerCheck::Auth, "auth/{flabel} must be Auth");
            let auth_menu_screen = format!("{select_login_full}\n{top}\n{pe}\n{ctx}\n{footer}");
            assert_eq!(
                Agy.composer_check_ansi(&lines(&auth_menu_screen)),
                ComposerCheck::Auth,
                "select-login-full/{flabel} must be Auth"
            );
            let busy_screen = format!("(compacting context)\n{top}\n{pe}\n{ctx}\n{footer}");
            assert_eq!(Agy.composer_check_ansi(&lines(&busy_screen)), ComposerCheck::Busy, "busy/{flabel} must be Busy");
            let full_cmd = format!(
                "Run this command?\n> 1. Yes, run command\n  2. Yes, always\n  3. Yes, persist\n  4. No, cancel\n  ↑/↓ Navigate · tab Amend\nesc to cancel\n{top}\n{pe}\n{ctx}\n{footer}"
            );
            assert_eq!(Agy.composer_check_ansi(&lines(&full_cmd)), ComposerCheck::Modal, "full-cmd/{flabel} must be Modal");
        }
    }

    #[test]
    fn agy164_footer_handles_active_items_overflow_busy_draft_and_dual_path() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let top = format!("\x1b[90m{}\x1b[39m", "─".repeat(120));
        let ctx = format!("\x1b[90m{}\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m52%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──", "─".repeat(109));
        let pe = "\x1b[94m>\x1b[39m";
        let nf = "? for shortcuts   auto · Gemini Neon · xhigh · ▆ 69%(8m)";
        let agent_foot = "? for shortcuts   auto · custom-agent (Gemini Neon · xhigh)  /agents · ▆ 69%(8m)";
        let short_foot = "? for shortcuts   auto · Gemini";
        let workers_18 = std::iter::repeat_n("  ● worker", 18).collect::<Vec<_>>().join("\n");

        // ActiveItemsModel rows (including overflow rows and >18 rows) with empty composer -> Ready & dual-path Some(false).
        for (label, between, footer) in [
            ("single-item", "  ● [15:04:05] npm run dev running", nf),
            ("overflow-items", "  ↑ 2 more\n  ● [15:04:05] npm run dev running\n  ↓ 3 more", nf),
            ("agent-footer", "  ● [15:04:05] worker task running", agent_foot),
            ("short-fallback", "  ● [15:04:05] worker task running", short_foot),
            ("eighteen-items-agent", workers_18.as_str(), agent_foot),
            ("eighteen-items-short", workers_18.as_str(), short_foot),
        ] {
            let screen = format!("{top}\n{pe}\n{ctx}\n{between}\n{footer}");
            let s = lines(&screen);
            assert_eq!(Agy.composer_check_ansi(&s), ComposerCheck::Ready, "{label} must be Ready");
            assert_eq!(Agy.composer_draft(&s), Some(false), "{label} composer_draft must be Some(false)");
            assert_eq!(agy_composer_draft(&s), Some(false), "{label} agy_composer_draft must be Some(false)");
        }

        // Active item rows carrying live cancel/interrupt/auth cues return their exact UI class (Busy / Auth),
        // even when followed by 18+ additional active rows and a short fallback footer.
        let busy_above_18 = format!("  ● task (esc to cancel)\n{workers_18}");
        for (label, between, footer, expected) in [
            ("busy-esc-cancel", "  ● [15:04:05] npm run dev running (esc to cancel)", nf, ComposerCheck::Busy),
            ("busy-esc-interrupt", "  ● [15:04:05] cargo test (esc to interrupt)", nf, ComposerCheck::Busy),
            ("busy-above-18-short", busy_above_18.as_str(), short_foot, ComposerCheck::Busy),
            ("auth-between", "  Select login method:", nf, ComposerCheck::Auth),
        ] {
            let screen = format!("{top}\n{pe}\n{ctx}\n{between}\n{footer}");
            assert_eq!(Agy.composer_check_ansi(&lines(&screen)), expected, "{label} must be {expected:?}");
        }

        // Active items with unsent drafts (1-line, 4-line, and multi-paragraph) stay Draft across both main & short footers.
        for (label, screen) in [
            (
                "single-line-draft",
                format!("{top}\n{pe} unsent reply\n{ctx}\n  ↑ 2 more\n  ● [15:04:05] npm run dev running\n{nf}"),
            ),
            (
                "four-line-draft-short",
                format!("{top}\n{pe} hi\none\ntwo\nthree\n{ctx}\n  ● task\n{short_foot}"),
            ),
            (
                "four-line-draft-agent",
                format!("{top}\n{pe} hi\none\ntwo\nthree\n{ctx}\n  ● task\n{agent_foot}"),
            ),
            (
                "multi-para-draft-short",
                format!("{top}\n{pe} para one\n\npara two\n{ctx}\n  ● task\n{short_foot}"),
            ),
        ] {
            let s = lines(&screen);
            assert_eq!(Agy.composer_check_ansi(&s), ComposerCheck::Draft, "{label} must be Draft");
            assert_eq!(Agy.composer_draft(&s), Some(true), "{label} composer_draft must be Some(true)");
            assert_eq!(agy_composer_draft(&s), Some(true), "{label} agy_composer_draft must be Some(true)");
        }

        // Non-indented item rows or arbitrary text between bottom border and footer must NOT be Ready.
        for (label, between) in [
            ("col0-bullet", "● [15:04:05] npm run dev running"),
            ("col0-overflow", "↑ 2 more"),
            ("unknown-text", "  unrecognized overlay row"),
        ] {
            let screen = format!("{top}\n{pe}\n{ctx}\n{between}\n{nf}");
            assert_ne!(Agy.composer_check_ansi(&lines(&screen)), ComposerCheck::Ready, "{label} must not be Ready");
        }

        // Direct agy_composer_draft only strips active items when `saw_footer` and immediately after bottom border.
        let no_footer = lines(&format!("{top}\n{pe}\n{ctx}\n  ● [15:04:05] npm run dev running"));
        assert_eq!(agy_composer_draft(&no_footer), Some(true));
        let no_border = lines(&format!("{top}\n{pe}\n  ● [15:04:05] npm run dev running\n{nf}"));
        assert_eq!(agy_composer_draft(&no_border), Some(true));
    }

    #[test]
    fn agy164_full_matrix_stays_sanitized_and_blocks_exposed_cards() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let top = format!("\x1b[90m{}\x1b[39m", "─".repeat(120));
        let top_p = "─".repeat(120);
        let ctx = format!("\x1b[90m{}\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m52%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──", "─".repeat(109));
        let ctx_p = format!("{} ctx 52% ──", "─".repeat(109));
        let pe = "\x1b[94m>\x1b[39m";
        let ph = "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m";
        let h60 = "─".repeat(60);
        let nf = "? for shortcuts   auto · Gemini Neon · xhigh · ▆ 69%(8m)";
        let ef = format!(
            "? for shortcuts{}auto · custom-agent (Gemini Neon · xhigh)  /agents · ▆ 69%(8m)",
            " ".repeat(140)
        );

        let matrix: Vec<(&str, String, ComposerCheck)> = vec![
            // Custom-agent variants across modes, optional segments, wrapping, history, and drafts.
            (
                "agent-plain-unpainted-hint",
                format!(
                    "{}\n> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n{} ctx 52% ──\n{ef}",
                    "─".repeat(228),
                    "─".repeat(217)
                ),
                ComposerCheck::Draft,
            ),
            (
                "agent-ansi-hint",
                format!("{}\n{ph}\n{} ctx 52% ──\n{ef}", "─".repeat(228), "─".repeat(217)),
                ComposerCheck::Ready,
            ),
            (
                "agent-default-mode",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   custom-agent (Gemini Neon · xhigh)  /agents · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "agent-plan-no-quota",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   plan · custom-agent (Gemini Neon · high)  /agents"),
                ComposerCheck::Ready,
            ),
            (
                "agent-accept-edits",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   accept-edits · review-bot (Gemini Neon · medium)  /agents · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "agent-best-of-n-no-timer",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   best-of-n · review-bot (Gemini Neon · xhigh)  /agents · ▆ 69%"),
                ComposerCheck::Ready,
            ),
            (
                "agent-no-effort",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · custom-agent (Gemini Neon)  /agents · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "agent-no-model",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · custom-agent  /agents · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "agent-with-history-reply",
                format!("{h60}\n> summarize findings\n\n  1. First item\n  2. Second item\n{top}\n{pe}\n{ctx}\n{ef}"),
                ComposerCheck::Ready,
            ),
            (
                "agent-init-no-slash",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · custom-agent (initializing...) · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "agent-wrap-before-slash",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · custom-agent (Gemini Neon · xhigh)\n/agents · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "agent-wrap-mid-no-slash",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · custom-agent (Gemini\nNeon · xhigh) · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "agent-kw-approve-bot",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · approve-bot (Gemini Neon · xhigh) · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "agent-real-draft",
                format!("{top}\n{pe} unsent\n{ctx}\n{ef}"),
                ComposerCheck::Draft,
            ),
            ("ctrl-ansi-hint", format!("{top}\n{ph}\n{ctx}\n{nf}"), ComposerCheck::Ready),
            ("ctrl-plain-empty", format!("{top_p}\n>\n{ctx_p}\n{nf}"), ComposerCheck::Ready),
            // Footer variants, left prefixes, wrapped statuses, and active items.
            (
                "tasks-slash",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · Gemini Neon · xhigh · 1 task(s) · /tasks · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "subagent-slash",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · Gemini Neon · xhigh · 2 subagents · /agents · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "credits-slash",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · Gemini Neon · xhigh · AI: 0 (/credits to add more)"),
                ComposerCheck::Ready,
            ),
            (
                "vim-insert",
                format!("{top}\n{pe}\n{ctx}\n-- INSERT -- ? for shortcuts   auto · Gemini Neon · xhigh · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "memory-off",
                format!("{top}\n{pe}\n{ctx}\nmemory off · ? for shortcuts   auto · Gemini Neon · xhigh · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "needs-you",
                format!("{top}\n{pe}\n{ctx}\n⚑ 1 needs you · ? for shortcuts   auto · Gemini Neon · xhigh · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "gem31-wrap",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · Gemini 3.1 Pro\n(High) · ▆ 69%(8m)"),
                ComposerCheck::Ready,
            ),
            (
                "resets-only-wrap",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   auto · Gemini Neon · xhigh\n· resets 4d"),
                ComposerCheck::Ready,
            ),
            (
                "active-item-row",
                format!("{top}\n{pe}\n{ctx}\n  ● [15:04:05] npm run dev running\n{nf}"),
                ComposerCheck::Ready,
            ),
            (
                "custom-multiline-status-unknown",
                format!("{top}\n{pe}\n{ctx}\n? for shortcuts   custom-widget alpha\ncustom-widget beta"),
                ComposerCheck::Unknown,
            ),
            // Slash completion menus & interactive overlay panels.
            (
                "slash-menu-agents",
                format!("{top}\n{pe} /ag\n{ctx}\n> /agents       Manage and switch agents\n  ↑/↓ Navigate · enter Select · tab Complete\n{nf}"),
                ComposerCheck::Modal,
            ),
            (
                "slash-menu-no-nav",
                format!("{top}\n{pe} /ag\n{ctx}\n> /agents       Manage and switch agents\n{nf}"),
                ComposerCheck::Modal,
            ),
            (
                "panel-agents",
                "Agents\n> 1. default\n  2. custom-agent\n  ↑/↓ Navigate · enter Select · esc to close".to_string(),
                ComposerCheck::Modal,
            ),
            (
                "panel-model",
                "Select a model\n> 1. Gemini Neon\n  2. Gemini Flash\n  ↑/↓ Navigate · enter to select · esc to close".to_string(),
                ComposerCheck::Modal,
            ),
            (
                "panel-config",
                "Settings\n> 1. Theme\n  2. Mode\n  ↑/↓ Navigate · esc to close".to_string(),
                ComposerCheck::Modal,
            ),
            (
                "panel-quota-limit-reached",
                "Quota limit reached\n> 1. Switch model\n  2. Wait for reset\n  ↑/↓ Navigate · enter Confirm · esc to dismiss".to_string(),
                ComposerCheck::Modal,
            ),
            // Permission, ask-question, above-input cards, trust, auth, narrow history, and live busy.
            (
                "perm-allow-url",
                "Allow access to this URL?\n> 1. Yes, allow access\n  2. No, deny access\n  ↑/↓ Navigate".to_string(),
                ComposerCheck::Modal,
            ),
            (
                "ask-question",
                "Question 1/2: Which target?\n  [ ] 1. main\n  [ ] 2. dev\n  space Toggle · enter Continue · esc Back".to_string(),
                ComposerCheck::Unknown,
            ),
            (
                "quota-card-menu",
                format!(
                    "│ Quota reached · 1 banked reset available (4d)\n│ 1. Use banked reset & retry  (uses 1 of 1)\n│ 2. Switch model (/model)\n│ 3. Dismiss\n│ ↑/↓ navigate\n{top}\n{pe}\n{ctx}\n{nf}"
                ),
                ComposerCheck::Modal,
            ),
            (
                "quota-card-confirm",
                format!(
                    "│ Confirm banked quota reset?\n│ [y] Yes, reset & retry\n│ [n] Cancel\n│ y/enter confirm · esc dismiss\n{top}\n{pe}\n{ctx}\n{nf}"
                ),
                ComposerCheck::Modal,
            ),
            (
                "quota-card-redeeming",
                format!("│ Redeeming banked reset...\n{top}\n{pe}\n{ctx}\n{ef}"),
                ComposerCheck::Modal,
            ),
            (
                "quota-card-agent",
                format!("│ Confirm banked quota reset?\n│ [y] Yes, reset & retry\n│ y/enter confirm · esc dismiss\n{top}\n{pe}\n{ctx}\n{ef}"),
                ComposerCheck::Modal,
            ),
            (
                "btw-card-above",
                format!("│ /btw quick answer\n│ Press Enter/Esc to dismiss\n{top}\n{pe}\n{ctx}\n{nf}"),
                ComposerCheck::Modal,
            ),
            (
                "trust-folder",
                "Accessing workspace: /workspace/app\nDo you trust the contents of this project?\n\n> Yes, I trust this folder\n  No, exit\n  ↑/↓ Navigate · enter Confirm".to_string(),
                ComposerCheck::Modal,
            ),
            (
                "auth-select-login",
                "Welcome back! You are currently not signed in.\n\nSelect login method:\n> 1. Continue with Google\n  2. Continue with Google Cloud".to_string(),
                ComposerCheck::Auth,
            ),
            (
                "hist-narrow-18-list",
                format!("{}\n> ask\n\n  1. One\n  2. Two\n{}\n{pe}\n────── ctx 52% ──\n? for shortcuts", "─".repeat(16), "─".repeat(18)),
                ComposerCheck::Ready,
            ),
            (
                "hist-narrow-18-nolist",
                format!("{}\n> ask\n\n  Plain answer line\n{}\n{pe}\n────── ctx 52% ──\n? for shortcuts", "─".repeat(16), "─".repeat(18)),
                ComposerCheck::Ready,
            ),
            (
                "busy-above-esc",
                format!("{h60}\n> run\n\n● Running command… (4s · esc to cancel)\n{top}\n{pe}\n{ctx}\n{nf}"),
                ComposerCheck::Busy,
            ),
            (
                "busy-edit-borderless",
                "● Editing files… (2s)\n>\n? for shortcuts".to_string(),
                ComposerCheck::Busy,
            ),
        ];

        assert!(matrix.len() >= 45);
        for (label, screen, expected) in &matrix {
            let s = lines(screen);
            assert_eq!(Agy.composer_check_ansi(&s), *expected, "matrix case `{label}`");
            match expected {
                ComposerCheck::Ready => assert_eq!(Agy.composer_draft(&s), Some(false), "matrix draft `{label}`"),
                ComposerCheck::Draft => assert_eq!(Agy.composer_draft(&s), Some(true), "matrix draft `{label}`"),
                _ => assert!(!Agy.composer_visible(&s), "matrix non-ready `{label}` must not be visible"),
            }
        }
        assert!(Agy.composer_visible(&lines(&format!("{top_p}\n>\n{ctx_p}\n{nf}"))));
        assert_eq!(
            Agy.trust_keys(&lines("Accessing workspace: /workspace/app\nDo you trust the contents of this project?\n\n> Yes, I trust this folder\n  No, exit\n  ↑/↓ Navigate · enter Confirm")),
            Some(vec![Key::Enter])
        );
        assert_eq!(
            Agy.screen(&lines("Allow access to this URL?\n> 1. Yes, allow access\n  2. No, deny access\n  ↑/↓ Navigate")),
            Seen::Unsure
        );
    }
}
