#![cfg(target_os = "macos")]
//! Isolated dual-window macOS GUI test for Tern viewing tmux-backed ACA sessions.
//! Run explicitly: `cargo test -p aca --test tern_windows v03_b3t_tern_switch -- --ignored --exact`

use std::ffi::OsStr;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn block_id(v: &Value) -> Option<String> {
    v.as_u64().filter(|&n| n > 0).map(|n| n.to_string()).or_else(|| v.as_str().filter(|s| !s.is_empty()).map(str::to_string))
}

fn wait_for(what: &str, mut check: impl FnMut() -> Result<(), String>) {
    let start = Instant::now();
    loop {
        let Err(err) = check() else { return };
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}: {err}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn kill_child(slot: &mut Option<Child>) {
    if let Some(mut c) = slot.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn check_child(slot: &mut Option<Child>, label: &str, err_log: &Path) {
    let child = slot.as_mut().unwrap_or_else(|| panic!("{label} is not running"));
    if let Some(st) = child.try_wait().expect("poll child") {
        panic!("{label} exited with {st}: {}", fs::read_to_string(err_log).unwrap_or_default());
    }
}

fn isolated_root() -> PathBuf {
    let base = Path::new("/private/tmp");
    assert!(base.is_dir(), "/private/tmp missing");
    let pid = std::process::id();
    let tag = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() & 0xffff_ffff;
    for n in 0u32..64 {
        let cand = base.join(format!("b3t-{pid:x}-{tag:x}-{n:x}"));
        match fs::create_dir(&cand) {
            Ok(()) => return fs::canonicalize(&cand).expect("canonicalize isolated root"),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("create {}: {e}", cand.display()),
        }
    }
    panic!("failed to allocate unique root under /private/tmp");
}

fn sandbox_profile(h: &str, uid: u32, tmux_sock: &str) -> String {
    assert!(h.starts_with("/private/tmp/") && h.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_')), "bad h: {h}");
    assert!(
        !tmux_sock.is_empty() && tmux_sock.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "bad tmux socket: {tmux_sock}"
    );
    format!(
        "(version 1)(allow default)(deny file-read-data file-write* (subpath \"/Users\"))\
         (deny network-outbound)(allow network-outbound (subpath \"{h}\")\
         (literal \"/private/tmp/tmux-{uid}/{tmux_sock}\")(subpath \"/private/var/run\"))\
         (deny appleevent-send)"
    )
}

fn window_clients(world: &Value) -> Vec<(String, String)> {
    world["clients"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["kind"].as_str() == Some("window"))
        .filter_map(|c| {
            let conn = c.get("conn").filter(|v| !v.is_null())?;
            let conn = conn.as_str().map(str::to_string).unwrap_or_else(|| conn.to_string());
            Some((conn, c.get("window")?.as_str()?.to_string()))
        })
        .collect()
}

fn check_inspect_front(world: &Value, tabs: usize, block: &str) -> Result<(), String> {
    let sessions = world["sessions"].as_array().ok_or_else(|| format!("missing sessions: {world}"))?;
    let shown: Vec<&Value> = sessions.iter().filter(|s| s["shown"] == true).collect();
    if shown.len() != 1 {
        return Err(format!("expected 1 shown session, got {}: {world}", shown.len()));
    }
    let stabs = shown[0]["tabs"].as_array().ok_or_else(|| format!("missing tabs: {}", shown[0]))?;
    if stabs.len() != tabs {
        return Err(format!("expected {tabs} tabs, got {}: {}", stabs.len(), shown[0]));
    }
    let shown_tabs: Vec<&Value> = stabs.iter().filter(|t| t["shown"] == true).collect();
    if shown_tabs.len() != 1 {
        return Err(format!("expected 1 shown tab, got {}: {}", shown_tabs.len(), shown[0]));
    }
    let blocks = shown_tabs[0]["blocks"].as_array().ok_or_else(|| format!("missing blocks: {}", shown_tabs[0]))?;
    let focused: Vec<&Value> = blocks.iter().filter(|b| b["focused"] == true).collect();
    if focused.len() != 1 {
        return Err(format!("expected 1 focused block, got {}: {}", focused.len(), shown_tabs[0]));
    }
    let got = block_id(&focused[0]["id"]).unwrap_or_default();
    if got != block || !focused[0]["exited"].is_null() {
        return Err(format!("focused block={got:?} exited={}, want {block:?}", focused[0]["exited"]));
    }
    Ok(())
}

struct Lab {
    h: PathBuf,
    work: PathBuf,
    tern: PathBuf,
    tmux: PathBuf,
    tmux_sock: String,
    profile: String,
    daemon: Option<Child>,
    win1: Option<Child>,
    win2: Option<Child>,
    win3: Option<Child>,
}

impl Lab {
    fn new() -> Self {
        assert!(Path::new("/usr/bin/sandbox-exec").is_file(), "/usr/bin/sandbox-exec missing");
        let tern = fs::canonicalize("/Applications/Tern.app/Contents/MacOS/tern")
            .expect("Tern.app binary missing at /Applications/Tern.app/Contents/MacOS/tern");
        assert!(tern.is_file(), "Tern path is not a file: {}", tern.display());
        let tmux = ["/opt/homebrew/bin/tmux", "/usr/local/bin/tmux", "/opt/local/bin/tmux"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
            .and_then(|p| fs::canonicalize(p).ok())
            .expect("tmux binary missing");

        let h = isolated_root();
        let uid = fs::metadata(&h).expect("stat isolated root").uid();
        let tmux_sock = h.file_name().and_then(OsStr::to_str).expect("root basename").to_string();
        let profile = sandbox_profile(h.to_str().expect("UTF-8 root"), uid, &tmux_sock);
        for d in ["home", "tmp", "tern", "logs", "aca/config", "work"] {
            fs::create_dir_all(h.join(d)).unwrap();
        }
        let quiet = r#"{ "auto_update": false, "crash_reports": false, "tray_icon": false,
  "agents": { "notify_needs_attention": false, "notify_turn_finished": false } }"#;
        fs::write(h.join("tern/settings.json"), quiet).unwrap();

        let script = h.join("mock.sh");
        fs::write(&script, "#!/bin/sh\necho $$ >> \"$ACA_HOME/pids-$ACA_SESSION_ID\"\necho \"Live $ACA_SESSION_ID\"\nexec cat\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(h.join("aca/config/config.toml"), format!("[tools.mock]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", script.display()))
            .unwrap();

        let work = h.join("work");
        let lab = Self { h, work, tern, tmux, tmux_sock, profile, daemon: None, win1: None, win2: None, win3: None };
        let tv = lab.base_cmd(&lab.tmux).arg("-V").output().expect("run tmux -V");
        assert!(tv.status.success(), "tmux -V failed: {}", String::from_utf8_lossy(&tv.stderr));
        lab
    }

    fn base_cmd(&self, prog: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(prog);
        c.env_clear()
            .current_dir(&self.work)
            .env("HOME", self.h.join("home"))
            .env("CFFIXED_USER_HOME", self.h.join("home"))
            .env("TMPDIR", self.h.join("tmp"))
            .env("ZDOTDIR", self.h.join("home"))
            .env("TERN_CONFIG_DIR", self.h.join("tern"))
            .env("STENCIL_LOG_DIR", self.h.join("logs"))
            .env("TERN_DAEMON_SOCKET", self.h.join("d"))
            .env("ACA_HOME", self.h.join("aca"))
            .env("ACA_TMUX_SOCKET", &self.tmux_sock)
            .env("ACA_IME", "0")
            .env("ACA_LANG", "en")
            .env("SHELL", "/bin/sh")
            .env("LANG", "en_US.UTF-8")
            .env("TERM", "xterm-256color")
            .env("PATH", "/usr/bin:/bin");
        c
    }

    fn spawn_sandboxed(&self, label: &str, args: &[&OsStr]) -> Child {
        let err = File::create(self.h.join("logs").join(format!("{label}.err"))).expect("create stderr log");
        let mut c = self.base_cmd("/usr/bin/sandbox-exec");
        c.args(["-p", &self.profile]).arg(&self.tern).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(err));
        c.spawn().unwrap_or_else(|e| panic!("spawn {label}: {e}"))
    }

    fn start_daemon(&mut self) {
        let sock = self.h.join("d");
        self.daemon = Some(self.spawn_sandboxed("daemon", &[OsStr::new("daemon"), OsStr::new("--socket"), sock.as_os_str()]));
        wait_for("isolated Tern daemon", || {
            self.assert_alive(false, false, false);
            if !self.h.join("d").exists() {
                return Err("daemon socket missing".into());
            }
            self.inspect(None).map(|_| ())
        });
    }

    fn spawn_window(&self, name: &str) -> Child {
        let sock = self.h.join(name);
        self.spawn_sandboxed(name, &[OsStr::new("--control"), sock.as_os_str()])
    }

    fn assert_alive(&mut self, w1: bool, w2: bool, w3: bool) {
        let logs = self.h.join("logs");
        check_child(&mut self.daemon, "daemon", &logs.join("daemon.err"));
        if w1 {
            check_child(&mut self.win1, "w1", &logs.join("w1.err"));
        }
        if w2 {
            check_child(&mut self.win2, "w2", &logs.join("w2.err"));
        }
        if w3 {
            check_child(&mut self.win3, "w3", &logs.join("w3.err"));
        }
    }

    fn tern(&self, args: &[&str]) -> Output {
        self.base_cmd(&self.tern).args(args).stdin(Stdio::null()).output().expect("run tern")
    }

    fn inspect(&self, window: Option<&str>) -> Result<Value, String> {
        let mut args = vec!["inspect", "--json"];
        if let Some(k) = window {
            args.extend(["--window", k]);
        }
        let o = self.tern(&args);
        if !o.status.success() {
            return Err(format!("tern {args:?}: {}", String::from_utf8_lossy(&o.stderr)));
        }
        serde_json::from_slice(&o.stdout).map_err(|e| format!("inspect JSON: {e}"))
    }

    fn ctl_state(&self, sock: &str) -> Result<(String, usize), String> {
        let path = self.h.join(sock);
        if !path.exists() {
            return Err(format!("control socket {} missing", path.display()));
        }
        let o = self.tern(&["ctl", "--control", path.to_str().unwrap(), "state"]);
        if !o.status.success() {
            return Err(format!("ctl state ({sock}): {}", String::from_utf8_lossy(&o.stderr)));
        }
        let v: Value = serde_json::from_slice(&o.stdout).map_err(|e| format!("ctl JSON: {e}"))?;
        let focused = block_id(&v["focused"]["id"]).ok_or_else(|| format!("missing focused.id: {v}"))?;
        let tabs = v["tabs"].as_array().ok_or_else(|| format!("missing tabs: {v}"))?.len();
        Ok((focused, tabs))
    }

    fn aca_ok(&self, extra: &[(&str, &str)], args: &[&str]) -> String {
        let o = self
            .base_cmd(env!("CARGO_BIN_EXE_aca"))
            .env("TERN_EXE", &self.tern)
            .envs(extra.iter().copied())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run aca");
        assert!(
            o.status.success(),
            "aca {args:?} failed: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn new_tmux(&self, title: &str) -> (String, String, u32) {
        let dir = self.work.to_str().unwrap();
        let id = self.aca_ok(&[("ACA_BACKEND", "tmux")], &["new", "mock", dir, "-g", "lab", "-t", title]);
        let marker = format!("Live {id}");
        wait_for(&format!("mock {title} ({id})"), || {
            let pids = self.pids(&id);
            if pids.len() != 1 || !aca_core::proc::alive(pids[0]) {
                return Err(format!("pids={pids:?}"));
            }
            let scr = self.aca_ok(&[("ACA_BACKEND", "tmux")], &["screen", &id]);
            if !scr.contains(&marker) {
                return Err(format!("screen missing {marker:?}"));
            }
            Ok(())
        });
        let pids = self.pids(&id);
        assert_eq!(pids.len(), 1, "expected 1 start for {id}: {pids:?}");
        let rows: Value = serde_json::from_str(&self.aca_ok(&[("ACA_BACKEND", "tmux")], &["ls", "--json"])).unwrap();
        let pane = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id.as_str())
            .and_then(|r| r["pane"].as_str())
            .filter(|p| !p.is_empty())
            .expect("tmux pane")
            .to_string();
        (id, pane, pids[0])
    }

    fn tern_go(&self, win: &str, id: &str) -> Value {
        let out = self.aca_ok(&[("ACA_BACKEND", "tern"), ("TERN_WINDOW_KEY", win)], &["tern", "go", id]);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("tern go JSON ({out:?}): {e}"))
    }

    fn pids(&self, id: &str) -> Vec<u32> {
        fs::read_to_string(self.h.join("aca").join(format!("pids-{id}")))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    fn assert_pids(&self, sessions: &[(&str, u32)]) {
        for &(id, pid) in sessions {
            assert_eq!(self.pids(id), [pid], "session {id} restarted or changed PID");
            assert!(aca_core::proc::alive(pid), "session {id} PID {pid} died");
        }
    }

    fn tmux_clients(&self) -> Vec<(u32, String, String)> {
        let o = self
            .base_cmd(&self.tmux)
            .args(["-u", "-L", &self.tmux_sock, "list-clients", "-F", "#{client_pid} #{client_name} #{client_control_mode} #{pane_id}"])
            .stdin(Stdio::null())
            .output()
            .expect("run tmux list-clients");
        if !o.status.success() {
            return vec![];
        }
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|line| {
                let mut it = line.split_whitespace();
                let (Some(p), Some(t), Some(c), Some(pane)) = (it.next(), it.next(), it.next(), it.next()) else { return None };
                let pid: u32 = (c == "0").then_some(p)?.parse().ok()?;
                (pid > 0).then(|| (pid, t.to_string(), pane.to_string()))
            })
            .collect()
    }

    fn check_clients(&self, w1: Option<(u32, &str, &str)>, w2: (u32, &str, &str)) -> Result<(), String> {
        let clients = self.tmux_clients();
        let has = |(pid, tty, pane): (u32, &str, &str)| clients.iter().any(|(p, t, pn)| *p == pid && t == tty && pn == pane);
        if clients.len() != 2 || !has(w2) || w1.is_some_and(|exp| !has(exp)) {
            return Err(format!("unexpected tmux clients: {clients:?}"));
        }
        Ok(())
    }

    fn verify_window(&self, sock: &str, key: &str, block: &str, tabs: usize, live: Option<&str>, ids: &[&str]) -> Result<(), String> {
        let (focused, count) = self.ctl_state(sock)?;
        if focused != block || count != tabs {
            return Err(format!("{sock} state=({focused:?}, {count}), want=({block:?}, {tabs})"));
        }
        check_inspect_front(&self.inspect(Some(key))?, tabs, block)?;
        if let Some(id) = live {
            let o = self.tern(&["capture", block, "--window", key]);
            if !o.status.success() {
                return Err(format!("capture {block} --window {key:?}: {}", String::from_utf8_lossy(&o.stderr)));
            }
            let cap = String::from_utf8_lossy(&o.stdout);
            if !cap.contains(&format!("Live {id}")) {
                return Err(format!("capture({block}, {key:?}) missing Live {id}: {cap:?}"));
            }
            for &other in ids {
                if other != id && cap.contains(&format!("Live {other}")) {
                    return Err(format!("capture({block}, {key:?}) contains unexpected Live {other}"));
                }
            }
        }
        Ok(())
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        kill_child(&mut self.win3);
        kill_child(&mut self.win2);
        kill_child(&mut self.win1);
        kill_child(&mut self.daemon);
        let _ = self
            .base_cmd(&self.tmux)
            .args(["-L", &self.tmux_sock, "kill-server"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if self.h.starts_with("/private/tmp/") {
            let _ = fs::remove_dir_all(&self.h);
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires an isolated macOS desktop and an explicit GUI test run"]
fn v03_b3t_tern_switch() {
    let mut lab = Lab::new();
    lab.start_daemon();

    // Launch window 1 first so it binds key "", then window 2 for key "2".
    lab.win1 = Some(lab.spawn_window("w1"));
    let mut w1_init = None;
    wait_for("window 1 ready as key \"\"", || {
        lab.assert_alive(true, false, false);
        let clients = window_clients(&lab.inspect(None)?);
        let Some((c1, _)) = clients.iter().find(|(_, w)| w.is_empty()) else {
            return Err(format!("window \"\" missing: {clients:?}"));
        };
        let (home, tabs) = lab.ctl_state("w1")?;
        if tabs == 0 {
            return Err("window 1 has 0 tabs".into());
        }
        check_inspect_front(&lab.inspect(Some(""))?, tabs, &home)?;
        w1_init = Some((c1.clone(), home, tabs));
        Ok(())
    });
    let (conn_w1, w1_home, w1_init_tabs) = w1_init.unwrap();

    lab.win2 = Some(lab.spawn_window("w2"));
    let mut w2_init = None;
    wait_for("window 2 ready as key \"2\"", || {
        lab.assert_alive(true, true, false);
        let clients = window_clients(&lab.inspect(None)?);
        let Some((c1, _)) = clients.iter().find(|(_, w)| w.is_empty()) else {
            return Err(format!("window \"\" missing: {clients:?}"));
        };
        let Some((c2, _)) = clients.iter().find(|(_, w)| w == "2") else {
            return Err(format!("window \"2\" missing: {clients:?}"));
        };
        if *c1 != conn_w1 || c1 == c2 {
            return Err(format!("need two distinct window conns: {clients:?}"));
        }
        let (home, tabs) = lab.ctl_state("w2")?;
        if tabs == 0 {
            return Err("window 2 has 0 tabs".into());
        }
        check_inspect_front(&lab.inspect(Some("2"))?, tabs, &home)?;
        lab.verify_window("w1", "", &w1_home, w1_init_tabs, None, &[])?;
        w2_init = Some((c2.clone(), home, tabs));
        Ok(())
    });
    let (conn_w2, w2_home, w2_init_tabs) = w2_init.unwrap();
    assert_ne!(w1_home, w2_home);

    let (id_a, pane_a, pid_a) = lab.new_tmux("A");
    let (id_b, pane_b, pid_b) = lab.new_tmux("B");
    let (id_c, pane_c, pid_c) = lab.new_tmux("C");
    assert!(id_a != id_b && id_b != id_c && id_a != id_c);
    assert!(pane_a != pane_b && pane_b != pane_c && pane_a != pane_c);
    assert!(pid_a != pid_b && pid_b != pid_c && pid_a != pid_c);
    let ids = [id_a.as_str(), id_b.as_str(), id_c.as_str()];
    let pids = [(id_a.as_str(), pid_a), (id_b.as_str(), pid_b), (id_c.as_str(), pid_c)];

    // Window 2 attaches to B first.
    let went_b = lab.tern_go("2", &id_b);
    assert_eq!((went_b["id"].as_str(), went_b["at"].as_str()), (Some(id_b.as_str()), Some("tmux")), "{went_b}");
    let viewer_2 = went_b["pane"].as_str().filter(|s| !s.is_empty()).expect("viewer_2").to_string();
    assert!(viewer_2 != w2_home && viewer_2 != w1_home, "{went_b}");
    let w2_tabs = w2_init_tabs + 1;
    let mut w2_cli = None;
    wait_for("window 2 attach B", || {
        lab.assert_alive(true, true, false);
        lab.verify_window("w2", "2", &viewer_2, w2_tabs, Some(&id_b), &ids)?;
        lab.verify_window("w1", "", &w1_home, w1_init_tabs, None, &ids)?;
        let clients = lab.tmux_clients();
        if clients.len() != 1 || clients[0].2 != pane_b {
            return Err(format!("expected 1 tmux client on {pane_b}: {clients:?}"));
        }
        w2_cli = Some((clients[0].0, clients[0].1.clone()));
        Ok(())
    });
    let (w2_pid, w2_tty) = w2_cli.unwrap();

    // Window 1 attaches to A next; afterwards neither window grows tabs again.
    let went_a = lab.tern_go("", &id_a);
    assert_eq!((went_a["id"].as_str(), went_a["at"].as_str()), (Some(id_a.as_str()), Some("tmux")), "{went_a}");
    let viewer_1 = went_a["pane"].as_str().filter(|s| !s.is_empty()).expect("viewer_1").to_string();
    assert!(viewer_1 != w1_home && viewer_1 != w2_home && viewer_1 != viewer_2, "{went_a}");
    let w1_tabs = w1_init_tabs + 1;
    let mut w1_cli = None;
    wait_for("window 1 attach A", || {
        lab.assert_alive(true, true, false);
        lab.verify_window("w1", "", &viewer_1, w1_tabs, Some(&id_a), &ids)?;
        lab.verify_window("w2", "2", &viewer_2, w2_tabs, Some(&id_b), &ids)?;
        let clients = lab.tmux_clients();
        let has_w2 = clients.iter().any(|(p, t, pn)| *p == w2_pid && *t == w2_tty && *pn == pane_b);
        let Some((p1, t1, _)) = clients.iter().find(|(p, t, pn)| *p != w2_pid && *t != w2_tty && *pn == pane_a) else {
            return Err(format!("window 1 tmux client missing on {pane_a}: {clients:?}"));
        };
        if clients.len() != 2 || !has_w2 {
            return Err(format!("unexpected tmux clients: {clients:?}"));
        }
        w1_cli = Some((*p1, t1.clone()));
        Ok(())
    });
    let (w1_pid, w1_tty) = w1_cli.unwrap();
    let w2_exp = (w2_pid, w2_tty.as_str(), pane_b.as_str());
    lab.assert_pids(&pids);

    // Cross-window focus and unknown window keys must be rejected.
    for args in [
        ["focus", viewer_2.as_str(), "--window", ""],
        ["focus", viewer_1.as_str(), "--window", "2"],
        ["focus", w2_home.as_str(), "--window", ""],
        ["focus", w1_home.as_str(), "--window", "2"],
        ["focus", viewer_1.as_str(), "--window", "999"],
    ] {
        assert!(!lab.tern(&args).status.success(), "wrong-window focus {args:?} unexpectedly succeeded");
    }
    lab.verify_window("w1", "", &viewer_1, w1_tabs, Some(&id_a), &ids).unwrap();
    lab.verify_window("w2", "2", &viewer_2, w2_tabs, Some(&id_b), &ids).unwrap();

    // Window 1 cycles A -> B -> C -> original overview block for 10 rounds; window 2 stays pinned on the same B.
    let targets = [(id_a.as_str(), pane_a.as_str()), (id_b.as_str(), pane_b.as_str()), (id_c.as_str(), pane_c.as_str())];
    for round in 0..10 {
        for &(id, pane) in &targets {
            let went = lab.tern_go("", id);
            assert_eq!(
                (went["id"].as_str(), went["at"].as_str(), went["pane"].as_str()),
                (Some(id), Some("tmux"), Some(viewer_1.as_str())),
                "round {round} go {id}: {went}"
            );
            wait_for(&format!("round {round} window 1 -> {id}"), || {
                lab.assert_alive(true, true, false);
                lab.verify_window("w1", "", &viewer_1, w1_tabs, Some(id), &ids)?;
                lab.verify_window("w2", "2", &viewer_2, w2_tabs, Some(&id_b), &ids)?;
                lab.check_clients(Some((w1_pid, &w1_tty, pane)), w2_exp)
            });
            lab.assert_pids(&pids);
        }
        let back = lab.tern(&["focus", &w1_home, "--window", ""]);
        assert!(back.status.success(), "round {round} overview focus: {}", String::from_utf8_lossy(&back.stderr));
        wait_for(&format!("round {round} window 1 -> overview"), || {
            lab.assert_alive(true, true, false);
            lab.verify_window("w1", "", &w1_home, w1_tabs, None, &ids)?;
            lab.verify_window("w2", "2", &viewer_2, w2_tabs, Some(&id_b), &ids)?;
            lab.check_clients(None, w2_exp)
        });
        lab.assert_pids(&pids);
    }

    // Close window 1 process only; window 2 remains untouched on B.
    kill_child(&mut lab.win1);
    wait_for("window 1 disconnect", || {
        lab.assert_alive(false, true, false);
        let clients = window_clients(&lab.inspect(None)?);
        let gone = !clients.iter().any(|(c, w)| *c == conn_w1 || w.is_empty());
        let kept = clients.iter().any(|(c, w)| *c == conn_w2 && w == "2");
        if !gone || !kept {
            return Err(format!("clients after closing w1: {clients:?}"));
        }
        lab.verify_window("w2", "2", &viewer_2, w2_tabs, Some(&id_b), &ids)
    });
    lab.assert_pids(&pids);

    // Remount window 1 on --control h/w3 and confirm persistence plus window 2 invariance.
    lab.win3 = Some(lab.spawn_window("w3"));
    wait_for("window 3 remount", || {
        lab.assert_alive(false, true, true);
        let clients = window_clients(&lab.inspect(None)?);
        let w2_ok = clients.iter().any(|(c, w)| *c == conn_w2 && w == "2");
        let w3_ok = clients.iter().any(|(c, w)| w.is_empty() && *c != conn_w1 && *c != conn_w2);
        if !w2_ok || !w3_ok {
            return Err(format!("clients after mounting w3: {clients:?}"));
        }
        lab.verify_window("w3", "", &w1_home, w1_tabs, None, &ids)?;
        lab.verify_window("w2", "2", &viewer_2, w2_tabs, Some(&id_b), &ids)
    });

    let went_remount = lab.tern_go("", &id_a);
    assert_eq!(
        (went_remount["id"].as_str(), went_remount["at"].as_str(), went_remount["pane"].as_str()),
        (Some(id_a.as_str()), Some("tmux"), Some(viewer_1.as_str())),
        "{went_remount}"
    );
    wait_for("window 3 switch A on persisted viewer_1", || {
        lab.assert_alive(false, true, true);
        lab.verify_window("w3", "", &viewer_1, w1_tabs, Some(&id_a), &ids)?;
        lab.verify_window("w2", "2", &viewer_2, w2_tabs, Some(&id_b), &ids)?;
        lab.check_clients(Some((w1_pid, &w1_tty, &pane_a)), w2_exp)
    });
    assert!(!lab.tern(&["focus", &viewer_2, "--window", ""]).status.success());
    assert!(!lab.tern(&["focus", &viewer_1, "--window", "2"]).status.success());
    lab.assert_pids(&pids);
}
