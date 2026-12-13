//! How full a session's context is, from the end of its conversation record: the tokens its last request sent, the window
//! they go into, and the share of it used. Claude and Codex only; other tools have none (None, and nothing is shown).
//!
//! - Claude: the last `assistant` entry of the main thread (not a subagent's). Its `message.usage` input + cache creation +
//!   cache read is what that request sent, the same sum Claude Code hands its status line as `total_input_tokens`
//! - Codex: the last `token_count` event whose `info.last_token_usage.input_tokens` isn't 0 (cached tokens are counted in
//!   input there), and `info.model_context_window`, the window it reports itself
//!
//! A compaction after that entry (Claude's `compact_boundary` system entry, Codex's `compacted` entry) with no request since:
//! the number from before no longer holds, and what it is now isn't written anywhere yet. Claude's boundary carries a
//! `postTokens`, but that counts the summary alone: the first request after it sends three to five times as much (system
//! prompt and tools; 13k-24k against 61k-87k on this machine, 2026-11-29). So it's [`Usage::compacted`], said as "just
//! compacted", rather than a number that would read as nearly empty.
//!
//! Records run to tens of megabytes, and `aca ls` reads one per session: they're read backwards from the end in growing
//! chunks, stopping at the first line that settles it, [`READ_MAX`] at most. What a file gave is kept by its length and
//! modification time for the rest of the process.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use serde::Serialize;
use serde_json::Value;

use crate::config::{Config, Tool};
use crate::runtime::Run;
use crate::{t, tr};

/// How full one session's context is
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    /// What its last request sent; 0 when it compacted after it
    pub tokens: u64,
    /// The window it goes into; None = not known (then only the tokens are shown)
    pub window: Option<u64>,
    /// `tokens` as a share of `window`, rounded
    pub percent: Option<u64>,
    /// Compacted since its last request, with no request after
    pub compacted: bool,
    /// At or over `[router] compact_at`: compact it before handing it new work (see [`Usage::mark`])
    pub over: bool,
}

impl Usage {
    fn new(tokens: u64, window: Option<u64>, compacted: bool) -> Usage {
        let percent = window.filter(|w| *w > 0 && !compacted).map(|w| (tokens.saturating_mul(100) + w / 2) / w);
        Usage { tokens, window, percent, compacted, over: false }
    }

    /// With `over` set by the threshold `at` (percent; 0 = never). A window not known can't be over anything
    pub fn judged(mut self, at: u64) -> Usage {
        self.over = at > 0 && self.percent.is_some_and(|p| p >= at);
        self
    }

    /// The mark of one over the threshold: what a router goes by, without working anything out
    pub fn mark() -> &'static str {
        t!("需压缩", "needs compacting")
    }

    /// "上下文 62%" ("context 62%"), with [`Usage::mark`] after it when over; "上下文 674k" without a window; "上下文 刚压缩"
    pub fn said(&self) -> String {
        tr!("上下文 {}", "context {}", self.value())
    }

    /// [`Usage::said`] without the word "context": "62% 需压缩", "674k", "刚压缩"
    pub fn value(&self) -> String {
        let value = match self.percent {
            _ if self.compacted => return t!("刚压缩", "just compacted").into(),
            Some(p) => format!("{p}%"),
            None => tokens(self.tokens),
        };
        if self.over { format!("{value} {}", Usage::mark()) } else { value }
    }
}

/// A token count the way people say it: 850, 12k, 674k, 1.2M
pub fn tokens(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..999_500 => format!("{}k", (n + 500) / 1000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// How full the context of a session of `tool` (and `account`, state `r`) is; None = nothing to say: not Claude or Codex,
/// nothing said yet, or its hooks never said where its record is ([`Run::transcript`]; adopted and not restarted, say). That
/// record isn't searched for under its config directory: one never started has a conversation id but no record, and looking
/// would go through every project directory for each one on every `aca ls`
pub fn of(cfg: &Config, tool: &str, account: &str, r: &Run) -> Option<Usage> {
    let def = super::tool(cfg, tool)?;
    let codex = match def.kind.as_str() {
        "claude" => false,
        "codex" => true,
        _ => return None,
    };
    let file = Path::new(&r.transcript);
    if r.transcript.is_empty() || !file.is_file() {
        return None;
    }
    let tail = read(file, codex)?;
    let window = match codex {
        true => def.context_window().or(tail.window),
        false if tail.compacted => None,
        false => claude_window(cfg, tool, account, &def, &tail.model),
    };
    Some(Usage::new(tail.tokens, window, tail.compacted).judged(cfg.router.compact_at()))
}

/// What the end of a record says
#[derive(Clone, Debug, Default, PartialEq)]
struct Tail {
    tokens: u64,
    /// The model of that request (Claude)
    model: String,
    /// The window it reported (Codex)
    window: Option<u64>,
    compacted: bool,
}

/// Read this far back from the end at most: past that, the last request is taken as not found
const READ_MAX: u64 = 8 << 20;
/// The first chunk read from the end, doubled each time up to [`CHUNK_MAX`]
const CHUNK: u64 = 64 << 10;
const CHUNK_MAX: u64 = 1 << 20;

/// What a file gave, by its length and modification time when it was read
type Kept = HashMap<PathBuf, (u64, SystemTime, Option<Tail>)>;

static TAILS: LazyLock<Mutex<Kept>> = LazyLock::new(Default::default);

fn read(file: &Path, codex: bool) -> Option<Tail> {
    let meta = std::fs::metadata(file).ok()?;
    let stamp = (meta.len(), meta.modified().ok()?);
    let mut kept = TAILS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((len, at, tail)) = kept.get(file)
        && (*len, *at) == stamp
    {
        return tail.clone();
    }
    let mut f = std::fs::File::open(file).ok()?;
    let tail = if codex { codex_tail(&mut f) } else { claude_tail(&mut f) }.ok().flatten();
    kept.insert(file.to_path_buf(), (stamp.0, stamp.1, tail.clone()));
    tail
}

/// Calls `look` on each line of `f`, the last first (without its line break), until it returns true; reads [`READ_MAX`]
/// from the end at most. Returns how many bytes it read
fn backwards<R: Read + Seek>(f: &mut R, mut look: impl FnMut(&[u8]) -> bool) -> std::io::Result<u64> {
    let len = f.seek(SeekFrom::End(0))?;
    let floor = len.saturating_sub(READ_MAX);
    let (mut pos, mut chunk, mut read) = (len, CHUNK, 0);
    // The end of a line whose start is further back, not read yet
    let mut carry: Vec<u8> = vec![];
    while pos > floor {
        let n = chunk.min(pos - floor);
        pos -= n;
        f.seek(SeekFrom::Start(pos))?;
        let mut buf = vec![0; n as usize];
        f.read_exact(&mut buf)?;
        read += n;
        buf.extend_from_slice(&carry);
        let mut end = buf.len();
        while let Some(at) = buf[..end].iter().rposition(|b| *b == b'\n') {
            if at + 1 < end && look(&buf[at + 1..end]) {
                return Ok(read);
            }
            end = at;
        }
        buf.truncate(end);
        carry = buf;
        chunk = (chunk * 2).min(CHUNK_MAX);
    }
    // The first line of the file; when stopped short of the start, a piece of one, left alone
    if pos == 0 && !carry.is_empty() {
        look(&carry);
    }
    Ok(read)
}

fn has(line: &[u8], what: &[u8]) -> bool {
    line.windows(what.len()).any(|w| w == what)
}

fn claude_tail<R: Read + Seek>(f: &mut R) -> std::io::Result<Option<Tail>> {
    let mut found = None;
    backwards(f, |line| {
        found = claude_line(line);
        found.is_some()
    })?;
    Ok(found)
}

/// One line of a Claude record, if it settles how full the context is
fn claude_line(line: &[u8]) -> Option<Tail> {
    if has(line, b"compact_boundary") {
        let v: Value = serde_json::from_slice(line).ok()?;
        if v["type"] == "system" && v["subtype"] == "compact_boundary" {
            return Some(Tail { compacted: true, ..Tail::default() });
        }
    }
    if !has(line, b"\"assistant\"") || !has(line, b"\"usage\"") {
        return None;
    }
    let v: Value = serde_json::from_slice(line).ok()?;
    if v["type"] != "assistant" || v["isSidechain"] == true {
        return None;
    }
    let u = &v["message"]["usage"];
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    let tokens = n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens");
    // An error Claude Code wrote itself (model "<synthetic>") has all zeros: it sent nothing
    let model = v["message"]["model"].as_str().unwrap_or_default();
    (tokens > 0 && !model.starts_with('<')).then(|| Tail { tokens, model: model.into(), ..Tail::default() })
}

fn codex_tail<R: Read + Seek>(f: &mut R) -> std::io::Result<Option<Tail>> {
    let (mut found, mut window) = (None, None);
    backwards(f, |line| {
        found = codex_line(line, &mut window);
        found.is_some()
    })?;
    Ok(found.map(|t| Tail { window: t.window.or(window), ..t }))
}

/// One line of a Codex rollout, if it settles how full the context is. A `token_count` with nothing sent (the one right after
/// a compaction, or at the start) only says the window
fn codex_line(line: &[u8], window: &mut Option<u64>) -> Option<Tail> {
    // The entry's own type comes before its payload, which for a compaction is the whole history kept: don't parse that
    if has(&line[..line.len().min(200)], b"\"type\":\"compacted\"") {
        return Some(Tail { compacted: true, ..Tail::default() });
    }
    if !has(line, b"\"token_count\"") {
        return None;
    }
    let v: Value = serde_json::from_slice(line).ok()?;
    let info = &v["payload"]["info"];
    if v["type"] != "event_msg" || v["payload"]["type"] != "token_count" || !info.is_object() {
        return None;
    }
    let reported = info["model_context_window"].as_u64().filter(|w| *w > 0);
    if window.is_none() {
        *window = reported;
    }
    let tokens = info["last_token_usage"]["input_tokens"].as_u64().unwrap_or(0);
    (tokens > 0).then_some(Tail { tokens, window: reported, ..Tail::default() })
}

/// Claude's window: not in its record, and Claude Code's own rule depends on things only it knows (an account's credit
/// state, flags it fetches). What can be seen from outside, read off 2.1.332's code (`Nm` / `fG` / `sk` / `C2s` there):
/// 1. `context_window` in this tool's section of config.toml: yours wins
/// 2. `DISABLE_COMPACT` with `CLAUDE_CODE_MAX_CONTEXT_TOKENS` above 0 in the tool's or account's environment: that number
///    (Claude Code puts it ahead of everything)
/// 3. The model catalog Claude Code keeps in the account's config directory (`cache/model-catalog/*.json`): the model's
///    `runtime.max_input_tokens`, kept within 100k-10M as it does; `CLAUDE_CODE_DISABLE_1M_CONTEXT` caps it at 200k.
///    (claude-opus-5-5 is 1000000 there; a session of it ran to 674k without compacting itself, 2026-11-29)
/// 4. Otherwise not known: no default number is made up, and only the tokens are shown
fn claude_window(cfg: &Config, tool: &str, account: &str, def: &Tool, model: &str) -> Option<u64> {
    if let Some(w) = def.context_window() {
        return Some(w);
    }
    let spec = if account.is_empty() { tool.to_string() } else { format!("{tool}:{account}") };
    let env = super::account_env(cfg, &spec).unwrap_or_default();
    let set = |k: &str| env.iter().rev().find(|(name, _)| name == k).map(|(_, v)| v.trim().to_string());
    let on = |k: &str| set(k).is_some_and(|v| !v.is_empty() && !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"));
    if on("DISABLE_COMPACT")
        && let Some(n) = set("CLAUDE_CODE_MAX_CONTEXT_TOKENS").and_then(|v| v.parse::<u64>().ok()).filter(|n| *n > 0)
    {
        return Some(n);
    }
    let home = super::home(cfg, tool, account).ok()??;
    let w = catalog_window(&home.join("cache").join("model-catalog"), model)?;
    Some(if on("CLAUDE_CODE_DISABLE_1M_CONTEXT") { w.min(ONE_M_OFF) } else { w })
}

/// What `CLAUDE_CODE_DISABLE_1M_CONTEXT` caps the window at (Claude Code's `CEn`)
const ONE_M_OFF: u64 = 200_000;

/// One catalog directory: its files' newest modification time and count, and what they say (model id → window)
type Catalog = (Option<SystemTime>, usize, HashMap<String, u64>);

static CATALOGS: LazyLock<Mutex<HashMap<PathBuf, Catalog>>> = LazyLock::new(Default::default);

/// The model's window in the catalog files there (one per org and user, with a few other shapes; newer files first)
fn catalog_window(dir: &Path, model: &str) -> Option<u64> {
    let mut files: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let stamp = (files.first().map(|f| f.0), files.len());
    let mut kept = CATALOGS.lock().unwrap_or_else(|e| e.into_inner());
    let entry = kept.entry(dir.to_path_buf()).or_insert_with(|| (None, usize::MAX, HashMap::new()));
    if (entry.0, entry.1) != stamp {
        let mut windows = HashMap::new();
        for (_, f) in &files {
            let Some(v) = std::fs::read(f).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
            windows_in(&v, &mut windows);
        }
        *entry = (stamp.0, stamp.1, windows);
    }
    entry.2.get(&model.to_ascii_lowercase()).copied()
}

/// Every `{ "id": …, "runtime": { "max_input_tokens": … } }` in a catalog, wherever it sits; the first one seen of an id wins
fn windows_in(v: &Value, out: &mut HashMap<String, u64>) {
    match v {
        Value::Object(o) => {
            if let (Some(id), Some(n)) = (o.get("id").and_then(Value::as_str), v["runtime"]["max_input_tokens"].as_u64()) {
                out.entry(id.to_ascii_lowercase()).or_insert(n.clamp(100_000, 10_000_000));
            }
            o.values().for_each(|x| windows_in(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| windows_in(x, out)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn claude_turn(tokens: (u64, u64, u64), model: &str) -> String {
        serde_json::json!({
            "type": "assistant", "isSidechain": false, "uuid": "u",
            "message": { "model": model, "role": "assistant", "content": [{ "type": "text", "text": "好" }],
                "usage": { "input_tokens": tokens.0, "cache_creation_input_tokens": tokens.1, "cache_read_input_tokens": tokens.2, "output_tokens": 9 } }
        })
        .to_string()
    }

    fn user(text: &str) -> String {
        serde_json::json!({ "type": "user", "message": { "role": "user", "content": text } }).to_string()
    }

    const BOUNDARY: &str = r#"{"parentUuid":null,"isSidechain":false,"type":"system","subtype":"compact_boundary","content":"Conversation compacted","compactMetadata":{"trigger":"manual","preTokens":450955,"postTokens":18013}}"#;

    fn claude(lines: &[String]) -> Option<Tail> {
        claude_tail(&mut Cursor::new(lines.join("\n") + "\n")).unwrap()
    }

    #[test]
    fn claude_counts_what_its_last_main_thread_request_sent() {
        let a = claude_turn((10, 2_000, 120_000), "claude-opus-5-5");
        let b = claude_turn((3, 500, 309_497), "claude-opus-5-5");
        // A subagent's entry, and the zero-usage error Claude Code writes itself, after the last real one: not counted
        let side = claude_turn((1, 1, 999), "claude-haiku-5-5").replace("\"isSidechain\":false", "\"isSidechain\":true");
        let synthetic = claude_turn((0, 0, 0), "<synthetic>");
        let got = claude(&[user("改"), a.clone(), user("再改"), b, side, synthetic, user("tool result")]).unwrap();
        assert_eq!((got.tokens, got.model.as_str(), got.compacted), (310_000, "claude-opus-5-5", false));
        // One turn only
        assert_eq!(claude(std::slice::from_ref(&a)).unwrap().tokens, 122_010);
        // Nothing said yet
        assert_eq!(claude(&[user("你好")]), None);
    }

    #[test]
    fn a_claude_compaction_after_the_last_request_voids_its_number_until_the_next_one() {
        let before = claude_turn((1, 0, 449_999), "claude-opus-5-5");
        let summary = user("This session is being continued from a previous conversation…");
        let got = claude(&[before.clone(), BOUNDARY.into(), summary.clone()]).unwrap();
        assert_eq!((got.tokens, got.compacted), (0, true));
        // The first request after it: that's the number again
        let after = claude_turn((2, 60_000, 8_000), "claude-opus-5-5");
        let got = claude(&[before, BOUNDARY.into(), summary, after]).unwrap();
        assert_eq!((got.tokens, got.compacted), (68_002, false));
    }

    /// A reader that counts what it reads
    struct Counted(Cursor<Vec<u8>>, u64);

    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1 += n as u64;
            Ok(n)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(to)
        }
    }

    #[test]
    fn a_big_record_is_read_only_from_its_end() {
        // 40 MB of earlier turns, the last request near the end
        let old = claude_turn((1, 1, 900_000), "claude-opus-5-5");
        let filler = format!("{}\n", user(&"x".repeat(4000)));
        let mut text = String::new();
        text += &(old + "\n");
        while text.len() < 40 << 20 {
            text += &filler;
        }
        text += &(claude_turn((5, 5, 200_000), "claude-opus-5-5") + "\n");
        text += &(user("tool result") + "\n");
        let mut f = Counted(Cursor::new(text.into_bytes()), 0);
        let mut found = None;
        backwards(&mut f, |l| {
            found = claude_line(l);
            found.is_some()
        })
        .unwrap();
        assert_eq!(found.map(|t| t.tokens), Some(200_010));
        assert!(f.1 <= CHUNK, "read {} bytes", f.1);
        // A last request further back than READ_MAX: given up on, not the old number from the start of the file
        let mut text = claude_turn((1, 1, 900_000), "claude-opus-5-5") + "\n";
        while (text.len() as u64) < READ_MAX + (1 << 20) {
            text += &filler;
        }
        let mut f = Counted(Cursor::new(text.into_bytes()), 0);
        let mut found = None;
        backwards(&mut f, |l| {
            found = claude_line(l);
            found.is_some()
        })
        .unwrap();
        assert_eq!((found, f.1), (None, READ_MAX));
    }

    #[test]
    fn lines_longer_than_a_chunk_and_a_line_being_written_are_read_whole_or_skipped() {
        let long = claude_turn((1, 2, 3), &"m".repeat(3 * CHUNK as usize));
        let got = claude_tail(&mut Cursor::new(format!("{long}\n{}", &claude_turn((9, 9, 9), "claude-x")[..40]))).unwrap();
        assert_eq!(got.map(|t| t.tokens), Some(6));
        // No line break at the end of the file, and the first line of the file
        assert_eq!(claude_tail(&mut Cursor::new(claude_turn((4, 0, 0), "claude-x"))).unwrap().map(|t| t.tokens), Some(4));
    }

    fn token_count(input: u64, window: u64) -> String {
        format!(
            r#"{{"timestamp":"2026-11-29T04:50:53.344Z","ordinal":59,"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":177943,"cached_input_tokens":144512,"output_tokens":2854,"total_tokens":180797}},"last_token_usage":{{"input_tokens":{input},"cached_input_tokens":43520,"output_tokens":1358,"total_tokens":50988}},"model_context_window":{window}}},"rate_limits":{{"limit_id":"codex"}}}}}}"#
        )
    }

    const COMPACTED: &str = r#"{"timestamp":"2026-11-27T06:51:32.739Z","ordinal":581,"type":"compacted","payload":{"message":"","replacement_history":[{"type":"message"}]}}"#;

    fn codex(lines: &[String]) -> Option<Tail> {
        codex_tail(&mut Cursor::new(lines.join("\n") + "\n")).unwrap()
    }

    #[test]
    fn codex_counts_its_last_token_count_against_the_window_it_reports() {
        let start = r#"{"timestamp":"x","type":"event_msg","payload":{"type":"token_count","info":null}}"#.to_string();
        let reply = r#"{"timestamp":"x","type":"response_item","payload":{"type":"message","role":"assistant"}}"#.to_string();
        let got = codex(&[start.clone(), token_count(43_090, 258_400), token_count(49_630, 258_400), reply.clone()]).unwrap();
        assert_eq!((got.tokens, got.window, got.compacted), (49_630, Some(258_400), false));
        assert_eq!(codex(&[start, reply.clone()]), None);
        // Compacted since: the zero one after it still says the window
        let got = codex(&[token_count(244_426, 258_400), COMPACTED.into(), token_count(0, 258_400), reply.clone()]).unwrap();
        assert_eq!((got.tokens, got.window, got.compacted), (0, Some(258_400), true));
        let got = codex(&[COMPACTED.into(), token_count(0, 258_400), token_count(32_796, 258_400)]).unwrap();
        assert_eq!((got.tokens, got.compacted), (32_796, false));
    }

    #[test]
    fn the_share_is_rounded_and_marked_at_the_threshold_and_a_window_not_known_shows_tokens() {
        crate::i18n::with(crate::i18n::Lang::Zh, || {
            let u = Usage::new(620_400, Some(1_000_000), false);
            assert_eq!((u.percent, u.said()), (Some(62), "上下文 62%".to_string()));
            let over = u.judged(50);
            assert_eq!((over.over, over.said()), (true, "上下文 62% 需压缩".to_string()));
            // Exactly at it counts; 0 = never; under it no mark
            assert!(Usage::new(500_000, Some(1_000_000), false).judged(50).over);
            assert!(!u.judged(0).over && !u.judged(63).over);
            assert_eq!(Usage::new(49_630, Some(258_400), false).percent, Some(19));
            let unknown = Usage::new(674_000, None, false).judged(50);
            assert_eq!((unknown.percent, unknown.over, unknown.said()), (None, false, "上下文 674k".to_string()));
            let just = Usage::new(0, Some(1_000_000), true).judged(50);
            assert_eq!((just.percent, just.over, just.said()), (None, false, "上下文 刚压缩".to_string()));
        });
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(Usage::new(620_400, Some(1_000_000), false).judged(50).said(), "context 62% needs compacting");
            assert_eq!(Usage::new(850, None, false).said(), "context 850");
            assert_eq!(Usage::new(0, None, true).said(), "context just compacted");
        });
        assert_eq!(
            [tokens(999), tokens(12_345), tokens(674_000), tokens(999_600), tokens(1_234_567)],
            ["999", "12k", "674k", "1.0M", "1.2M"]
        );
    }

    #[test]
    fn claudes_window_comes_from_its_own_catalog_unless_you_say_otherwise() {
        let dir = std::env::temp_dir().join(format!("aca-catalog-{}", crate::paths::short_id()));
        let cat = dir.join("cache/model-catalog");
        std::fs::create_dir_all(&cat).unwrap();
        // Two of the shapes seen: the CLI's per-account catalog, and the published document
        std::fs::write(
            cat.join("org-user-cc.json"),
            r#"{"version":2,"catalog":{"config":{"models":[{"id":"claude-opus-5-5","runtime":{"max_input_tokens":1000000}},{"id":"claude-haiku-4-5-20251001","runtime":{"max_input_tokens":200000}},{"id":"tiny","runtime":{"max_input_tokens":5}}]}}}"#,
        )
        .unwrap();
        std::fs::write(
            cat.join("published-1.json"),
            r#"{"document":{"surfaces":{"cc":{"model_selector_config":[{"models":[{"id":"claude-sonnet-5-5","runtime":{"max_input_tokens":1000000}}]}]}}}}"#,
        )
        .unwrap();
        std::fs::write(cat.join("broken.json"), "{").unwrap();
        let home = dir.display();
        let cfg = |more: &str| crate::config::parse(&format!("[accounts.claude]\nw = \"{home}\"\n{more}"));
        let window = |c: &Config, model: &str| claude_window(c, "claude", "w", &super::super::tool(c, "claude").unwrap(), model);
        let plain = cfg("");
        assert_eq!(window(&plain, "claude-opus-5-5"), Some(1_000_000));
        assert_eq!(window(&plain, "claude-sonnet-5-5"), Some(1_000_000));
        assert_eq!(window(&plain, "claude-haiku-4-5-20251001"), Some(200_000));
        // Kept within 100k-10M, as Claude Code does; one it doesn't list isn't known
        assert_eq!(window(&plain, "tiny"), Some(100_000));
        assert_eq!(window(&plain, "claude-mystery"), None);
        // The environment Claude Code looks at, set on the tool or the account
        assert_eq!(window(&cfg("[tools.claude]\nenv = { CLAUDE_CODE_DISABLE_1M_CONTEXT = \"1\" }\n"), "claude-opus-5-5"), Some(200_000));
        let capped = format!(
            "[accounts.claude]\nw = {{ home = \"{home}\", env = {{ DISABLE_COMPACT = \"1\", CLAUDE_CODE_MAX_CONTEXT_TOKENS = \"300000\" }} }}\n"
        );
        let c = crate::config::parse(&capped);
        assert_eq!(window(&c, "claude-opus-5-5"), Some(300_000));
        // Yours wins over all of it
        assert_eq!(window(&cfg("[tools.claude]\ncontext_window = 400000\n"), "claude-mystery"), Some(400_000));
        assert_eq!(window(&cfg("[tools.claude]\ncontext_window = \"1m\"\n"), "claude-mystery"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
