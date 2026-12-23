//! The Tern backend end to end, on a Tern daemon this test starts for itself (its own socket, config and logs; never the
//! one your Tern runs): `aca new` opens a tab whose program is `aca tern-run`, in the Tern session named after the
//! session's group; `aca ls` lists it; typing, the screen and renaming go through `tern`; `aca stop` ends the runner well
//! and `aca start` opens a tab again; Tern brings a running session back after it's killed and started again, and leaves a
//! stopped one alone; a session that runs under tmux isn't started in Tern as well, nor the other way round; and one that
//! runs under tmux is brought over to Tern when nothing is lost by stopping it there. With a fake agent, so no account is
//! used.
//!
//! Opt-in: runs only with `ACA_TEST_TERN=1` and a `tern` program (`$TERN_BIN`, PATH, or the Mac app's); skipped otherwise.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

fn tern_bin() -> Option<PathBuf> {
    let given = std::env::var_os("TERN_BIN").map(PathBuf::from);
    let on_path = || {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path).map(|d| d.join("tern")).find(|f| f.is_file())
    };
    let app = || Some(PathBuf::from("/Applications/Tern.app/Contents/MacOS/tern")).filter(|p| p.is_file());
    given.filter(|p| p.is_file()).or_else(on_path).or_else(app)
}

/// Nothing of the outer session's: not its aca, its tmux, its Claude, nor its Tern terminal
fn scrub(c: &mut Command) -> &mut Command {
    for (k, _) in std::env::vars() {
        let ours = ["CLAUDE", "ACA_", "REX_", "TERN_", "TMUX", "STENCIL_"].iter().any(|p| k.starts_with(p));
        if ours || k == "OSC7577_TOKEN" {
            c.env_remove(k);
        }
    }
    c.env("ACA_LANG", "en")
}

struct Lab {
    home: PathBuf,
    tern: PathBuf,
    daemon: Child,
    /// This lab's tmux server, for the tests that put a session there
    tmux: String,
}

impl Lab {
    /// `name`: this test's own, so tests running at once don't share a lab
    fn new(name: &str) -> Option<Lab> {
        if std::env::var("ACA_TEST_TERN").ok().as_deref() != Some("1") {
            eprintln!("ACA_TEST_TERN isn't 1: skipped");
            return None;
        }
        let Some(tern) = tern_bin() else {
            eprintln!("no tern: skipped");
            return None;
        };
        // Short: a unix socket path has to fit in about 100 bytes
        let home = std::env::temp_dir().join(format!("aca-tern-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for d in ["config", "proj", "tern", "logs", "home"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        // The agent: says it's up, notes that it started, then writes what's typed into it to a file of the session's
        let agent = format!(
            "#!/bin/sh\necho fake agent up\necho start >> '{0}/starts-'$ACA_SESSION_ID\necho \"$CLAUDE_CONFIG_DIR\" >> '{0}/homes-'$ACA_SESSION_ID\necho '❯ '\nexec cat >> '{0}/typed-'$ACA_SESSION_ID\n",
            home.join("proj").display()
        );
        std::fs::write(home.join("agent.sh"), agent).unwrap();
        let cfg = format!("[tools.fake]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", home.join("agent.sh").display());
        std::fs::write(home.join("config/config.toml"), cfg).unwrap();
        // Tern on its own: no updates, reports, tray icon or notifications from a test
        let quiet = r#"{ "auto_update": false, "crash_reports": false, "tray_icon": false,
  "agents": { "notify_needs_attention": false, "notify_turn_finished": false } }"#;
        std::fs::write(home.join("tern/settings.json"), quiet).unwrap();
        let tmux = format!("aca-tern-{}-{name}", std::process::id());
        let daemon = Lab::start_daemon(&tern, &home);
        let lab = Lab { home, tern, daemon, tmux };
        lab.wait_daemon();
        Some(lab)
    }

    fn socket_in(home: &std::path::Path) -> PathBuf {
        home.join("d.sock")
    }

    fn socket(&self) -> PathBuf {
        Lab::socket_in(&self.home)
    }

    /// A `tern` command for this lab's daemon only
    fn tern_in(tern: &std::path::Path, home: &std::path::Path) -> Command {
        let mut c = Command::new(tern);
        scrub(&mut c)
            .env("HOME", home.join("home"))
            .env("TERN_CONFIG_DIR", home.join("tern"))
            .env("TERN_DAEMON_SOCKET", Lab::socket_in(home))
            .env("STENCIL_LOG_DIR", home.join("logs"));
        c
    }

    fn start_daemon(tern: &std::path::Path, home: &std::path::Path) -> Child {
        let mut c = Lab::tern_in(tern, home);
        c.arg("daemon").arg("--socket").arg(Lab::socket_in(home));
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
    }

    fn wait_daemon(&self) {
        let t = Instant::now();
        while !self.tern(&["inspect", "--json"]).status.success() {
            assert!(t.elapsed() < Duration::from_secs(15), "the test's Tern daemon didn't come up");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Kills the daemon as a crash would, and starts it again
    fn restart_daemon(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_file(self.socket());
        self.daemon = Lab::start_daemon(&self.tern, &self.home);
        self.wait_daemon();
    }

    fn tern(&self, args: &[&str]) -> std::process::Output {
        Lab::tern_in(&self.tern, &self.home).args(args).output().unwrap()
    }

    // Tern uses the Mac's actual keyboard and mouse idle time for the foreground pane.
    fn focus_observer(&self) {
        let o = self.tern(&["new", "session", "observer", "--json", "--", "exec cat"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let tab: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert!(self.tern(&["focus", &tab["block"].to_string()]).status.success(), "{tab}");
        assert_eq!(self.shown(), "observer");
    }

    fn inspect(&self) -> Value {
        let o = self.tern(&["inspect", "--json"]);
        assert!(o.status.success(), "tern inspect --json: {}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).unwrap()
    }

    /// Live process pids Tern reports for `block` (its program and foreground process).
    fn process_pids(&self, block: &str) -> Vec<u64> {
        let o = self.tern(&["process", block, "--json"]);
        if !o.status.success() {
            return vec![];
        }
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        ["child", "foreground"].into_iter().filter_map(|k| v[k]["pid"].as_u64()).filter(|&p| p > 0).collect()
    }

    /// Writes a fake agent that announces its session id, records its pid and start count, and echoes stdin to a file.
    fn install_pid_agent(&self) {
        let proj = self.home.join("proj");
        let agent = format!(
            "#!/bin/sh\necho \"fake agent up $ACA_SESSION_ID\"\necho $$ >> '{0}/pids-'$ACA_SESSION_ID\n\
             echo start >> '{0}/starts-'$ACA_SESSION_ID\necho '❯ '\nexec cat >> '{0}/typed-'$ACA_SESSION_ID\n",
            proj.display()
        );
        std::fs::write(self.home.join("agent.sh"), agent).unwrap();
    }

    /// Starts a fake session in `group`, waits until it records its pid and banner, and returns (id, block, runner, pid).
    fn spawn_pid_session(&self, title: &str, group: &str) -> (String, String, u64, u64) {
        let dir = self.home.join("proj");
        let id = self.aca(&["new", "fake", dir.to_str().unwrap(), "-t", title, "-g", group]);
        let (block, runner) = self.at(&id);
        wait_for("the agent to start and record its pid", || {
            self.lines(&format!("starts-{id}")).len() == 1 && self.aca(&["screen", &id]).contains(&format!("fake agent up {id}"))
        });
        let pids = self.lines(&format!("pids-{id}"));
        assert_eq!(pids.len(), 1, "{pids:?}");
        let pid: u64 = pids[0].parse().unwrap();
        assert!(alive(runner) && alive(pid), "runner={runner} pid={pid}");
        wait_for("tern process to report the runner pid", || self.process_pids(&block).contains(&runner));
        (id, block, runner, pid)
    }

    /// Verifies that a pid-tracked session still owns its original block, runner, and agent process with one start.
    fn assert_pid_session_intact(&self, id: &str, block: &str, runner: u64, pid: u64) {
        assert_eq!(self.at(id), (block.to_string(), runner), "{}", self.run_state(id));
        assert!(alive(runner) && alive(pid), "session {id} runner={runner} pid={pid}");
        assert!(self.process_pids(block).contains(&runner), "block {block} lost runner {runner}");
        assert_eq!(self.lines(&format!("starts-{id}")).len(), 1);
        assert_eq!(self.lines(&format!("pids-{id}")), [pid.to_string()]);
    }

    /// Every block the daemon has, as (Tern session name, tab name, block)
    fn blocks(&self) -> Vec<(String, String, Value)> {
        let o = self.tern(&["inspect", "--json"]);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        let mut out = vec![];
        for s in v["sessions"].as_array().into_iter().flatten() {
            for t in s["tabs"].as_array().into_iter().flatten() {
                for b in t["blocks"].as_array().into_iter().flatten() {
                    let name = |x: &Value| x["name"].as_str().unwrap_or_default().to_string();
                    out.push((name(s), name(t), b.clone()));
                }
            }
        }
        out
    }

    /// The name of the Tern session the window shows
    fn shown(&self) -> String {
        let o = self.tern(&["inspect", "--json"]);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        let s = v["sessions"].as_array().into_iter().flatten().find(|s| s["shown"] == true);
        s.and_then(|s| s["name"].as_str()).unwrap_or_default().to_string()
    }

    fn block(&self, id: &str) -> Option<(String, String, Value)> {
        self.blocks().into_iter().find(|(_, _, b)| b["id"].as_u64().is_some_and(|n| n.to_string() == id))
    }

    /// aca with this test's home, on the Tern backend, talking to this test's daemon
    fn aca(&self, args: &[&str]) -> String {
        let o = self.aca_with(&[], args);
        assert!(o.status.success(), "aca {args:?}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn aca_json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.aca(args)).unwrap()
    }

    /// The same, with these variables too, whatever it ends with
    fn aca_with(&self, env: &[(&str, &str)], args: &[&str]) -> std::process::Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_aca"));
        scrub(&mut c)
            .env("ACA_HOME", &self.home)
            .env("ACA_BACKEND", "tern")
            .env("ACA_TMUX_SOCKET", &self.tmux)
            .env("TERN_EXE", &self.tern)
            .env("TERN_DAEMON_SOCKET", self.socket())
            .envs(env.iter().copied())
            .args(args)
            .output()
            .unwrap()
    }

    /// What an agent's hook would report about session `id`, as Claude's hooks do
    fn hook(&self, id: &str, event: &str) {
        use std::io::Write;
        let mut c = Command::new(env!("CARGO_BIN_EXE_aca"));
        scrub(&mut c).env("ACA_HOME", &self.home).env("ACA_SESSION_ID", id).args(["hook", "claude"]);
        let mut child = c.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(event.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
    }

    fn row(&self, id: &str) -> Value {
        let rows = self.aca_json(&["ls", "--json"]);
        rows.as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap_or(Value::Null)
    }

    fn run_state(&self, id: &str) -> Value {
        let text = std::fs::read_to_string(self.home.join("state/run").join(format!("{id}.json"))).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    fn run_state_typed(&self, id: &str) -> aca_core::runtime::Run {
        serde_json::from_value(self.run_state(id)).unwrap()
    }

    /// Where session `id` runs: its block and its runner's pid
    fn at(&self, id: &str) -> (String, u64) {
        let b = self.run_state(id)["backend"].clone();
        assert_eq!(b["kind"], "tern", "{b}");
        (b["pane"].as_str().unwrap_or_default().to_string(), b["runner_pid"].as_u64().unwrap_or(0))
    }

    fn lines(&self, file: &str) -> Vec<String> {
        let text = std::fs::read_to_string(self.home.join("proj").join(file)).unwrap_or_default();
        text.lines().map(String::from).collect()
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = Lab::tern_in(&self.tern, &self.home).arg("daemon").arg("stop").arg("--socket").arg(self.socket()).output();
        let t = Instant::now();
        while self.daemon.try_wait().ok().flatten().is_none() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = Command::new("tmux").args(["-L", &self.tmux, "kill-server"]).env_remove("TMUX").stderr(Stdio::null()).status();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn alive(pid: u64) -> bool {
    pid != 0 && unsafe { libc_kill(pid as i32, 0) == 0 }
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
fn agy_sessions_receive_each_others_messages_in_tern() {
    let Some(lab) = Lab::new("agy") else { return };
    let proj = lab.home.join("proj");
    let script = lab.home.join("agent.sh");
    let config = format!("[tools.fake]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n", script.display());
    std::fs::write(lab.home.join("config/config.toml"), config).unwrap();
    std::fs::write(
        script,
        "#!/bin/sh\nprintf '──────────────────────\\n\\033[0;38;2;126;86;12m>\\033[m \\033[0;38;2;78;101;86m\
         Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\\033[m\\n\
         ──────────── ctx 10%% ──\\n? for shortcuts        auto · Gemini\\n'\nexec cat > typed-$ACA_SESSION_ID\n",
    )
    .unwrap();
    let start = || lab.aca(&["new", "fake", proj.to_str().unwrap()]);
    let (a, b) = (start(), start());
    lab.focus_observer();
    for (from, to) in [(&a, &b), (&b, &a)] {
        wait_for("agy composer", || lab.aca(&["screen", to]).contains("? for shortcuts"));
        let msg = format!("hello from {from}");
        let out = lab.aca_with(&[("ACA_SESSION_ID", from)], &["msg", to, &msg]);
        assert!(out.status.success(), "{out:?}");
        wait_for("incoming message and Enter", || lab.lines(&format!("typed-{to}")).contains(&msg));
        let mail = lab.aca_json(&["inbox", to, "--json"]);
        assert_eq!(mail[0]["from"], from.as_str());
        assert_eq!(mail[0]["stage"], "unconfirmed");
    }
}

#[test]
fn a_session_runs_in_a_tab_of_its_groups_tern_session_and_goes_with_rm() {
    let Some(lab) = Lab::new("a") else { return };
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();
    let id = lab.aca(&["new", "fake", dir, "-t", "terny", "-g", "work/api"]);
    assert_eq!(id.len(), 8, "{id}");

    // Where it runs: the block, the runner in it (alive), and the daemon it's on
    let (block, runner) = lab.at(&id);
    assert!(alive(runner), "{}", lab.run_state(&id));
    assert_eq!(lab.run_state(&id)["backend"]["server"], lab.socket().to_str().unwrap());
    // Tern has that block in the session named after the group, in a tab named after the session, running the runner with
    // what it needs on its command line (a block's program doesn't get the environment of what opened it)
    let (session, tab, b) = lab.block(&block).expect("the block is in Tern");
    assert_eq!((session.as_str(), tab.as_str()), ("work/api", "terny"), "{b}");
    let cmd = b["command"].as_str().unwrap_or_default();
    assert!(cmd.contains(&format!("aca' 'tern-run' '{id}' 'ACA_BACKEND=tern' ")), "{cmd}");
    assert!(cmd.contains(&format!("'ACA_HOME={}'", lab.home.display())), "{cmd}");
    // As Tern has it: with the links in the path followed (/var → /private/var)
    assert_eq!(b["cwd"].as_str().map(PathBuf::from), std::fs::canonicalize(&proj).ok(), "{b}");

    // The list has it running, in that block; a second one of the same group lands in the same Tern session, one of no
    // group asked for from outside Tern in the one the window shows (none is kept for them: a session named aca may be a
    // group's), and one asked for from a block in that block's
    let row = lab.row(&id);
    assert_eq!((row["pane"].as_str(), row["backend"].as_str()), (Some(block.as_str()), Some("tern")), "{row}");
    assert!(!matches!(row["state"].as_str(), Some("stopped" | "exited")), "{row}");
    let (same, none) = (lab.aca(&["new", "fake", dir, "-g", "work/api"]), lab.aca(&["new", "fake", dir, "-t", "loose"]));
    assert_eq!(lab.block(&lab.at(&same).0).unwrap().0, "work/api");
    assert_eq!(lab.block(&lab.at(&none).0).unwrap().0, lab.shown());
    let o = lab.aca_with(&[("TERN_PANE", block.as_str())], &["new", "fake", dir, "-t", "here"]);
    let here = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert_eq!(lab.block(&lab.at(&here).0).unwrap().0, "work/api");
    assert_eq!(lab.row(&here)["group"].as_str(), Some(""), "{}", lab.row(&here));

    // Typing: the text and Enter reach the agent; the screen is read back; the tab follows a rename
    wait_for("the agent to be up", || lab.aca(&["screen", &id]).contains("fake agent up"));
    // The block's terminal title has the tool's word (a claude kind: Tern shows Claude's icon on the tab)
    assert_eq!(lab.block(&block).unwrap().2["title"], "claude");
    lab.focus_observer();
    lab.aca(&["send", &id, "-m", "hello from aca"]);
    wait_for("the text to arrive", || lab.lines(&format!("typed-{id}")).iter().any(|l| l.contains("hello from aca")));
    lab.aca(&["rename", &id, "terny two"]);
    assert_eq!(lab.block(&block).unwrap().1, "terny two");

    // stop: the runner ends well (status 0: Tern closes the tab, nothing listed as failed); start: a new tab, a new runner
    lab.aca(&["stop", &id]);
    wait_for("the runner to exit", || !alive(runner));
    wait_for("the block to end with 0 or be closed", || lab.block(&block).is_none_or(|(_, _, b)| b["exited"] == 0));
    assert!(matches!(lab.row(&id)["state"].as_str(), Some("stopped" | "exited")), "{}", lab.row(&id));
    lab.aca(&["start", &id]);
    let (again, runner) = lab.at(&id);
    assert!(alive(runner) && again != block, "{}", lab.run_state(&id));
    let (session, tab, _) = lab.block(&again).expect("the new block is in Tern");
    assert_eq!((session.as_str(), tab.as_str()), ("work/api", "terny two"));
    assert!(lab.block(&block).is_none(), "the old block is still there");
    assert_eq!(lab.lines(&format!("starts-{id}")).len(), 2);

    // rm: the runner and its tab are gone, and so is its state
    lab.aca(&["rm", &id]);
    wait_for("the runner to exit", || !alive(runner));
    wait_for("the tab to close", || lab.block(&again).is_none_or(|(_, _, b)| !b["exited"].is_null()));
    assert_eq!(lab.run_state(&id), Value::Null);
}

#[test]
fn switching_accounts_and_restarting_keep_the_tab_and_its_runner() {
    let Some(lab) = Lab::new("x") else { return };
    // Two accounts of the fake tool's kind
    let (one, two) = (lab.home.join("acct-one"), lab.home.join("acct-two"));
    let cfg = std::fs::read_to_string(lab.home.join("config/config.toml")).unwrap();
    let accounts = format!("\n[accounts.claude]\none = \"{}\"\ntwo = \"{}\"\n", one.display(), two.display());
    std::fs::write(lab.home.join("config/config.toml"), cfg + &accounts).unwrap();
    let dir = lab.home.join("proj");
    let id = lab.aca(&["new", "fake:one", dir.to_str().unwrap(), "-t", "swap", "-g", "ops"]);
    let (block, runner) = lab.at(&id);
    wait_for("the agent to be up", || lab.aca(&["screen", &id]).contains("fake agent up"));
    // The runner said it waits when paused
    assert_eq!(std::fs::read_to_string(lab.home.join("state/tern").join(format!("{id}.waits"))).unwrap().trim(), runner.to_string());

    // Another account: the same block and runner, the agent started again under the new account's directory
    lab.aca(&["restart", &id, "--as", "two"]);
    assert_eq!(lab.at(&id), (block.clone(), runner), "{}", lab.run_state(&id));
    wait_for("the agent to start again", || lab.lines(&format!("starts-{id}")).len() == 2);
    assert_eq!(lab.lines(&format!("homes-{id}")), [one.display().to_string(), two.display().to_string()]);
    assert_eq!(lab.row(&id)["account"].as_str(), Some("two"), "{}", lab.row(&id));
    let (session, tab, _) = lab.block(&block).expect("the tab is still there");
    assert_eq!((session.as_str(), tab.as_str()), ("ops", "swap"));
    // No hold left behind
    assert!(!lab.home.join("state/tern").join(format!("{id}.hold")).exists());

    // Asked for by the row picked on the jump page rather than by the block the page is over: that session, whichever
    // block is named
    let list: Value = serde_json::from_str(&lab.aca(&["tern", "switch", "--id", &id, "--from", "0"])).unwrap();
    assert_eq!((list["id"].as_str(), list["title"].as_str()), (Some(id.as_str()), Some("swap")), "{list}");
    assert!(list["items"].as_array().is_some_and(|i| i.iter().any(|i| i["arg"].as_str().is_some_and(|a| a.ends_with(":one")))), "{list}");

    // A plain restart: in place as well
    lab.aca(&["restart", &id]);
    assert_eq!(lab.at(&id), (block.clone(), runner));
    wait_for("the agent to start a third time", || lab.lines(&format!("starts-{id}")).len() == 3);

    // A runner of an aca from before (it never said it waits) isn't paused, which would have it start the agent again at
    // once under the old account: it's stopped, and a new tab opened in the same Tern session
    std::fs::remove_file(lab.home.join("state/tern").join(format!("{id}.waits"))).unwrap();
    lab.aca(&["restart", &id, "--as", "one"]);
    let (again, second) = lab.at(&id);
    assert!(again != block && second != runner && alive(second), "{}", lab.run_state(&id));
    wait_for("the old runner to exit", || !alive(runner));
    assert_eq!(lab.block(&again).unwrap().0, "ops");
    wait_for("the agent to start under the first account", || {
        lab.lines(&format!("homes-{id}")).last().is_some_and(|h| *h == one.display().to_string())
    });
}

#[test]
fn tern_brings_a_running_session_back_and_leaves_a_stopped_one() {
    let Some(mut lab) = Lab::new("b") else { return };
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();
    // An agent that does as Claude does when its terminal goes away or it's told to go: its SessionEnd hook says the
    // session ended, on its way out
    let agent = format!(
        "#!/bin/sh\necho fake agent up\necho start >> '{0}/starts-'$ACA_SESSION_ID\n\
         trap 'echo \"{{\\\"hook_event_name\\\":\\\"SessionEnd\\\",\\\"reason\\\":\\\"other\\\",\\\"session_id\\\":\\\"c1\\\"}}\" | \"$ACA_BIN\" hook claude; \
         echo end >> '{0}/ends-'$ACA_SESSION_ID; exit 0' HUP TERM\n\
         cat >> '{0}/typed-'$ACA_SESSION_ID <&0 &\nwait\n",
        proj.display()
    );
    std::fs::write(lab.home.join("agent.sh"), agent).unwrap();
    let (keeps, stops) = (lab.aca(&["new", "fake", dir, "-t", "keeps"]), lab.aca(&["new", "fake", dir, "-t", "stops"]));
    let (block, runner) = lab.at(&keeps);
    let (_, stopped_runner) = lab.at(&stops);
    wait_for("both agents to be up", || [&keeps, &stops].iter().all(|i| lab.lines(&format!("starts-{i}")).len() == 1));
    lab.aca(&["stop", &stops]);
    wait_for("the stopped one's runner to exit", || !alive(stopped_runner));

    // Tern dies and comes back: the running session is started again by Tern itself, in the same block, once; the list has
    // it running there again. Its agent said it ended when the terminal went away under it, and that isn't a stop. The
    // stopped one stays stopped, whatever Tern still had of its tab
    lab.restart_daemon();
    wait_for("the hung-up agent to have said it ended", || lab.lines(&format!("ends-{keeps}")).len() == 1);
    assert!(!alive(runner), "the runner hung up with its terminal is gone");
    wait_for("the runner to be back", || {
        let (b, r) = lab.at(&keeps);
        b == block && r != runner && alive(r)
    });
    wait_for("the agent to be started again", || lab.lines(&format!("starts-{keeps}")).len() == 2);
    let row = lab.row(&keeps);
    assert_eq!(row["pane"].as_str(), Some(block.as_str()), "{row}");
    assert!(!matches!(row["state"].as_str(), Some("stopped" | "exited")), "{row}");
    assert_eq!(lab.block(&block).unwrap().1, "keeps");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(lab.lines(&format!("starts-{keeps}")).len(), 2);
    assert_eq!(lab.lines(&format!("starts-{stops}")).len(), 1);
    let stopped = lab.row(&stops);
    assert!(matches!(stopped["state"].as_str(), Some("stopped" | "exited")), "{stopped}");
    assert!(!lab.aca_with(&[], &["send", &stops, "-m", "do not type into a restored shell"]).status.success());
}

#[test]
fn a_session_running_under_one_backend_isnt_started_under_the_other() {
    let Some(lab) = Lab::new("c") else { return };
    if !Command::new("tmux").arg("-V").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
        eprintln!("no tmux: skipped");
        return;
    }
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();
    let tmux = [("ACA_BACKEND", "tmux")];
    let said = |o: &std::process::Output| String::from_utf8_lossy(&o.stderr).into_owned();

    // Running in Tern: a caller in tmux sees its owner and doesn't start a second agent on it
    let in_tern = lab.aca(&["new", "fake", dir, "-t", "in tern"]);
    wait_for("the agent to be up", || lab.lines(&format!("starts-{in_tern}")).len() == 1);
    let o = lab.aca_with(&tmux, &["start", &in_tern]);
    assert!(!o.status.success() && said(&o).contains("already runs in tern"), "{}", said(&o));

    // Running in tmux: not started in Tern, by aca start or by a runner in a Tern block
    let o = lab.aca_with(&tmux, &["new", "fake", dir, "-t", "in tmux"]);
    assert!(o.status.success(), "{}", said(&o));
    let in_tmux = String::from_utf8_lossy(&o.stdout).trim().to_string();
    wait_for("the agent to be up", || lab.lines(&format!("starts-{in_tmux}")).len() == 1);
    let o = lab.aca_with(&[], &["start", &in_tmux]);
    assert!(!o.status.success() && said(&o).contains("already runs in tmux"), "{}", said(&o));
    // Asked by a program started from the Dock, whose PATH has none of the places tmux is installed to: seen all the same
    // (where this machine's tmux is in one of the usual places)
    if ["/usr/bin", "/opt/homebrew/bin", "/usr/local/bin"].iter().any(|d| std::path::Path::new(d).join("tmux").is_file()) {
        let o = lab.aca_with(&[("PATH", "/usr/bin:/bin")], &["start", &in_tmux]);
        assert!(!o.status.success() && said(&o).contains("already runs in tmux"), "{}", said(&o));
    }
    let line = format!(
        "exec /usr/bin/env ACA_HOME='{}' ACA_LANG=en ACA_TMUX_SOCKET='{}' PATH=\"$PATH\" '{}' tern-run {in_tmux}",
        lab.home.display(),
        lab.tmux,
        env!("CARGO_BIN_EXE_aca")
    );
    let o = lab.tern(&["new", "tab", "--cwd", dir, "--json", "--", &line]);
    assert!(o.status.success(), "{}", said(&o));
    let made: Value = serde_json::from_slice(&o.stdout).unwrap();
    let by_hand = made["block"].to_string();
    wait_for("the runner by hand to refuse", || lab.block(&by_hand).is_none_or(|(_, _, b)| b["exited"] == 1));
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(lab.lines(&format!("starts-{in_tern}")).len(), 1);
    assert_eq!(lab.lines(&format!("starts-{in_tmux}")).len(), 1);

    // A runner hung up with its terminal leaves its pid on the record, and the number goes to another process in time
    // (here: this test). That isn't the session running in Tern, and tmux's side starts it
    let (_, runner) = lab.at(&in_tern);
    lab.aca(&["stop", &in_tern]);
    wait_for("the runner to exit", || !alive(runner));
    let file = lab.home.join("state/run").join(format!("{in_tern}.json"));
    let mut state = lab.run_state(&in_tern);
    state["backend"] = serde_json::json!({ "kind": "tern", "pane": "1", "runner_pid": std::process::id(), "server": lab.socket() });
    std::fs::write(&file, state.to_string()).unwrap();
    let o = lab.aca_with(&tmux, &["start", &in_tern]);
    assert!(o.status.success(), "{}", said(&o));
    wait_for("the agent to be started in tmux", || lab.lines(&format!("starts-{in_tern}")).len() == 2);
}

/// A session that runs under tmux is shown in place by `tern go` without restarting, and comes over to Tern on `tern hop`
/// or `tern take`: stopped there, its pane gone, resumed here on its conversation; one in the middle of a turn stays where
/// it is, untouched, and the reason is said; afterwards tmux's side doesn't start it
#[test]
fn a_session_running_under_tmux_is_brought_over_when_nothing_is_lost() {
    let Some(lab) = Lab::new("t") else { return };
    if !Command::new("tmux").arg("-V").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
        eprintln!("no tmux: skipped");
        return;
    }
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();
    // An agent with a conversation to resume: it says where its record is, as Claude's SessionStart hook does, and notes
    // its own pid and what it was started with
    let agent = format!(
        "#!/bin/sh\nconv=conv-$ACA_SESSION_ID\n: >> '{0}/'$conv.jsonl\n\
         echo \"{{\\\"hook_event_name\\\":\\\"SessionStart\\\",\\\"source\\\":\\\"startup\\\",\\\"session_id\\\":\\\"$conv\\\",\\\"transcript_path\\\":\\\"{0}/$conv.jsonl\\\"}}\" | \"$ACA_BIN\" hook claude\n\
         echo fake agent up\necho $$ >> '{0}/pids-'$ACA_SESSION_ID\necho \"start $*\" >> '{0}/starts-'$ACA_SESSION_ID\nexec cat >> '{0}/typed-'$ACA_SESSION_ID\n",
        proj.display()
    );
    std::fs::write(lab.home.join("agent.sh"), agent).unwrap();
    let tmux = [("ACA_BACKEND", "tmux")];
    let said = |o: &std::process::Output| String::from_utf8_lossy(&o.stderr).into_owned();
    let new_in_tmux = |title: &str| {
        let o = lab.aca_with(&tmux, &["new", "fake", dir, "-t", title]);
        assert!(o.status.success(), "{}", said(&o));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let listed_from_tmux = |id: &str| {
        let o = lab.aca_with(&tmux, &["ls", "--json"]);
        let rows: Value = serde_json::from_slice(&o.stdout).unwrap();
        rows.as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone()
    };
    let in_tmux = |id: &str| {
        let row = listed_from_tmux(id);
        assert_eq!(row["backend"], "tmux", "{row}");
        row["state"].as_str().unwrap().to_string()
    };
    let moved_to_tern = |id: &str| {
        let row = listed_from_tmux(id);
        assert_eq!(row["backend"], "tern", "{row}");
        assert_eq!(row["pane"], lab.at(id).0, "{row}");
        assert!(!matches!(row["state"].as_str(), Some("stopped" | "exited" | "unknown")), "{row}");
    };
    let page = || -> Value { serde_json::from_str(&lab.aca(&["tern", "jump"])).expect("aca tern jump prints JSON") };
    let at = |v: &Value, id: &str| v["rows"].as_array().unwrap().iter().find(|r| r["id"] == id).map(|r| r["at"].clone()).unwrap();

    let (idle, busy) = (new_in_tmux("idle one"), new_in_tmux("busy one"));
    wait_for("both agents to be up", || [&idle, &busy].iter().all(|i| lab.lines(&format!("starts-{i}")).len() == 1));
    lab.hook(&busy, &format!(r#"{{"hook_event_name":"UserPromptSubmit","session_id":"conv-{busy}","prompt":"work"}}"#));
    wait_for("the busy one to read as running", || in_tmux(&busy) == "running");

    // From Tern both read as in tmux
    let v = page();
    assert_eq!((v["away"].as_u64(), at(&v, &idle).as_str(), at(&v, &busy).as_str()), (Some(2), Some("tmux"), Some("tmux")), "{v}");

    // All of them asked for: the idle one comes, the busy one stays and why is said
    let took: Value = serde_json::from_str(&lab.aca(&["tern", "take", "--all"])).unwrap();
    assert_eq!(took["moved"].as_array().map(|a| a.len()), Some(1), "{took}");
    assert_eq!(took["moved"][0]["id"], idle.as_str(), "{took}");
    assert_eq!(took["left"][0]["id"], busy.as_str(), "{took}");
    assert!(took["left"][0]["why"].as_str().unwrap().contains("isn't finished"), "{took}");

    // The one that came runs in a Tern block, resumed on its conversation, and is gone from tmux, where it isn't started
    // again
    let (_, runner) = lab.at(&idle);
    assert!(alive(runner), "{}", lab.run_state(&idle));
    wait_for("the agent to be started in Tern", || lab.lines(&format!("starts-{idle}")).len() == 2);
    assert!(
        lab.lines(&format!("starts-{idle}"))[1].contains(&format!("--resume conv-{idle}")),
        "{:?}",
        lab.lines(&format!("starts-{idle}"))
    );
    moved_to_tern(&idle);
    let o = lab.aca_with(&tmux, &["start", &idle]);
    assert!(!o.status.success() && said(&o).contains("already runs in tern"), "{}", said(&o));

    // The one that stayed wasn't touched: still its first start, still running in tmux, still not started in Tern
    assert_eq!(in_tmux(&busy), "running");
    let o = lab.aca_with(&[], &["start", &busy]);
    assert!(!o.status.success() && said(&o).contains("already runs in tmux"), "{}", said(&o));
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!((lab.lines(&format!("starts-{idle}")).len(), lab.lines(&format!("starts-{busy}")).len()), (2, 1));

    // Its turn over, `tern go` shows it in place through a Tern block attached to tmux without restarting or migrating it;
    // an explicit `tern hop` then brings it over and leaves nothing in tmux
    lab.hook(&busy, &format!(r#"{{"hook_event_name":"Stop","session_id":"conv-{busy}"}}"#));
    wait_for("the busy one to be done", || in_tmux(&busy) != "running");
    let tmux_out = |args: &[&str]| -> String {
        let mut c = Command::new("tmux");
        scrub(&mut c).args(["-u", "-L", lab.tmux.as_str()]).args(args);
        let o = c.output().unwrap();
        assert!(o.status.success(), "tmux {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let busy_tmux_pane = {
        let o = lab.aca_with(&tmux, &["ls", "--json"]);
        assert!(o.status.success(), "{}", said(&o));
        let rows: Value = serde_json::from_slice(&o.stdout).unwrap();
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == busy.as_str())
            .and_then(|r| r["pane"].as_str())
            .map(String::from)
            .unwrap()
    };
    let tmux_pane_info = |pane: &str| -> (String, u64) {
        let out = tmux_out(&["display-message", "-p", "-t", pane, "#{session_id} #{pane_pid}"]);
        let (sid, pid) = out.split_once(' ').expect("tmux display-message prints session_id and pane_pid");
        (sid.to_string(), pid.parse().unwrap())
    };
    let (busy_tmux_sid, busy_tmux_pane_pid) = tmux_pane_info(&busy_tmux_pane);
    let busy_pids_before = lab.lines(&format!("pids-{busy}"));
    assert_eq!(busy_pids_before.len(), 1, "{busy_pids_before:?}");
    let busy_agent_pid: u64 = busy_pids_before[0].parse().unwrap();
    assert!(alive(busy_tmux_pane_pid) && alive(busy_agent_pid), "original tmux processes must be alive");

    // `tern go` shows the tmux session in place: returns at=tmux, opens a live Tern viewer block attached to tmux, and
    // leaves original PIDs, start count and tmux ownership unchanged
    let went = lab.aca_json(&["tern", "go", &busy]);
    assert_eq!((went["id"].as_str(), went["at"].as_str()), (Some(busy.as_str()), Some("tmux")), "{went}");
    let viewer_block = went["pane"].as_str().unwrap_or_default().to_string();
    assert!(!viewer_block.is_empty(), "{went}");
    let (viewer_session, _, viewer) = lab.block(&viewer_block).expect("the tmux viewer block is in Tern");
    assert_eq!(viewer_session, lab.shown(), "{viewer}");
    assert!(viewer["exited"].is_null(), "{viewer}");
    assert_eq!(viewer["focused"], true, "{viewer}");
    let viewer_cmd = viewer["command"].as_str().unwrap_or_default();
    assert!(
        viewer_cmd.contains("attach-session") && viewer_cmd.contains(busy_tmux_pane.as_str()) && viewer_cmd.contains(lab.tmux.as_str()),
        "{viewer_cmd}"
    );
    wait_for("the Tern viewer block to attach to the tmux session", || {
        let block_pids = lab.process_pids(&viewer_block);
        if block_pids.is_empty() {
            return false;
        }
        let mut c = Command::new("tmux");
        scrub(&mut c).args([
            "-u",
            "-L",
            lab.tmux.as_str(),
            "list-clients",
            "-F",
            "#{client_pid} #{client_control_mode} #{session_id} #{pane_id}",
        ]);
        let Ok(co) = c.output() else { return false };
        if !co.status.success() {
            return false;
        }
        String::from_utf8_lossy(&co.stdout).lines().any(|line| {
            let mut parts = line.split_whitespace();
            let (Some(pid), Some(ctrl), Some(sid), Some(pane)) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
                return false;
            };
            let Ok(pid) = pid.parse::<u64>() else { return false };
            pid > 0 && ctrl == "0" && sid == busy_tmux_sid.as_str() && pane == busy_tmux_pane.as_str() && block_pids.contains(&pid)
        })
    });
    assert!(lab.block(&viewer_block).is_some_and(|(_, _, b)| b["exited"].is_null()), "the tmux viewer block should stay alive");
    assert_eq!(tmux_pane_info(&busy_tmux_pane), (busy_tmux_sid.clone(), busy_tmux_pane_pid));
    assert!(alive(busy_tmux_pane_pid) && alive(busy_agent_pid));
    assert_eq!(lab.lines(&format!("pids-{busy}")), [busy_agent_pid.to_string()]);
    assert_eq!(lab.lines(&format!("starts-{busy}")).len(), 1);
    let v = page();
    assert_eq!((v["away"].as_u64(), at(&v, &busy).as_str()), (Some(1), Some("tmux")), "{v}");
    assert!(!matches!(in_tmux(&busy).as_str(), "stopped" | "exited"), "busy should still run in tmux");
    assert_ne!(lab.run_state(&busy)["backend"]["kind"].as_str(), Some("tern"), "{}", lab.run_state(&busy));
    let o = lab.aca_with(&[], &["start", &busy]);
    assert!(!o.status.success() && said(&o).contains("already runs in tmux"), "{}", said(&o));

    // Explicit `tern hop` brings it over to Tern: returns to=tern, starts a runner in a new block, resumes the conversation,
    // and leaves nothing in tmux
    let hopped = lab.aca_json(&["tern", "hop", &busy]);
    assert_eq!((hopped["id"].as_str(), hopped["to"].as_str()), (Some(busy.as_str()), Some("tern")), "{hopped}");
    let (block, runner) = lab.at(&busy);
    assert!(
        alive(runner) && hopped["pane"].as_str() == Some(block.as_str()) && block != viewer_block,
        "{hopped} {}",
        lab.run_state(&busy)
    );
    wait_for("the second agent to be started in Tern", || lab.lines(&format!("starts-{busy}")).len() == 2);
    assert!(
        lab.lines(&format!("starts-{busy}"))[1].contains(&format!("--resume conv-{busy}")),
        "{:?}",
        lab.lines(&format!("starts-{busy}"))
    );
    let busy_pids_after = lab.lines(&format!("pids-{busy}"));
    assert_eq!(busy_pids_after.len(), 2, "{busy_pids_after:?}");
    assert_ne!(busy_pids_after[1], busy_agent_pid.to_string(), "{busy_pids_after:?}");
    wait_for("the original tmux agent to exit", || !alive(busy_agent_pid));
    moved_to_tern(&busy);
    let o = lab.aca_with(&tmux, &["start", &busy]);
    assert!(!o.status.success() && said(&o).contains("already runs in tern"), "{}", said(&o));
    assert_eq!(page()["away"].as_u64(), Some(0));

    // One whose agent exited in tmux keeps its pane there. Started in Tern, it isn't started in that pane as well
    let exited = new_in_tmux("exited one");
    wait_for("the third agent to be up", || lab.lines(&format!("starts-{exited}")).len() == 1);
    let o = lab.aca_with(&tmux, &["ls", "--json"]);
    let rows: Value = serde_json::from_slice(&o.stdout).unwrap();
    let pane =
        rows.as_array().unwrap().iter().find(|r| r["id"] == exited.as_str()).map(|r| r["pane"].as_str().unwrap().to_string()).unwrap();
    let typed = Command::new("tmux").args(["-L", &lab.tmux, "send-keys", "-t", &pane, "C-d"]).env_remove("TMUX").status();
    assert!(typed.is_ok_and(|s| s.success()));
    wait_for("its agent to have exited, the pane left", || in_tmux(&exited) == "exited");
    lab.aca(&["start", &exited]);
    wait_for("it to be started in Tern", || lab.lines(&format!("starts-{exited}")).len() == 2);
    let o = lab.aca_with(&tmux, &["start", &exited]);
    assert!(!o.status.success() && said(&o).contains("already runs in tern"), "{}", said(&o));
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(lab.lines(&format!("starts-{exited}")).len(), 2);
}

/// What the Tern plugin asks aca for (`aca tern …`): the jump page with its letters, pins, going to a stopped one, a new one
/// where the block asked from is
#[test]
fn the_plugins_page_has_letters_that_stay_and_going_starts_a_stopped_session() {
    let Some(lab) = Lab::new("p") else { return };
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();
    let page = |args: &[&str]| -> Vec<Value> {
        let mut all = vec!["tern", "jump"];
        all.extend_from_slice(args);
        let v: Value = serde_json::from_str(&lab.aca(&all)).expect("aca tern jump prints JSON");
        v["rows"].as_array().cloned().unwrap_or_default()
    };
    let of = |rows: &[Value], id: &str| rows.iter().find(|r| r["id"] == id).cloned().unwrap_or(Value::Null);
    let (one, two) = (lab.aca(&["new", "fake", dir, "-t", "one", "-g", "work"]), lab.aca(&["new", "fake", dir, "-t", "two"]));
    let (block_one, _) = lab.at(&one);
    let (block_two, runner_two) = lab.at(&two);

    // Both run: both on the page with a letter each, in their blocks
    let rows = page(&[]);
    let (a, b) = (of(&rows, &one), of(&rows, &two));
    assert_eq!((a["part"].as_str(), b["part"].as_str()), (Some("recent"), Some("recent")), "{rows:?}");
    assert_eq!((a["pane"].as_str(), b["pane"].as_str()), (Some(block_one.as_str()), Some(block_two.as_str())));
    let (key_one, key_two) = (a["key"].as_str().unwrap().to_string(), b["key"].as_str().unwrap().to_string());
    assert!(key_one.len() == 1 && key_two.len() == 1 && key_one != key_two, "{rows:?}");

    // Going to a block puts its session first among the recent ones; the letters stay
    let rows = page(&["--visit", &block_one]);
    assert_eq!(rows[0]["id"], one.as_str(), "{rows:?}");
    assert_eq!((of(&rows, &one)["key"].as_str(), of(&rows, &two)["key"].as_str()), (Some(key_one.as_str()), Some(key_two.as_str())));

    // Pinned: first, and still on the page with its letter once it is stopped; the other one stopped is found without one
    let pinned: Value = serde_json::from_str(&lab.aca(&["tern", "pin", "--from", &block_two])).unwrap();
    assert_eq!((pinned["id"].as_str(), pinned["pinned"].as_bool()), (Some(two.as_str()), Some(true)));
    lab.aca(&["stop", &two]);
    lab.aca(&["stop", &one]);
    wait_for("the runners to exit", || !alive(runner_two) && matches!(lab.row(&one)["state"].as_str(), Some("stopped" | "exited")));
    let rows = page(&[]);
    let (a, b) = (of(&rows, &one), of(&rows, &two));
    assert_eq!(
        (b["part"].as_str(), b["key"].as_str(), b["state"].as_str()),
        (Some("pin"), Some(key_two.as_str()), Some("stopped")),
        "{rows:?}"
    );
    assert_eq!((a["part"].as_str(), a["key"].as_str(), a["pane"].as_str()), (Some("rest"), Some(""), Some("")), "{rows:?}");

    // Going to a stopped one starts it: a new block, its agent started a second time
    let went: Value = serde_json::from_str(&lab.aca(&["tern", "go", &two])).unwrap();
    let (again, runner) = lab.at(&two);
    assert!(alive(runner) && again != block_two, "{}", lab.run_state(&two));
    assert_eq!(went["pane"].as_str(), Some(again.as_str()));
    wait_for("the agent to start again", || lab.lines(&format!("starts-{two}")).len() == 2);

    // A new one asked for from a session's block: in that session's directory and group, so in its Tern session
    lab.aca(&["start", &one]);
    let (block_one, _) = lab.at(&one);
    let menu: Value = serde_json::from_str(&lab.aca(&["tern", "menu", "--from", &block_one])).unwrap();
    // The directory as the session has it: with the links in the path followed (/var → /private/var)
    assert_eq!(menu["dir"].as_str().map(PathBuf::from), std::fs::canonicalize(&proj).ok(), "{menu}");
    assert_eq!(menu["group"].as_str(), Some("work"), "{menu}");
    assert!(menu["items"].as_array().is_some_and(|i| i.iter().any(|x| x["arg"] == "fake")), "{menu}");
    let made: Value = serde_json::from_str(&lab.aca(&["tern", "new", "fake", "--from", &block_one])).unwrap();
    let new = made["id"].as_str().unwrap().to_string();
    assert_eq!(lab.block(made["pane"].as_str().unwrap()).unwrap().0, "work");
    assert_eq!(lab.row(&new)["group"].as_str(), Some("work"), "{}", lab.row(&new));

    // From a plain shell: in a Tern session named after one of your groups, that group (one group, one Tern session)
    let shell = |at: &[&str]| -> String {
        let o = lab.tern(&[&["new"], at, &["--json"]].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice::<Value>(&o.stdout).unwrap()["block"].to_string()
    };
    let in_work = shell(&["tab", "work", "--cwd", dir]);
    let made: Value = serde_json::from_str(&lab.aca(&["tern", "new", "fake", "--from", &in_work])).unwrap();
    let new = made["id"].as_str().unwrap().to_string();
    assert_eq!((lab.block(made["pane"].as_str().unwrap()).unwrap().0.as_str(), lab.row(&new)["group"].as_str()), ("work", Some("work")));
    // In one that isn't a group: the directory decides, as `aca new -g .` does (a group named after it, made with this as its
    // directory), and the tab opens in that group's Tern session
    let other = lab.home.join("lone");
    std::fs::create_dir_all(&other).unwrap();
    let in_scratch = shell(&["session", "scratch", "--cwd", other.to_str().unwrap()]);
    let menu: Value = serde_json::from_str(&lab.aca(&["tern", "menu", "--from", &in_scratch])).unwrap();
    assert_eq!(menu["group"].as_str(), Some("lone"), "{menu}");
    let made: Value = serde_json::from_str(&lab.aca(&["tern", "new", "fake", "--from", &in_scratch])).unwrap();
    let new = made["id"].as_str().unwrap().to_string();
    assert_eq!((lab.block(made["pane"].as_str().unwrap()).unwrap().0.as_str(), lab.row(&new)["group"].as_str()), ("lone", Some("lone")));
    // Another directory given (the picker's "换目录…"): that directory decides, not the block's session
    let made: Value =
        serde_json::from_str(&lab.aca(&["tern", "new", "fake", "--from", &in_work, "--dir", other.to_str().unwrap()])).unwrap();
    assert_eq!(lab.row(made["id"].as_str().unwrap())["group"].as_str(), Some("lone"));
    // A group the directory names, as `aca new -g .` finds one, comes before the name of the Tern session it is in: its own
    // directory, and a directory named after a group of yours, even inside another group's (aca's own rule)
    let astray = shell(&["tab", "work", "--cwd", other.to_str().unwrap()]);
    let menu: Value = serde_json::from_str(&lab.aca(&["tern", "menu", "--from", &astray])).unwrap();
    assert_eq!(menu["group"].as_str(), Some("lone"), "{menu}");
    lab.aca(&["new", "fake", dir, "-g", "inner"]);
    let inner = other.join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    let deep = shell(&["tab", "work", "--cwd", inner.to_str().unwrap()]);
    let made: Value = serde_json::from_str(&lab.aca(&["tern", "new", "fake", "--from", &deep])).unwrap();
    assert_eq!(lab.row(made["id"].as_str().unwrap())["group"].as_str(), Some("inner"));
    // Short of one, the Tern session's name, and a group's own directory around it after that
    let nowhere = lab.home.join("nowhere");
    std::fs::create_dir_all(&nowhere).unwrap();
    let plain = shell(&["tab", "work", "--cwd", nowhere.to_str().unwrap()]);
    let menu: Value = serde_json::from_str(&lab.aca(&["tern", "menu", "--from", &plain])).unwrap();
    assert_eq!(menu["group"].as_str(), Some("work"), "{menu}");
}

#[test]
fn an_agent_started_by_hand_is_adopted_where_it_runs_and_its_shell_is_left_to_you() {
    let Some(lab) = Lab::new("h") else { return };
    let dir = lab.home.join("proj");
    let dir = dir.to_str().unwrap();
    // A program named claude (it only waits), as a Claude typed into a shell or opened by Tern as a block's program. Built
    // here: a copy of the system's sleep is killed on start (a platform binary out of place)
    let bin = lab.home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("wait.c"), "#include <unistd.h>\nint main(void) { sleep(600); return 0; }\n").unwrap();
    let cc = Command::new("cc").arg("-o").arg(bin.join("claude")).arg(bin.join("wait.c")).status();
    assert!(cc.is_ok_and(|s| s.success()), "cc couldn't build the stand-in agent");
    let claude = bin.join("claude").display().to_string();
    // A Tern session to open tabs in (a fresh daemon has none)
    assert!(lab.tern(&["new", "session", "work", "--cwd", dir, "--json", "--", "exec cat"]).status.success());
    let open = |line: &str| -> String {
        let o = lab.tern(&["new", "tab", "work", "--cwd", dir, "--json", "--", line]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice::<Value>(&o.stdout).unwrap()["block"].to_string()
    };
    // The agent's pid: the block's program when that is it, else the claude under it
    let agent_in = |block: &str| -> u64 {
        let o = lab.tern(&["process", block, "--json"]);
        let child = &serde_json::from_slice::<Value>(&o.stdout).unwrap_or(Value::Null)["child"];
        let pid = child["pid"].as_u64().unwrap_or(0);
        if pid == 0 || child["name"] == "claude" {
            return pid;
        }
        let o = Command::new("pgrep").args(["-P", &pid.to_string(), "-x", "claude"]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).lines().next().and_then(|l| l.trim().parse().ok()).unwrap_or(0)
    };
    let screen = |block: &str| String::from_utf8_lossy(&lab.tern(&["capture", block]).stdout).into_owned();
    // In a shell: the agent first, what stays after it (the shell, here cat) once it's gone
    let typed = open(&format!("'{claude}' 600; echo agent gone; exec cat"));
    wait_for("the agent to run", || agent_in(&typed) != 0);

    // Listed as adoptable, and the jump page over it offers it
    let listed = || -> Value { serde_json::from_str(&lab.aca(&["adopt", "--json"])).unwrap() };
    wait_for("it to be listed", || listed().as_array().unwrap().iter().any(|p| p["pane"] == typed.as_str()));
    let page: Value = serde_json::from_str(&lab.aca(&["tern", "jump", "--from", &typed])).unwrap();
    assert_eq!((page["adopt"]["pane"].as_str(), page["adopt"]["tool"].as_str()), (Some(typed.as_str()), Some("claude")), "{page}");

    // Adopted as the fake tool (so that starting it again doesn't start a real Claude): its block and the agent's process are
    // recorded, no runner; it runs there, and its tab, which had no name, takes the title (the directory's)
    let agent = agent_in(&typed);
    let adopted: Value = serde_json::from_str(&lab.aca(&["adopt", &typed, "--as", "fake", "--json"])).unwrap();
    let id = adopted[0]["id"].as_str().unwrap().to_string();
    let b = lab.run_state(&id)["backend"].clone();
    assert_eq!((b["pane"].as_str(), b["agent_pid"].as_u64(), b["runner_pid"].as_u64()), (Some(typed.as_str()), Some(agent), None), "{b}");
    let row = lab.row(&id);
    assert_eq!(row["pane"].as_str(), Some(typed.as_str()), "{row}");
    assert!(!matches!(row["state"].as_str(), Some("stopped" | "exited")), "{row}");
    assert_eq!(lab.block(&typed).unwrap().1, "proj");
    // Now aca's: nothing more to offer or adopt there
    let page: Value = serde_json::from_str(&lab.aca(&["tern", "jump", "--from", &typed])).unwrap();
    assert!(page["adopt"].is_null() && page["rows"].as_array().unwrap().iter().any(|r| r["id"] == id.as_str()), "{page}");
    assert!(!lab.aca_with(&[], &["adopt", &typed]).status.success());

    // stop: the agent goes, the shell it was typed into stays
    lab.aca(&["stop", &id]);
    wait_for("the agent to exit", || !alive(agent));
    assert!(matches!(lab.row(&id)["state"].as_str(), Some("stopped" | "exited")), "{}", lab.row(&id));
    wait_for("the shell to go on", || screen(&typed).contains("agent gone"));
    assert!(lab.block(&typed).is_some_and(|(_, _, b)| b["exited"].is_null()));
    // start: a new tab in the same Tern session, with a runner; the old block is still yours
    lab.aca(&["start", &id]);
    let (again, runner) = lab.at(&id);
    assert!(alive(runner) && again != typed, "{}", lab.run_state(&id));
    assert_eq!(lab.block(&again).unwrap().0, lab.block(&typed).unwrap().0);
    assert!(lab.run_state(&id)["backend"]["agent_pid"].is_null(), "{}", lab.run_state(&id));
    wait_for("the fake agent to start", || lab.lines(&format!("starts-{id}")).len() == 1);
    assert!(lab.block(&typed).is_some_and(|(_, _, b)| b["exited"].is_null()));
    lab.aca(&["rm", &id]);
    wait_for("the runner to exit", || !alive(runner));
    assert!(lab.block(&typed).is_some_and(|(_, _, b)| b["exited"].is_null()), "the shell was closed");

    // The agent as a block's own program, adopted from the plugin's verb: deleted, its block goes with it
    let own = open(&format!("exec '{claude}' 600"));
    wait_for("the agent to run", || agent_in(&own) != 0);
    let agent = agent_in(&own);
    let made: Value = serde_json::from_str(&lab.aca(&["tern", "adopt", "--from", &own])).unwrap();
    let id = made["id"].as_str().unwrap().to_string();
    assert_eq!(made["who"].as_str(), Some("claude"), "{made}");
    lab.aca(&["rm", &id]);
    wait_for("the agent to exit", || !alive(agent));
    wait_for("its block to close", || lab.block(&own).is_none());
    // A plain shell isn't made a session from there; and letting go of an adopted one leaves its agent running
    let plain = open("exec cat");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!lab.aca_with(&[], &["tern", "adopt", "--from", &plain]).status.success());
    let held = open(&format!("exec '{claude}' 600"));
    wait_for("the agent to run", || agent_in(&held) != 0);
    let agent = agent_in(&held);
    let made: Value = serde_json::from_str(&lab.aca(&["tern", "adopt", "--from", &held])).unwrap();
    let id = made["id"].as_str().unwrap().to_string();
    lab.aca(&["release", &id]);
    assert!(alive(agent) && lab.block(&held).is_some() && lab.run_state(&id).is_null());
    unsafe { libc_kill(agent as i32, 15) };
}

/// Verifies the visible Tern session, tab count, and focused live block directly from `tern inspect --json`.
fn check_front(world: &Value, session: &str, tabs: usize, front_block: &str) -> Result<(), String> {
    let sessions = world["sessions"].as_array().ok_or_else(|| format!("missing sessions array: {world}"))?;
    let shown_sessions: Vec<&Value> = sessions.iter().filter(|s| s["shown"] == true).collect();
    if shown_sessions.len() != 1 {
        return Err(format!("expected 1 shown session, got {}: {world}", shown_sessions.len()));
    }
    let s = shown_sessions[0];
    let got_name = s["name"].as_str().unwrap_or_default();
    if got_name != session {
        return Err(format!("expected shown session {session:?}, got {got_name:?}"));
    }
    let stabs = s["tabs"].as_array().ok_or_else(|| format!("missing tabs array in {s}"))?;
    if stabs.len() != tabs {
        return Err(format!("expected {tabs} tabs in {session:?}, got {}", stabs.len()));
    }
    let shown_tabs: Vec<&Value> = stabs.iter().filter(|t| t["shown"] == true).collect();
    if shown_tabs.len() != 1 {
        return Err(format!("expected 1 shown tab in {session:?}, got {}: {s}", shown_tabs.len()));
    }
    let blocks = shown_tabs[0]["blocks"].as_array().ok_or_else(|| format!("missing blocks array in {}", shown_tabs[0]))?;
    let focused: Vec<&Value> = blocks.iter().filter(|b| b["focused"] == true).collect();
    if focused.len() != 1 {
        return Err(format!("expected 1 focused block in shown tab, got {}: {}", focused.len(), shown_tabs[0]));
    }
    let b = focused[0];
    let got_block = b["id"].as_u64().map(|n| n.to_string()).unwrap_or_default();
    if got_block != front_block {
        return Err(format!("expected focused block {front_block:?}, got {got_block:?}"));
    }
    if !b["exited"].is_null() {
        return Err(format!("focused block {front_block:?} exited with {}", b["exited"]));
    }
    Ok(())
}

/// Capability probe (isolated Tern daemon + CLI): creates same-group A/B/C fake sessions and confirms adding tabs keeps
/// focus on A (A*, A* B, A* B C) while CLI rejects unsupported `--no-focus` and `park`, switches across A/B/C for 10 rounds
/// via `aca tern go` and returns to A while directly checking `tern inspect --json` (visible session, tab count, block id,
/// focus) and `tern process --json` (PIDs), checks layout/target counterexamples, verifies isolated `tern plugin` dir/list,
/// and probes daemon restart reconnect. Dual real GUI windows and `window.luau` plugin layout APIs are not covered by a
/// headless daemon test.
#[test]
fn v03_v2_window_layout() {
    let Some(mut lab) = Lab::new("v2w") else { return };
    lab.install_pid_agent();
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();

    // Isolated plugin CLI check: plugin dir stays inside this lab and starts empty with no problems
    let pdir_out = lab.tern(&["plugin", "dir", "--json"]);
    assert!(pdir_out.status.success(), "{}", String::from_utf8_lossy(&pdir_out.stderr));
    let pdir_json: Value = serde_json::from_slice(&pdir_out.stdout).unwrap();
    let pdir = PathBuf::from(pdir_json["dir"].as_str().unwrap_or_default());
    assert_eq!(
        pdir.parent().and_then(|p| std::fs::canonicalize(p).ok()),
        std::fs::canonicalize(lab.home.join("tern")).ok(),
        "{pdir_json}"
    );
    assert_eq!(pdir.file_name().and_then(|n| n.to_str()), Some("plugins"), "{pdir_json}");
    let plist_out = lab.tern(&["plugin", "list", "--json"]);
    assert!(plist_out.status.success(), "{}", String::from_utf8_lossy(&plist_out.stderr));
    let plist: Value = serde_json::from_slice(&plist_out.stdout).unwrap();
    assert_eq!(plist["plugins"].as_array().map(Vec::len), Some(0), "{plist}");
    assert_eq!(plist["problems"].as_array().map(Vec::len), Some(0), "{plist}");

    // Create A, verify single-tab focus, and confirm CLI rejects unsupported --no-focus flag without altering layout
    let (id_a, block_a, runner_a, pid_a) = lab.spawn_pid_session("proc-a", "v2grp");
    check_front(&lab.inspect(), "v2grp", 1, &block_a).unwrap();
    let silent_try = lab.tern(&["new", "tab", "v2grp", "--no-focus", "--cwd", dir, "--json", "--", "exec cat"]);
    assert!(!silent_try.status.success(), "CLI unexpectedly accepted --no-focus");
    check_front(&lab.inspect(), "v2grp", 1, &block_a).unwrap();

    // Create B and C in the same group: new tabs keep focus on A while tab count grows (A*, A* B, A* B C)
    let (id_b, block_b, runner_b, pid_b) = lab.spawn_pid_session("proc-b", "v2grp");
    check_front(&lab.inspect(), "v2grp", 2, &block_a).unwrap();
    let (id_c, block_c, runner_c, pid_c) = lab.spawn_pid_session("proc-c", "v2grp");
    let world = lab.inspect();
    check_front(&world, "v2grp", 3, &block_a).unwrap();
    assert!(block_a != block_b && block_b != block_c && block_a != block_c);
    assert!(runner_a != runner_b && runner_b != runner_c && runner_a != runner_c);
    assert!(pid_a != pid_b && pid_b != pid_c && pid_a != pid_c);
    assert!(world["detached"].as_array().is_some_and(|d| d.is_empty()), "{world}");

    // CLI lacks park/unpark unmount verb; rejecting it keeps detached empty and focus on A
    assert!(!lab.tern(&["park", block_c.as_str()]).status.success(), "CLI unexpectedly accepted park");
    check_front(&lab.inspect(), "v2grp", 3, &block_a).unwrap();

    // Counterexamples: unselected B/C, wrong tab count, wrong session, and invalid CLI focus target must be detected
    assert!(check_front(&world, "v2grp", 3, &block_b).is_err(), "unselected block B must fail check_front");
    assert!(check_front(&world, "v2grp", 3, &block_c).is_err(), "unselected block C must fail check_front");
    assert!(check_front(&world, "v2grp", 2, &block_a).is_err(), "wrong tab count must fail check_front");
    assert!(check_front(&world, "other", 3, &block_a).is_err(), "wrong session name must fail check_front");
    assert!(!lab.tern(&["focus", "999999999"]).status.success(), "focusing nonexistent block must fail");
    check_front(&lab.inspect(), "v2grp", 3, &block_a).unwrap();

    // Rapid switching A -> B -> C across 10 rounds and return to A via `aca tern go`, verifying visible tab, focus and PIDs
    let trio = [
        (id_a.as_str(), block_a.as_str(), runner_a, pid_a),
        (id_b.as_str(), block_b.as_str(), runner_b, pid_b),
        (id_c.as_str(), block_c.as_str(), runner_c, pid_c),
    ];
    for _ in 0..10 {
        for &(id, block, _, _) in &trio {
            let went = lab.aca_json(&["tern", "go", id]);
            assert_eq!((went["id"].as_str(), went["pane"].as_str()), (Some(id), Some(block)), "{went}");
            check_front(&lab.inspect(), "v2grp", 3, block).unwrap();
        }
    }
    let returned = lab.aca_json(&["tern", "go", id_a.as_str()]);
    assert_eq!((returned["id"].as_str(), returned["pane"].as_str()), (Some(id_a.as_str()), Some(block_a.as_str())), "{returned}");
    let after_switch = lab.inspect();
    check_front(&after_switch, "v2grp", 3, &block_a).unwrap();
    let tab_names: Vec<&str> = after_switch["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "v2grp")
        .and_then(|s| s["tabs"].as_array())
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(tab_names, ["proc-a", "proc-b", "proc-c"], "{after_switch}");
    for &(id, block, runner, pid) in &trio {
        lab.assert_pid_session_intact(id, block, runner, pid);
    }

    // Daemon disconnect and reconnect: Tern restores all three tabs in the same block ids with fresh live runners
    lab.restart_daemon();
    for &(id, block, old_runner, _) in &trio {
        wait_for("the runner to come back in the same block", || {
            let (b, r) = lab.at(id);
            b.as_str() == block && r != old_runner && alive(r) && !alive(old_runner)
        });
        wait_for("the agent to start a second time after daemon restart", || lab.lines(&format!("starts-{id}")).len() == 2);
    }
    let back = lab.aca_json(&["tern", "go", id_b.as_str()]);
    assert_eq!((back["id"].as_str(), back["pane"].as_str()), (Some(id_b.as_str()), Some(block_b.as_str())), "{back}");
    check_front(&lab.inspect(), "v2grp", 3, &block_b).unwrap();
}

/// Capability probe (isolated Tern daemon + CLI): closes a focused target block and later an entire Tern session, attempts
/// stale `tern focus` and target operations against the lost handles, verifies failure and confirms surviving sessions,
/// PIDs, I/O and visible layout stay intact. Does not touch any user window.
#[test]
fn v03_v2_lost_window() {
    let Some(lab) = Lab::new("v2x") else { return };
    lab.install_pid_agent();

    let (keep_a, block_a, runner_a, pid_a) = lab.spawn_pid_session("keep-a", "keep");
    let (victim, block_v, runner_v, pid_v) = lab.spawn_pid_session("victim", "keep");
    let (other_b, block_b, runner_b, pid_b) = lab.spawn_pid_session("other-b", "other");

    // Focus the soon-to-be-closed victim tab in "keep"
    let went_v = lab.aca_json(&["tern", "go", victim.as_str()]);
    assert_eq!(went_v["pane"].as_str(), Some(block_v.as_str()), "{went_v}");
    check_front(&lab.inspect(), "keep", 2, &block_v).unwrap();

    // Close the focused target block directly, then attempt stale focus and operations against the lost block
    let closed = lab.tern(&["close", block_v.as_str()]);
    assert!(closed.status.success(), "{}", String::from_utf8_lossy(&closed.stderr));
    wait_for("the closed block and its processes to disappear", || {
        lab.block(&block_v).is_none() && !alive(runner_v) && !alive(pid_v)
    });
    for args in [
        &["focus", block_v.as_str()][..],
        &["focus", "999999999"][..],
        &["process", block_v.as_str(), "--json"][..],
        &["close", block_v.as_str()][..],
    ] {
        let o = lab.tern(args);
        let msg = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(!o.status.success(), "stale command {args:?} unexpectedly succeeded: {msg}");
        assert!(!msg.trim().is_empty(), "stale command {args:?} should emit a diagnostic");
    }
    assert!(matches!(lab.row(&victim)["state"].as_str(), Some("stopped" | "exited")), "{}", lab.row(&victim));

    // Surviving visible layout in "keep" falls back cleanly to keep_a; keep_a and other_b stay untouched and responsive
    check_front(&lab.inspect(), "keep", 1, &block_a).unwrap();
    assert!(check_front(&lab.inspect(), "keep", 2, &block_a).is_err(), "stale tab count must be rejected");
    assert!(check_front(&lab.inspect(), "keep", 1, &block_v).is_err(), "lost block must not read as focused");
    for (id, block, runner, pid) in [
        (keep_a.as_str(), block_a.as_str(), runner_a, pid_a),
        (other_b.as_str(), block_b.as_str(), runner_b, pid_b),
    ] {
        lab.assert_pid_session_intact(id, block, runner, pid);
        assert!(!matches!(lab.row(id)["state"].as_str(), Some("stopped" | "exited")), "{}", lab.row(id));
    }
    assert!(lab.tern(&["focus", &block_b]).status.success());
    lab.aca(&["send", keep_a.as_str(), "-m", "surviving keep-a"]);
    wait_for("keep_a to receive input after victim closed", || {
        lab.lines(&format!("typed-{keep_a}")).iter().any(|l| l.contains("surviving keep-a"))
    });
    let to_other = lab.aca_json(&["tern", "go", other_b.as_str()]);
    assert_eq!(to_other["pane"].as_str(), Some(block_b.as_str()), "{to_other}");
    check_front(&lab.inspect(), "other", 1, &block_b).unwrap();
    let back_keep = lab.aca_json(&["tern", "go", keep_a.as_str()]);
    assert_eq!(back_keep["pane"].as_str(), Some(block_a.as_str()), "{back_keep}");
    check_front(&lab.inspect(), "keep", 1, &block_a).unwrap();

    // Kill the entire "other" Tern session: stale focus on its lost block fails while "keep" and keep_a stay intact
    let killed = lab.tern(&["kill", "session", "other"]);
    assert!(killed.status.success(), "{}", String::from_utf8_lossy(&killed.stderr));
    wait_for("the killed session's block and processes to disappear", || {
        lab.block(&block_b).is_none() && !alive(runner_b) && !alive(pid_b)
    });
    assert!(!lab.tern(&["focus", block_b.as_str()]).status.success(), "stale focus on killed session's block must fail");
    assert!(!lab.tern(&["kill", "session", "other"]).status.success(), "re-killing gone session must fail");
    let after_kill = lab.inspect();
    check_front(&after_kill, "keep", 1, &block_a).unwrap();
    assert!(check_front(&after_kill, "other", 1, &block_b).is_err(), "killed session must fail check_front");
    assert!(!after_kill["sessions"].as_array().unwrap().iter().any(|s| s["name"] == "other"), "{after_kill}");
    lab.assert_pid_session_intact(&keep_a, &block_a, runner_a, pid_a);
    lab.focus_observer();
    lab.aca(&["send", keep_a.as_str(), "-m", "after kill other"]);
    wait_for("keep_a to receive input after other session killed", || {
        lab.lines(&format!("typed-{keep_a}")).iter().any(|l| l.contains("after kill other"))
    });

    // Recovery: `aca tern go` on the lost victim starts it in a new block of "keep" without disturbing keep_a
    let recovered = lab.aca_json(&["tern", "go", victim.as_str()]);
    let (new_v_block, new_v_runner) = lab.at(&victim);
    assert!(
        alive(new_v_runner) && new_v_block != block_v && recovered["pane"].as_str() == Some(new_v_block.as_str()),
        "{recovered} {}",
        lab.run_state(&victim)
    );
    wait_for("the recovered victim agent to start again", || lab.lines(&format!("starts-{victim}")).len() == 2);
    check_front(&lab.inspect(), "keep", 2, &new_v_block).unwrap();
    lab.assert_pid_session_intact(&keep_a, &block_a, runner_a, pid_a);
}

// Direct sends follow the verified owner. Starting in another backend still requires explicit handover.
#[test]
fn v03_b1_mixed_backends() {
    let Some(lab) = Lab::new("b1") else { return };
    lab.install_pid_agent();
    let (a, block, runner, pid) = lab.spawn_pid_session("tern-a", "mixed");
    let (b, peer, other, _) = lab.spawn_pid_session("tern-b", "mixed");
    let tmux = [("ACA_BACKEND", "tmux")];
    let run = |env: &[(&str, &str)], args: &[&str]| {
        let out = lab.aca_with(env, args);
        assert!(out.status.success(), "aca {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let id = run(&tmux, &["new", "fake", lab.home.join("proj").to_str().unwrap(), "-t", "tmux"]);
    wait_for("tmux agent", || lab.lines(&format!("starts-{id}")).len() == 1);
    let typed = |id: &str| lab.lines(&format!("typed-{id}"));
    lab.focus_observer();
    run(&tmux, &["send", &a, "-m", "to-tern"]);
    run(&[], &["send", &id, "-m", "to-tmux"]);
    wait_for("delivery to each owner", || typed(&a) == ["to-tern"] && typed(&id) == ["to-tmux"]);

    let file = lab.home.join("state/run").join(format!("{a}.json"));
    let original = lab.run_state(&a);
    let mut mismatch = original.clone();
    mismatch["backend"]["server"] = serde_json::json!(lab.home.join("absent.sock"));
    std::fs::write(&file, mismatch.to_string()).unwrap();
    let offline = lab.aca_with(&[], &["send", &a, "-m", "wrong-server"]);
    let start = lab.aca_with(&[], &["start", &a]);
    let mut reused = original.clone();
    reused["backend"]["pane"] = serde_json::json!(peer);
    std::fs::write(&file, reused.to_string()).unwrap();
    let wrong = lab.aca_with(&[], &["send", &a, "-m", "wrong-block"]);
    std::fs::write(&file, original.to_string()).unwrap();
    assert!(!offline.status.success() && !start.status.success() && !wrong.status.success(), "{offline:?} {start:?} {wrong:?}");
    lab.aca(&["send", &a, "-m", "still-a"]);
    lab.aca(&["send", &b, "-m", "still-b"]);
    wait_for("verified deliveries", || typed(&a).contains(&"still-a".to_owned()) && typed(&b).contains(&"still-b".to_owned()));
    assert_eq!(typed(&a), ["to-tern", "still-a"]);
    assert_eq!(typed(&b), ["still-b"]);
    assert_eq!(typed(&id), ["to-tmux"]);
    assert_eq!(lab.at(&a), (block, runner));
    assert_eq!(lab.at(&b), (peer, other));
    assert!(alive(pid) && alive(runner) && alive(other));
    for session in [&a, &b, &id] {
        assert_eq!(lab.lines(&format!("starts-{session}")).len(), 1);
    }
}

#[test]
fn v03_b1_unverifiable_run() {
    let Some(lab) = Lab::new("b1bad") else { return };
    lab.install_pid_agent();
    let (id, block, runner, pid) = lab.spawn_pid_session("active", "broken");
    let file = lab.home.join("state/run").join(format!("{id}.json"));
    let original = lab.run_state(&id);
    let mut no_pid = original.clone();
    no_pid["backend"]["runner_pid"] = Value::Null;
    for (backend, data) in [("tmux", "{".to_owned()), ("tern", no_pid.to_string())] {
        std::fs::write(&file, &data).unwrap();
        let out = lab.aca_with(&[("ACA_BACKEND", backend)], &["start", &id]);
        assert!(!out.status.success(), "{backend} relaunched an unverifiable session: {out:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), data);
        assert!(alive(runner) && alive(pid) && lab.process_pids(&block).contains(&runner));
    }
    std::fs::write(&file, original.to_string()).unwrap();
    lab.focus_observer();
    lab.aca(&["send", &id, "-m", "intact"]);
    wait_for("original runner accepts input", || lab.lines(&format!("typed-{id}")) == ["intact"]);
    assert_eq!(lab.at(&id), (block, runner));
    assert_eq!(lab.lines(&format!("starts-{id}")).len(), 1);
}

#[test]
fn v03_c1_tern_marks() {
    let Some(lab) = Lab::new("c1marks") else { return };
    lab.install_pid_agent();
    let (id, block, runner, _) = lab.spawn_pid_session("read", "markers");
    let op = |name: &str| lab.aca(&["tern", "op", name, "--id", &id]);
    let rev = || lab.run_state(&id)["mark_rev"].as_u64().unwrap_or(0);
    let prior = rev();
    op("unread");
    let marked = rev();
    assert!(marked > prior && lab.run_state(&id)["manual_unread"] == true);
    assert_eq!(lab.row(&id)["state"], "unread");
    op("read");
    assert!(rev() > marked && !lab.run_state_typed(&id).manual_unread);
    assert_eq!(lab.row(&id)["state"], "idle");
    let file = lab.home.join(format!("state/run/{id}.lock"));
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let state = lab.run_state(&id);
    let denied = lab.aca_with(&[], &["tern", "op", "unread", "--id", &id]);
    assert!(!denied.status.success());
    assert_eq!(lab.run_state(&id), state);
    std::fs::remove_dir(&file).unwrap();
    assert_eq!(lab.at(&id), (block, runner));
}

// Failure injection for the existing Tern CLI path. A daemon alone cannot prove dual GUI isolation.
#[test]
fn v03_b3t_no_false_seen() {
    use std::os::unix::fs::PermissionsExt;
    let Some(lab) = Lab::new("b3seen") else { return };
    lab.install_pid_agent();
    let (_, home, _, home_pid) = lab.spawn_pid_session("home", "focus");
    let (id, target, runner, pid) = lab.spawn_pid_session("target", "focus");
    let mark = || lab.aca(&["tern", "op", "unread", "--id", &id]);
    let state = || lab.run_state_typed(&id);
    mark();
    let before = state();
    assert!(before.manual_unread);
    let old_reads = || std::fs::read(lab.home.join("state/ui/read")).ok();
    let prior = old_reads();
    let shim = lab.home.join("tern-wrapper");
    std::fs::write(
        &shim,
        r#"#!/bin/sh
if [ "$1" = focus ] && [ "$2" = "$TARGET" ]; then
  echo "$CAUSE" >> "$ACA_HOME/focus-attempts"
  case "$CAUSE" in
    refused) exit 17 ;;
    noop) exit 0 ;;
    late) "$REAL_TERN" "$@" || exit 1; exec "$REAL_TERN" focus "$ORIGIN" ;;
    mark) "$REAL_TERN" "$@" || exit 1; TERN_EXE="$REAL_TERN" exec "$ACA" tern op unread --id "$ID" ;;
    lost) exec "$REAL_TERN" close "$TARGET" ;;
  esac
fi
exec "$REAL_TERN" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let go = |cause| {
        lab.aca_with(
            &[
                ("TERN_EXE", shim.to_str().unwrap()),
                ("REAL_TERN", lab.tern.to_str().unwrap()),
                ("ACA", env!("CARGO_BIN_EXE_aca")),
                ("ID", &id),
                ("TARGET", &target),
                ("ORIGIN", &home),
                ("CAUSE", cause),
            ],
            &["tern", "go", &id],
        )
    };
    for cause in ["refused", "noop", "late"] {
        assert!(!go(cause).status.success(), "reported arrival on {cause}");
        check_front(&lab.inspect(), "focus", 2, &home).unwrap();
        assert_eq!(state().seen_seq, before.seen_seq);
        assert_eq!(state().mark_rev, before.mark_rev);
        assert!(state().manual_unread);
        assert_eq!(old_reads(), prior);
        assert!(alive(home_pid) && alive(pid) && lab.process_pids(&target).contains(&runner));
    }
    // A manual mark made during focus must win even though the intended block is now visible.
    let _ = go("mark");
    check_front(&lab.inspect(), "focus", 2, &target).unwrap();
    assert!(state().manual_unread && state().mark_rev > before.mark_rev);
    assert_eq!(old_reads(), prior);
    assert!(lab.tern(&["focus", &home]).status.success());
    let arrived = lab.aca_json(&["tern", "go", &id]);
    assert_eq!(arrived["pane"], target);
    check_front(&lab.inspect(), "focus", 2, &target).unwrap();
    assert!(!state().manual_unread);
    assert!(lab.tern(&["focus", &home]).status.success());
    mark();
    let lost = state();
    assert!(!go("lost").status.success());
    wait_for("target to disappear", || !alive(pid) && lab.block(&target).is_none());
    assert!(state().manual_unread && state().seen_seq == lost.seen_seq && alive(home_pid));
    check_front(&lab.inspect(), "focus", 1, &home).unwrap();
    assert_eq!(std::fs::read_to_string(lab.home.join("focus-attempts")).unwrap(), "refused\nnoop\nlate\nmark\nlost\n");
}

// Isolated daemon E2E for `aca tern jump --visit` guard, legacy unmigrated counterexample, manual unread, and
// explicit `TERN_WINDOW_KEY` routing. Dual real GUI windows remain reserved for `v03_b3t_tern_switch`.
#[test]
fn v03_b3t_visit_guard() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};
    let Some(lab) = Lab::new("b3visit") else { return };
    lab.install_pid_agent();

    let (home_id, home_block, home_runner, home_pid) = lab.spawn_pid_session("home", "visit");
    let (target_id, target_block, target_runner, target_pid) = lab.spawn_pid_session("target", "visit");
    let (legacy_id, legacy_block, legacy_runner, legacy_pid) = lab.spawn_pid_session("legacy", "visit");
    check_front(&lab.inspect(), "visit", 3, &home_block).unwrap();

    let state = |id: &str| lab.run_state_typed(id);
    let old_reads = || std::fs::read(lab.home.join("state/ui/read")).ok();
    let row_state = |page: &Value, id: &str| -> String {
        page["rows"].as_array().unwrap().iter().find(|r| r["id"] == id).and_then(|r| r["state"].as_str()).unwrap_or_default().to_string()
    };

    // Migrated session with both an unseen Stop event and an explicit manual unread mark.
    lab.hook(&target_id, r#"{"hook_event_name":"Stop","session_id":"conv-target"}"#);
    lab.aca(&["tern", "op", "unread", "--id", &target_id]);
    let target_before = state(&target_id);
    assert!(
        target_before.is_migrated()
            && target_before.event_seq > target_before.seen_seq
            && target_before.manual_unread
            && target_before.mark_rev > 0
            && target_before.seen == 0,
        "{target_before:?}"
    );

    // Legacy unmigrated (`state_version == 0`) counterexample with a done turn and legacy `ui/read` unread mark.
    let done_ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs().saturating_sub(60);
    let legacy_file = lab.home.join("state/run").join(format!("{legacy_id}.json"));
    let mut legacy_json = lab.run_state(&legacy_id);
    legacy_json["state_version"] = serde_json::json!(0);
    legacy_json["status"] = serde_json::json!("done");
    legacy_json["done"] = serde_json::json!(done_ts);
    legacy_json["seen"] = serde_json::json!(0);
    legacy_json["event_seq"] = serde_json::json!(0);
    legacy_json["seen_seq"] = serde_json::json!(0);
    legacy_json["mark_rev"] = serde_json::json!(0);
    legacy_json["manual_unread"] = serde_json::json!(false);
    std::fs::write(&legacy_file, legacy_json.to_string()).unwrap();
    let legacy_before = state(&legacy_id);
    assert!(!legacy_before.is_migrated() && legacy_before.done == done_ts && legacy_before.seen == 0, "{legacy_before:?}");
    let ui_dir = lab.home.join("state/ui");
    std::fs::create_dir_all(&ui_dir).unwrap();
    std::fs::write(ui_dir.join("read"), format!("{legacy_id}\t-\n")).unwrap();
    let reads_before = old_reads();

    // Background/stale `--visit` on migrated `target` while `home` is in front: still returns the page without
    // changing `seen`, `seen_seq`, `mark_rev`, `manual_unread`, or legacy `ui/read`.
    let stale_out = lab.aca_with(&[], &["tern", "jump", "--visit", &target_block]);
    assert!(stale_out.status.success(), "{}", String::from_utf8_lossy(&stale_out.stderr));
    let stale_page: Value = serde_json::from_slice(&stale_out.stdout).unwrap();
    assert_eq!(stale_page["here"].as_str(), Some(""), "{stale_page}");
    assert_eq!(row_state(&stale_page, &target_id), "unread", "{stale_page}");
    assert_eq!(state(&target_id), target_before);
    assert_eq!(old_reads(), reads_before);
    check_front(&lab.inspect(), "visit", 3, &home_block).unwrap();

    // Background/stale `--visit` on legacy unmigrated `legacy`: still returns the page and keeps `seen == 0` and `ui/read`.
    let legacy_stale = lab.aca_with(&[], &["tern", "jump", "--visit", &legacy_block]);
    assert!(legacy_stale.status.success(), "{}", String::from_utf8_lossy(&legacy_stale.stderr));
    let legacy_stale_page: Value = serde_json::from_slice(&legacy_stale.stdout).unwrap();
    assert_eq!(legacy_stale_page["here"].as_str(), Some(""), "{legacy_stale_page}");
    assert_eq!(row_state(&legacy_stale_page, &legacy_id), "unread", "{legacy_stale_page}");
    assert_eq!(state(&legacy_id), legacy_before);
    assert_eq!(old_reads(), reads_before);

    // Focus `target`, then verify an invalid explicit `TERN_WINDOW_KEY` never falls back to default or `TERN_PANE`.
    assert!(lab.tern(&["focus", &target_block]).status.success());
    check_front(&lab.inspect(), "visit", 3, &target_block).unwrap();
    let bad_win_env = [("TERN_WINDOW_KEY", "no-such-window"), ("TERN_PANE", target_block.as_str())];
    let bad_visit = lab.aca_with(&bad_win_env, &["tern", "jump", "--visit", &target_block]);
    assert!(bad_visit.status.success(), "{}", String::from_utf8_lossy(&bad_visit.stderr));
    let bad_visit_page: Value = serde_json::from_slice(&bad_visit.stdout).unwrap();
    assert_eq!(bad_visit_page["here"].as_str(), Some(""), "{bad_visit_page}");
    assert!(bad_visit_page["rows"].is_array(), "{bad_visit_page}");
    assert_eq!(state(&target_id), target_before);
    assert_eq!(old_reads(), reads_before);

    let bad_go = lab.aca_with(&bad_win_env, &["tern", "go", &target_id]);
    assert!(!bad_go.status.success(), "go with invalid TERN_WINDOW_KEY unexpectedly succeeded");
    assert_eq!(state(&target_id), target_before);
    assert_eq!(old_reads(), reads_before);
    lab.assert_pid_session_intact(&target_id, &target_block, target_runner, target_pid);

    // Verify explicit `--window ""` forwarding when `TERN_WINDOW_KEY=""` is set (and no `--window` when unset),
    // plus concurrent manual unread winning over an in-flight `--visit`.
    let log_file = lab.home.join("tern-args.log");
    let shim = lab.home.join("tern-visit-shim");
    std::fs::write(
        &shim,
        r#"#!/bin/sh
if [ "$1" = inspect ] || [ "$1" = focus ]; then
  first=1
  for a in "$@"; do
    if [ "$first" = 1 ]; then
      printf '%s' "$a" >> "$LOG_FILE"
      first=0
    else
      printf '|%s' "$a" >> "$LOG_FILE"
    fi
  done
  printf '\n' >> "$LOG_FILE"
fi
if [ "${INJECT_MARK:-}" = "1" ] && [ "$1" = process ] && [ "$2" = "$MARK_BLOCK" ]; then
  INJECT_MARK=0 TERN_EXE="$REAL_TERN" "$ACA" tern op unread --id "$MARK_ID" >/dev/null 2>&1 || exit 1
fi
exec "$REAL_TERN" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

    let raced = lab.aca_with(
        &[
            ("TERN_EXE", shim.to_str().unwrap()),
            ("REAL_TERN", lab.tern.to_str().unwrap()),
            ("LOG_FILE", log_file.to_str().unwrap()),
            ("ACA", env!("CARGO_BIN_EXE_aca")),
            ("INJECT_MARK", "1"),
            ("MARK_BLOCK", target_block.as_str()),
            ("MARK_ID", target_id.as_str()),
            ("TERN_WINDOW_KEY", ""),
        ],
        &["tern", "jump", "--visit", &target_block],
    );
    assert!(raced.status.success(), "{}", String::from_utf8_lossy(&raced.stderr));
    let raced_page: Value = serde_json::from_slice(&raced.stdout).unwrap();
    let after_race = state(&target_id);
    assert!(
        after_race.manual_unread
            && after_race.mark_rev > target_before.mark_rev
            && after_race.seen_seq == target_before.seen_seq
            && after_race.seen == 0,
        "{after_race:?}"
    );
    assert_eq!(row_state(&raced_page, &target_id), "unread", "{raced_page}");
    assert_eq!(old_reads(), reads_before);

    // Positive control with explicit empty window key `TERN_WINDOW_KEY=""`: verified foreground `--visit` confirms
    // `target` read without bumping `mark_rev` or writing legacy `ui/read`.
    let _ = std::fs::remove_file(&log_file);
    let ok_visit = lab.aca_with(
        &[
            ("TERN_EXE", shim.to_str().unwrap()),
            ("REAL_TERN", lab.tern.to_str().unwrap()),
            ("LOG_FILE", log_file.to_str().unwrap()),
            ("TERN_WINDOW_KEY", ""),
        ],
        &["tern", "jump", "--visit", &target_block],
    );
    assert!(ok_visit.status.success(), "{}", String::from_utf8_lossy(&ok_visit.stderr));
    let ok_page: Value = serde_json::from_slice(&ok_visit.stdout).unwrap();
    assert_eq!(ok_page["here"].as_str(), Some(target_id.as_str()), "{ok_page}");
    assert_eq!(row_state(&ok_page, &target_id), "idle", "{ok_page}");
    let target_after = state(&target_id);
    assert!(
        !target_after.manual_unread
            && target_after.seen_seq == target_before.event_seq
            && target_after.seen > 0
            && target_after.mark_rev == after_race.mark_rev,
        "{target_after:?}"
    );
    assert_eq!(old_reads(), reads_before);
    let win_log = std::fs::read_to_string(&log_file).unwrap();
    assert!(win_log.lines().any(|l| l == "inspect|--json|--window|"), "{win_log}");

    // Positive `aca tern go` with explicit `TERN_WINDOW_KEY=""` passes `--window ""` on `focus`; unset omits `--window`.
    let _ = std::fs::remove_file(&log_file);
    let go_win = lab.aca_with(
        &[
            ("TERN_EXE", shim.to_str().unwrap()),
            ("REAL_TERN", lab.tern.to_str().unwrap()),
            ("LOG_FILE", log_file.to_str().unwrap()),
            ("TERN_WINDOW_KEY", ""),
        ],
        &["tern", "go", &home_id],
    );
    assert!(go_win.status.success(), "{}", String::from_utf8_lossy(&go_win.stderr));
    check_front(&lab.inspect(), "visit", 3, &home_block).unwrap();
    let go_win_log = std::fs::read_to_string(&log_file).unwrap();
    let want_home_focus = format!("focus|{home_block}|--window|");
    assert!(go_win_log.lines().any(|l| l == want_home_focus), "{go_win_log}");

    let _ = std::fs::remove_file(&log_file);
    let go_default = lab.aca_with(
        &[("TERN_EXE", shim.to_str().unwrap()), ("REAL_TERN", lab.tern.to_str().unwrap()), ("LOG_FILE", log_file.to_str().unwrap())],
        &["tern", "go", &target_id],
    );
    assert!(go_default.status.success(), "{}", String::from_utf8_lossy(&go_default.stderr));
    check_front(&lab.inspect(), "visit", 3, &target_block).unwrap();
    let go_default_log = std::fs::read_to_string(&log_file).unwrap();
    let want_target_focus = format!("focus|{target_block}");
    assert!(go_default_log.lines().any(|l| l == "inspect|--json"), "{go_default_log}");
    assert!(go_default_log.lines().any(|l| l == want_target_focus), "{go_default_log}");
    assert!(!go_default_log.contains("--window"), "{go_default_log}");

    // Positive control for legacy unmigrated session once focused in front.
    assert!(lab.tern(&["focus", &legacy_block]).status.success());
    check_front(&lab.inspect(), "visit", 3, &legacy_block).unwrap();
    let legacy_ok = lab.aca_json(&["tern", "jump", "--visit", &legacy_block]);
    assert_eq!(legacy_ok["here"].as_str(), Some(legacy_id.as_str()), "{legacy_ok}");
    assert_eq!(row_state(&legacy_ok, &legacy_id), "idle", "{legacy_ok}");
    assert!(state(&legacy_id).seen > 0);
    assert_ne!(old_reads(), reads_before);

    // Rapid switch / late `--visit`: mark `target` unread, bounce focus `target` -> `home`, then send late `--visit target`.
    assert!(lab.tern(&["focus", &home_block]).status.success());
    lab.aca(&["tern", "op", "unread", "--id", &target_id]);
    let rapid_before = state(&target_id);
    let reads_rapid = old_reads();
    assert!(lab.tern(&["focus", &target_block]).status.success());
    assert!(lab.tern(&["focus", &home_block]).status.success());
    check_front(&lab.inspect(), "visit", 3, &home_block).unwrap();
    let late_visit = lab.aca_json(&["tern", "jump", "--visit", &target_block]);
    assert_eq!(late_visit["here"].as_str(), Some(""), "{late_visit}");
    assert_eq!(row_state(&late_visit, &target_id), "unread", "{late_visit}");
    assert_eq!(state(&target_id), rapid_before);
    assert_eq!(old_reads(), reads_rapid);

    lab.assert_pid_session_intact(&home_id, &home_block, home_runner, home_pid);
    lab.assert_pid_session_intact(&target_id, &target_block, target_runner, target_pid);
    lab.assert_pid_session_intact(&legacy_id, &legacy_block, legacy_runner, legacy_pid);
}

// Isolated daemon E2E for tmux-via-Tern `go`/`show_tmux`/`jump --visit`: verifies foreground Tern block, live tmux
// client session+pane arrival, focus refusal/noop/late switch rejection, manual unread preservation, and no restarts.
#[test]
fn v03_b3t_tmux_arrival() {
    use std::os::unix::fs::PermissionsExt;
    let Some(lab) = Lab::new("b3tmux") else { return };
    if !Command::new("tmux").arg("-V").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
        eprintln!("no tmux: skipped");
        return;
    }
    lab.install_pid_agent();
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();
    let tmux = [("ACA_BACKEND", "tmux")];
    let said = |o: &std::process::Output| String::from_utf8_lossy(&o.stderr).into_owned();
    let state = |id: &str| lab.run_state_typed(id);
    let old_reads = || std::fs::read(lab.home.join("state/ui/read")).ok();
    let row_of = |page: &Value, id: &str| -> Value {
        page["rows"].as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap_or(Value::Null)
    };
    let tmux_out = |args: &[&str]| -> String {
        let mut c = Command::new("tmux");
        scrub(&mut c).args(["-u", "-L", lab.tmux.as_str()]).args(args);
        let o = c.output().unwrap();
        assert!(o.status.success(), "tmux {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let live_tmux_clients = || -> Vec<(u64, String, String, String)> {
        let mut c = Command::new("tmux");
        scrub(&mut c).args([
            "-u",
            "-L",
            lab.tmux.as_str(),
            "list-clients",
            "-F",
            "#{client_pid}\t#{client_name}\t#{client_control_mode}\t#{session_id}\t#{pane_id}",
        ]);
        let Ok(o) = c.output() else { return vec![] };
        if !o.status.success() {
            return vec![];
        }
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|line| {
                let parts: Vec<&str> = line.split('\t').collect();
                let &[pid, name, ctrl, sid, pane] = parts.as_slice() else { return None };
                if ctrl != "0" {
                    return None;
                }
                let pid = pid.parse::<u64>().ok()?;
                (pid > 0).then(|| (pid, name.to_string(), sid.to_string(), pane.to_string()))
            })
            .collect()
    };
    let spawn_tmux = |title: &str| -> (String, String, String, u64, u64) {
        let o = lab.aca_with(&tmux, &["new", "fake", dir, "-t", title]);
        assert!(o.status.success(), "{}", said(&o));
        let id = String::from_utf8_lossy(&o.stdout).trim().to_string();
        wait_for("tmux agent to start and record pid", || {
            lab.lines(&format!("starts-{id}")).len() == 1 && lab.lines(&format!("pids-{id}")).len() == 1
        });
        let agent_pid: u64 = lab.lines(&format!("pids-{id}")).pop().unwrap().parse().unwrap();
        let ls = lab.aca_with(&tmux, &["ls", "--json"]);
        assert!(ls.status.success(), "{}", said(&ls));
        let rows: Value = serde_json::from_slice(&ls.stdout).unwrap();
        let pane = rows.as_array().unwrap().iter().find(|r| r["id"] == id.as_str()).and_then(|r| r["pane"].as_str()).unwrap().to_string();
        let info = tmux_out(&["display-message", "-p", "-t", &pane, "#{session_id} #{pane_pid}"]);
        let (sid, pane_pid) = info.split_once(' ').unwrap();
        let pane_pid: u64 = pane_pid.parse().unwrap();
        assert!(alive(pane_pid) && alive(agent_pid));
        (id, sid.to_string(), pane, pane_pid, agent_pid)
    };

    let (home_id, home_block, home_runner, home_pid) = lab.spawn_pid_session("home", "mix");
    check_front(&lab.inspect(), "mix", 1, &home_block).unwrap();
    let (ta, ta_sid, ta_pane, ta_pane_pid, ta_agent_pid) = spawn_tmux("tmux-a");
    let (tb, tb_sid, tb_pane, tb_pane_pid, tb_agent_pid) = spawn_tmux("tmux-b");

    // Mark both tmux sessions unread via Stop hook + manual unread.
    for id in [&ta, &tb] {
        lab.hook(id, &format!(r#"{{"hook_event_name":"Stop","session_id":"conv-{id}"}}"#));
        lab.aca(&["tern", "op", "unread", "--id", id]);
    }
    let ta_before = state(&ta);
    let tb_before = state(&tb);
    let reads_before = old_reads();
    assert!(ta_before.manual_unread && ta_before.event_seq > ta_before.seen_seq && ta_before.seen == 0, "{ta_before:?}");
    assert!(tb_before.manual_unread && tb_before.event_seq > tb_before.seen_seq && tb_before.seen == 0, "{tb_before:?}");

    // Invalid explicit `TERN_WINDOW_KEY` must fail before touching tmux or opening any tab.
    let bad_go = lab.aca_with(&[("TERN_WINDOW_KEY", "no-such-window"), ("TERN_PANE", home_block.as_str())], &["tern", "go", &ta]);
    assert!(!bad_go.status.success(), "tmux go with invalid TERN_WINDOW_KEY unexpectedly succeeded");
    check_front(&lab.inspect(), "mix", 1, &home_block).unwrap();
    assert!(live_tmux_clients().is_empty());
    assert_eq!(state(&ta), ta_before);
    assert_eq!(old_reads(), reads_before);

    // Failure-injection shim for `tern focus` on any non-origin block.
    let shim = lab.home.join("tern-tmux-shim");
    std::fs::write(
        &shim,
        r#"#!/bin/sh
if [ "$1" = focus ] && [ "$2" != "$ORIGIN" ]; then
  echo "$CAUSE" >> "$ACA_HOME/focus-attempts"
  case "$CAUSE" in
    refused) exit 17 ;;
    noop) exit 0 ;;
    late) "$REAL_TERN" "$@" || exit 1; exec "$REAL_TERN" focus "$ORIGIN" ;;
    mark) "$REAL_TERN" "$@" || exit 1; TERN_EXE="$REAL_TERN" exec "$ACA" tern op unread --id "$ID" ;;
  esac
fi
exec "$REAL_TERN" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let go_with_cause = |id: &str, cause: &str| {
        lab.aca_with(
            &[
                ("TERN_EXE", shim.to_str().unwrap()),
                ("REAL_TERN", lab.tern.to_str().unwrap()),
                ("ACA", env!("CARGO_BIN_EXE_aca")),
                ("ID", id),
                ("ORIGIN", home_block.as_str()),
                ("CAUSE", cause),
            ],
            &["tern", "go", id],
        )
    };

    // Cold attach with focus refused: fails, keeps focus on `home`, does not mark `ta` read.
    assert!(!go_with_cause(&ta, "refused").status.success(), "cold tmux go succeeded despite refused focus");
    check_front(&lab.inspect(), "mix", 2, &home_block).unwrap();
    assert_eq!(state(&ta), ta_before);
    assert_eq!(old_reads(), reads_before);
    let bg_viewer = lab
        .blocks()
        .into_iter()
        .find_map(|(sess, _, b)| {
            let id = b["id"].as_u64()?.to_string();
            (sess == "mix" && id != home_block).then_some(id)
        })
        .expect("background viewer block opened by refused cold attach");
    assert!(lab.tern(&["close", &bg_viewer]).status.success());
    wait_for("background viewer block and its tmux client to close", || lab.block(&bg_viewer).is_none() && live_tmux_clients().is_empty());
    assert_eq!(state(&ta), ta_before);

    // Cold attach positive control with explicit `TERN_WINDOW_KEY=""`: bounded wait confirms live attachment before returning.
    let went_ta_out = lab.aca_with(&[("TERN_WINDOW_KEY", "")], &["tern", "go", &ta]);
    assert!(went_ta_out.status.success(), "{}", said(&went_ta_out));
    let went_ta: Value = serde_json::from_slice(&went_ta_out.stdout).unwrap();
    assert_eq!((went_ta["id"].as_str(), went_ta["at"].as_str()), (Some(ta.as_str()), Some("tmux")), "{went_ta}");
    let viewer_block = went_ta["pane"].as_str().unwrap_or_default().to_string();
    assert!(!viewer_block.is_empty() && viewer_block != home_block, "{went_ta}");
    check_front(&lab.inspect(), "mix", 2, &viewer_block).unwrap();
    let viewer_pids = lab.process_pids(&viewer_block);
    assert!(
        live_tmux_clients().iter().any(|(pid, _, sid, pane)| viewer_pids.contains(pid) && sid == &ta_sid && pane == &ta_pane),
        "cold attach returned before viewer block attached to target tmux pane"
    );
    let ta_after_go = state(&ta);
    assert!(
        !ta_after_go.manual_unread
            && ta_after_go.seen_seq == ta_before.event_seq
            && ta_after_go.seen > 0
            && ta_after_go.mark_rev == ta_before.mark_rev,
        "{ta_after_go:?}"
    );
    assert_eq!(state(&tb), tb_before);
    assert_eq!(old_reads(), reads_before);

    // Focus back to `home`; existing viewer reuse must fail on refused, noop, and late focus without marking `tb` read.
    assert!(lab.tern(&["focus", &home_block]).status.success());
    check_front(&lab.inspect(), "mix", 2, &home_block).unwrap();
    for cause in ["refused", "noop", "late"] {
        assert!(!go_with_cause(&tb, cause).status.success(), "tmux go reported arrival on {cause}");
        check_front(&lab.inspect(), "mix", 2, &home_block).unwrap();
        assert_eq!(state(&tb), tb_before);
        assert_eq!(old_reads(), reads_before);
    }

    // Stale/background `jump --visit <viewer_block>` while `home` is in front must not mark `tb` read.
    let bg_visit = lab.aca_json(&["tern", "jump", "--visit", &viewer_block]);
    assert_eq!(bg_visit["here"].as_str(), Some(""), "{bg_visit}");
    assert_eq!(row_of(&bg_visit, &tb)["state"].as_str(), Some("unread"), "{bg_visit}");
    assert_eq!(state(&tb), tb_before);
    assert_eq!(old_reads(), reads_before);

    // Concurrent manual unread during focus must win over the in-flight `aca tern go` receipt.
    let _ = go_with_cause(&tb, "mark");
    check_front(&lab.inspect(), "mix", 2, &viewer_block).unwrap();
    let tb_marked = state(&tb);
    assert!(
        tb_marked.manual_unread
            && tb_marked.mark_rev > tb_before.mark_rev
            && tb_marked.seen_seq == tb_before.seen_seq
            && tb_marked.seen == 0,
        "{tb_marked:?}"
    );
    assert_eq!(old_reads(), reads_before);

    // Positive existing-viewer reuse with explicit `TERN_WINDOW_KEY=""`.
    assert!(lab.tern(&["focus", &home_block]).status.success());
    let went_tb_out = lab.aca_with(&[("TERN_WINDOW_KEY", "")], &["tern", "go", &tb]);
    assert!(went_tb_out.status.success(), "{}", said(&went_tb_out));
    let went_tb: Value = serde_json::from_slice(&went_tb_out.stdout).unwrap();
    assert_eq!(
        (went_tb["id"].as_str(), went_tb["pane"].as_str(), went_tb["at"].as_str()),
        (Some(tb.as_str()), Some(viewer_block.as_str()), Some("tmux")),
        "{went_tb}"
    );
    check_front(&lab.inspect(), "mix", 2, &viewer_block).unwrap();
    let viewer_pids = lab.process_pids(&viewer_block);
    let viewer_client = live_tmux_clients()
        .into_iter()
        .find_map(|(pid, name, sid, pane)| (viewer_pids.contains(&pid) && sid == tb_sid && pane == tb_pane).then_some(name))
        .expect("viewer block client must display tb session and pane");
    let tb_after = state(&tb);
    assert!(
        !tb_after.manual_unread && tb_after.seen_seq == tb_marked.event_seq && tb_after.seen > 0 && tb_after.mark_rev == tb_marked.mark_rev,
        "{tb_after:?}"
    );
    assert_eq!(old_reads(), reads_before);

    // Mark `ta` unread again; viewer block in front but showing a non-agent window of `ta_sid` must NOT mark `ta` read.
    lab.aca(&["tern", "op", "unread", "--id", &ta]);
    let ta_unread = state(&ta);
    assert!(ta_unread.manual_unread);
    let other_pane = tmux_out(&["new-window", "-t", &ta_sid, "-P", "-F", "#{pane_id}", "sleep", "90"]);
    assert!(other_pane.starts_with('%') && other_pane != ta_pane);
    tmux_out(&["switch-client", "-c", &viewer_client, "-t", &other_pane]);
    wait_for("viewer client to show non-agent pane", || {
        live_tmux_clients().iter().any(|(_, name, sid, pane)| name == &viewer_client && sid == &ta_sid && pane == &other_pane)
    });
    let wrong_pane_visit_out = lab.aca_with(&[("TERN_WINDOW_KEY", "")], &["tern", "jump", "--visit", &viewer_block]);
    assert!(wrong_pane_visit_out.status.success(), "{}", said(&wrong_pane_visit_out));
    let wrong_pane_visit: Value = serde_json::from_slice(&wrong_pane_visit_out.stdout).unwrap();
    assert_eq!(wrong_pane_visit["here"].as_str(), Some(""), "{wrong_pane_visit}");
    assert_eq!(state(&ta), ta_unread);
    assert_eq!(old_reads(), reads_before);

    // Switch viewer client onto `ta`'s real agent pane: invalid window key still refuses; valid `TERN_WINDOW_KEY=""` confirms.
    tmux_out(&["switch-client", "-c", &viewer_client, "-t", &ta_pane]);
    wait_for("viewer client to show ta agent pane", || {
        live_tmux_clients().iter().any(|(_, name, sid, pane)| name == &viewer_client && sid == &ta_sid && pane == &ta_pane)
    });
    let bad_win_visit_out = lab.aca_with(&[("TERN_WINDOW_KEY", "no-such-window")], &["tern", "jump", "--visit", &viewer_block]);
    assert!(bad_win_visit_out.status.success(), "{}", said(&bad_win_visit_out));
    let bad_win_visit: Value = serde_json::from_slice(&bad_win_visit_out.stdout).unwrap();
    assert_eq!(bad_win_visit["here"].as_str(), Some(""), "{bad_win_visit}");
    assert_eq!(state(&ta), ta_unread);
    assert_eq!(old_reads(), reads_before);

    let ok_tmux_visit_out = lab.aca_with(&[("TERN_WINDOW_KEY", "")], &["tern", "jump", "--visit", &viewer_block]);
    assert!(ok_tmux_visit_out.status.success(), "{}", said(&ok_tmux_visit_out));
    let ok_tmux_visit: Value = serde_json::from_slice(&ok_tmux_visit_out.stdout).unwrap();
    assert_eq!(ok_tmux_visit["here"].as_str(), Some(ta.as_str()), "{ok_tmux_visit}");
    let ta_row = row_of(&ok_tmux_visit, &ta);
    assert_eq!(
        (ta_row["state"].as_str(), ta_row["at"].as_str(), ta_row["part"].as_str()),
        (Some("idle"), Some("tmux"), Some("recent")),
        "{ok_tmux_visit}"
    );
    let ta_final = state(&ta);
    assert!(
        !ta_final.manual_unread
            && ta_final.seen_seq == ta_unread.event_seq
            && ta_final.seen >= ta_unread.seen
            && ta_final.seen > 0
            && ta_final.mark_rev == ta_unread.mark_rev,
        "{ta_final:?}"
    );
    assert_eq!(old_reads(), reads_before);

    // Neither tmux session nor native home session was restarted or disturbed.
    lab.assert_pid_session_intact(&home_id, &home_block, home_runner, home_pid);
    for (id, sid, pane, pane_pid, agent_pid) in
        [(&ta, &ta_sid, &ta_pane, ta_pane_pid, ta_agent_pid), (&tb, &tb_sid, &tb_pane, tb_pane_pid, tb_agent_pid)]
    {
        let info = tmux_out(&["display-message", "-p", "-t", pane.as_str(), "#{session_id} #{pane_pid}"]);
        assert_eq!(info, format!("{sid} {pane_pid}"));
        assert!(alive(pane_pid) && alive(agent_pid));
        assert_eq!(lab.lines(&format!("starts-{id}")).len(), 1);
        assert_eq!(lab.lines(&format!("pids-{id}")), [agent_pid.to_string()]);
        assert_ne!(lab.run_state(id)["backend"]["kind"].as_str(), Some("tern"));
    }
    assert_eq!(std::fs::read_to_string(lab.home.join("focus-attempts")).unwrap(), "refused\nrefused\nnoop\nlate\nmark\n");
}

fn out_said(o: &std::process::Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn ui_ctl_navigates_a_live_home_and_only_consumes_the_startup_origin() {
    use aca_core::agent::sh_quote;

    let Some(lab) = Lab::new("ctl") else { return };
    let id = lab.aca(&["new", "fake", lab.home.join("proj").to_str().unwrap(), "-g", "work/app", "-t", "CtlTarget"]);
    let (pane, _) = lab.at(&id);
    let window = [("TERN_WINDOW_KEY", "")];
    let refresh = || lab.aca_with(&window, &["ui", "ctl", "refresh"]);

    // A restricted TUI can display its own session but must leave this window's home available to the owner.
    let line = format!(
        "exec env ACA_HOME={} ACA_BACKEND=tern ACA_TMUX_SOCKET={} ACA_SESSION_ID={id} TERN_WINDOW_KEY='' {} ui",
        sh_quote(lab.home.to_str().unwrap()),
        sh_quote(&lab.tmux),
        sh_quote(env!("CARGO_BIN_EXE_aca"))
    );
    let restricted = lab.tern(&["new", "session", "restricted", "--json", "--", &line]);
    assert!(restricted.status.success(), "{}", out_said(&restricted));
    let block = serde_json::from_slice::<Value>(&restricted.stdout).unwrap()["block"].to_string();
    wait_for("the restricted TUI to draw", || String::from_utf8_lossy(&lab.tern(&["capture", &block]).stdout).contains("CtlTarget"));
    assert!(!refresh().status.success());

    let home = lab.aca_with(&window, &["tern", "tui", "--from", &pane]);
    assert!(home.status.success(), "{}", out_said(&home));
    let home: Value = serde_json::from_slice(&home.stdout).unwrap();
    wait_for("the resident control socket", || refresh().status.success());
    assert_eq!(refresh().stdout, b"accepted\n");
    let select = |cmd: &str, target: &str, expected: &str| {
        let out = lab.aca_with(&window, &["ui", "ctl", cmd, target, "--json"]);
        assert!(out.status.success(), "{}", out_said(&out));
        let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(receipt["pane"], home["pane"]);
        assert_eq!(receipt["status"], expected);
        receipt["instance"].as_str().unwrap().to_string()
    };
    let instance = select("select-session", &id[..6], "applied");
    let dir = std::fs::read_dir(lab.home.join("state/tern"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join("tern-tui"))
        .find(|dir| dir.join("win-main.json").is_file())
        .unwrap();
    let marker: Value = serde_json::from_slice(&std::fs::read(dir.join("win-main.json")).unwrap()).unwrap();
    assert_eq!(marker["instance"], instance);
    let origin = dir.join("from-main.json");
    assert!(!origin.exists(), "the cold-start handoff was not consumed");
    std::fs::write(&origin, serde_json::json!({"pane": pane, "window": "", "ts": aca_core::paths::now()}).to_string()).unwrap();
    assert_eq!(select("select-group", "work/app", "applied"), instance);
    assert_eq!(select("select-session", "absent", "missing"), instance);
    assert!(origin.exists(), "a live TUI must not poll the handoff file");
}

#[test]
fn tern_tui_home_creates_home_aca_tab_and_reuses_live_marker() {
    let Some(lab) = Lab::new("tuihome") else { return };
    // Works even when caller's ACA_BACKEND is tmux (e.g. from Ctrl+Q or a default-tmux shell inside Tern).
    let first_out = lab.aca_with(&[("ACA_BACKEND", "tmux")], &["tern", "tui"]);
    assert!(first_out.status.success(), "{}", out_said(&first_out));
    let first: Value = serde_json::from_slice(&first_out.stdout).unwrap();
    let pane1 = first["pane"].as_str().unwrap().to_string();
    assert_eq!(first["created"].as_bool(), Some(true), "{first}");
    let (sess, tab, _) = lab.block(&pane1).expect("ACA tab must exist in Tern");
    assert_eq!((sess.as_str(), tab.as_str()), ("home", "ACA"));

    // Simulate a resident aca-tui marker pointing to a live block (with our own live test PID) and a second tab elsewhere.
    let other_out = lab.tern(&["new", "session", "other", "--json", "--", "exec cat"]);
    assert!(other_out.status.success(), "{}", String::from_utf8_lossy(&other_out.stderr));
    let other_block = serde_json::from_slice::<Value>(&other_out.stdout).unwrap()["block"].to_string();
    assert!(lab.tern(&["focus", &other_block]).status.success());
    assert_eq!(lab.shown(), "other");

    let live_out = lab.tern(&["new", "tab", "home", "--json", "--", "exec cat"]);
    assert!(live_out.status.success(), "{}", String::from_utf8_lossy(&live_out.stderr));
    let live_block = serde_json::from_slice::<Value>(&live_out.stdout).unwrap()["block"].to_string();
    assert!(lab.tern(&["focus", &other_block]).status.success());

    let marker_dir = lab.home.join("state/tern-tui");
    std::fs::create_dir_all(&marker_dir).unwrap();
    let marker = serde_json::json!({
        "pid": std::process::id(),
        "pane": live_block,
        "window": "",
        "server": lab.socket().display().to_string(),
        "ts": 1
    });
    std::fs::write(marker_dir.join("win-main.json"), marker.to_string()).unwrap();

    // Second `aca tern tui` focuses the live marker instead of creating a duplicate tab.
    let count_before = lab.blocks().len();
    let second_out = lab.aca_with(&[], &["tern", "tui"]);
    assert!(second_out.status.success(), "{}", out_said(&second_out));
    let second: Value = serde_json::from_slice(&second_out.stdout).unwrap();
    assert_eq!((second["pane"].as_str(), second["created"].as_bool()), (Some(live_block.as_str()), Some(false)), "{second}");
    assert_eq!(lab.blocks().len(), count_before, "must reuse live resident tab without creating another");
    assert_eq!(lab.shown(), "home");
}

#[test]
fn tern_op_group_visibility_and_jump_metadata() {
    let Some(lab) = Lab::new("vis") else { return };
    let dir = lab.home.join("proj").display().to_string();
    let s_tern = lab.aca(&["new", "fake", &dir, "-t", "InTern", "-g", "secret"]);
    wait_for("InTern to start", || lab.lines(&format!("starts-{s_tern}")).len() == 1);
    let out_tmux = lab.aca_with(&[("ACA_BACKEND", "tmux")], &["new", "fake", &dir, "-t", "InTmux", "-g", "secret/sub"]);
    assert!(out_tmux.status.success(), "{}", out_said(&out_tmux));
    let s_tmux = String::from_utf8_lossy(&out_tmux.stdout).trim().to_string();
    wait_for("InTmux to start", || lab.lines(&format!("starts-{s_tmux}")).len() == 1);

    // Owner toggles `secret` to private; child `secret/sub` inherits effective_visibility=private.
    let op = lab.aca_json(&["tern", "op", "group-visibility", "--group", "secret", "--to", "private"]);
    assert!(op["msg"].as_str().is_some(), "{op}");

    let jump = lab.aca_json(&["tern", "jump"]);
    assert_eq!(jump["is_owner"].as_bool(), Some(true), "{jump}");
    let row = |id: &str| jump["rows"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone();
    assert_eq!((row(&s_tern)["host"].as_str(), row(&s_tern)["backend"].as_str()), (Some("local"), Some("tern")));
    assert_eq!((row(&s_tmux)["host"].as_str(), row(&s_tmux)["backend"].as_str()), (Some("local"), Some("tmux")));

    let grp = |path: &str| jump["groups"].as_array().unwrap().iter().find(|g| g["path"] == path).unwrap().clone();
    assert_eq!(
        (grp("secret")["visibility"].as_str(), grp("secret")["effective_visibility"].as_str(), grp("secret")["inherited_private"].as_bool()),
        (Some("private"), Some("private"), Some(false)),
        "{jump}"
    );
    assert_eq!(
        (
            grp("secret/sub")["visibility"].as_str(),
            grp("secret/sub")["effective_visibility"].as_str(),
            grp("secret/sub")["inherited_private"].as_bool()
        ),
        (Some("share"), Some("private"), Some(true)),
        "{jump}"
    );

    // Non-owner agent actor is refused from mutating group visibility and jump reports is_owner=false.
    let denied = lab.aca_with(&[("ACA_SESSION_ID", &s_tern)], &["tern", "op", "group-visibility", "--group", "secret", "--to", "share"]);
    assert!(!denied.status.success(), "non-owner must not toggle group visibility");
    let non_owner_jump_out = lab.aca_with(&[("ACA_SESSION_ID", &s_tern)], &["tern", "jump"]);
    assert!(non_owner_jump_out.status.success(), "{}", out_said(&non_owner_jump_out));
    let non_owner_jump: Value = serde_json::from_slice(&non_owner_jump_out.stdout).unwrap();
    assert_eq!(non_owner_jump["is_owner"].as_bool(), Some(false));

    // Owner toggles back to share.
    let _ = lab.aca_json(&["tern", "op", "group-visibility", "--group", "secret", "--to", "share"]);
    let after = lab.aca_json(&["tern", "jump"]);
    let g_after = after["groups"].as_array().unwrap().iter().find(|g| g["path"] == "secret/sub").unwrap();
    assert_eq!((g_after["effective_visibility"].as_str(), g_after["inherited_private"].as_bool()), (Some("share"), Some(false)));
}

#[test]
fn tern_context_staging_end_to_end() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let Some(lab) = Lab::new("ctx") else { return };
    let acct_dir = lab.home.join("claude-home");
    std::fs::create_dir_all(&acct_dir).unwrap();
    let cfg_path = lab.home.join("config/config.toml");
    let mut cfg_text = std::fs::read_to_string(&cfg_path).unwrap();
    cfg_text.push_str(&format!("\n[accounts.claude]\nlab = \"{}\"\n", acct_dir.display()));
    std::fs::write(&cfg_path, cfg_text).unwrap();

    let dir = lab.home.join("proj").display().to_string();
    let src = lab.aca(&["new", "fake:lab", &dir, "-t", "SourceSess", "-g", "alpha"]);
    let dst = lab.aca(&["new", "fake:lab", &dir, "-t", "TargetSess", "-g", "beta"]);
    wait_for("both sessions up", || {
        lab.lines(&format!("starts-{src}")).len() == 1 && lab.lines(&format!("starts-{dst}")).len() == 1
    });

    // Attach a real Claude JSONL transcript inside the synthetic account directory so X1's account containment holds.
    let proj_canon = lab.home.join("proj").canonicalize().unwrap();
    let proj_key: String = proj_canon.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let transcript = acct_dir.join("projects").join(&proj_key).join("conv-src.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let lines = [
        serde_json::json!({
            "type": "user", "sessionId": "conv-src", "cwd": proj_canon, "isSidechain": false,
            "timestamp": "2026-12-16T01:00:00Z",
            "message": { "role": "user", "content": "Check the database lock timeout" }
        })
        .to_string(),
        serde_json::json!({
            "type": "assistant", "sessionId": "conv-src", "cwd": proj_canon, "isSidechain": false,
            "timestamp": "2026-12-16T01:01:00Z",
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "Busy timeout set to 5000ms in sqlite.rs" }] }
        })
        .to_string(),
    ];
    std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();
    let common = format!("\"session_id\":\"conv-src\",\"transcript_path\":\"{}\"", transcript.display());
    lab.hook(&src, &format!("{{\"hook_event_name\":\"SessionStart\",\"source\":\"startup\",{common}}}"));
    lab.hook(&src, &format!("{{\"hook_event_name\":\"Stop\",\"last_assistant_message\":\"Busy timeout set to 5000ms\",{common}}}"));

    let aca_stdin = |env: &[(&str, &str)], args: &[&str], body: &str| -> std::process::Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_aca"));
        scrub(&mut c)
            .env("ACA_HOME", &lab.home)
            .env("ACA_BACKEND", "tern")
            .env("ACA_TMUX_SOCKET", &lab.tmux)
            .env("TERN_EXE", &lab.tern)
            .env("TERN_DAEMON_SOCKET", lab.socket())
            .envs(env.iter().copied())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        child.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    };

    // 1. Sources & turns
    let sources = lab.aca_json(&["tern", "context", "sources", "--to", &dst]);
    assert_eq!(sources["pinned"]["id"].as_str(), Some(dst.as_str()), "{sources}");
    assert_eq!(sources["pinned"]["can_paste"].as_bool(), Some(true), "{sources}");
    assert!(sources["sources"].as_array().unwrap().iter().any(|s| s["id"] == src.as_str()), "{sources}");

    let turns = lab.aca_json(&["tern", "context", "turns", "--source", &src, "--to", &dst]);
    let t_arr = turns["turns"].as_array().unwrap();
    assert_eq!(t_arr.len(), 1, "{turns}");
    assert!(t_arr[0]["snippet"].as_str().unwrap().contains("database lock"), "{turns}");

    let ctx_dir = lab.home.join("state/context");
    let bundle_count = || -> usize {
        std::fs::read_dir(&ctx_dir).map(|d| d.flatten().count()).unwrap_or(0)
    };

    // 2. Read-only preview writes zero files.
    let preview_req = serde_json::json!({
        "target": { "kind": "session", "id": dst },
        "items": [{ "kind": "turns", "session": src, "start": 1, "end": 1 }],
        "budget": 32768
    });
    let pv_out = aca_stdin(&[], &["tern", "context", "preview"], &preview_req.to_string());
    assert!(pv_out.status.success(), "{}", out_said(&pv_out));
    let pv: Value = serde_json::from_slice(&pv_out.stdout).unwrap();
    let token = pv["token"].as_str().unwrap().to_string();
    assert!(!token.is_empty(), "{pv}");
    assert!(pv["content"].as_str().unwrap().contains("5000ms"), "{pv}");
    assert_eq!(bundle_count(), 0, "preview must be strictly read-only");

    // 3. Paste without token or with wrong token fails and writes zero files.
    let no_tok = aca_stdin(&[], &["tern", "context", "paste"], &preview_req.to_string());
    assert!(!no_tok.status.success(), "paste without token must fail");
    let mut bad_req = preview_req.clone();
    bad_req["token"] = serde_json::json!("wrong-token");
    let bad_tok = aca_stdin(&[], &["tern", "context", "paste"], &bad_req.to_string());
    assert!(!bad_tok.status.success(), "paste with mismatched token must fail");
    assert_eq!(bundle_count(), 0, "failed paste must leave zero bundle files");

    // 4. Paste with valid token writes 0600 bundle and pastes into Tern target WITHOUT Enter.
    let mut ok_req = preview_req.clone();
    ok_req["token"] = serde_json::json!(token);
    let pasted_out = aca_stdin(&[], &["tern", "context", "paste"], &ok_req.to_string());
    assert!(pasted_out.status.success(), "{}", out_said(&pasted_out));
    let pasted: Value = serde_json::from_slice(&pasted_out.stdout).unwrap();
    let bundle_path = PathBuf::from(pasted["path"].as_str().unwrap());
    assert!(bundle_path.is_file(), "{pasted}");
    let mode = std::fs::metadata(&bundle_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "context bundle must have 0600 permissions");
    let (dst_block, _) = lab.at(&dst);
    wait_for("pasted handoff note to appear on Tern pane screen", || {
        let cap = String::from_utf8_lossy(&lab.tern(&["capture", &dst_block]).stdout).into_owned();
        cap.contains(bundle_path.file_name().unwrap().to_str().unwrap())
    });
    // Because Enter was NOT sent, `cat >> typed-<dst>` must not have received a submitted line yet.
    std::thread::sleep(Duration::from_millis(200));
    assert!(lab.lines(&format!("typed-{dst}")).is_empty(), "paste must NOT press Enter: {:?}", lab.lines(&format!("typed-{dst}")));

    // 5. Stopped target refuses paste and leaves no orphan file.
    lab.aca(&["stop", &dst]);
    wait_for("dst to stop", || matches!(lab.row(&dst)["state"].as_str(), Some("stopped" | "exited")));
    let before_stop_count = bundle_count();
    let pv2_out = aca_stdin(&[], &["tern", "context", "preview"], &preview_req.to_string());
    assert!(pv2_out.status.success(), "{}", out_said(&pv2_out));
    let pv2: Value = serde_json::from_slice(&pv2_out.stdout).unwrap();
    let mut stopped_req = preview_req.clone();
    stopped_req["token"] = pv2["token"].clone();
    let stopped_paste = aca_stdin(&[], &["tern", "context", "paste"], &stopped_req.to_string());
    assert!(!stopped_paste.status.success(), "pasting into stopped target must fail");
    assert_eq!(bundle_count(), before_stop_count, "refused paste must not leave orphan bundle");

    // 6. Deliver to a new session with valid token.
    let new_req = serde_json::json!({
        "target": { "kind": "new", "tool": "fake", "account": "lab", "group": "beta", "dir": dir, "title": "SpawnedCtx" },
        "items": [{ "kind": "turns", "session": src, "start": 1, "end": 1 }],
        "budget": 32768
    });
    let pv_new_out = aca_stdin(&[], &["tern", "context", "preview"], &new_req.to_string());
    assert!(pv_new_out.status.success(), "{}", out_said(&pv_new_out));
    let pv_new: Value = serde_json::from_slice(&pv_new_out.stdout).unwrap();
    let mut deliver_new = new_req.clone();
    deliver_new["token"] = pv_new["token"].clone();
    let made_out = aca_stdin(&[], &["tern", "context", "new"], &deliver_new.to_string());
    assert!(made_out.status.success(), "{}", out_said(&made_out));
    let made: Value = serde_json::from_slice(&made_out.stdout).unwrap();
    let new_id = made["id"].as_str().unwrap().to_string();
    assert_eq!(made["title"].as_str(), Some("SpawnedCtx"));
    wait_for("new session to start", || lab.lines(&format!("starts-{new_id}")).len() == 1);

    // 7. Live ACL check: flipping `alpha` to private hides `src` from an agent actor in `beta`.
    let _ = lab.aca_json(&["tern", "op", "group-visibility", "--group", "alpha", "--to", "private"]);
    let chk_out = lab.aca_with(&[("ACA_SESSION_ID", &new_id)], &["tern", "context", "check", "--to", &new_id]);
    assert!(chk_out.status.success(), "{}", out_said(&chk_out));
    let chk: Value = serde_json::from_slice(&chk_out.stdout).unwrap();
    let visible_ids: Vec<&str> = chk["sources"].as_array().unwrap().iter().filter_map(|s| s["id"].as_str()).collect();
    assert!(!visible_ids.contains(&src.as_str()), "revoked private source must vanish from live check: {chk}");
}

#[test]
fn multi_backend_dynamic_routing_controls_tern_session_from_tmux_backend() {
    let Some(lab) = Lab::new("mbroute") else { return };
    let dir = lab.home.join("proj").display().to_string();
    let s_tern = lab.aca(&["new", "fake", &dir, "-t", "TernTarget", "-g", "work"]);
    let (block, runner) = lab.at(&s_tern);
    wait_for("TernTarget up", || lab.lines(&format!("starts-{s_tern}")).len() == 1);

    let out_tmux = lab.aca_with(&[("ACA_BACKEND", "tmux")], &["new", "fake", &dir, "-t", "TmuxTarget", "-g", "work"]);
    assert!(out_tmux.status.success(), "{}", out_said(&out_tmux));
    let s_tmux = String::from_utf8_lossy(&out_tmux.stdout).trim().to_string();
    wait_for("TmuxTarget up", || lab.lines(&format!("starts-{s_tmux}")).len() == 1);

    // From default tmux backend, `aca rename` still renames the live Tern tab!
    let ren = lab.aca_with(&[("ACA_BACKEND", "tmux")], &["rename", &s_tern, "RenamedViaTmux"]);
    assert!(ren.status.success(), "{}", out_said(&ren));
    wait_for("Tern tab renamed", || lab.block(&block).is_some_and(|(_, t, _)| t == "RenamedViaTmux"));

    // From default tmux backend, `aca stop` cleanly stops the live Tern session!
    let stp = lab.aca_with(&[("ACA_BACKEND", "tmux")], &["stop", &s_tern]);
    assert!(stp.status.success(), "{}", out_said(&stp));
    wait_for("Tern runner stopped", || !alive(runner));

    // From Tern backend, `aca stop` cleanly stops the live tmux session!
    let stp2 = lab.aca_with(&[("ACA_BACKEND", "tern")], &["stop", &s_tmux]);
    assert!(stp2.status.success(), "{}", out_said(&stp2));
    wait_for("tmux session stopped", || {
        let o = lab.aca_with(&[("ACA_BACKEND", "tmux")], &["ls", "--json"]);
        let rows: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        rows.as_array()
            .and_then(|a| a.iter().find(|r| r["id"] == s_tmux.as_str()))
            .and_then(|r| r["state"].as_str())
            .is_some_and(|s| matches!(s, "stopped" | "exited"))
    });
}

#[test]
fn removing_one_session_in_a_shared_tern_tab_leaves_the_other_running() {
    let Some(lab) = Lab::new("sharedtab") else { return };
    lab.install_pid_agent();
    let (first, a, runner, _) = lab.spawn_pid_session("First", "work");
    let (second, b, other, pid) = lab.spawn_pid_session("Second", "work");
    let moved = lab.tern(&["move", &b, "right-of", &a]);
    assert!(moved.status.success(), "{}", out_said(&moved));
    assert!(lab.tern(&["focus", &b]).status.success());
    check_front(&lab.inspect(), "work", 1, &b).unwrap();

    lab.aca(&["tern", "op", "restart", "--id", &first]);
    assert_eq!(lab.at(&first), (a.clone(), runner));
    lab.assert_pid_session_intact(&second, &b, other, pid);
    lab.aca(&["rm", &first]);
    wait_for("the first block to close", || !alive(runner) && lab.block(&a).is_none());
    lab.assert_pid_session_intact(&second, &b, other, pid);
}

#[test]
fn a_failed_tern_close_keeps_its_registration_and_does_not_block_the_rest_of_rm() {
    use std::os::unix::fs::PermissionsExt;
    let Some(lab) = Lab::new("rmretry") else { return };
    lab.install_pid_agent();
    let (id, block, runner, _) = lab.spawn_pid_session("Retry", "work");
    let (other, peer, _, _) = lab.spawn_pid_session("Other", "work");
    assert!(lab.tern(&["keep-open", &block, "on"]).status.success());
    let shim = lab.home.join("tern-wrapper");
    std::fs::write(
        &shim,
        r#"#!/bin/sh
if [ "$1" = close ] && [ "$2" = "$TARGET" ]; then echo 'close refused' >&2; exit 1; fi
exec "$REAL_TERN" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = lab.aca_with(
        &[("TERN_EXE", shim.to_str().unwrap()), ("REAL_TERN", lab.tern.to_str().unwrap()), ("TARGET", &block)],
        &["rm", &id, &other],
    );
    assert!(!out.status.success() && out_said(&out).contains("close refused"), "{}", out_said(&out));
    assert!(!alive(runner) && lab.block(&block).is_some());
    assert_eq!(lab.row(&id)["id"], id);
    assert!(lab.block(&peer).is_none() && lab.row(&other).is_null());
    lab.aca(&["rm", &id]);
    assert!(lab.block(&block).is_none() && lab.row(&id).is_null());
}

#[test]
fn tern_lifecycle_with_an_empty_running_tmux_server() {
    let Some(lab) = Lab::new("emptytmux") else { return };
    lab.install_pid_agent();
    let (id, block, runner, agent) = lab.spawn_pid_session("EmptyTmux", "work");

    // tmux 3.8 reports "no current target" for list-panes -a and list-clients on a server with zero sessions.
    let tmux = |args: &[&str]| {
        let mut c = Command::new("tmux");
        let out = scrub(&mut c).args(["-L", &lab.tmux, "-f", "/dev/null"]).args(args).output().unwrap();
        assert!(out.status.success(), "tmux {args:?}: {}", out_said(&out));
        out.stdout
    };
    tmux(&["start-server", ";", "set-option", "-g", "exit-empty", "off"]);
    assert!(tmux(&["list-sessions"]).is_empty());

    lab.aca(&["tern", "op", "restart", "--id", &id, "--at", "tern"]);
    wait_for("one replacement agent in the original Tern block", || !alive(agent) && lab.lines(&format!("pids-{id}")).len() == 2);
    assert_eq!(lab.at(&id), (block.clone(), runner));
    let removed = lab.aca_json(&["tern", "op", "rm", "--id", &id, "--at", "tern"]);
    assert!(removed["undo"].as_str().is_some_and(|t| t.starts_with(&format!("history:{id}:"))));
    wait_for("the runner and its tab to go", || !alive(runner) && lab.block(&block).is_none());

    lab.aca(&["start", &id]);
    let (new_block, new_runner) = lab.at(&id);
    wait_for("the agent to resume from History", || lab.lines(&format!("pids-{id}")).len() == 3);
    lab.aca(&["rm", &id]);
    wait_for("the restarted tab to close", || !alive(new_runner) && lab.block(&new_block).is_none());
    assert_eq!(lab.run_state(&id), Value::Null);
    assert!(tmux(&["list-sessions"]).is_empty());
}

#[test]
fn tern_history_lifecycle_releases_block_and_sidebar_undo() {
    let Some(lab) = Lab::new("history") else { return };
    let dir = lab.home.join("proj").display().to_string();
    let id = lab.aca(&["new", "fake", &dir, "-t", "TernHistSession", "-g", "work"]);
    let (block, runner) = lab.at(&id);
    wait_for("session started", || lab.lines(&format!("starts-{id}")).len() == 1);
    assert!(alive(runner) && lab.block(&block).is_some());

    // 1. `aca stop` keeps the stopped placeholder in main `aca ls --json`.
    lab.aca(&["stop", &id]);
    wait_for("runner stopped", || !alive(runner));
    assert!(matches!(lab.row(&id)["state"].as_str(), Some("stopped" | "exited")));

    // 2. `aca history add` closes the Tern block, removes from main list, and lists in History.
    lab.aca(&["history", "add", &id]);
    wait_for("Tern block closed on history add", || lab.block(&block).is_none());
    let main_rows = lab.aca_json(&["ls", "--json"]);
    assert!(!main_rows.as_array().unwrap().iter().any(|r| r["id"] == id.as_str()), "{main_rows}");
    let hist_rows = lab.aca_json(&["history", "ls", "--json"]);
    assert!(hist_rows.as_array().unwrap().iter().any(|r| r["id"] == id.as_str()), "{hist_rows}");

    // 3. `aca start` resumes from History into a new Tern block and clears History.
    lab.aca(&["start", &id]);
    wait_for("session restarted from history", || lab.lines(&format!("starts-{id}")).len() == 2);
    let (block2, runner2) = lab.at(&id);
    assert!(alive(runner2) && lab.block(&block2).is_some());
    assert!(!lab.aca_json(&["history", "ls", "--json"]).as_array().unwrap().iter().any(|r| r["id"] == id.as_str()));

    // 4. Tern sidebar `op rm` moves to History, closes block2, returns history undo token; `op undo` restores once.
    let rm_out = lab.aca_json(&["tern", "op", "rm", "--id", &id]);
    let undo_token = rm_out["undo"].as_str().expect("sidebar rm must return undo token").to_string();
    assert!(undo_token.starts_with(&format!("history:{id}:")), "{rm_out}");
    wait_for("runner2 exited and block2 closed", || !alive(runner2) && lab.block(&block2).is_none());
    assert!(lab.aca_json(&["history", "ls", "--json"]).as_array().unwrap().iter().any(|r| r["id"] == id.as_str()));

    let _undo_out = lab.aca_json(&["tern", "op", "undo", "--item", &undo_token]);
    assert!(!lab.aca_json(&["history", "ls", "--json"]).as_array().unwrap().iter().any(|r| r["id"] == id.as_str()));
    assert!(lab.aca_json(&["ls", "--json"]).as_array().unwrap().iter().any(|r| r["id"] == id.as_str()));
    // Replaying the consumed undo token must fail.
    let replay = lab.aca_with(&[], &["tern", "op", "undo", "--item", &undo_token]);
    assert!(!replay.status.success(), "replaying undo token must fail: {}", out_said(&replay));
}

#[test]
fn tern_auto_detects_backend_and_syncs_group_rename() {
    let Some(lab) = Lab::new("autorename") else { return };
    let dir = lab.home.join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_str().unwrap();

    // Open a plain Tern tab to provide a real $TERN_PANE.
    let seed = lab.tern(&["new", "session", "seed", "--json", "--", "exec cat"]);
    assert!(seed.status.success(), "{}", String::from_utf8_lossy(&seed.stderr));
    let seed_block = serde_json::from_slice::<Value>(&seed.stdout).unwrap()["block"].to_string();

    // Without ACA_BACKEND, running inside $TERN_PANE auto-detects Tern and creates the group's Tern session.
    let out = Command::new(env!("CARGO_BIN_EXE_aca"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &lab.home)
        .env("ACA_HOME", &lab.home)
        .env("ACA_LANG", "en")
        .env("ACA_TMUX_SOCKET", &lab.tmux)
        .env("TERN_EXE", &lab.tern)
        .env("TERN_DAEMON_SOCKET", lab.socket())
        .env("TERN_PANE", &seed_block)
        .args(["new", "fake", dir_s, "-g", "team", "-t", "worker"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", out_said(&out));
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (block, _) = lab.at(&id);
    let (sess, _, _) = lab.block(&block).expect("session must open in Tern");
    assert_eq!(sess, "team");

    // Renaming the group syncs the corresponding Tern session name.
    let ren = lab.aca_with(&[("TERN_PANE", &seed_block)], &["group", "rename", "team", "core"]);
    assert!(ren.status.success(), "{}", out_said(&ren));
    let (sess_after, _, _) = lab.block(&block).expect("renamed session must remain in Tern");
    assert_eq!(sess_after, "core");

    // `aca tern tui` forwards ACA_BACKEND=tern into the launched resident ACA tab command.
    let tui = lab.aca_with(&[("ACA_BACKEND", "tmux")], &["tern", "tui"]);
    assert!(tui.status.success(), "{}", out_said(&tui));
    let tui_pane = serde_json::from_slice::<Value>(&tui.stdout).unwrap()["pane"].as_str().unwrap().to_string();
    let (_, _, b) = lab.block(&tui_pane).expect("ACA tab must exist");
    let cmd = b["command"].as_str().unwrap_or_default();
    assert!(cmd.contains("ACA_BACKEND=tern"), "{cmd}");

    // When $TMUX is set alongside $TERN_PANE, tmux wins (does not spawn into Tern).
    let nested = Command::new(env!("CARGO_BIN_EXE_aca"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &lab.home)
        .env("ACA_HOME", &lab.home)
        .env("ACA_LANG", "en")
        .env("ACA_TMUX_SOCKET", &lab.tmux)
        .env("TERN_EXE", &lab.tern)
        .env("TERN_DAEMON_SOCKET", lab.socket())
        .env("TERN_PANE", &seed_block)
        .env("TMUX", "/tmp/nonexistent-tmux,1,0")
        .args(["new", "fake", dir_s, "-g", "core", "-t", "in-tmux"])
        .output()
        .unwrap();
    assert!(nested.status.success(), "{}", out_said(&nested));
    let nested_id = String::from_utf8_lossy(&nested.stdout).trim().to_string();
    let run = lab.run_state(&nested_id);
    assert_ne!(run["backend"]["kind"].as_str(), Some("tern"), "{run}");
    let panes = Command::new("tmux")
        .args(["-L", &lab.tmux, "list-panes", "-a", "-F", "#{@aca_id}"])
        .output()
        .unwrap();
    let panes = String::from_utf8_lossy(&panes.stdout);
    assert!(panes.lines().any(|line| line == nested_id), "expected {nested_id} in tmux panes, got: {panes}");
}

#[test]
fn stop_closes_tern_block_even_when_agent_traps_sigterm_and_exits_nonzero() {
    let Some(lab) = Lab::new("sigterm1") else { return };
    let proj = lab.home.join("proj");
    let dir = proj.to_str().unwrap();

    // Agent traps TERM/HUP and exits 1 (like codex/agy CLI wrappers that don't die by signal 143).
    let trap_agent = format!(
        "#!/bin/sh\necho fake trap agent up\necho start >> '{0}/starts-'$ACA_SESSION_ID\n\
         trap 'exit 1' TERM HUP\n\
         while true; do sleep 1; done\n",
        proj.display()
    );
    std::fs::write(lab.home.join("agent.sh"), trap_agent).unwrap();

    let id = lab.aca(&["new", "fake", dir, "-t", "TrapExit1", "-g", "work"]);
    let (block, runner) = lab.at(&id);
    wait_for("trap agent started", || lab.lines(&format!("starts-{id}")).len() == 1);
    assert!(alive(runner) && lab.block(&block).is_some());

    // `aca stop` must terminate the runner cleanly and close the Tern block instead of leaving `exited: 1`.
    lab.aca(&["stop", &id]);
    wait_for("trap runner exited", || !alive(runner));
    wait_for("Tern block closed after stop", || lab.block(&block).is_none());
    assert!(matches!(lab.row(&id)["state"].as_str(), Some("stopped" | "exited")), "{}", lab.row(&id));

    // Stopped main-list session is absent from archived-only `history ls` but visible via `history ls --stopped`.
    let hist_only = lab.aca_json(&["history", "ls", "--json"]);
    assert!(!hist_only.as_array().unwrap().iter().any(|r| r["id"] == id.as_str()), "{hist_only}");
    let hist_with_stopped = lab.aca_json(&["history", "ls", "--stopped", "--json"]);
    assert!(
        hist_with_stopped.as_array().unwrap().iter().any(|r| r["id"] == id.as_str() && r["history_at"] == 0),
        "{hist_with_stopped}"
    );

    // An already-dead `exited: 1` Tern tab (e.g. agent crashed on its own) can also be closed via `aca stop` / `tern op stop`.
    let crash_agent = format!(
        "#!/bin/sh\necho start >> '{0}/starts-'$ACA_SESSION_ID\nexit 1\n",
        proj.display()
    );
    std::fs::write(lab.home.join("agent.sh"), crash_agent).unwrap();
    let dead_id = lab.aca(&["new", "fake", dir, "-t", "CrashedTab", "-g", "work"]);
    let (dead_block, dead_runner) = lab.at(&dead_id);
    wait_for("crash agent exited", || !alive(dead_runner));
    // Tern keeps non-zero exited blocks open until explicitly closed.
    wait_for("dead block exited 1", || lab.block(&dead_block).is_none_or(|(_, _, b)| b["exited"] == 1));
    if lab.block(&dead_block).is_some() {
        let op = lab.aca_with(&[], &["tern", "op", "stop", "--id", &dead_id]);
        assert!(op.status.success(), "{}", out_said(&op));
        wait_for("dead Tern block closed via tern op stop", || lab.block(&dead_block).is_none());
    }
}

#[test]
fn closing_aca_session_closes_entire_tern_tab_including_splits() {
    let Some(lab) = Lab::new("wholetab") else { return };
    let dir = lab.home.join("proj").display().to_string();

    let split_beside = |block: &str| -> String {
        let o = lab.tern(&["split", block, "right", "--json", "--", "exec cat"]);
        assert!(o.status.success(), "tern split: {}", String::from_utf8_lossy(&o.stderr));
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        v["block"].to_string()
    };

    // 1. `aca stop` on an aca-owned tab with a live split closes BOTH the agent block and the split block (whole tab).
    let s1 = lab.aca(&["new", "fake", &dir, "-t", "StopWholeTab", "-g", "work"]);
    let (b1, r1) = lab.at(&s1);
    wait_for("s1 started", || lab.lines(&format!("starts-{s1}")).len() == 1);
    let split1 = split_beside(&b1);
    assert!(lab.block(&b1).is_some() && lab.block(&split1).is_some());

    lab.aca(&["stop", &s1]);
    wait_for("s1 runner stopped", || !alive(r1));
    wait_for("entire s1 Tern tab (agent + split) closed on stop", || {
        lab.block(&b1).is_none() && lab.block(&split1).is_none()
    });
    assert!(matches!(lab.row(&s1)["state"].as_str(), Some("stopped" | "exited")), "{}", lab.row(&s1));

    // 2. Tern sidebar `op rm` (same path as `d` in TUI / sidebar) on a tab with a live split succeeds and closes whole tab.
    let s2 = lab.aca(&["new", "fake", &dir, "-t", "SidebarRmWholeTab", "-g", "work"]);
    let (b2, r2) = lab.at(&s2);
    wait_for("s2 started", || lab.lines(&format!("starts-{s2}")).len() == 1);
    let split2 = split_beside(&b2);
    assert!(lab.block(&b2).is_some() && lab.block(&split2).is_some());

    let rm_out = lab.aca_with(&[], &["tern", "op", "rm", "--id", &s2]);
    assert!(rm_out.status.success(), "tern op rm failed on split tab: {}", out_said(&rm_out));
    wait_for("entire s2 Tern tab closed on tern op rm", || {
        !alive(r2) && lab.block(&b2).is_none() && lab.block(&split2).is_none()
    });
    assert!(lab.aca_json(&["history", "ls", "--json"]).as_array().unwrap().iter().any(|r| r["id"] == s2.as_str()));

    // 3. `aca history add` on a tab with a live split succeeds and closes whole tab.
    let s3 = lab.aca(&["new", "fake", &dir, "-t", "HistAddWholeTab", "-g", "work"]);
    let (b3, r3) = lab.at(&s3);
    wait_for("s3 started", || lab.lines(&format!("starts-{s3}")).len() == 1);
    let split3 = split_beside(&b3);
    assert!(lab.block(&b3).is_some() && lab.block(&split3).is_some());

    lab.aca(&["history", "add", &s3]);
    wait_for("entire s3 Tern tab closed on history add", || {
        !alive(r3) && lab.block(&b3).is_none() && lab.block(&split3).is_none()
    });
    assert!(lab.aca_json(&["history", "ls", "--json"]).as_array().unwrap().iter().any(|r| r["id"] == s3.as_str()));
}
