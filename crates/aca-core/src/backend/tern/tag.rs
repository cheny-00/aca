//! The agent's tool in its block's terminal title, so Tern shows that tool's icon on the tab. Tern tells which program a
//! block runs by its terminal title (OSC 0 / 2), and for most tools only by a title that starts with the tool's name
//! (`gemini · x` is Gemini, `x · gemini` isn't; Claude and Codex are known anywhere in it). Not by the command line (an
//! aca tab's is the runner's, `aca tern-run …`), nor by the program status reports' `app`, nor by the tab's name. So
//! `aca tern-run` writes the tool's word before each title the agent sets ([`Tagged`]), and the backend reads titles back
//! without it ([`bare`]): the title is where aca reads the agent's own title and its spinner from. The word shows nowhere
//! else: an aca tab's name is aca's own (`tern rename`).

/// The word Tern knows a tool by, for an agent kind (`Agent::name`); None: Tern has no icon for it (pi: Tern's `agent`
/// icon goes only to the names it knows, aider, amp, goose…)
pub fn word(kind: &str) -> Option<&'static str> {
    match kind {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "opencode" => Some("opencode"),
        // Antigravity's CLI: Tern has no key of its own for it; Gemini's is Google's too
        "agy" => Some("gemini"),
        _ => None,
    }
}

/// Every word [`word`] gives out
const WORDS: &[&str] = &["claude", "codex", "opencode", "gemini"];

const SEP: &str = " · ";

/// The title with the tool's word before it
pub fn tagged(title: &str, word: &str) -> String {
    if title.is_empty() { word.to_string() } else { format!("{word}{SEP}{title}") }
}

/// A block's title without the word [`tagged`] put before it: the title as the agent set it
pub fn bare(title: &str) -> &str {
    for w in WORDS {
        if title == *w {
            return "";
        }
        if let Some(t) = title.strip_prefix(w).and_then(|t| t.strip_prefix(SEP)) {
            return t;
        }
    }
    title
}

/// The sequence setting the terminal title to `title`
pub fn osc(title: &str) -> Vec<u8> {
    format!("\x1b]2;{title}\x07").into_bytes()
}

/// A title longer than this isn't held for its end: it goes on as it is
const MAX: usize = 4096;

/// The terminal titles (OSC 0 and 2) in the agent's output, each with the tool's word before it; every other byte goes on as
/// it came. A title cut between two pieces of output is held until its end comes
pub struct Tagged {
    word: &'static str,
    held: Vec<u8>,
}

impl Tagged {
    pub fn new(word: &'static str) -> Tagged {
        Tagged { word, held: vec![] }
    }

    /// The title to start with, before the agent sets one: the word alone
    pub fn start(&self) -> Vec<u8> {
        osc(self.word)
    }

    /// One piece of the agent's output, as it goes on
    pub fn pass(&mut self, data: &[u8]) -> Vec<u8> {
        if self.held.is_empty() && !data.contains(&0x1b) {
            return data.to_vec();
        }
        let mut buf = std::mem::take(&mut self.held);
        buf.extend_from_slice(data);
        let mut out = Vec::with_capacity(buf.len() + 16);
        let mut i = 0;
        while let Some(at) = buf[i..].iter().position(|&b| b == 0x1b).map(|p| i + p) {
            out.extend_from_slice(&buf[i..at]);
            let rest = &buf[at..];
            let n = match start_of(rest) {
                Start::Title(n) => n,
                Start::No => {
                    out.push(0x1b);
                    i = at + 1;
                    continue;
                }
                Start::Partial => {
                    self.held = rest.to_vec();
                    return out;
                }
            };
            let body = &rest[4..];
            match end_of(body) {
                Some((len, term)) => {
                    let whole = 4 + len + term;
                    match std::str::from_utf8(&body[..len]) {
                        Ok(text) if term > 0 => {
                            out.extend_from_slice(&[0x1b, b']', n, b';']);
                            out.extend_from_slice(tagged(bare(text), self.word).as_bytes());
                            out.extend_from_slice(&body[len..len + term]);
                        }
                        // Cut off, or not text: as it came
                        _ => out.extend_from_slice(&rest[..whole]),
                    }
                    i = at + whole;
                }
                None if body.len() > MAX => {
                    out.extend_from_slice(&rest[..4]);
                    i = at + 4;
                }
                None => {
                    self.held = rest.to_vec();
                    return out;
                }
            }
        }
        out.extend_from_slice(&buf[i..]);
        out
    }

    /// Nothing came for a while: what was held for the rest of a sequence goes on as it is (no more is coming for now)
    pub fn quiet(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.held)
    }
}

/// What starts at an ESC: a title sequence (`ESC ] 0 ;` or `ESC ] 2 ;`), not one, or too little yet to tell
enum Start {
    Title(u8),
    No,
    Partial,
}

fn start_of(b: &[u8]) -> Start {
    let want: [&[u8]; 3] = [b"]", b"02", b";"];
    for (i, w) in want.iter().enumerate() {
        match b.get(i + 1) {
            None => return Start::Partial,
            Some(c) if w.contains(c) => {}
            Some(_) => return Start::No,
        }
    }
    Start::Title(b[2])
}

/// Where a title's text ends: (its length, how many terminator bytes follow). BEL or ST (`ESC \`); an ESC followed by
/// anything else cuts it off (a terminal drops such a title): terminator 0. None = not ended yet
fn end_of(body: &[u8]) -> Option<(usize, usize)> {
    let n = body.iter().position(|&b| b == 0x07 || b == 0x1b)?;
    match (body[n], body.get(n + 1)) {
        (0x07, _) => Some((n, 1)),
        (_, Some(b'\\')) => Some((n, 2)),
        (_, Some(_)) => Some((n, 0)),
        (_, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(t: &mut Tagged, parts: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![];
        for p in parts {
            out.extend(t.pass(p));
        }
        out.extend(t.quiet());
        out
    }

    #[test]
    fn each_title_gets_the_word_before_it_and_everything_else_goes_on_as_it_came() {
        let mut t = Tagged::new("claude");
        let out = feed(&mut t, &[b"hi \x1b[1mbold\x1b]0;\xe2\x9c\xb3 Fix login\x07 then \x1b]2;Next\x1b\\ end"]);
        assert_eq!(String::from_utf8(out).unwrap(), "hi \x1b[1mbold\x1b]0;claude · ✳ Fix login\x07 then \x1b]2;claude · Next\x1b\\ end");
        // The program status reports and other OSC sequences: untouched
        let s: &[u8] = b"\x1b]7501;state=working\x1b\\\x1b]1;icon\x07\x1b]7;file:///p\x07";
        assert_eq!(feed(&mut t, &[s]), s);
    }

    #[test]
    fn a_title_cut_anywhere_comes_out_whole_once_its_end_arrives() {
        let whole = b"a\x1b]2;\xe6\x94\xb9\xe5\x90\x8e\xe7\xab\xaf\x07b";
        for cut in 1..whole.len() {
            let mut t = Tagged::new("codex");
            let out = feed(&mut t, &[&whole[..cut], &whole[cut..]]);
            assert_eq!(String::from_utf8(out).unwrap(), "a\x1b]2;codex · 改后端\x07b", "cut at {cut}");
        }
    }

    #[test]
    fn an_empty_title_becomes_the_word_and_one_cut_off_goes_on_as_it_came() {
        let mut t = Tagged::new("gemini");
        assert_eq!(feed(&mut t, &[b"\x1b]2;\x07"]), b"\x1b]2;gemini\x07");
        // An ESC that isn't ST cuts the title off: a terminal drops it, so we don't make one of it
        assert_eq!(feed(&mut t, &[b"\x1b]2;half\x1b[0m"]), b"\x1b]2;half\x1b[0m");
        assert_eq!(t.start(), b"\x1b]2;gemini\x07");
    }

    #[test]
    fn titles_read_back_bare_and_a_word_is_never_added_twice() {
        assert_eq!(bare("claude · ✳ Fix login"), "✳ Fix login");
        assert_eq!(bare("gemini · 修登录"), "修登录");
        assert_eq!(bare("claude"), "");
        assert_eq!(bare("Fix login"), "Fix login");
        assert_eq!(bare("claude code review"), "claude code review");
        let mut t = Tagged::new("claude");
        assert_eq!(feed(&mut t, &[b"\x1b]2;claude \xc2\xb7 x\x07"]), "\x1b]2;claude · x\x07".as_bytes());
        let w = [word("claude"), word("agy"), word("pi"), word("shell"), word("my-tool")];
        assert_eq!(w, [Some("claude"), Some("gemini"), None, None, None]);
    }
}
