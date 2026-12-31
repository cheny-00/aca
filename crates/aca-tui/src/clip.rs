//! Copy to the clipboard.
//!
//! - Connected over ssh (phone): hand it to the terminal with OSC 52; Moshi puts it into the phone's clipboard
//! - Running in tmux (desktop): `tmux load-buffer -w`; tmux itself passes it on to the outer terminal with OSC 52
//! - Running directly on this machine: macOS `pbcopy`, Linux `wl-copy` / `xclip` / `xsel`, falling back to OSC 52

use std::io::Write;
use std::process::{Command, Stdio};

use aca_core::{t, tr};

/// Some terminals drop an OSC 52 that's too long; keep OSC 52 and tmux payloads bounded at 64 KiB.
const OSC52_MAX: usize = 64 * 1024;
/// Native local clipboard tools do not have OSC 52 terminal escape-sequence limits.
const LOCAL_MAX: usize = 512 * 1024;

/// Returns "how it was copied", for the bottom bar hint.
pub fn copy(text: &str) -> Result<&'static str, String> {
    let remote = std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
    if let Some(res) = crate::host::copy_via_host(cut(text, OSC52_MAX), remote) {
        return res;
    }
    if remote {
        return osc52(text);
    }
    match copy_native(text) {
        Ok(tool) => Ok(tool),
        Err(local_err) => osc52(text).map_err(|osc_err| format!("{local_err}; OSC 52: {osc_err}")),
    }
}

/// Copies directly into the local desktop clipboard (`pbcopy` on macOS; `wl-copy` / `xclip` / `xsel` on Linux).
pub(crate) fn copy_native(text: &str) -> Result<&'static str, String> {
    let text = cut(text, LOCAL_MAX);
    let candidates = local_candidates();
    if candidates.is_empty() {
        return Err(t!("未检测到本地图形剪贴板环境", "no local graphical clipboard environment detected").into());
    }
    try_candidates(&candidates, text, |bin, args, body| pipe(Command::new(bin).args(args), body)).map_err(|errs| errs.join("; "))
}

fn local_candidates() -> Vec<(&'static str, &'static [&'static str])> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    local_candidates_for(cfg!(target_os = "macos"), wayland, x11)
}

fn local_candidates_for(macos: bool, wayland: bool, x11: bool) -> Vec<(&'static str, &'static [&'static str])> {
    if macos {
        return vec![("pbcopy", &[])];
    }
    let mut out: Vec<(&'static str, &'static [&'static str])> = Vec::new();
    if wayland {
        out.push(("wl-copy", &[]));
    }
    if x11 {
        out.push(("xclip", &["-selection", "clipboard"]));
        out.push(("xsel", &["--clipboard", "--input"]));
    }
    out
}

fn try_candidates(
    candidates: &[(&'static str, &[&str])],
    text: &str,
    mut run: impl FnMut(&str, &[&str], &str) -> Result<(), String>,
) -> Result<&'static str, Vec<String>> {
    let mut errors = Vec::new();
    for &(bin, args) in candidates {
        match run(bin, args, text) {
            Ok(()) => return Ok(bin),
            Err(e) => errors.push(format!("{bin}: {e}")),
        }
    }
    Err(errors)
}

fn osc52(text: &str) -> Result<&'static str, String> {
    let text = cut(text, OSC52_MAX);
    let mut out = std::io::stdout().lock();
    write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes())).and_then(|_| out.flush()).map_err(|e| e.to_string())?;
    Ok("OSC 52")
}

/// Truncate by bytes, but never in the middle of a character
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn pipe(cmd: &mut Command, text: &str) -> Result<(), String> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    // Close stdin immediately after writing so backgrounding clipboard daemons (wl-copy / xclip) see EOF before wait().
    child.stdin.take().unwrap().write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    let st = child.wait().map_err(|e| e.to_string())?;
    st.success().then_some(()).ok_or_else(|| tr!("退出码 {st}", "{st}"))
}

pub(crate) fn base64(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("中文".as_bytes()), "5Lit5paH");
    }

    #[test]
    fn cut_keeps_whole_chars_and_local_limit_exceeds_osc52() {
        assert_eq!(cut("中文", 4), "中");
        assert_eq!(cut("abc", 10), "abc");
        const { assert!(LOCAL_MAX > OSC52_MAX) };
        let large = "a".repeat(OSC52_MAX + 128);
        assert_eq!(cut(&large, OSC52_MAX).len(), OSC52_MAX);
        assert_eq!(cut(&large, LOCAL_MAX).len(), OSC52_MAX + 128);
    }

    #[test]
    fn local_candidates_follow_platform_and_display_env() {
        let mac = local_candidates_for(true, true, true);
        assert_eq!(mac.iter().map(|(b, _)| *b).collect::<Vec<_>>(), ["pbcopy"]);

        let both = local_candidates_for(false, true, true);
        assert_eq!(both.iter().map(|(b, _)| *b).collect::<Vec<_>>(), ["wl-copy", "xclip", "xsel"]);
        assert_eq!(both[1].1, &["-selection", "clipboard"]);
        assert_eq!(both[2].1, &["--clipboard", "--input"]);

        let wayland_only = local_candidates_for(false, true, false);
        assert_eq!(wayland_only.iter().map(|(b, _)| *b).collect::<Vec<_>>(), ["wl-copy"]);

        let x11_only = local_candidates_for(false, false, true);
        assert_eq!(x11_only.iter().map(|(b, _)| *b).collect::<Vec<_>>(), ["xclip", "xsel"]);

        assert!(local_candidates_for(false, false, false).is_empty());
    }

    #[test]
    fn candidate_fallback_picks_first_working_tool_and_reports_errors() {
        let candidates = local_candidates_for(false, true, true);
        let mut tried = Vec::new();
        let used = try_candidates(&candidates, "hello", |bin, args, body| {
            tried.push((bin.to_string(), args.join(" "), body.to_string()));
            if bin == "xclip" { Ok(()) } else { Err("not found".into()) }
        })
        .unwrap();
        assert_eq!(used, "xclip");
        assert_eq!(tried, [("wl-copy".into(), String::new(), "hello".into()), ("xclip".into(), "-selection clipboard".into(), "hello".into())]);

        let errs = try_candidates(&candidates, "hello", |_, _, _| Err("missing".into())).unwrap_err();
        assert_eq!(errs, ["wl-copy: missing", "xclip: missing", "xsel: missing"]);
    }

    #[test]
    fn pipe_delivers_utf8_stdin_and_closes_before_wait() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aca-clip-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sink = dir.join("captured.txt");
        let ok_bin = dir.join("fake-copy");
        std::fs::write(&ok_bin, format!("#!/bin/sh\ncat > '{}'\n", sink.display())).unwrap();
        std::fs::set_permissions(&ok_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

        pipe(&mut Command::new(&ok_bin), "完整中文內容\n第二行").unwrap();
        assert_eq!(std::fs::read_to_string(&sink).unwrap(), "完整中文內容\n第二行");

        let bad_bin = dir.join("fail-copy");
        std::fs::write(&bad_bin, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&bad_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(pipe(&mut Command::new(&bad_bin), "x").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
