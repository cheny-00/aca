//! The Rex backend end to end, on a Rex server this test starts for itself (its own socket, state and config; never the
//! default one). Rex starts the runner as its terminal child. Stop releases the block, start creates a new one,
//! and an in-place account change keeps the same runner. No real agent account is used.
//!
//! Opt-in: runs only with `ACA_TEST_REX=1` and a `rex` program (`$REX_BIN`, PATH, or the Mac app's); skipped otherwise.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

fn rex_bin() -> Option<PathBuf> {
    let given = std::env::var_os("REX_BIN").map(PathBuf::from);
    let on_path = || {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path).map(|d| d.join("rex")).find(|f| f.is_file())
    };
    let app = || {
        let home = std::env::var_os("HOME")?;
        let p = PathBuf::from(home)
            .join("Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex");
        p.is_file().then_some(p)
    };
    given.filter(|p| p.is_file()).or_else(on_path).or_else(app)
}

/// Nothing of the outer session's: not its aca, its tmux, its Claude, nor its Rex terminal
fn scrub(c: &mut Command) -> &mut Command {
    for (k, _) in std::env::vars() {
        if k.starts_with("CLAUDE") || k.starts_with("ACA_") || k.starts_with("REX_") || k.starts_with("TMUX") || k == "OSC7577_TOKEN" {
            c.env_remove(k);
        }
    }
    c.env("ACA_LANG", "en")
}

struct Lab {
    home: PathBuf,
    rex: PathBuf,
    server: Child,
}

impl Lab {
    /// `name`: this test's own, so tests running at once don't share a lab
    fn new(name: &str) -> Option<Lab> {
        if std::env::var("ACA_TEST_REX").ok().as_deref() != Some("1") {
            eprintln!("ACA_TEST_REX isn't 1: skipped");
            return None;
        }
        let Some(rex) = rex_bin() else {
            eprintln!("no rex: skipped");
            return None;
        };
        // Short: a unix socket path has to fit in about 100 bytes
        let home = std::env::temp_dir().join(format!("aca-rex-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("config")).unwrap();
        std::fs::create_dir_all(home.join("proj")).unwrap();
        std::fs::write(home.join("agent.sh"), "#!/bin/sh\necho fake agent up\nexec sleep 600\n").unwrap();
        let cfg = format!(
            "[tools.fake]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n\n[backend]\nkind = \"rex\"\n",
            home.join("agent.sh").display()
        );
        std::fs::write(home.join("config/config.toml"), cfg).unwrap();
        // Trust this build's runner to come back after a restart, as the rex-aca config does for an installed aca
        let rule = format!(
            "rex.set(\"resume.trust.acatest\", {{ command = {{ \"{}\", \"rex-run\", rex.match.id }}, env = {{ ACA_HOME = \"keep\", ACA_BACKEND = \"keep\" }} }})\n",
            env!("CARGO_BIN_EXE_aca")
        );
        std::fs::write(home.join("init.lua"), rule).unwrap();
        let mut c = Command::new(&rex);
        scrub(&mut c).env("TMUX_TMPDIR", &home).env("ACA_HOME", &home).arg("--autostart=false").args(["server", "run", "--listen"]);
        c.arg(home.join("rex.sock")).arg("--state-dir").arg(home.join("state")).arg("--config").arg(home.join("init.lua"));
        let server = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let lab = Lab { home, rex, server };
        let t = Instant::now();
        while !lab.rex(&["ls"]).status.success() {
            assert!(t.elapsed() < Duration::from_secs(15), "the test's Rex server didn't come up");
            std::thread::sleep(Duration::from_millis(200));
        }
        Some(lab)
    }

    fn tmux_socket(&self) -> &str {
        self.home.file_name().unwrap().to_str().unwrap()
    }

    fn socket(&self) -> PathBuf {
        self.home.join("rex.sock")
    }

    /// `rex` against this test's server only
    fn rex(&self, args: &[&str]) -> std::process::Output {
        let mut c = Command::new(&self.rex);
        scrub(&mut c).arg("-S").arg(self.socket()).arg("--autostart=false").args(args).output().unwrap()
    }

    fn rex_json(&self, args: &[&str]) -> Value {
        let o = self.rex(args);
        assert!(o.status.success(), "rex {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).unwrap()
    }

    /// aca with this test's home, talking to this test's Rex server
    fn aca(&self, args: &[&str]) -> String {
        let o = self.aca_with(&[], args);
        assert!(o.status.success(), "aca {args:?}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// The same, with these variables too, whatever it ends with
    fn aca_with(&self, env: &[(&str, &str)], args: &[&str]) -> std::process::Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_aca"));
        scrub(&mut c)
            .env("TMUX_TMPDIR", &self.home)
            .env("ACA_TMUX_SOCKET", self.tmux_socket())
            .env("ACA_HOME", &self.home)
            .env("REX_SERVER", self.socket())
            .envs(env.iter().copied())
            .args(args)
            .output()
            .unwrap()
    }

    /// Every session, window and block on this test's server, by id
    fn ids(&self) -> Vec<String> {
        const ALL: &str = r#"
rex.call("session.attach_all", { event_scope = "session" })
local out = {}
for _, s in ipairs((rex.call("session.list") or {}).sessions or {}) do
  out[#out + 1] = s.session_id
  for _, w in ipairs((rex.call("session.view", { session_id = s.session_id }) or {}).windows or {}) do
    out[#out + 1] = w.window_id
    for _, l in ipairs(w.layers or {}) do
      for _, b in ipairs(l.blocks or {}) do out[#out + 1] = b.block_id end
    end
  end
end
table.sort(out)
return out
"#;
        let v = self.rex_json(&["do", "-e", ALL, "--json"]);
        v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
    }

    fn run_state(&self, id: &str) -> Value {
        let text = std::fs::read_to_string(self.home.join("state/run").join(format!("{id}.json"))).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = self.rex(&["server", "stop"]);
        let t = Instant::now();
        while self.server.try_wait().ok().flatten().is_none() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.server.kill();
        let _ = self.server.wait();
        // The mixed routing test can leave a private tmux server if it fails.
        let _ = scrub(&mut Command::new("tmux")).env("TMUX_TMPDIR", &self.home).args(["-L", self.tmux_socket(), "kill-server"]).output();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn alive(pid: u64) -> bool {
    unsafe { libc_kill(pid as i32, 0) == 0 }
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(15), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_session_runs_in_a_rex_tab_reports_how_to_come_back_and_goes_with_rm() {
    let Some(lab) = Lab::new("a") else { return };
    let proj = lab.home.join("proj");
    let id = lab.aca(&["new", "fake", proj.to_str().unwrap(), "-t", "rexy"]);
    assert_eq!(id.len(), 8, "{id}");

    // Where it runs: the block, and the runner in it, alive
    let b = lab.run_state(&id)["backend"].clone();
    assert_eq!(b["kind"], "rex", "{b}");
    let block = b["pane"].as_str().unwrap().to_string();
    assert!(block.starts_with("block:"), "{b}");
    let runner = b["runner_pid"].as_u64().unwrap();
    assert!(alive(runner));
    // What runs in the tab talks to this server, not the default one: Rex doesn't put REX_SERVER in the terminals of a server
    // with its own --listen, so the runner has the one aca new was given
    let ps = Command::new("ps").args(["eww", "-o", "command=", "-p", &runner.to_string()]).output().unwrap();
    let env = String::from_utf8_lossy(&ps.stdout);
    let want = format!("REX_SERVER={}", lab.socket().display());
    assert!(env.split_whitespace().any(|w| w == want), "{want} not in: {env}");

    // No intermediate interactive shell, input injection, or prompt probe.
    let p = lab.rex_json(&["block", "call", "-b", &block, "process"]);
    assert_eq!(p["foreground"]["pid"].as_u64(), Some(runner), "{p}");
    assert_eq!(p["child"]["pid"].as_u64(), Some(runner), "{p}");
    let exe = Path::new(env!("CARGO_BIN_EXE_aca")).to_str().unwrap().to_string();
    wait_for("the resume record", || {
        let r = lab.rex_json(&["block", "call", "-b", &block, "program_resume_records"]);
        r["records"].as_array().is_some_and(|rs| {
            rs.len() == 1
                && rs[0]["trusted"] == true
                && rs[0]["chosen"] == true
                && rs[0]["command"] == serde_json::json!([exe, "rex-run", id])
        })
    });

    // The list has it running, in that block
    let rows: Value = serde_json::from_str(&lab.aca(&["ls", "--json"])).unwrap();
    let row = rows.as_array().unwrap().iter().find(|r| r["id"] == id.as_str()).cloned().unwrap();
    assert_eq!(row["pane"], block.as_str(), "{row}");
    assert!(!matches!(row["state"].as_str(), Some("stopped" | "exited")), "{row}");

    // Stop releases the terminal. Starting again creates a new direct child.
    lab.aca(&["stop", &id]);
    wait_for("the runner and block to exit", || !alive(runner) && !lab.ids().contains(&block));
    lab.aca(&["start", &id]);
    let again = lab.run_state(&id)["backend"].clone();
    assert_ne!(again["pane"], block.as_str(), "{again}");
    let block = block_of(&lab, &id);
    let runner = again["runner_pid"].as_u64().unwrap();
    assert!(alive(runner));
    let p = lab.rex_json(&["block", "call", "-b", &block, "process"]);
    assert_eq!(p["foreground"]["pid"].as_u64(), Some(runner), "{p}");

    // rm: the runner and its tab are gone, and so is its state
    lab.aca(&["rm", &id]);
    wait_for("the runner to exit", || !alive(runner));
    let blocks = lab.rex(&["block", "call", "-b", &block, "process"]);
    assert!(!blocks.status.success(), "the block is still there");
    assert_eq!(lab.run_state(&id), Value::Null);
}

#[test]
fn a_terminal_that_isnt_on_the_server_opens_nothing() {
    let Some(lab) = Lab::new("b") else { return };
    let proj = lab.home.join("proj");
    // A session with a tab there, so a session labeled aca or any other is there to fall back to if aca still did
    lab.rex_json(&["new", "aca", "--json", "-c", proj.to_str().unwrap()]);
    let before = lab.ids();
    assert!(before.iter().any(|i| i.starts_with("block:")), "{before:?}");

    let o = lab.aca_with(&[("REX_BLOCK", "block:00000000-0000-0000-0000-000000000000")], &["new", "fake", proj.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "aca new succeeded: {}", String::from_utf8_lossy(&o.stdout));
    assert!(err.contains("isn't on this Rex server"), "{err}");

    // Nothing new on the server, nothing left in aca
    assert_eq!(lab.ids(), before);
    assert_eq!(lab.aca(&["ls", "--json"]), "[]");
}

/// The tab a Rex session shows
fn active(lab: &Lab, session: &str) -> String {
    lab.rex_json(&["api", "call", "-s", session, "session.view"])["active_window_id"].as_str().unwrap_or_default().to_string()
}

#[test]
fn sessions_in_two_rex_sessions_are_listed_where_they_are_and_gone_to_there() {
    let Some(lab) = Lab::new("c") else { return };
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();
    // A fake agent that reports itself waiting for a permission (program status protocol), as Claude does
    let asks = lab.home.join("ask.sh");
    std::fs::write(&asks, "#!/bin/sh\nprintf '\\033]7501;state=blocked:kind=permission:msg=YXBwcm92ZQ==\\033\\\\'\nexec sleep 600\n")
        .unwrap();
    let cfg = lab.home.join("config/config.toml");
    let more = format!("\n[tools.asks]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", asks.display());
    std::fs::write(&cfg, std::fs::read_to_string(&cfg).unwrap() + &more).unwrap();

    // Two Rex sessions, a terminal in each
    let one = lab.rex_json(&["new", "one", "--json", "-c", dir]);
    let two = lab.rex_json(&["new", "two", "--json", "-c", dir]);
    let (s1, s2) = (one["session_id"].as_str().unwrap(), two["session_id"].as_str().unwrap());
    let t1 = one["initial_windows"][0]["block_ids"][0].as_str().unwrap();
    let t2 = two["initial_windows"][0]["block_ids"][0].as_str().unwrap();
    let (w1, w2) = (active(&lab, s1), active(&lab, s2));

    // Opened from the command line, each in its terminal's Rex session: neither tab is brought up
    let new_in = |t: &str, tool: &str| {
        let o = lab.aca_with(&[("REX_BLOCK", t)], &["new", tool, dir]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let a = new_in(t1, "fake");
    let b = new_in(t2, "fake");
    assert_eq!((active(&lab, s1), active(&lab, s2)), (w1.clone(), w2.clone()));
    // The server it's on is recorded for the runner to put back
    assert_eq!(lab.run_state(&a)["backend"]["server"], lab.socket().to_str().unwrap(), "{}", lab.run_state(&a));

    // ls --json says where each runs: the Rex session, the tab, the block
    let rows: Value = serde_json::from_str(&lab.aca(&["ls", "--json", "--attention"])).unwrap();
    let row = |id: &str| rows.as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap();
    let (ra, rb) = (row(&a), row(&b));
    assert_eq!((ra["backend"].as_str(), ra["session"].as_str(), rb["session"].as_str()), (Some("rex"), Some(s1), Some(s2)), "{ra} {rb}");
    let view = lab.rex_json(&["api", "call", "-s", s1, "session.view"]);
    let tab_of_a = view["windows"].as_array().unwrap().iter().find(|w| w["window_id"] == ra["window"]).cloned().unwrap();
    assert!(tab_of_a.to_string().contains(ra["pane"].as_str().unwrap()), "{tab_of_a} {ra}");
    assert_eq!((ra["attention"].as_str(), ra["last"].as_str()), (Some("idle"), Some("")), "{ra}");

    // attach --json from the terminal in two: a's tab becomes the one Rex session one shows, nothing else moves; it says where
    let o = lab.aca_with(&[("REX_BLOCK", t2)], &["attach", &a, "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let at: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((at["session"].as_str(), at["window"].as_str()), (Some(s1), ra["window"].as_str()), "{at}");
    assert_eq!((active(&lab, s1), active(&lab, s2)), (ra["window"].as_str().unwrap().to_string(), w2.clone()));

    // Plain attach to b from the terminal in one: b's tab comes up in two, but with no Rex.app connected nothing can show it
    let o = lab.aca_with(&[("REX_BLOCK", t1)], &["attach", &b]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("no Rex.app is connected"), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(active(&lab, s2), rb["window"].as_str().unwrap());

    // Nothing waits: next says null and moves nothing
    let o = lab.aca_with(&[("REX_BLOCK", t2)], &["next", "--json"]);
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "null", "{}", String::from_utf8_lossy(&o.stderr));

    // One asks, in one: from two, next goes to it; from its own tab, it's skipped and nothing else waits
    let q = new_in(t1, "asks");
    wait_for("the ask", || {
        let rows: Value = serde_json::from_str(&lab.aca(&["ls", "--json"])).unwrap();
        rows.as_array().unwrap().iter().any(|r| r["id"] == q.as_str() && r["attention"] == "ask")
    });
    let rq = serde_json::from_str::<Value>(&lab.aca(&["ls", "--json"]))
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == q.as_str())
        .cloned()
        .unwrap();
    let o = lab.aca_with(&[("REX_BLOCK", t2)], &["next", "--json"]);
    let went: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((went["id"].as_str(), went["session"].as_str()), (Some(q.as_str()), Some(s1)), "{went}");
    assert_eq!(active(&lab, s1), rq["window"].as_str().unwrap());
    let o = lab.aca_with(&[("REX_BLOCK", rq["pane"].as_str().unwrap())], &["next", "--json"]);
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "null");
    // The overview's order: the one that asks first
    let rows: Value = serde_json::from_str(&lab.aca(&["ls", "--json", "--attention"])).unwrap();
    assert_eq!(rows[0]["id"], q.as_str(), "{rows}");
}

/// The Rex session holding this block: (its id, its label)
fn holder(lab: &Lab, block: &str) -> (String, String) {
    const WHERE: &str = r#"
rex.call("session.attach_all", { event_scope = "session" })
for _, s in ipairs((rex.call("session.list") or {}).sessions or {}) do
  for _, b in ipairs((rex.call("session.list_blocks", { session_id = s.session_id }) or {}).blocks or {}) do
    if b.block_id == rex.args.block then return { s.session_id, s.label } end
  end
end
return { "", "" }
"#;
    let v = lab.rex_json(&["do", "-e", WHERE, "--json", &format!("block={block}")]);
    (v[0].as_str().unwrap_or_default().to_string(), v[1].as_str().unwrap_or_default().to_string())
}

fn block_of(lab: &Lab, id: &str) -> String {
    lab.run_state(id)["backend"]["pane"].as_str().unwrap_or_default().to_string()
}

fn group_of(lab: &Lab, id: &str) -> String {
    let rows: Value = serde_json::from_str(&lab.aca(&["ls", "--json"])).unwrap();
    let row = rows.as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap_or(Value::Null);
    row["group"].as_str().unwrap_or_default().to_string()
}

/// A group's tabs are in a Rex session of their own, labeled with it; one asked from a terminal there with no group goes into
/// that group (a Rex session holding none gives none); a session moved to another group takes its tab there, still running;
/// renaming the group renames its Rex session
#[test]
fn a_groups_tabs_are_in_its_own_rex_session_and_follow_it() {
    let Some(lab) = Lab::new("g") else { return };
    let proj = lab.home.join("proj");
    let p = proj.to_str().unwrap();
    let a1 = lab.aca(&["new", "-g", "A", "fake", p, "-t", "a1"]);
    let a2 = lab.aca(&["new", "-g", "A", "fake", p, "-t", "a2"]);
    let b1 = lab.aca(&["new", "-g", "B", "fake", p, "-t", "b1"]);
    let (sa, la) = holder(&lab, &block_of(&lab, &a1));
    assert_eq!(la, "A");
    assert_eq!(holder(&lab, &block_of(&lab, &a2)), (sa.clone(), "A".into()));
    let (sb, lb) = holder(&lab, &block_of(&lab, &b1));
    assert_eq!(lb, "B");
    assert_ne!(sa, sb);

    // Asked from a1's terminal with no group: group A, in A's Rex session
    let o = lab.aca_with(&[("REX_BLOCK", &block_of(&lab, &a1))], &["new", "fake", p, "-t", "here"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let here = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert_eq!(group_of(&lab, &here), "A");
    assert_eq!(holder(&lab, &block_of(&lab, &here)).0, sa);
    // From a Rex session that holds no group: none, and no group is made
    let plain = lab.rex_json(&["new", "plain", "--json", "-c", p]);
    let plain_block = plain["initial_windows"][0]["block_ids"][0].as_str().unwrap().to_string();
    let o = lab.aca_with(&[("REX_BLOCK", &plain_block)], &["new", "fake", p, "-t", "loose"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let loose = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert_eq!(group_of(&lab, &loose), "");
    assert_eq!(holder(&lab, &block_of(&lab, &loose)).1, "plain");
    let groups: Value = serde_json::from_str(&lab.aca(&["group", "ls", "--json"])).unwrap();
    assert_eq!(groups.as_array().unwrap().len(), 2, "{groups}");

    // Moved to B: the same block, the same runner, now in B's Rex session
    let (block, runner) = (block_of(&lab, &a2), lab.run_state(&a2)["backend"]["runner_pid"].as_u64().unwrap());
    lab.aca(&["move", &a2, "B"]);
    assert_eq!(group_of(&lab, &a2), "B");
    assert_eq!(holder(&lab, &block).0, sb);
    assert_eq!(block_of(&lab, &a2), block);
    assert!(alive(runner));
    let ps = lab.rex_json(&["block", "call", "-b", &block, "process"]);
    assert_eq!(ps["foreground"]["pid"].as_u64(), Some(runner), "{ps}");

    // Renamed: its Rex session takes the name
    lab.aca(&["group", "rename", "B", "Bee"]);
    assert_eq!(holder(&lab, &block), (sb, "Bee".into()));
}

/// `aca restart --as`: the agent starts again on the other account in the same block, under the same runner, which reports
/// how to bring it back again; nothing is typed into the shell
#[test]
fn switching_accounts_keeps_the_block_and_its_runner() {
    let Some(lab) = Lab::new("r") else { return };
    let proj = lab.home.join("proj");
    let acct = lab.home.join("acct2");
    std::fs::create_dir_all(&acct).unwrap();
    // An agent that writes down which account directory it started with (macOS doesn't show a system program's environment)
    let seen = lab.home.join("seen");
    let script = lab.home.join("agent-env.sh");
    std::fs::write(&script, format!("#!/bin/sh\necho \"[$CLAUDE_CONFIG_DIR]\" >> '{}'\nexec sleep 600\n", seen.display())).unwrap();
    let cfg = lab.home.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    let tool = format!("[tools.fakeenv]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n\n", script.display());
    std::fs::write(&cfg, tool + &text).unwrap();
    let id = lab.aca(&["new", "fakeenv", proj.to_str().unwrap(), "-t", "rehome"]);
    let b = lab.run_state(&id)["backend"].clone();
    let (block, runner) = (b["pane"].as_str().unwrap().to_string(), b["runner_pid"].as_u64().unwrap());
    let records = || lab.rex_json(&["block", "call", "-b", &block, "program_resume_records"]);
    wait_for("the resume record", || records()["records"].as_array().is_some_and(|r| r.len() == 1));
    let reported = records()["records"][0]["reported_at"].clone();
    // The agent the runner runs: its child
    let agent = || {
        let o = Command::new("pgrep").args(["-P", &runner.to_string()]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).split_whitespace().next().and_then(|p| p.parse::<u64>().ok())
    };
    let first = agent().unwrap();

    std::thread::sleep(Duration::from_millis(1100));
    let said = lab.aca(&["restart", &id, "--as", &format!("fakeenv:{}", acct.display())]);
    assert!(said.contains("restarted in place"), "{said}");
    let now = lab.run_state(&id)["backend"].clone();
    assert_eq!((now["pane"].as_str(), now["runner_pid"].as_u64()), (Some(block.as_str()), Some(runner)), "{now}");
    wait_for("the new agent", || agent().is_some_and(|p| p != first));
    assert!(!alive(first));
    // The first agent had the tool's default (none), the second the new account's
    wait_for("the new agent to write", || std::fs::read_to_string(&seen).unwrap_or_default().lines().count() == 2);
    let lines = std::fs::read_to_string(&seen).unwrap();
    assert_eq!(lines.lines().collect::<Vec<_>>(), ["[]".to_string(), format!("[{}]", acct.display())], "{lines}");
    let p = lab.rex_json(&["block", "call", "-b", &block, "process"]);
    assert_eq!(p["foreground"]["pid"].as_u64(), Some(runner), "{p}");
    // Reported again by the same runner, with the same command (which starts the session as now registered)
    wait_for("the resume record reported again", || {
        let r = records();
        r["records"].as_array().is_some_and(|rs| rs.len() == 1 && rs[0]["reported_at"] != reported && rs[0]["owner"]["pid"].as_u64() == Some(runner))
    });
    let row: Value = serde_json::from_str(&lab.aca(&["show", &id, "--json"])).unwrap();
    assert_eq!(row["account"].as_str(), Some(acct.to_str().unwrap()), "{row}");
}

/// `aca rm` with several ids (Rex's 「删除会话」 (delete sessions) list): only their tabs close, a stopped one's too; the
/// others in the same Rex session stay, and the group's Rex session stays once no tab of aca's is left in it
#[test]
fn removing_several_closes_only_their_tabs_and_keeps_the_groups_rex_session() {
    let Some(lab) = Lab::new("m") else { return };
    let proj = lab.home.join("proj");
    let p = proj.to_str().unwrap();
    let ids: Vec<String> = ["a1", "a2", "a3", "keep"].iter().map(|t| lab.aca(&["new", "-g", "A", "fake", p, "-t", t])).collect();
    let blocks: Vec<String> = ids.iter().map(|id| block_of(&lab, id)).collect();
    let (held, label) = holder(&lab, &blocks[0]);
    assert_eq!(label, "A");
    lab.aca(&["stop", &ids[1]]);
    let said = lab.aca(&["rm", &ids[0], &ids[1], &ids[2]]);
    assert_eq!(said, "deleted “a1”\ndeleted “a2”\ndeleted “a3”");
    let all = lab.ids();
    for b in &blocks[..3] {
        assert!(!all.contains(b), "{b} is still there: {all:?}");
    }
    assert!(all.contains(&blocks[3]) && all.contains(&held), "{all:?}");
    let rows: Value = serde_json::from_str(&lab.aca(&["ls", "--json"])).unwrap();
    assert_eq!(rows.as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect::<Vec<_>>(), [ids[3].as_str()]);
    // The last one: the group's Rex session stays
    lab.aca(&["rm", &ids[3]]);
    let all = lab.ids();
    assert!(!all.contains(&blocks[3]) && all.contains(&held), "{all:?}");
}

/// `aca restart --wait`: past its time, the command stops waiting for the agent before anything has changed and says so;
/// the session stays on its account, and its runner starts the agent again in the same block
#[test]
fn a_restart_past_its_wait_changes_nothing_and_the_agent_comes_back_in_place() {
    let Some(lab) = Lab::new("w") else { return };
    let proj = lab.home.join("proj");
    let acct = lab.home.join("acct2");
    std::fs::create_dir_all(&acct).unwrap();
    let id = lab.aca(&["new", "fake", proj.to_str().unwrap(), "-t", "wait"]);
    let b = lab.run_state(&id)["backend"].clone();
    let (block, runner) = (b["pane"].as_str().unwrap().to_string(), b["runner_pid"].as_u64().unwrap());
    let agent = || {
        let o = Command::new("pgrep").args(["-P", &runner.to_string()]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).split_whitespace().next().and_then(|p| p.parse::<u64>().ok())
    };
    wait_for("the agent", || agent().is_some());
    let first = agent().unwrap();
    let o = lab.aca_with(&[], &["restart", &id, "--as", &format!("fake:{}", acct.display()), "--wait", "0"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("didn't stop within 0 seconds"), "{}", String::from_utf8_lossy(&o.stderr));
    let row: Value = serde_json::from_str(&lab.aca(&["show", &id, "--json"])).unwrap();
    assert_eq!(row["account"].as_str(), Some(""), "{row}");
    wait_for("the agent again", || agent().is_some_and(|p| p != first));
    let now = lab.run_state(&id)["backend"].clone();
    assert_eq!((now["pane"].as_str(), now["runner_pid"].as_u64()), (Some(block.as_str()), Some(runner)), "{now}");
    let o = lab.aca_with(&[], &["restart", &id, "--wait", "x"]);
    assert_eq!(String::from_utf8_lossy(&o.stderr).trim(), "--wait takes seconds");
}

/// rex-aca's jump mode in this test server's configuration: its `aca_jump` action (doing nothing here: `aca attach --key`
/// is called directly), which is what turns the letters on
fn with_jump_mode(lab: &Lab) {
    let mut cfg = std::fs::read_to_string(lab.home.join("init.lua")).unwrap();
    cfg.push_str("rex.action{ name = \"aca_jump\", title = \"jump\", args = { key = \"string\" }, run = function() end }\n");
    cfg.push_str("rex.mode(\"aca-jump\", { exclusive = true })\nrex.bind(\"aca-jump/a\", \"aca_jump\", { key = \"a\" })\n");
    std::fs::write(lab.home.join("init.lua"), cfg).unwrap();
    let o = lab.rex(&["config", "reload"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

fn title_of(lab: &Lab, block: &str) -> String {
    lab.rex_json(&["block", "call", "-b", block, "title"])["title"].as_str().unwrap_or_default().to_string()
}

fn keys_of(lab: &Lab) -> Vec<(String, String)> {
    let rows: Value = serde_json::from_str(&lab.aca(&["ls", "--json"])).unwrap();
    rows.as_array().unwrap().iter().map(|r| (r["id"].as_str().unwrap().to_string(), r["key"].as_str().unwrap().to_string())).collect()
}

/// With rex-aca's jump mode configured: each session with a tab has a lowercase letter before its tab's title (the agent's
/// own title kept), each group's Rex session a capital before its name, and `aca attach --key` goes there; a letter stays
/// with its session while others come and go
#[test]
fn letters_for_jumping_lead_tab_titles_and_group_names_and_go_there() {
    let Some(lab) = Lab::new("j") else { return };
    with_jump_mode(&lab);
    let proj = lab.home.join("proj");
    let p = proj.to_str().unwrap();
    let a1 = lab.aca(&["new", "-g", "work", "fake", p, "-t", "修登录页"]);
    let a2 = lab.aca(&["new", "-g", "work", "fake", p, "-t", "迁移脚本"]);
    let b1 = lab.aca(&["new", "-g", "personal", "fake", p, "-t", "读论文笔记"]);
    // Given out in the interface's jump-hint order, in the order the tabs are in Rex
    wait_for("the letters", || {
        let k = keys_of(&lab);
        k.iter().all(|(_, key)| !key.is_empty())
    });
    let key = |id: &str| keys_of(&lab).into_iter().find(|(i, _)| i == id).map(|(_, k)| k).unwrap();
    assert_eq!((key(&a1), key(&a2), key(&b1)), ("s".to_string(), "d".to_string(), "f".to_string()));
    // Before the titles (each fake agent has none of its own: its session's title), and before the groups' Rex sessions' names
    wait_for("the titles", || title_of(&lab, &block_of(&lab, &a2)) == "d  迁移脚本");
    assert_eq!(title_of(&lab, &block_of(&lab, &b1)), "f  读论文笔记");
    let (work, wl) = holder(&lab, &block_of(&lab, &a1));
    assert_eq!(wl, "W  work");
    let (personal, pl) = holder(&lab, &block_of(&lab, &b1));
    assert_eq!(pl, "P  personal");
    // aca's own titles have no letter
    let row: Value = serde_json::from_str(&lab.aca(&["show", &a2, "--json"])).unwrap();
    assert_eq!(row["title"], "迁移脚本");

    // A letter: that session's tab, brought up in its Rex session; a capital: that group's Rex session; nobody's: null
    let went: Value = serde_json::from_str(&lab.aca(&["attach", "--key", "d", "--json"])).unwrap();
    assert_eq!((went["id"].as_str(), went["session"].as_str(), went["key"].as_str()), (Some(a2.as_str()), Some(work.as_str()), Some("d")));
    assert_eq!(active(&lab, &work), went["window"].as_str().unwrap());
    let g: Value = serde_json::from_str(&lab.aca(&["attach", "--key", "P", "--json"])).unwrap();
    assert_eq!((g["group"].as_str(), g["session"].as_str()), (Some("personal"), Some(personal.as_str())), "{g}");
    assert_eq!(lab.aca(&["attach", "--key", "z", "--json"]), "null");
    assert_eq!(lab.aca(&["attach", "--key", "Q", "--json"]), "null");

    // a1 goes: the others keep theirs, and the next one takes the letter it left
    lab.aca(&["rm", &a1]);
    let a3 = lab.aca(&["new", "-g", "work", "fake", p, "-t", "第三个"]);
    wait_for("a3's letter", || keys_of(&lab).iter().any(|(i, k)| *i == a3 && !k.is_empty()));
    assert_eq!((key(&a2), key(&b1), key(&a3)), ("d".to_string(), "f".to_string(), "s".to_string()));
    // Renamed, the group's Rex session takes the new name with its letter
    lab.aca(&["group", "rename", "personal", "papers"]);
    assert_eq!(holder(&lab, &block_of(&lab, &b1)).1, "P  papers");
}

#[test]
fn simultaneous_returns_share_one_home_and_closing_it_leaves_the_source_alone() {
    let Some(lab) = Lab::new("home") else { return };
    let src = lab.rex_json(&["new", "project", "--json", "--shell=none", "--", "/bin/sleep", "300"]);
    let from = src["initial_windows"][0]["block_ids"][0].as_str().unwrap();
    let original = lab.ids();
    let open = || serde_json::from_str::<Value>(&lab.aca(&["rex", "tui", "--from", from])).unwrap();
    for args in [&["rex", "tui", "--from", "block:gone"][..], &["rex", "tui", "--from", from, "--client", "unknown"]] {
        assert!(!lab.aca_with(&[], args).status.success());
        assert_eq!(lab.ids(), original);
    }
    let (a, b) = std::thread::scope(|scope| {
        let other = scope.spawn(open);
        (open(), other.join().unwrap())
    });
    assert_ne!(a["created"], b["created"]);
    assert_eq!(a["pane"], b["pane"]);
    assert_ne!(a["session"], src["session_id"]);
    assert_eq!(lab.ids().len(), original.len() + 3);
    let pane = a["pane"].as_str().unwrap();
    assert_eq!(open()["pane"], pane);
    lab.aca(&["ui", "ctl", "refresh", "--json"]);
    assert!(lab.rex(&["block", "close", pane]).status.success());
    wait_for("overview to exit", || !lab.ids().iter().any(|id| id == pane));
    wait_for("control socket to close", || !lab.aca_with(&[], &["ui", "ctl", "refresh", "--json"]).status.success());
    let remaining = lab.ids();
    assert!(original.iter().all(|id| remaining.contains(id)));
    let next = open();
    assert_eq!(next["created"], true);
    assert_ne!(next["pane"], pane);
    assert_eq!(lab.ids().len(), original.len() + 3);
    // A key-launched home must not swallow real input during the normal startup quiet period.
    let second = next["pane"].as_str().unwrap();
    lab.aca(&["ui", "ctl", "refresh", "--json"]);
    assert!(lab.rex(&["send-key", "-b", second, "q", "q"]).status.success());
    wait_for("qq to close the new home", || !lab.ids().iter().any(|id| id == second));
}

#[test]
fn raw_rex_terminals_return_the_created_ids_and_never_retarget_a_missing_block() {
    let Some(lab) = Lab::new("raw") else { return };
    let work = lab.home.join("proj/with spaces");
    std::fs::create_dir(&work).unwrap();
    let open = |args: &[&str]| serde_json::from_str::<Value>(&lab.aca(args)).unwrap();
    let first = open(&["rex", "session", "new", "Build A", "--cwd", work.to_str().unwrap(), "--json"]);
    let session = first["session_id"].as_str().unwrap();
    let block = first["block_id"].as_str().unwrap();
    assert_eq!(holder(&lab, block), (session.into(), "Build A".into()));
    assert_eq!(active(&lab, session), first["window_id"]);
    let split = open(&[
        "rex", "block", "new", "--beside", block, "--below", "--cwd", work.to_str().unwrap(), "--json", "--", "/bin/sh", "-c",
        r#"printf '%s\n' "$ACA_BACKEND" "$1" "$2" "$3" > proof; exec /bin/sleep 60"#, "sh", "--help", "--json", "a b",
    ]);
    let other = split["block_id"].as_str().unwrap();
    assert_ne!(block, other);
    assert_eq!(split["session_id"], session);
    assert_eq!(split["window_id"], first["window_id"]);
    wait_for("command in the new block", || {
        std::fs::read_to_string(work.join("proof")).unwrap_or_default() == "rex\n--help\n--json\na b\n"
    });
    let tab = open(&["rex", "block", "new", "--session", session, "--json"]);
    assert_eq!(tab["session_id"], session);
    assert_ne!(tab["window_id"], first["window_id"]);
    let view = lab.rex_json(&["api", "call", "-s", session, "session.view"]);
    assert_eq!(view["active_window_id"], first["window_id"]);
    assert_eq!(view["windows"][0]["focused_block_id"], block);
    let before = lab.ids();
    assert!(before.contains(&other.to_owned()));
    assert!(before.contains(&tab["block_id"].as_str().unwrap().to_owned()));
    for args in [
        &["rex", "block", "new", "--beside", "block:missing"][..],
        &["rex", "block", "new", "--session", "Build A"],
        &["rex", "block", "new", "--session", session, "--beside", block],
        &["rex", "session", "new", "Bad", "--cwd", "/does-not-exist-aca-rex"],
    ] {
        assert!(!lab.aca_with(&[], args).status.success());
        assert_eq!(before, lab.ids());
    }
}

#[test]
fn new_can_choose_rex_when_the_callers_default_is_tmux() {
    let Some(lab) = Lab::new("target") else { return };
    let project = lab.home.join("proj");
    let call = |kind| lab.aca_with(&[("ACA_BACKEND", "tmux")], &["new", "fake", project.to_str().unwrap(), "--backend", kind, "-g", "demo"]);
    assert!(!call("unknown").status.success());
    assert!(lab.ids().is_empty());
    let created = call("rex");
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    let out = String::from_utf8(created.stdout).unwrap();
    let id = out.trim();
    let block = block_of(&lab, id);
    assert_eq!(lab.run_state(id)["backend"]["kind"], "rex");
    assert_eq!(holder(&lab, &block).1, "demo");
    let other = lab.aca(&["rex", "block", "new", "--beside", &block]);
    assert!(other.starts_with("block:"));
    assert_ne!(other, block);
    assert_eq!(holder(&lab, &other), holder(&lab, &block));
    assert_eq!(block_of(&lab, id), block);
}

#[test]
fn deleting_a_registered_row_moves_it_to_history_and_leaves_its_split_alive() {
    let Some(lab) = Lab::new("history") else { return };
    let project = lab.home.join("proj");
    let id = lab.aca(&["new", "fake", project.to_str().unwrap(), "-g", "with-split"]);
    let block = block_of(&lab, &id);
    let other = lab.aca(&["rex", "block", "new", "--beside", &block, "--", "/bin/sleep", "60"]);
    let before = lab.rex_json(&["block", "call", "-b", &other, "process"]);
    assert!(before["child"]["pid"].is_number());
    let runner = lab.run_state(&id)["backend"]["runner_pid"].as_u64().unwrap();
    let uri = format!("unix://{}", lab.socket().display());
    let moved = lab.aca_with(&[("REX_SERVER", &uri)], &["history", "add", &id]);
    assert!(moved.status.success(), "{}", String::from_utf8_lossy(&moved.stderr));
    assert!(!alive(runner));
    assert!(!lab.ids().contains(&block));
    assert_eq!(lab.rex_json(&["block", "call", "-b", &other, "process"])["child"]["pid"], before["child"]["pid"]);
    lab.aca(&["history", "restore", &id]);
    lab.aca(&["start", &id]);
    assert_ne!(block_of(&lab, &id), block);
    lab.aca(&["rm", &id]);
    assert!(lab.ids().contains(&other));
}

#[test]
fn a_foreign_terminal_can_stop_and_remove_its_rex_runner_without_closing_the_window() {
    let Some(lab) = Lab::new("stop") else { return };
    let project = lab.home.join("proj");
    let id = lab.aca(&["new", "fake", project.to_str().unwrap()]);
    let call = |cmd| {
        let out = lab.aca_with(&[("ACA_BACKEND", "tmux")], &[cmd, &id]);
        assert!(out.status.success(), "{cmd}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let split = |block: &str| lab.aca(&["rex", "block", "new", "--beside", block, "--", "/bin/sleep", "60"]);
    let block = block_of(&lab, &id);
    let other = split(&block);
    call("stop");
    assert!(!lab.ids().contains(&block));
    assert!(lab.ids().contains(&other));
    call("start");
    let restarted = block_of(&lab, &id);
    assert_ne!(restarted, block);
    let next = split(&restarted);
    call("rm");
    let ids = lab.ids();
    assert!(!ids.contains(&restarted));
    assert!(ids.contains(&other) && ids.contains(&next));
}

#[test]
fn d_in_the_resident_overview_closes_the_agent_then_the_remaining_plain_block() {
    let Some(lab) = Lab::new("delete") else { return };
    let project = lab.home.join("proj");
    let id = lab.aca(&["new", "fake", project.to_str().unwrap(), "-t", "focus"]);
    let block = block_of(&lab, &id);
    let sibling = lab.aca(&["rex", "block", "new", "--beside", &block, "--", "/bin/sleep", "60"]);
    let home: Value = serde_json::from_str(&lab.aca(&["rex", "tui", "--from", &block])).unwrap();
    let pane = home["pane"].as_str().unwrap();
    let delete = |target: &str| {
        lab.aca(&["ui", "ctl", "refresh", "--json"]);
        assert!(lab.rex(&["send-key", "-b", pane, "d", "y"]).status.success());
        wait_for("selected block to close", || !lab.ids().iter().any(|id| id == target));
    };
    delete(&block);
    assert!(lab.ids().contains(&sibling));
    wait_for("agent history transition to finish", || lab.aca_with(&[], &["history", "restore", &id]).status.success());
    delete(&sibling);
    assert!(lab.ids().iter().any(|id| id == pane));
}

impl Lab {
    fn from(&self, kind: &str, args: &[&str]) -> String {
        let out = self.aca_with(&[("ACA_BACKEND", kind)], args);
        assert!(out.status.success(), "aca {args:?} from {kind}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn read_agent(&self, prefix: &str, id: &str) -> String {
        std::fs::read_to_string(self.home.join(format!("{prefix}-{id}"))).unwrap_or_default()
    }
}

#[test]
fn routing_follows_each_session_from_other_backends() {
    let Some(lab) = Lab::new("route") else { return };
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();
    let script = format!(
        r#"#!/bin/sh
echo "fake agent up $ACA_SESSION_ID"
echo '❯ '
echo "$$" >> '{0}/starts-'"$ACA_SESSION_ID"
exec cat >> '{0}/typed-'"$ACA_SESSION_ID"
"#,
        lab.home.display()
    );
    std::fs::write(lab.home.join("agent.sh"), script).unwrap();

    let new: Value = serde_json::from_str(&lab.from("tmux", &["new", "fake", dir, "--backend", "rex", "--json"])).unwrap();
    let id = new["id"].as_str().unwrap();
    let block = block_of(&lab, id);
    assert_eq!(new["pane"], block, "{new}");
    let other = lab.from("tmux", &["new", "fake", dir, "-t", "other"]);
    wait_for("both agents", || [id, &other].iter().all(|s| !lab.read_agent("starts", s).is_empty()));
    for host in ["tmux", "rex", "tern"] {
        let rows: Vec<Value> = serde_json::from_str(&lab.from(host, &["ls", "--json", "--no-screen"])).unwrap();
        let row = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();
        assert_eq!(row(id)["backend"], "rex");
        assert_eq!(row(id)["pane"], block);
        assert_eq!(row(&other)["backend"], "tmux");
        assert!(row(&other)["pane"].as_str().unwrap().starts_with('%'));
    }
    let missing = lab.home.join("missing.sock");
    let offline = [("ACA_BACKEND", "tmux"), ("REX_SERVER", missing.to_str().unwrap())];
    let rows = lab.aca_with(&offline, &["ls", "--json"]);
    let rows: Vec<Value> = serde_json::from_slice(&rows.stdout).unwrap();
    let row = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(row(id)["state"], "unknown");
    assert_eq!(row(&other)["backend"], "tmux");
    assert!(row(&other)["pane"].as_str().unwrap().starts_with('%'));

    assert!(lab.from("tmux", &["screen", id]).contains(&format!("fake agent up {id}")));
    let shown: Value = serde_json::from_str(&lab.from("tmux", &["show", id, "--json"])).unwrap();
    assert_eq!(shown["pane"], block);
    lab.from("tmux", &["send", id, "-m", "to-rex"]);
    lab.from("rex", &["send", &other, "-m", "to-tmux"]);
    wait_for("both sends", || lab.read_agent("typed", id).contains("to-rex") && lab.read_agent("typed", &other).contains("to-tmux"));
    assert!(!lab.read_agent("typed", id).contains("to-tmux"));
    assert!(!lab.read_agent("typed", &other).contains("to-rex"));
    lab.from("tmux", &["restart", id]);
    wait_for("restart on Rex", || lab.read_agent("starts", id).lines().count() == 2);
    assert_eq!(block_of(&lab, id), block);
    assert_eq!(lab.read_agent("starts", &other).lines().count(), 1);
    lab.from("rex", &["stop", &other]);
    lab.from("rex", &["rm", &other]);
    lab.from("tmux", &["history", "add", id]);
    wait_for("retiring only the Rex block", || !lab.ids().contains(&block));
}

#[test]
fn routing_refuses_unreachable_and_conflicting_rex_owners() {
    let Some(lab) = Lab::new("lost") else { return };
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();
    let id = lab.aca(&["new", "fake", dir]);
    let peer = lab.aca(&["new", "fake", dir]);
    let before = lab.ids();
    let missing = lab.home.join("missing.sock");
    let offline = [("ACA_BACKEND", "tmux"), ("REX_SERVER", missing.to_str().unwrap())];
    let rows = lab.aca_with(&offline, &["ls", "--json"]);
    assert!(rows.status.success());
    let rows: Vec<Value> = serde_json::from_slice(&rows.stdout).unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row["state"], "unknown", "{row}");
        assert!(row["pane"].as_str().unwrap_or_default().is_empty(), "{row}");
    }
    for args in [
        &["show", &id][..],
        &["send", &id, "-m", "unsafe"],
        &["stop", &id],
        &["start", &id],
        &["restart", &id],
        &["history", "add", &id],
        &["rm", &id],
    ] {
        assert!(!lab.aca_with(&offline, args).status.success(), "{args:?}");
    }
    let original = lab.run_state(&id);
    let file = lab.home.join("state/run").join(format!("{id}.json"));
    let mut alias = original.clone();
    alias["backend"]["server"] = Value::String(format!("unix://{}", lab.socket().display()));
    std::fs::write(&file, alias.to_string()).unwrap();
    let shown: Value = serde_json::from_str(&lab.from("tmux", &["show", &id, "--json"])).unwrap();
    assert_eq!(shown["pane"], original["backend"]["pane"]);
    for key in ["pane", "runner_pid", "server"] {
        let mut bad = original.clone();
        bad["backend"][key] = match key {
            "server" => Value::String(missing.display().to_string()),
            _ => lab.run_state(&peer)["backend"][key].clone(),
        };
        std::fs::write(&file, bad.to_string()).unwrap();
        let tmux = [("ACA_BACKEND", "tmux")];
        let screen = lab.aca_with(&tmux, &["screen", &id]);
        let send = lab.aca_with(&tmux, &["send", &id, "-m", "unsafe"]);
        std::fs::write(&file, original.to_string()).unwrap();
        assert!(!screen.status.success() && !send.status.success(), "{key}");
    }
    assert_eq!(lab.ids(), before);
    assert!(alive(original["backend"]["runner_pid"].as_u64().unwrap()));
    lab.from("tmux", &["stop", &id]);
    assert!(lab.ids().contains(&block_of(&lab, &peer)));
    lab.aca(&["rm", &id, &peer]);
}

#[test]
fn routing_answers_the_rex_prompt_seen_from_tmux() {
    let Some(lab) = Lab::new("gate") else { return };
    let config = lab.home.join("config/config.toml");
    let cfg = std::fs::read_to_string(&config).unwrap().replace("claude", "codex");
    std::fs::write(config, cfg).unwrap();
    let script = format!(
        r#"#!/bin/sh
echo 'Folder access
  /p/api
  Trust this folder? Codex can read, edit, and run files here.
› 1. Trust and continue
  2. Quit
  enter continue · esc quit'
exec cat > '{}/typed-'"$ACA_SESSION_ID"
"#,
        lab.home.display()
    );
    std::fs::write(lab.home.join("agent.sh"), script).unwrap();
    let id = lab.aca(&["new", "fake", lab.home.join("proj").to_str().unwrap()]);
    wait_for("the gate", || lab.from("tmux", &["screen", &id]).contains("esc quit"));
    assert!(lab.from("tmux", &["answer", &id]).contains("2 Quit"));
    assert!(!lab.aca_with(&[("ACA_BACKEND", "tmux")], &["answer", &id, "3"]).status.success());
    lab.from("tmux", &["answer", &id, "2"]);
    wait_for("Down and Enter", || lab.read_agent("typed", &id) == "\x1b[B\n");
    lab.aca(&["rm", &id]);
}

#[test]
fn mixed_ui_lists_real_owners_and_isolates_a_lost_server() {
    let Some(lab) = Lab::new("mix") else { return };
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();
    let rex = lab.aca(&["new", "fake", dir, "-t", "native"]);
    let tmux = lab.from("tmux", &["new", "fake", dir, "-t", "legacy"]);
    let block = block_of(&lab, &rex);
    let raw = lab.aca(&["rex", "block", "new", "--beside", &block, "--", "/bin/sleep", "60"]);
    let uri = format!("unix://{}", lab.socket().display());
    let same = lab.aca_with(&[("ACA_BACKEND", "tmux"), ("REX_SERVER", &uri)], &["show", &rex, "--json"]);
    assert!(same.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&same.stdout).unwrap()["pane"], block);
    let rows = |kind: &str, socket: &std::path::Path| {
        let out = lab.aca_with(&[("ACA_BACKEND", kind), ("REX_SERVER", socket.to_str().unwrap())], &["ui", "-l", "--json"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let page: Value = serde_json::from_slice(&out.stdout).unwrap();
        page["rows"].as_array().unwrap().clone()
    };
    for host in ["rex", "tmux"] {
        let list = rows(host, &lab.socket());
        for (id, backend) in [(&rex, "rex"), (&tmux, "tmux")] {
            assert_eq!(list.iter().filter(|r| r["id"] == *id && r["backend"] == backend).count(), 1, "{list:?}");
        }
        if host == "tmux" {
            assert!(!list.iter().any(|r| r["id"].as_str().unwrap_or_default().contains(&raw)));
        }
    }
    let lost = rows("tmux", &lab.home.join("lost.sock"));
    assert!(lost.iter().any(|r| r["id"] == rex && r["state"] == "unknown"), "{lost:?}");
    assert!(lost.iter().any(|r| r["id"] == tmux && r["backend"] == "tmux"), "{lost:?}");
    assert!(lab.ids().contains(&raw));
    lab.aca(&["rm", &rex, &tmux]);
}

#[test]
fn an_empty_running_tmux_server_does_not_hide_native_rows() {
    let Some(lab) = Lab::new("empty") else { return };
    let server = |args: &[&str]| {
        let out = scrub(&mut Command::new("tmux"))
            .env("TMUX_TMPDIR", &lab.home)
            .args(["-L", lab.tmux_socket(), "-f", "/dev/null"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    server(&["start-server", ";", "set-option", "-s", "exit-empty", "off"]);
    assert!(server(&["list-sessions", "-F", "#{session_id}"]).is_empty());
    let rex = lab.aca(&["new", "fake", lab.home.join("proj").to_str().unwrap()]);
    let page: Value = serde_json::from_str(&lab.aca(&["ui", "-l", "--json"])).unwrap();
    assert!(page["rows"].as_array().unwrap().iter().any(|r| r["id"] == rex && r["backend"] == "rex"), "{page}");
    lab.aca(&["rm", &rex]);
}

#[test]
fn mixed_ui_handover_resumes_one_agent_and_preserves_sibling_blocks() {
    let Some(lab) = Lab::new("hop") else { return };
    let proj = lab.home.join("proj");
    let agent = format!(
        r#"#!/bin/sh
conv=conv-$ACA_SESSION_ID
: >> '{0}/'$conv.jsonl
echo "{{\"hook_event_name\":\"SessionStart\",\"source\":\"startup\",\"session_id\":\"$conv\",\"transcript_path\":\"{0}/$conv.jsonl\"}}" | "$ACA_BIN" hook claude
echo "start $*" >> '{0}/starts-'"$ACA_SESSION_ID"
echo "fake agent up"
echo '❯ '
exec cat
"#,
        lab.home.display()
    );
    std::fs::write(lab.home.join("agent.sh"), agent).unwrap();
    let id = lab.aca(&["new", "fake", proj.to_str().unwrap()]);
    let block = block_of(&lab, &id);
    let sibling = lab.aca(&["rex", "block", "new", "--beside", &block, "--", "/bin/sleep", "90"]);
    let started = |n| lab.read_agent("starts", &id).lines().count() == n;
    wait_for("first start", || started(1));
    let take = ["start", "--take", &id];
    let home: Value = serde_json::from_str(&lab.aca(&["rex", "tui", "--from", &block])).unwrap();
    let overview = home["pane"].as_str().unwrap();
    lab.aca(&["ui", "ctl", "refresh", "--json"]);
    assert!(lab.rex(&["send-key", "-b", overview, "shift+b", "y"]).status.success());
    wait_for("tmux resume via the resident Rex overview", || started(2));
    assert!(!lab.ids().contains(&block));
    assert!(lab.ids().contains(&sibling));
    let row = || serde_json::from_str::<Value>(&lab.aca(&["show", &id, "--json"])).unwrap();
    let original = row()["pane"].clone();
    assert!(original.as_str().unwrap().starts_with('%'));
    let missing = lab.home.join("missing.sock");
    assert!(!lab.aca_with(&[("ACA_BACKEND", "rex"), ("REX_SERVER", missing.to_str().unwrap())], &take).status.success());
    assert_eq!(row()["pane"], original);
    assert!(started(2));
    lab.from("rex", &take);
    wait_for("Rex resume", || started(3));
    assert!(row()["pane"].as_str().unwrap().starts_with("block:"));
    for cmd in lab.read_agent("starts", &id).lines().skip(1) {
        assert!(cmd.contains(&format!("--resume conv-{id}")), "{cmd}");
    }
    lab.from("rex", &take);
    assert!(started(3) && lab.ids().contains(&sibling));
    lab.aca(&["rm", &id]);
}

#[test]
fn mixed_ui_adopts_and_releases_an_agent_without_taking_its_shell() {
    let Some(lab) = Lab::new("adopt") else { return };
    let proj = lab.home.join("proj");
    let source = lab.home.join("fake.c");
    let binary = lab.home.join("claude");
    std::fs::write(&source, "#include <unistd.h>\nint main(void){sleep(180);return 0;}\n").unwrap();
    assert!(Command::new("cc").arg("-o").arg(&binary).arg(&source).status().unwrap().success());
    let script = format!("'{}'; echo shell > '{}/returned'; exec cat", binary.display(), lab.home.display());
    let opened: Value = serde_json::from_str(&lab.aca(&[
        "rex",
        "session",
        "new",
        "manual",
        "--cwd",
        proj.to_str().unwrap(),
        "--json",
        "--",
        "/bin/sh",
        "-c",
        &script,
    ]))
    .unwrap();
    let block = opened["block_id"].as_str().unwrap();
    let sibling = lab.aca(&["rex", "block", "new", "--beside", block, "--", "/bin/sleep", "60"]);
    assert!(!lab.aca_with(&[], &["adopt", &sibling, "-n"]).status.success());
    let adopted_pid = |id: &str| {
        let mark = lab.run_state(id)["backend"].clone();
        assert_eq!(mark["pane"], block);
        assert!(mark["runner_pid"].is_null());
        let shown: Value = serde_json::from_str(&lab.from("tmux", &["show", id, "--json"])).unwrap();
        assert_eq!(shown["pane"], block);
        mark["agent_pid"].as_u64().unwrap()
    };
    let adopted: Value = serde_json::from_str(&lab.aca(&["adopt", block, "--as", "fake", "--json"])).unwrap();
    let id = adopted[0]["id"].as_str().unwrap();
    let pid = adopted_pid(id);
    assert!(!lab.aca_with(&[], &["adopt", block]).status.success());
    lab.from("tmux", &["release", id]);
    assert!(alive(pid));

    // The overview can discover and adopt the same agent without a tool override.
    let home: Value = serde_json::from_str(&lab.aca(&["rex", "tui", "--from", block])).unwrap();
    let overview = home["pane"].as_str().unwrap();
    lab.aca(&["ui", "ctl", "refresh", "--json"]);
    assert!(lab.rex(&["send-key", "-b", overview, "shift+a", "y"]).status.success());
    let registered = || {
        let rows: Value = serde_json::from_str(&lab.aca(&["ls", "--json"])).unwrap();
        rows.as_array()?.iter().find(|r| r["pane"] == block)?["id"].as_str().map(str::to_owned)
    };
    wait_for("adoption via the resident overview", || registered().is_some());
    let id = registered().unwrap();
    assert_eq!(pid, adopted_pid(&id));
    lab.from("tmux", &["stop", &id]);
    wait_for("handing control back to the host", || lab.home.join("returned").exists());
    assert!(!alive(pid));
    // The default "open" scope hides stopped rows. A search includes them.
    let page: Value = serde_json::from_str(&lab.aca(&["ui", "-l", "--json", &id])).unwrap();
    assert!(page["rows"].as_array().unwrap().iter().any(|r| r["id"] == id && r["state"] == "stopped"), "{page}");
    lab.aca(&["rm", &id]);
    let ids = lab.ids();
    assert!(ids.contains(&block.to_owned()) && ids.contains(&sibling));
}
