//! omp (can1357/oh-my-pi), a fork of pi with its own config directory, extension events and screen. Hooks are passed at
//! startup with `-e <extension>`: the extension is the `omp_ext.ts` next to this file, written into `state/hooks/`, which
//! turns omp's events into hook-protocol shape and reports them to `aca hook omp`. Like pi, the conversation id is fixed at
//! registration (`--session-id`).
//!
//! Tested on 19.5.0:
//! - `--session-id <id>` (a lowercase UUID): resumes it if it exists, else starts a new one with this id. One recorded under
//!   another directory is resumed there (omp moves to that directory). `--fork <id> --session-id <new id>` forks into a new
//!   one
//! - It reports its own state over OSC 7501 (working / blocked with kind permission or question / done / error), so it runs
//!   behind aca's relay like Claude and Codex: the approval dialog and its `ask` tool are known from there, without the
//!   extension subscribing to tool events (any such handler stops it from launching subagents early)
//! - Approval dialogs only appear outside the default `tools.approvalMode = yolo`: Enter takes the highlighted "Approve"
//!   (ignored for the first half second), Esc denies
//! - On upstream errors it retries itself, with an `agent_end` per attempt carrying `willContinue`; the one without it is the
//!   real end. One Esc interrupts; pressed before any reply it puts the prompt back into the input box instead
//! - It names the conversation itself (`<icon> <CODE>: <title>`) once the first reply starts; no event says so, so every
//!   report carries the current name. The pane title is `π > <name>` (`π <spinner> …` while running, `π ! …` while it asks
//!   you), with the directory's name when there's no name yet
//! - Config directory `~/.omp/agent`, moved by `PI_CODING_AGENT_DIR` (default profile only; `--profile` ignores it).
//!   Conversations are in `sessions/<directory>/<time>_<id>.jsonl`, message lines shaped as in pi
//! - MCP servers can't be added per start by flag or variable, but a directory passed with `-e` is read as an extension
//!   package, its `.mcp.json` included: aca's plugin servers go in one such directory
//! - The process name is `omp` for its own binary on Linux; on macOS a binary installed by version (Tern's
//!   `omp/versions/19.5.0`) is named after the version, like Claude's, and told apart by the program it was started as
//!   ([`crate::proc::agent_of`])

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use super::{Agent, Compact, How, Live, pi, tail};
use crate::config::Tool;
use crate::key::Key;
use crate::paths::{self, Res};
use crate::runtime::Run;
use crate::screen::Seen;
use crate::store::Session;

pub struct Omp;

const EXTENSION: &str = include_str!("omp_ext.ts");

/// The entry point of the directory holding aca's MCP servers: nothing to do, the directory is there for its `.mcp.json`
const PACKAGE_ENTRY: &str =
    "// aca's MCP servers for this omp start are in the .mcp.json next to this file.\nexport default function () {}\n";

fn plan(tool: &Tool, s: &Session, how: &How, ext: &str, mcp: Option<&str>) -> Vec<String> {
    let mut argv = super::base(tool, "omp");
    let mut a = |xs: &[&str]| argv.extend(xs.iter().map(|x| x.to_string()));
    match how {
        How::Fresh if s.conv.is_empty() => {}
        How::Fresh => a(&["--session-id", &s.conv]),
        How::Resume(conv) => a(&["--session-id", conv]),
        How::Fork(from) => {
            a(&["--fork", from]);
            if !s.conv.is_empty() {
                a(&["--session-id", &s.conv]);
            }
        }
    }
    a(&["-e", ext]);
    if let Some(dir) = mcp {
        a(&["-e", dir]);
    }
    argv.extend(tool.bindings.skill_dirs.iter().map(|dir| format!("--skill={dir}")));
    argv.extend(super::extra(tool, s));
    argv
}

/// The `.mcp.json` of the directory passed for plugin MCP servers: omp reads it as an extension package's
pub fn omp_mcp_config(aca: &str, mcp: &[(String, Vec<String>)]) -> String {
    let servers: serde_json::Map<String, serde_json::Value> =
        mcp.iter().map(|(name, args)| (name.clone(), serde_json::json!({ "type": "stdio", "command": aca, "args": args }))).collect();
    serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": servers })).unwrap()
}

/// `state/hooks/omp-mcp-<hash>/`, named by its content, holding the servers and an empty entry point. None when no plugin
/// gives this tool a server
fn mcp_dir(aca: &str, mcp: &[(String, Vec<String>)]) -> Res<Option<PathBuf>> {
    if mcp.is_empty() {
        return Ok(None);
    }
    let text = omp_mcp_config(aca, mcp);
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    let dir = format!("omp-mcp-{:016x}", h.finish());
    super::hook_file(&format!("{dir}/index.ts"), PACKAGE_ENTRY)?;
    let file = super::hook_file(&format!("{dir}/.mcp.json"), &text)?;
    Ok(file.parent().map(Path::to_path_buf))
}

/// A whole lowercase UUID: what `--session-id` takes. `--resume` also takes a prefix or a path, which can't be used as the id
fn uuid(v: &str) -> bool {
    let parts: Vec<&str> = v.split('-').collect();
    parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
        && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// Not carried over when adopting: the flags saying which conversation to resume, and the extensions aca passed in (rebuilt
/// on start)
fn not_carried(rest: &[String]) -> usize {
    match rest[0].as_str() {
        "-c" | "--continue" => 1,
        "-e" | "--extension" | "--hook" if rest.get(1).is_some_and(|v| ours(v)) => 2,
        "-r" | "--resume" | "--session" | "--restore" => super::optional(rest, &["-r", "--resume", "--session", "--restore"]),
        _ => super::valued(rest, &["--session-id", "--fork"]),
    }
}

/// aca's extension and MCP directory, as passed with `-e`
fn ours(path: &str) -> bool {
    path.ends_with("/hooks/omp.ts") || (path.contains("/hooks/") && path.rsplit('/').next().is_some_and(|d| d.starts_with("omp-mcp-")))
}

/// The name in the pane title: `π > 🧪 FLAKY: fix tests`, `π ⠸ …` while running, `π ! …` while asking, `π: …` with the state
/// turned off, perhaps after a prefix of your own. Before it has a name the directory's name stands there: not a title
fn pane_title(title: &str, dir: &str) -> Option<String> {
    let t = title.trim();
    let at = if t.starts_with("π") { 0 } else { t.find(" π")? + 1 };
    let rest = &t[at + "π".len()..];
    let label = match rest.strip_prefix(':') {
        Some(r) => r,
        None => rest.strip_prefix(' ')?.split_once(' ').map(|(_, l)| l)?,
    }
    .trim();
    let dir_name = Path::new(dir.trim_end_matches('/')).file_name().map(|n| n.to_string_lossy().into_owned());
    (!label.is_empty() && dir_name.as_deref() != Some(label)).then(|| label.to_string())
}

/// The working row above the input box starts with the Esc mark (`⎋ Working…`, or what the current tool call is for);
/// retrying and compacting say `(⎋ to cancel)`. Its status bar and input box sit below it
fn busy(lines: &[String]) -> bool {
    lines.iter().rev().filter(|l| !l.trim().is_empty()).take(12).any(|l| {
        let t = l.trim();
        t.starts_with("⎋ ") || t.contains("(⎋ to cancel)")
    })
}

impl Agent for Omp {
    fn name(&self) -> &str {
        "omp"
    }

    fn home_var(&self) -> Option<&str> {
        Some("PI_CODING_AGENT_DIR")
    }

    fn default_home(&self) -> Option<&str> {
        Some("~/.omp/agent")
    }

    fn conv_files(&self, home: &Path, conv: &str) -> Vec<PathBuf> {
        pi::record_of(home, conv)
    }

    fn new_conv(&self) -> String {
        paths::uuid4()
    }

    fn can_fork(&self) -> bool {
        true
    }

    fn argv(&self, tool: &Tool, s: &Session, how: &How, aca: &str) -> Res<Vec<String>> {
        let ext = super::hook_file("omp.ts", EXTENSION)?;
        let mcp = mcp_dir(aca, &tool.bindings.mcp)?;
        Ok(plan(tool, s, how, &ext.to_string_lossy(), mcp.as_deref().map(|d| d.to_str().unwrap_or_default())))
    }

    /// Resume if the conversation record exists; a fork never talked to forks again from the original; otherwise start with the
    /// registered id
    fn resume(&self, conv: &str, r: &Run) -> How {
        let known = !conv.is_empty() && Path::new(&r.transcript).is_file();
        match (known, r.fork_from.is_empty()) {
            (true, _) => How::Resume(conv.to_string()),
            (false, false) => How::Fork(r.fork_from.clone()),
            (false, true) => How::Fresh,
        }
    }

    /// The name the extension reports; if none (adopted, not restarted yet), the pane title
    fn title(&self, r: &Run, pane: &str) -> Option<String> {
        (!r.hook_title.is_empty()).then(|| r.hook_title.clone()).or_else(|| pane_title(pane, &r.cwd))
    }

    fn live(&self, _pid: u32, _home: Option<&str>, argv: &[String], ours: &dyn Fn(&str) -> bool) -> Live {
        let argv = super::skill_options(argv);
        let value = |flags: &[&str]| {
            let at = argv.iter().position(|a| flags.contains(&a.as_str()))?;
            argv.get(at + 1).filter(|v| uuid(v)).cloned()
        };
        let conv = value(&["--session-id"]).or_else(|| value(&["-r", "--resume", "--session", "--restore"])).unwrap_or_default();
        Live { conv, args: super::carry_skills(argv, ours, not_carried), ..Default::default() }
    }

    fn last_reply(&self, r: &Run) -> Option<String> {
        pi::last_reply(&tail(&r.transcript, 1024 * 1024)?)
    }

    /// Enter takes "Approve", highlighted when the dialog opens; Esc denies
    fn permission_keys(&self) -> Option<(Key, Key)> {
        Some((Key::Enter, Key::Escape))
    }

    /// `/compact [focus]`
    fn compact(&self) -> Option<Compact> {
        Some(Compact { command: "/compact", hint: true })
    }

    fn compacting(&self, lines: &[String]) -> bool {
        super::near_bottom(lines, "Compacting context…")
    }

    /// One Esc stops it; the extension reports `Interrupt`
    fn interrupt_keys(&self) -> Option<&'static [Key]> {
        Some(&[Key::Escape])
    }

    fn reports_interrupt(&self) -> bool {
        true
    }

    /// The extension leaves tool events alone; the approval dialog and the `ask` tool show in its status report
    fn asks_in_status(&self) -> bool {
        true
    }

    /// `omp -- <message>`: everything after `--` is the first message
    fn opening(&self, text: &str) -> Option<Vec<String>> {
        super::opening_after_dashes(text)
    }

    /// While running there's the working row. Its dialogs come through the relay, not the screen
    fn screen(&self, lines: &[String]) -> Seen {
        if busy(lines) { Seen::Running(0) } else { Seen::Unsure }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(String::from).collect()
    }

    fn sess(conv: &str) -> Session {
        Session { conv: conv.into(), args: vec!["--model".into(), "fake-1".into()], ..Default::default() }
    }

    #[test]
    fn it_names_the_conversation_up_front_and_forks_into_a_new_one() {
        let t = Tool { args: vec!["--thinking".into(), "high".into()], ..Default::default() };
        let run = |s: &Session, how: How| plan(&t, s, &how, "/st/hooks/omp.ts", None).join(" ");
        assert_eq!(run(&sess("c-1"), How::Fresh), "omp --session-id c-1 -e /st/hooks/omp.ts --thinking high --model fake-1");
        assert_eq!(run(&sess(""), How::Fresh), "omp -e /st/hooks/omp.ts --thinking high --model fake-1");
        assert_eq!(run(&sess("c-1"), How::Resume("c-9".into())), "omp --session-id c-9 -e /st/hooks/omp.ts --thinking high --model fake-1");
        assert_eq!(
            run(&sess("c-2"), How::Fork("c-1".into())),
            "omp --fork c-1 --session-id c-2 -e /st/hooks/omp.ts --thinking high --model fake-1"
        );
        // Plugin MCP servers come in a second extension directory
        assert_eq!(
            plan(&t, &sess("c"), &How::Fresh, "/st/hooks/omp.ts", Some("/st/hooks/omp-mcp-1")).join(" "),
            "omp --session-id c -e /st/hooks/omp.ts -e /st/hooks/omp-mcp-1 --thinking high --model fake-1"
        );
        let wrapped = Tool { cmd: vec!["/w/omp.sh".into()], ..Default::default() };
        assert_eq!(plan(&wrapped, &sess("c"), &How::Fresh, "/e", None)[..3], ["/w/omp.sh", "--session-id", "c"]);
    }

    #[test]
    fn plugin_servers_are_an_extension_package_mcp_file() {
        let mcp = vec![("aca".to_string(), vec!["plugin".to_string(), "tools".to_string()])];
        let v: serde_json::Value = serde_json::from_str(&omp_mcp_config("/bin/aca", &mcp)).unwrap();
        assert_eq!(
            v,
            serde_json::json!({ "mcpServers": { "aca": { "type": "stdio", "command": "/bin/aca", "args": ["plugin", "tools"] } } })
        );
    }

    #[test]
    fn the_pane_title_gives_the_name_but_not_the_directory() {
        assert_eq!(pane_title("π > 🧪 FLAKY: Fix flaky tests", "/w/api").as_deref(), Some("🧪 FLAKY: Fix flaky tests"));
        assert_eq!(pane_title("π ⠸ fix login", "/w/api").as_deref(), Some("fix login"));
        assert_eq!(pane_title("π ! fix login", "/w/api").as_deref(), Some("fix login"));
        assert_eq!(pane_title("π: fix login", "/w/api").as_deref(), Some("fix login"));
        assert_eq!(pane_title("work π > fix login", "/w/api").as_deref(), Some("fix login"));
        // No name yet: the directory's
        assert_eq!(pane_title("π > api", "/w/api/"), None);
        assert_eq!(pane_title("π >", "/w/api"), None);
        assert_eq!(pane_title("my-host", "/w/api"), None);
        let named = Run { hook_title: "它报的".into(), ..Default::default() };
        assert_eq!(Omp.title(&named, "π > x").as_deref(), Some("它报的"));
        assert_eq!(Omp.title(&Run { cwd: "/w/api".into(), ..Default::default() }, "π > x").as_deref(), Some("x"));
    }

    #[test]
    fn the_working_row_is_what_says_running() {
        let busy = "  hello there\n\n  ⎋ Working…\n╭──────────╮\n│ >        │\n╰──────────╯\n ⠸ 3s   gpt-6\n";
        assert_eq!(Omp.screen(&lines(busy)), Seen::Running(0));
        let tool = "  hello\n\n  ⎋ Reading the config  12 tok/s\n╭───╮\n│ > │\n╰───╯\n";
        assert_eq!(Omp.screen(&lines(tool)), Seen::Running(0));
        let retry = "  Retrying (1/3) in 2s… (⎋ to cancel)\n╭───╮\n│ > │\n╰───╯\n";
        assert_eq!(Omp.screen(&lines(retry)), Seen::Running(0));
        let idle = "  done, the tests pass\n╭──────────╮\n│ >        │\n╰──────────╯\n π   gpt-6\n";
        assert_eq!(Omp.screen(&lines(idle)), Seen::Unsure);
        assert!(Omp.compacting(&lines("  Compacting context… (⎋ to cancel)\n╭───╮\n")));
    }

    #[test]
    fn adopting_takes_the_conversation_and_carries_the_other_flags() {
        let id = "0b5a7a1e-1c2d-4e5f-8a9b-0c1d2e3f4a5b";
        let argv: Vec<String> =
            ["omp", "-e", "/st/hooks/omp.ts", "-e", "/st/hooks/omp-mcp-12ab", "--session-id", id, "--model", "fake-1", "-e", "./mine.ts"]
                .map(String::from)
                .to_vec();
        let l = Omp.live(1, None, &argv, &|_| false);
        assert_eq!(l.conv, id);
        assert_eq!(l.args.unwrap(), ["--model", "fake-1", "-e", "./mine.ts"]);
        // A resumed id prefix isn't the id; the picker takes no value
        let prefix = Omp.live(1, None, &["omp".into(), "--resume".into(), "0b5a".into()], &|_| false);
        assert_eq!((prefix.conv.as_str(), prefix.args.unwrap()), ("", vec![]));
        assert_eq!(
            Omp.live(1, None, &["omp".into(), "-r".into(), "--model".into(), "m".into()], &|_| false).args.unwrap(),
            ["--model", "m"]
        );
        assert_eq!(Omp.live(1, None, &["omp".into(), "-c".into()], &|_| false).args.unwrap(), Vec::<String>::new());
    }

    #[test]
    fn it_resumes_when_the_transcript_is_there_and_refork_when_a_fork_never_spoke() {
        let d = std::env::temp_dir().join(format!("aca-omp-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let t = d.join("2026-12-11T14-23-00-213Z_c1.jsonl");
        std::fs::write(&t, "{}\n").unwrap();
        let r = Run { transcript: t.to_string_lossy().into(), ..Default::default() };
        assert_eq!(Omp.resume("c1", &r), How::Resume("c1".into()));
        assert_eq!(Omp.resume("c1", &Run::default()), How::Fresh);
        assert_eq!(Omp.resume("", &Run { fork_from: "c0".into(), ..Default::default() }), How::Fork("c0".into()));
        let _ = std::fs::remove_dir_all(&d);
    }
}
