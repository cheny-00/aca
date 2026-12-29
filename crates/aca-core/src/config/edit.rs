//! Lexical, lossless TOML editing primitives and strict config file I/O.
//!
//! Operates on byte ranges with a single lexical state machine tracking multiline strings
//! (`"""` / `'''`), brackets (`[`/`]`), braces (`{`/`}`), and `#` comments so edits and
//! section lookups never mistake multiline string contents or quoted table headers for
//! real headings or keys, and never alter untouched bytes, line endings (CRLF/LF), or
//! trailing-newline style. Unsupported syntax (multiline values, dotted keys, inline table
//! fields, duplicate headers/keys) fails closed with [`EditError::Unsupported`] so callers
//! can direct the user to `$EDITOR`.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::{paths, t, tr};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    Malformed(String),
    Unsupported(String),
    Io(String),
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(s) | Self::Unsupported(s) | Self::Io(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for EditError {}

fn malformed_err() -> EditError {
    EditError::Malformed(t!("config.toml 格式有误,未保存", "config.toml is malformed; not saved").into())
}

fn unsupported_err() -> EditError {
    EditError::Unsupported(
        t!(
            "config.toml 该项写法暂不支持页内修改,请按 e 手动编辑",
            "this config.toml syntax isn't supported for inline editing; press e to edit it manually"
        )
        .into(),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrMode {
    None,
    MultiBasic,
    MultiLiteral,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LexState {
    str_mode: Option<StrMode>,
    bracket_depth: usize,
    brace_depth: usize,
}

impl LexState {
    fn new() -> Self {
        Self { str_mode: Some(StrMode::None), bracket_depth: 0, brace_depth: 0 }
    }

    fn mode(&self) -> StrMode {
        self.str_mode.unwrap_or(StrMode::None)
    }

    fn set_mode(&mut self, mode: StrMode) {
        self.str_mode = Some(mode);
    }

    fn is_top_level(&self) -> bool {
        self.mode() == StrMode::None && self.bracket_depth == 0 && self.brace_depth == 0
    }
}

#[derive(Debug)]
enum LineKind {
    BlankOrComment,
    TableHeader(Vec<String>),
    ArrayTableHeader(Vec<String>),
    Assignment { key_path: Vec<String>, multiline: bool },
    Continuation,
    Other,
}

#[derive(Debug)]
struct ScannedLine<'a> {
    line_no: usize,
    content_start: usize,
    content_end: usize,
    line_end: usize,
    raw: &'a str,
    comment_start: Option<usize>,
    kind: LineKind,
}

struct ScanResult<'a> {
    lines: Vec<ScannedLine<'a>>,
}

/// Parses a TOML dotted key / table path (without surrounding `[` `]`), e.g. `ui`,
/// `tools.claude`, `tools."a.b"`, `["\x74ools"."a.b"]` inner, or `tools.'a.b'`.
/// Quoted keys are decoded through the linked `toml` crate so TOML 1.1 escapes (`\xHH`,
/// `\e`, `\uXXXX`, etc.) match the actual TOML parser identically.
pub fn parse_section_path(raw: &str) -> Option<Vec<String>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut parts = Vec::new();
    loop {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let seg = match bytes[i] {
            b'"' => {
                let (val, next) = parse_basic_string(s, i)?;
                i = next;
                val
            }
            b'\'' => {
                let (val, next) = parse_literal_string(s, i)?;
                i = next;
                val
            }
            _ => {
                let start = i;
                while i < bytes.len() && is_bare_key_byte(bytes[i]) {
                    i += 1;
                }
                if i == start {
                    return None;
                }
                s[start..i].to_string()
            }
        };
        parts.push(seg);
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i == bytes.len() {
            return Some(parts);
        }
        if bytes[i] != b'.' {
            return None;
        }
        i += 1;
    }
}

fn is_bare_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn decode_toml_string_literal(lit: &str) -> Option<String> {
    if lit.contains('\n') || lit.contains('\r') {
        return None;
    }
    let tbl: toml::Table = toml::from_str(&format!("k = {lit}")).ok()?;
    tbl.get("k")?.as_str().map(String::from)
}

fn parse_basic_string(s: &str, start: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' | b'\r' => return None,
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return None;
                }
                let ch_len = s[i..].chars().next().map_or(1, char::len_utf8);
                i += ch_len;
            }
            b'"' => {
                let lit = &s[start..=i];
                let val = decode_toml_string_literal(lit)?;
                return Some((val, i + 1));
            }
            _ => {
                let ch_len = s[i..].chars().next().map_or(1, char::len_utf8);
                i += ch_len;
            }
        }
    }
    None
}

fn parse_literal_string(s: &str, start: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'\'') {
        return None;
    }
    let rest = &s[start + 1..];
    let end = rest.find('\'')?;
    let lit = &s[start..=start + 1 + end];
    let val = decode_toml_string_literal(lit)?;
    Some((val, start + 1 + end + 1))
}

fn format_key(k: &str) -> String {
    if !k.is_empty() && k.bytes().all(is_bare_key_byte) {
        k.to_string()
    } else {
        toml::Value::String(k.to_string()).to_string()
    }
}

fn format_section_path(section: &[&str]) -> String {
    section.iter().map(|s| format_key(s)).collect::<Vec<_>>().join(".")
}

fn format_value(value: &toml::Value) -> Result<String, EditError> {
    let rendered = match value {
        toml::Value::Table(t) => {
            if t.is_empty() {
                "{}".to_string()
            } else {
                let mut parts = Vec::with_capacity(t.len());
                for (k, v) in t {
                    parts.push(format!("{} = {}", format_key(k), format_value(v)?));
                }
                format!("{{ {} }}", parts.join(", "))
            }
        }
        toml::Value::Array(arr) => {
            let mut parts = Vec::with_capacity(arr.len());
            for v in arr {
                parts.push(format_value(v)?);
            }
            format!("[{}]", parts.join(", "))
        }
        _ => value.to_string(),
    };
    if rendered.contains('\n') || rendered.contains('\r') {
        return Err(unsupported_err());
    }
    Ok(rendered)
}

fn find_top_level_eq(code: &str) -> Option<usize> {
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'=' => return Some(i),
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn detect_eol(text: &str) -> &'static str {
    let bytes = text.as_bytes();
    if let Some(lf) = bytes.iter().position(|&b| b == b'\n')
        && lf > 0
        && bytes[lf - 1] == b'\r'
    {
        return "\r\n";
    }
    "\n"
}

fn scan_lines(text: &str) -> ScanResult<'_> {
    let mut state = LexState::new();
    let mut out = Vec::new();
    let all = text.as_bytes();
    // Skip leading UTF-8 BOM on line 1 while preserving those 3 bytes untouched in byte-range edits.
    let mut pos = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let mut line_no = 0;
    while pos < all.len() {
        line_no += 1;
        let content_start = pos;
        while pos < all.len() && all[pos] != b'\n' {
            pos += 1;
        }
        let line_end = if pos < all.len() && all[pos] == b'\n' { pos + 1 } else { pos };
        let content_end = if line_end > content_start && all[line_end - 1] == b'\n' {
            let before_lf = line_end - 1;
            if before_lf > content_start && all[before_lf - 1] == b'\r' { before_lf - 1 } else { before_lf }
        } else {
            line_end
        };
        pos = line_end;
        let raw = &text[content_start..content_end];

        let started_top = state.is_top_level();
        let bytes = raw.as_bytes();
        let mut i = 0;
        let mut comment_start = None;
        while i < bytes.len() {
            match state.mode() {
                StrMode::MultiBasic => {
                    if bytes[i] == b'\\' {
                        i += 1;
                        if i < bytes.len() {
                            let ch_len = raw[i..].chars().next().map_or(1, char::len_utf8);
                            i += ch_len;
                        }
                    } else if bytes[i] == b'"' {
                        let start = i;
                        while i < bytes.len() && bytes[i] == b'"' {
                            i += 1;
                        }
                        if i - start >= 3 {
                            state.set_mode(StrMode::None);
                        }
                    } else {
                        i += 1;
                    }
                }
                StrMode::MultiLiteral => {
                    if bytes[i] == b'\'' {
                        let start = i;
                        while i < bytes.len() && bytes[i] == b'\'' {
                            i += 1;
                        }
                        if i - start >= 3 {
                            state.set_mode(StrMode::None);
                        }
                    } else {
                        i += 1;
                    }
                }
                StrMode::None => match bytes[i] {
                    b'#' => {
                        comment_start = Some(i);
                        break;
                    }
                    b'"' => {
                        if bytes[i..].starts_with(b"\"\"\"") {
                            state.set_mode(StrMode::MultiBasic);
                            i += 3;
                        } else {
                            i += 1;
                            while i < bytes.len() {
                                if bytes[i] == b'\\' {
                                    i += 1;
                                    if i < bytes.len() {
                                        let ch_len = raw[i..].chars().next().map_or(1, char::len_utf8);
                                        i += ch_len;
                                    }
                                } else if bytes[i] == b'"' {
                                    i += 1;
                                    break;
                                } else {
                                    i += 1;
                                }
                            }
                        }
                    }
                    b'\'' => {
                        if bytes[i..].starts_with(b"'''") {
                            state.set_mode(StrMode::MultiLiteral);
                            i += 3;
                        } else {
                            i += 1;
                            while i < bytes.len() && bytes[i] != b'\'' {
                                i += 1;
                            }
                            if i < bytes.len() {
                                i += 1;
                            }
                        }
                    }
                    b'[' => {
                        state.bracket_depth += 1;
                        i += 1;
                    }
                    b']' => {
                        state.bracket_depth = state.bracket_depth.saturating_sub(1);
                        i += 1;
                    }
                    b'{' => {
                        state.brace_depth += 1;
                        i += 1;
                    }
                    b'}' => {
                        state.brace_depth = state.brace_depth.saturating_sub(1);
                        i += 1;
                    }
                    _ => i += 1,
                },
            }
        }
        let ended_top = state.is_top_level();
        let kind = if !started_top {
            LineKind::Continuation
        } else {
            let code = match comment_start {
                Some(c) => &raw[..c],
                None => raw,
            };
            let trimmed = code.trim();
            if trimmed.is_empty() {
                LineKind::BlankOrComment
            } else if trimmed.starts_with("[[") {
                if ended_top
                    && let Some(inner) = trimmed.strip_prefix("[[").and_then(|s| s.strip_suffix("]]"))
                    && let Some(path) = parse_section_path(inner)
                {
                    LineKind::ArrayTableHeader(path)
                } else {
                    LineKind::Other
                }
            } else if trimmed.starts_with('[') {
                if ended_top
                    && let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                    && let Some(path) = parse_section_path(inner)
                {
                    LineKind::TableHeader(path)
                } else {
                    LineKind::Other
                }
            } else if let Some(eq) = find_top_level_eq(code) {
                match parse_section_path(&code[..eq]) {
                    Some(key_path) => LineKind::Assignment { key_path, multiline: !ended_top },
                    None => LineKind::Other,
                }
            } else {
                LineKind::Other
            }
        };
        out.push(ScannedLine { line_no, content_start, content_end, line_end, raw, comment_start, kind });
    }
    ScanResult { lines: out }
}

/// Classifies `toml::from_str` failures caused by duplicate keys or redefined tables as
/// [`EditError::Unsupported`] (guiding to `e`), while keeping genuine syntax errors as
/// [`EditError::Malformed`]. Running `toml::from_str` first guarantees valid TOML (such as
/// repeated sub-tables under distinct `[[array]]` elements or UTF-8 BOM files) is never
/// falsely rejected.
fn is_duplicate_toml_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("duplicate key") || m.contains("redefinition of table") || m.contains("cannot extend")
}

fn parse_doc_or_classify(text: &str) -> Result<toml::Table, EditError> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    if body.trim().is_empty() {
        return Ok(toml::Table::new());
    }
    match toml::from_str::<toml::Table>(text) {
        Ok(doc) => Ok(doc),
        Err(e) if is_duplicate_toml_error(e.message()) => Err(unsupported_err()),
        Err(_) => Err(malformed_err()),
    }
}

fn path_eq(a: &[String], b: &[&str]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x == y)
}

fn path_starts_with(a: &[String], prefix: &[&str]) -> bool {
    a.len() >= prefix.len() && a.iter().zip(prefix).all(|(x, y)| x == y)
}

/// Returns the 1-based line number of the explicit `[section]` table heading, skipping
/// multiline strings (`"""` / `'''`) and comments, and decoding quoted path segments.
pub fn section_line(text: &str, section: &[&str]) -> Option<usize> {
    if section.is_empty() {
        return None;
    }
    scan_lines(text).lines.into_iter().find_map(|line| match line.kind {
        LineKind::TableHeader(ref path) if path_eq(path, section) => Some(line.line_no),
        _ => None,
    })
}

/// Returns the 1-based line number where `section` is explicitly or implicitly defined
/// (exact `[section]` heading first; otherwise the first lexical sub-table heading like
/// `[tools.codex]` / `[tools."a.b"]` / `["\x74ools"."a.b"]` or dotted/inline assignment
/// like `tools.x = ...` or `tools = { ... }`), always skipping multiline strings and `#` comments.
pub fn open_at_line(text: &str, section: &[&str]) -> Option<usize> {
    if section.is_empty() {
        return None;
    }
    if let Some(n) = section_line(text, section) {
        return Some(n);
    }
    let mut cur_section: Vec<String> = Vec::new();
    for line in scan_lines(text).lines {
        match line.kind {
            LineKind::TableHeader(path) | LineKind::ArrayTableHeader(path) => {
                if path.len() > section.len() && path_starts_with(&path, section) {
                    return Some(line.line_no);
                }
                cur_section = path;
            }
            LineKind::Assignment { key_path, .. } => {
                if cur_section.len() + key_path.len() >= section.len() {
                    let matches = cur_section
                        .iter()
                        .chain(key_path.iter())
                        .zip(section.iter())
                        .all(|(a, b)| a == b);
                    if matches {
                        return Some(line.line_no);
                    }
                }
            }
            LineKind::BlankOrComment | LineKind::Continuation | LineKind::Other => {}
        }
    }
    None
}

fn lookup_path<'a>(doc: &'a toml::Table, section: &[&str], key: &str) -> Option<&'a toml::Value> {
    let mut at = doc;
    for part in section {
        at = at.get(*part)?.as_table()?;
    }
    at.get(key)
}

fn without(mut t: toml::Table, keys: &[&str]) -> toml::Table {
    fn go(t: &mut toml::Table, keys: &[&str]) {
        match keys {
            [] => {}
            [k] => {
                t.remove(*k);
            }
            [k, rest @ ..] => {
                if let Some(toml::Value::Table(sub)) = t.get_mut(*k) {
                    go(sub, rest);
                    if sub.is_empty() {
                        t.remove(*k);
                    }
                }
            }
        }
    }
    go(&mut t, keys);
    t
}

fn leading_indent(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

fn trailing_comment_with_gap(line: &str, comment_start: Option<usize>) -> &str {
    let Some(c) = comment_start else { return "" };
    let before_end = line[..c].trim_end().len();
    &line[before_end..]
}

fn is_header(kind: &LineKind) -> bool {
    matches!(kind, LineKind::TableHeader(_) | LineKind::ArrayTableHeader(_))
}

/// Losslessly sets `[section] key = value`, keeping untouched bytes, line endings (CRLF/LF),
/// trailing-newline style, indentation, and trailing `#` comments.
/// Fails closed with [`EditError::Malformed`] on syntax errors or [`EditError::Unsupported`]
/// on unsupported syntax (including duplicate headers/keys) or round-trip mismatch.
pub fn set_value(text: &str, section: &[&str], key: &str, value: &toml::Value) -> Result<String, EditError> {
    if section.is_empty() || key.is_empty() {
        return Err(unsupported_err());
    }
    let doc = parse_doc_or_classify(text)?;
    let scan = scan_lines(text);
    let scanned = &scan.lines;

    let rendered_value = format_value(value)?;
    let fmt_k = format_key(key);
    let assignment = format!("{fmt_k} = {rendered_value}");

    let headers: Vec<usize> = scanned
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| match &line.kind {
            LineKind::TableHeader(path) if path_eq(path, section) => Some(idx),
            _ => None,
        })
        .collect();
    if headers.len() > 1 {
        return Err(unsupported_err());
    }

    let eol = detect_eol(text);
    let end_eol = if text.is_empty() || text.ends_with('\n') { eol } else { "" };
    let out = match headers.first().copied() {
        Some(h) => {
            let end = scanned[h + 1..]
                .iter()
                .position(|l| is_header(&l.kind))
                .map_or(scanned.len(), |i| h + 1 + i);

            let mut exact_hits = Vec::new();
            for (offset, sl) in scanned[h + 1..end].iter().enumerate() {
                if let LineKind::Assignment { key_path, multiline } = &sl.kind {
                    if key_path.len() > 1 && key_path[0] == key {
                        return Err(unsupported_err());
                    }
                    if key_path.len() == 1 && key_path[0] == key {
                        exact_hits.push((h + 1 + offset, *multiline));
                    }
                }
            }
            if exact_hits.len() > 1 {
                return Err(unsupported_err());
            }
            match exact_hits.first().copied() {
                Some((_, true)) => return Err(unsupported_err()),
                Some((idx, false)) => {
                    let sl = &scanned[idx];
                    let indent = leading_indent(sl.raw);
                    let tail = trailing_comment_with_gap(sl.raw, sl.comment_start);
                    format!("{}{indent}{assignment}{tail}{}", &text[..sl.content_start], &text[sl.content_end..])
                }
                None => {
                    if lookup_path(&doc, section, key).is_some() {
                        return Err(unsupported_err());
                    }
                    let pad = scanned
                        .get(h + 1)
                        .filter(|_| h + 1 < end)
                        .filter(|sl| !matches!(sl.kind, LineKind::BlankOrComment))
                        .map(|sl| leading_indent(sl.raw))
                        .unwrap_or("");
                    let hdr = &scanned[h];
                    if hdr.content_end < hdr.line_end {
                        let hdr_eol = &text[hdr.content_end..hdr.line_end];
                        format!("{}{pad}{assignment}{hdr_eol}{}", &text[..hdr.line_end], &text[hdr.line_end..])
                    } else {
                        format!("{text}{eol}{pad}{assignment}{end_eol}")
                    }
                }
            }
        }
        None => {
            if lookup_path(&doc, section, key).is_some() {
                return Err(unsupported_err());
            }
            let gap = if text.is_empty() || text.ends_with("\r\n\r\n") || text.ends_with("\n\n") {
                String::new()
            } else if text.ends_with('\n') {
                eol.to_string()
            } else {
                format!("{eol}{eol}")
            };
            format!("{text}{gap}[{}]{eol}{assignment}{end_eol}", format_section_path(section))
        }
    };

    let back: toml::Table = toml::from_str(&out).map_err(|_| unsupported_err())?;
    let mut full: Vec<&str> = Vec::with_capacity(section.len() + 1);
    full.extend_from_slice(section);
    full.push(key);
    if lookup_path(&back, section, key) != Some(value) || without(doc, &full) != without(back, &full) {
        return Err(unsupported_err());
    }
    Ok(out)
}

/// Losslessly removes `key` under `[section]` so it falls back to its default, keeping all
/// untouched bytes, line endings (CRLF/LF), and trailing-newline style intact.
/// If the key is already absent from the document, returns `text` unchanged.
/// Fails closed on multiline values, dotted keys, inline tables, or duplicate definitions.
pub fn unset_value(text: &str, section: &[&str], key: &str) -> Result<String, EditError> {
    if section.is_empty() || key.is_empty() {
        return Err(unsupported_err());
    }
    let doc = parse_doc_or_classify(text)?;
    if lookup_path(&doc, section, key).is_none() {
        return Ok(text.to_string());
    }

    let scan = scan_lines(text);
    let scanned = &scan.lines;
    let headers: Vec<usize> = scanned
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| match &line.kind {
            LineKind::TableHeader(path) if path_eq(path, section) => Some(idx),
            _ => None,
        })
        .collect();
    if headers.len() != 1 {
        return Err(unsupported_err());
    }
    let h = headers[0];
    let end = scanned[h + 1..]
        .iter()
        .position(|l| is_header(&l.kind))
        .map_or(scanned.len(), |i| h + 1 + i);

    let mut exact_hits = Vec::new();
    for (offset, sl) in scanned[h + 1..end].iter().enumerate() {
        if let LineKind::Assignment { key_path, multiline } = &sl.kind {
            if key_path.len() > 1 && key_path[0] == key {
                return Err(unsupported_err());
            }
            if key_path.len() == 1 && key_path[0] == key {
                exact_hits.push((h + 1 + offset, *multiline));
            }
        }
    }
    if exact_hits.len() != 1 || exact_hits[0].1 {
        return Err(unsupported_err());
    }

    let sl = &scanned[exact_hits[0].0];
    let out = if sl.line_end == text.len() && sl.content_end == sl.line_end {
        // Removing a final line in a file without a trailing newline: drop the separator
        // newline on the preceding line so the file keeps its no-trailing-newline style.
        let prefix = &text[..sl.content_start];
        prefix.strip_suffix("\r\n").or_else(|| prefix.strip_suffix('\n')).unwrap_or(prefix).to_string()
    } else {
        format!("{}{}", &text[..sl.content_start], &text[sl.line_end..])
    };
    let back: toml::Table = if out.strip_prefix('\u{feff}').unwrap_or(&out).trim().is_empty() {
        toml::Table::new()
    } else {
        toml::from_str(&out).map_err(|_| unsupported_err())?
    };
    let mut full: Vec<&str> = Vec::with_capacity(section.len() + 1);
    full.extend_from_slice(section);
    full.push(key);
    if lookup_path(&back, section, key).is_some() || without(doc, &full) != without(back, &full) {
        return Err(unsupported_err());
    }
    Ok(out)
}

enum TargetKind {
    Missing,
    ExistingFile(PathBuf),
}

fn inspect_config_target(path: &Path) -> Result<TargetKind, EditError> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(TargetKind::Missing),
        Err(e) => Err(EditError::Io(tr!("无法读取 config.toml：{e}", "can't read config.toml: {e}"))),
        Ok(meta) if meta.file_type().is_symlink() => {
            let resolved = std::fs::canonicalize(path).map_err(|e| {
                EditError::Io(tr!(
                    "config.toml 是无效或悬空的符号链接，拒绝读写：{e}",
                    "config.toml is a dangling or broken symlink; refusing to read or write: {e}"
                ))
            })?;
            let target_meta = std::fs::metadata(&resolved)
                .map_err(|e| EditError::Io(tr!("无法读取 config.toml：{e}", "can't read config.toml: {e}")))?;
            if !target_meta.is_file() {
                return Err(EditError::Io(
                    t!("config.toml 链接目标不是普通文件，拒绝读写", "config.toml symlink target is not a regular file").into(),
                ));
            }
            Ok(TargetKind::ExistingFile(resolved))
        }
        Ok(meta) if meta.is_file() => Ok(TargetKind::ExistingFile(path.to_path_buf())),
        Ok(_) => Err(EditError::Io(
            t!("config.toml 不是普通文件，拒绝读写", "config.toml is not a regular file").into(),
        )),
    }
}

/// Resolves `path` for safe config operations: returns `Ok(None)` only when `path` itself
/// does not exist, `Ok(Some(resolved))` for a regular file or valid symlink to a regular
/// file (preserving the symlink when writing to `resolved`), and `Err` for dangling
/// symlinks, directories, or other non-regular files.
pub fn resolve_existing_file(path: &Path) -> Result<Option<PathBuf>, EditError> {
    match inspect_config_target(path)? {
        TargetKind::Missing => Ok(None),
        TargetKind::ExistingFile(p) => Ok(Some(p)),
    }
}

/// Strictly reads a config file: only a genuinely missing path counts as empty; dangling
/// symlinks, directories, permission errors, and invalid UTF-8 all fail closed.
pub fn read_strict(path: &Path) -> Result<String, EditError> {
    let Some(target) = resolve_existing_file(path)? else {
        return Ok(String::new());
    };
    std::fs::read_to_string(&target)
        .map_err(|e| EditError::Io(tr!("无法读取 config.toml：{e}", "can't read config.toml: {e}")))
}

/// Atomically writes `config.toml`:
/// - Missing path: creates a new regular file mode `0600` via [`paths::write_private`].
/// - Existing regular file: atomic write preserving permissions via [`paths::write_atomic`].
/// - Valid symlink to a regular file: writes atomically to the resolved target so the
///   symlink itself stays intact and the target file's permissions are preserved.
/// - Dangling symlink / directory / non-regular file: fails closed without modifying disk.
pub fn write_config(path: &Path, text: &str) -> Result<(), EditError> {
    let res = match inspect_config_target(path)? {
        TargetKind::Missing => paths::write_private(path, text),
        TargetKind::ExistingFile(target) => paths::write_atomic(&target, text),
    };
    res.map_err(|e| EditError::Io(tr!("写入 config.toml 失败：{e}", "failed to write config.toml: {e}")))
}

/// Strictly reads `path`, applies `f`, and writes back only if the text changed.
/// Returns `Ok(true)` when the file was written, `Ok(false)` when unchanged.
pub fn edit_file<F>(path: &Path, f: F) -> Result<bool, EditError>
where
    F: FnOnce(&str) -> Result<String, EditError>,
{
    let old = read_strict(path)?;
    let next = f(&old)?;
    if next == old {
        return Ok(false);
    }
    write_config(path, &next)?;
    Ok(true)
}
