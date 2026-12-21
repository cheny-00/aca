//! Focused reads for a single reference. Passage numbers always refer to the original dialog,
//! including when the caller opens a subrange or expands a summary from a different window.
use super::*;
use aca_core::runtime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View<'a> {
    Recent,
    Last(usize),
    First(usize),
    Range(usize, usize),
    Search(&'a str),
    Files,
    Summary(&'a str),
}

/// Agent callers must attribute a transcript to its registered project and account before reading it.
/// Recent can still report the last reply recorded by a hook when no attributed record is available.
pub fn read_view(cfg: &Config, s: &store::Session, view: View<'_>, fold: bool, verify: bool) -> Result<String, String> {
    let source = if verify {
        let r = runtime::try_load(&s.id)?;
        crate::transcript::session_record(cfg, s, &r, &mut None).map(|(agent, conv, log)| (agent, log, conv))
    } else {
        record(cfg, s)
    };
    let loaded = source.and_then(|(agent, log, conv)| {
        let d = if view == View::Files { dialog(&log, agent)? } else { dialog_turns_only(&log, agent)? };
        Ok((agent, log, conv, d))
    });
    let (agent, log, conv, d) = match loaded {
        Ok(found) => found,
        Err(e) if view == View::Recent => {
            let last = runtime::try_load(&s.id)?.last;
            if last.trim().is_empty() {
                return Err(e);
            }
            return Ok(tr!("{} · 仅有最后回复（可能截断）\n{last}\n", "{} · last reply only (possibly clipped)\n{last}\n", s.id));
        }
        Err(e) => return Err(e),
    };
    if let View::Summary(key) = view {
        return expand_summary(s, &log, &conv, d, key);
    }
    let off = crate::usage::local_offset();
    let row = aca_core::status::one(cfg, s, false);
    let mut out = where_now(cfg, s, &row, agent, unix_now() as u64);
    out.push('\n');
    let (from, to) = match view {
        View::Recent | View::Last(_) => {
            let n = if let View::Last(n) = view { n } else { 5 };
            if n == 0 {
                return Err(t!("轮数须为正整数", "the number of turns must be positive").into());
            }
            let (from, total) = last_turns(&d, n);
            let label = if from == 0 {
                tr!("全部 {total} 轮", "all {total} turns")
            } else if view == View::Recent {
                tr!(
                    "最近 {n} 轮（共 {total} 轮） · --first N · --search 关键词 · --turns A..B · --files",
                    "last {n} of {total} turns · --first N · --search TEXT · --turns A..B · --files"
                )
            } else {
                tr!(
                    "最近 {n} 轮(共 {total} 轮;整段:aca output {} --file)",
                    "last {n} of {total} turns (all of it: aca output {} --file)",
                    s.id
                )
            };
            let _ = writeln!(out, "{label}");
            (from, d.said.len())
        }
        View::First(_) | View::Range(..) => {
            let starts = turn_starts(&d);
            let total = starts.len();
            let (start, end) = match view {
                View::First(n) => (1, n.min(total)),
                View::Range(a, b) => (a, b),
                _ => unreachable!(),
            };
            let bounds = turn_bounds(&d, &starts, start, end)?;
            let _ = writeln!(out, "{}", tr!("第 {start}..{end} 轮（共 {total} 轮）", "turns {start}..{end} of {total}"));
            bounds
        }
        View::Search(q) => {
            out.push_str(&search(&d, q)?);
            return Ok(out);
        }
        View::Files => {
            render_files(&mut out, agent, &d, off);
            return Ok(out);
        }
        View::Summary(_) => unreachable!(),
    };
    for (i, p) in d.said.iter().enumerate().take(to).skip(from) {
        let marker = ((fold || view == View::Recent) && p.who == Who::Summary).then(|| {
            let key = summary_key(&s.id, &log, &conv, i, p);
            let id = aca_core::agent::sh_quote(&s.id);
            tr!("展开旧摘要: aca output {id} --summary {key}", "Expand earlier summary: aca output {id} --summary {key}")
        });
        passage(&mut out, p, agent, off, marker.as_deref().unwrap_or(&p.text));
    }
    Ok(out)
}

/// One short excerpt per matching turn, newest first. Use byte offsets from the original text
/// (Unicode lowercase mappings can change length). Limit the rendered result, not the search horizon.
fn search(d: &Dialog, query: &str) -> Result<String, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err(t!("请提供搜索关键词", "provide a search keyword").into());
    }
    let re = regex::RegexBuilder::new(&regex::escape(q)).case_insensitive(true).build().map_err(|e| e.to_string())?;
    let starts = turn_starts(d);
    let mut out = String::new();
    let mut count = 0;
    for n in (1..=starts.len()).rev() {
        let (from, to) = turn_bounds(d, &starts, n, n)?;
        let Some((text, hit)) = d.said[from..to].iter().rev().find_map(|p| re.find(&p.text).map(|m| (&p.text, m))) else {
            continue;
        };
        count += 1;
        if count > 20 {
            break;
        }
        let start = text[..hit.start()].char_indices().rev().nth(47).map_or(0, |(i, _)| i);
        let snippet: String = text[start..].chars().take(180).collect();
        let excerpt = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
        let _ = writeln!(out, "{}", tr!("第 {n} 轮  {excerpt}", "turn {n}  {excerpt}"));
    }
    out.push_str(match count {
        0 => t!("没有匹配的轮次\n", "No matching turns.\n"),
        21 => {
            t!("仅显示最近 20 个命中轮次，可用 --turns 起..止 展开。\n", "Latest 20 matching turns only. Expand with --turns START..END.\n")
        }
        _ => t!("用 --turns 起..止 展开。\n", "Expand with --turns START..END.\n"),
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_is_literal_unicode_safe_bounded_and_numbered_from_the_start() {
        let mut d = Dialog::default();
        for n in 1..=22 {
            d.say(Some(Said { who: Who::User, at: 0, text: format!("问题 {n} · 这不是通配符 aXXb") }));
            d.say(Some(Said { who: Who::Agent, at: 0, text: format!("{}İa.*B 处理完毕 {}", "汉".repeat(65), "字".repeat(280)) }));
        }
        let hits = search(&d, "a.*b").unwrap();
        let lines: Vec<_> = hits.lines().collect();
        assert_eq!(lines.len(), 21);
        assert!(lines[0].contains("22") && lines[19].contains("3"));
        assert!(lines[..20].iter().all(|line| line.contains("İa.*B 处理完毕") && line.chars().count() < 200));
        assert!(search(&d, "  ").is_err());
    }
}
