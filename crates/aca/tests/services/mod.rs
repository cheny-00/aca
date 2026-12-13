//! Services (`[[services]]`) and `aca screen`. Services rely on launchd, which tests don't touch: the plist written in
//! `state/services` counts as loaded, and the test starts the wrapper (`aca plugin service run`) itself, as launchd would.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Sandbox, alive, write};

/// A wrapper started by the test, as launchd would start it: TERMed when the test ends, however it ends (it stops its
/// command on the way out)
struct Wrapper(Child);

impl Wrapper {
    fn start(sb: &Sandbox, q: &str) -> Wrapper {
        Wrapper(
            sb.cmd()
                .args(["plugin", "service", "run", q])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    /// Wait for it to exit by itself (at most 8 seconds)
    fn exits(&mut self) -> bool {
        let until = Instant::now() + Duration::from_secs(8);
        while Instant::now() < until {
            if self.0.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }
}

impl Drop for Wrapper {
    fn drop(&mut self) {
        // Only while it still runs: once reaped, its pid may already be someone else's
        if let Ok(None) = self.0.try_wait() {
            let _ = Command::new("kill").args(["-TERM", &self.0.id().to_string()]).stderr(Stdio::null()).status();
            let _ = self.exits();
        }
    }
}

/// Wait until it's true, at most `secs` seconds
fn until(secs: u64, ok: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    ok()
}

struct Plugin<'a> {
    sb: &'a Sandbox,
    dir: PathBuf,
}

impl Plugin<'_> {
    /// `t.svc`: a command `bot` (a script that says which version it is, writes down its pid and environment, then waits),
    /// kept running as a service when `service` is set
    fn new(sb: &Sandbox) -> Plugin<'_> {
        let p = Plugin { sb, dir: sb.home.join("work/svc") };
        p.manifest(true);
        p.script("v1");
        p
    }

    fn manifest(&self, service: bool) {
        let mut m = "id = \"t.svc\"\nname = \"Svc\"\nversion = \"1\"\n\
                     [[commands]]\nid = \"bot\"\nexpose = [\"cli\"]\ncommand = [\"sh\", \"bot.sh\"]\n"
            .to_string();
        if service {
            m.push_str("[[services]]\nrun = \"bot\"\n");
        }
        write(&self.dir.join("aca-plugin.toml"), &m);
    }

    fn script(&self, version: &str) {
        write(
            &self.dir.join("bot.sh"),
            &format!(
                "echo \"{version} up $$\"\necho \"stderr line\" >&2\necho $$ >> \"$ACA_PLUGIN_STATE_DIR/pids\"\n\
                 echo \"by=$ACA_INVOKED_BY service=$ACA_PLUGIN_SERVICE state=$ACA_PLUGIN_STATE_DIR\" > \"$ACA_PLUGIN_STATE_DIR/env\"\n\
                 [ -e \"$ACA_PLUGIN_STATE_DIR/off\" ] && \"$ACA_BIN\" plugin disable \"$ACA_PLUGIN_ID\"\n\
                 exec sleep 120\n"
            ),
        );
    }

    fn link(&self) -> String {
        self.sb.aca(&["plugin", "link", self.dir.to_str().unwrap()])
    }

    fn state(&self, f: &str) -> String {
        std::fs::read_to_string(self.sb.home.join("state/plugins/t.svc").join(f)).unwrap_or_default()
    }

    fn plist(&self) -> PathBuf {
        self.sb.home.join("state/services/com.aca.service.t-svc.bot.plist")
    }

    fn record(&self) -> PathBuf {
        self.sb.home.join("state/services/t.svc.bot.json")
    }

    fn row(&self) -> Value {
        let out = self.sb.aca(&["plugin", "service", "ls", "--json"]);
        out.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|r| r["id"] == "t.svc.bot").unwrap_or(Value::Null)
    }

    /// The pid of the command now running, once it's running and isn't `not` (at most 15 seconds)
    fn running(&self, not: &str) -> String {
        let pid = || Some(self.row()["pid"].as_u64().filter(|p| *p != 0)?.to_string()).filter(|p| p != not);
        assert!(until(15, || pid().is_some()), "{}", self.sb.aca(&["plugin", "service"]));
        pid().unwrap()
    }
}

fn exists(p: &Path) -> bool {
    p.exists()
}

/// Its plist follows the plugin: written when linked (runs this aca's wrapper, kept alive, again 10 s after it exits),
/// removed while the plugin is off and back when it's on, rewritten when the plugin is registered again, removed with the
/// record when the manifest drops it or the plugin goes
#[test]
fn a_services_plist_follows_its_plugin_on_off_update_and_removal() {
    let Some(sb) = Sandbox::new("svc-plist") else { return };
    let p = Plugin::new(&sb);
    let out = p.link();
    assert!(!out.contains("提醒"), "{out}");
    let text = std::fs::read_to_string(p.plist()).unwrap();
    assert!(text.contains("<string>service</string>\n        <string>run</string>\n        <string>t.svc.bot</string>"), "{text}");
    assert!(text.contains(env!("CARGO_BIN_EXE_aca")) && text.contains("<key>KeepAlive</key>"), "{text}");
    assert!(text.contains("<key>ThrottleInterval</key>\n    <integer>10</integer>") && text.contains("<key>RunAtLoad</key>"), "{text}");
    // Set up but its wrapper not started (launchd would start it at once): on, not running
    let ls = sb.aca(&["plugin", "service"]);
    assert_eq!(ls, "○ t.svc.bot  已开启 · 未运行", "{ls}");
    let r = p.row();
    assert_eq!(
        (r["enabled"].as_bool(), r["loaded"].as_bool(), r["running"].as_bool(), r["pid"].as_u64()),
        (Some(true), Some(true), Some(false), Some(0))
    );
    assert!(sb.aca(&["help", "plugin"]).contains("plugin service restart <插件.能力>"));

    // Off: removed; on: back
    sb.aca(&["plugin", "disable", "t.svc"]);
    assert!(!exists(&p.plist()));
    assert_eq!(sb.aca(&["plugin", "service"]), "○ t.svc.bot  插件已关闭 · 未运行");
    let o = sb.run(&["plugin", "service", "restart", "t.svc.bot"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("已关闭"), "{o:?}");
    sb.aca(&["plugin", "enable", "t.svc"]);
    assert!(exists(&p.plist()));
    // Registered again (as an update does): rewritten, still there; not running, so restart has nobody to ask
    std::fs::write(p.plist(), "stale").unwrap();
    p.link();
    assert!(std::fs::read_to_string(p.plist()).unwrap().contains("<string>t.svc.bot</string>"));
    let o = sb.run(&["plugin", "service", "restart", "t.svc.bot"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("t.svc.bot 未在运行"), "{o:?}");
    // launchd lost it: listed with what to do, and restart sets it up again
    std::fs::remove_file(p.plist()).unwrap();
    assert!(sb.aca(&["plugin", "service"]).contains("⚠ t.svc.bot 已开启,但系统服务未安装"));
    assert_eq!(sb.aca(&["plugin", "service", "restart", "t.svc.bot"]), "已重新安装 t.svc.bot");
    assert!(exists(&p.plist()));

    // The manifest drops it: removed and forgotten
    p.manifest(false);
    p.link();
    assert!(!exists(&p.plist()) && !exists(&p.record()));
    assert!(sb.aca(&["plugin", "service"]).contains("没有插件设置常驻服务"));
    // Back, then the plugin removed: gone with it
    p.manifest(true);
    p.link();
    assert!(exists(&p.plist()) && exists(&p.record()));
    sb.aca(&["plugin", "unlink", "t.svc"]);
    assert!(!exists(&p.plist()) && !exists(&p.record()));
    // A wrapper started for one that's gone: exits at once and leaves nothing behind
    let mut w = Wrapper::start(&sb, "t.svc.bot");
    assert!(w.exits());
    assert!(!exists(&p.record()) && p.state("pids").is_empty());
}

/// The wrapper runs the command with the plugin's environment and its output in the plugin's log, records each start and
/// exit, starts it again about 10 seconds after it exits, restarts it at once on `restart` and when the plugin is
/// registered again (new code), and stops it and exits by itself once the plugin is switched off or removed
#[test]
fn the_wrapper_keeps_the_command_running_restarts_it_and_exits_once_its_plugin_is_off() {
    let Some(sb) = Sandbox::new("svc-run") else { return };
    let p = Plugin::new(&sb);
    p.link();
    let mut w = Wrapper::start(&sb, "t.svc.bot");
    let first = p.running("");
    assert!(alive(&first));
    // The command's own pid, the environment of a plugin command (no session) plus which service this is
    assert_eq!(p.state("pids").trim(), first);
    let state_dir = sb.home.join("state/plugins/t.svc");
    assert_eq!(p.state("env").trim(), format!("by=service service=t.svc.bot state={}", state_dir.display()));
    let ls = sb.aca(&["plugin", "service", "ls"]);
    assert!(ls.starts_with(&format!("● t.svc.bot  已开启 · 运行中 · pid {first} · ")) && ls.contains("前启动"), "{ls}");
    assert!(!ls.contains("上次"), "{ls}");
    // Both stdout and stderr go to the plugin's log, after a line for the start
    assert!(until(5, || sb.aca(&["plugin", "log", "t.svc"]).contains("stderr line")));
    let log = sb.aca(&["plugin", "log", "t.svc"]);
    assert!(log.contains(" service bot\n") && log.contains(&format!("v1 up {first}")), "{log}");

    // restart: the command is stopped and started again at once (a new pid; the old one gone); not a failure
    let said = sb.aca(&["plugin", "service", "restart", "t.svc.bot"]);
    let second = p.running(&first);
    assert_eq!(said, format!("已重启 t.svc.bot(pid {second})"));
    assert!(until(5, || !alive(&first)));
    assert!(sb.aca(&["plugin", "service"]).contains("上次由 aca 停止"));
    assert!(!sb.aca(&["plugin", "ls"]).contains("常驻服务 bot"));

    // Killed from outside: recorded, named as failing, and started again about 10 seconds later
    let killed = Instant::now();
    assert!(Command::new("kill").args(["-KILL", &second]).status().unwrap().success());
    assert!(until(3, || p.row()["running"] == false));
    let ls = sb.aca(&["plugin", "service"]);
    assert!(ls.contains("已开启 · 未运行") && ls.contains("上次退出:被信号 9 终止"), "{ls}");
    let health = sb.aca(&["plugin", "ls"]);
    assert!(health.contains("⚠ t.svc:常驻服务 bot 被信号 9 终止"), "{health}");
    let third = p.running(&second);
    let waited = killed.elapsed();
    assert!(waited >= Duration::from_secs(9) && waited < Duration::from_secs(15), "{waited:?}");
    assert_eq!(p.row()["rc"], Value::Null);

    // Registered again with new code (an update): the running one starts again on it
    p.script("v2");
    p.link();
    let fourth = p.running(&third);
    assert!(until(5, || sb.aca(&["plugin", "log", "t.svc"]).contains(&format!("v2 up {fourth}"))));
    assert!(until(5, || !alive(&third)));

    // Plugin switched off: its plist goes, and the wrapper stops the command and exits by itself
    sb.aca(&["plugin", "disable", "t.svc"]);
    assert!(w.exits(), "the wrapper didn't exit after the plugin was switched off");
    assert!(until(5, || !alive(&fourth)));
    let r = p.row();
    assert_eq!((r["running"].as_bool(), r["stopped"].as_bool()), (Some(false), Some(true)), "{r}");
    assert!(sb.aca(&["plugin", "service"]).starts_with("○ t.svc.bot  插件已关闭 · 未运行"));
    // On again (launchd would start it at once). Its own command switches its plugin off: aca leaves it alone while that
    // runs, and the wrapper sees the plugin off in the registry, stops it and exits
    sb.aca(&["plugin", "enable", "t.svc"]);
    let mut w = Wrapper::start(&sb, "t.svc.bot");
    let fifth = p.running(&fourth);
    write(&sb.home.join("state/plugins/t.svc/off"), "");
    sb.aca(&["plugin", "service", "restart", "t.svc.bot"]);
    assert!(w.exits(), "the wrapper didn't exit after its command switched its plugin off");
    assert!(until(5, || !alive(&fifth)) && !p.plist().exists());
    assert!(sb.aca(&["plugin", "service"]).starts_with("○ t.svc.bot  插件已关闭 · 未运行"));
    std::fs::remove_file(sb.home.join("state/plugins/t.svc/off")).unwrap();
    // On again; then removed: it exits by itself and its record goes
    sb.aca(&["plugin", "enable", "t.svc"]);
    let mut w = Wrapper::start(&sb, "t.svc.bot");
    let fifth = p.running(&fifth);
    sb.aca(&["plugin", "remove", "t.svc"]);
    assert!(w.exits(), "the wrapper didn't exit after the plugin was removed");
    assert!(until(5, || !alive(&fifth)));
    assert!(!p.record().exists() && !p.plist().exists());
}

/// Setting it up fails (in tests its plist can't be written; for real, launchctl can't load it): that's recorded like a
/// start that failed — `aca plugin service` says why and the health check names it — while the plugin stays on; once it
/// can be set up again, restart does
#[test]
fn a_service_that_cant_be_set_up_says_why_and_counts_as_a_problem() {
    let Some(sb) = Sandbox::new("svc-why") else { return };
    let p = Plugin::new(&sb);
    p.link();
    std::fs::remove_file(p.plist()).unwrap();
    std::fs::create_dir(p.plist()).unwrap();
    // Registered again (an update, a built-in plugin rewritten): set up again, which fails
    let out = p.link();
    assert!(out.contains("常驻服务设置失败:t.svc.bot:无法写入常驻服务的 plist"), "{out}");
    let r = p.row();
    assert_eq!((r["enabled"].as_bool(), r["running"].as_bool(), r["stopped"].as_bool()), (Some(true), Some(false), Some(false)), "{r}");
    assert!(r["why"].as_str().unwrap().starts_with("无法写入常驻服务的 plist") && r["rc"].is_null(), "{r}");
    assert!(r["exited"].as_u64().unwrap() > 0);
    let ls = sb.aca(&["plugin", "service"]);
    assert!(ls.starts_with("○ t.svc.bot  已开启 · 未运行 · 上次退出:无法写入常驻服务的 plist"), "{ls}");
    let health = sb.aca(&["plugin", "ls"]);
    assert!(health.contains("⚠ t.svc:常驻服务 bot 无法写入常驻服务的 plist"), "{health}");
    // It can be written again: restart sets it up
    std::fs::remove_dir(p.plist()).unwrap();
    assert!(sb.aca(&["plugin", "ls"]).contains("⚠ t.svc:常驻服务 bot 无法写入常驻服务的 plist"));
    assert_eq!(sb.aca(&["plugin", "service", "restart", "t.svc.bot"]), "已重新安装 t.svc.bot");
    assert!(p.plist().is_file());
}

/// `aca screen`: the plain text on its pane now, the last N lines (40 by default), no empty lines at the end; a session
/// that isn't running exits 1 and says so on stderr
#[test]
fn screen_prints_the_last_lines_of_a_running_sessions_pane() {
    let Some(sb) = Sandbox::new("screen") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "scr", &sb.proj()]);
    let pane = sb.pane(&id);
    let lines: Vec<String> = (1..=45).map(|i| format!("\x1b[1;32mline {i}\x1b[0m")).collect();
    sb.tmux(&["resize-window", "-t", &pane, "-x", "100", "-y", "60"]);
    sb.set_screen(&id, &pane, &lines.join("\n"));
    assert!(sb.wait_screen(&pane, "line 45").contains("line 45"));
    let plain: Vec<String> = (1..=45).map(|i| format!("line {i}")).collect();
    let out = sb.aca(&["screen", &id]);
    assert_eq!(out, plain[5..].join("\n"), "{out}");
    assert!(!out.contains('\x1b'));
    assert_eq!(sb.aca(&["screen", &id, "-n", "3"]), plain[42..].join("\n"));
    assert_eq!(sb.aca(&["screen", "-n", "1", &id]), "line 45");
    let o = sb.run(&["screen", &id, "-n", "0"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("-n 要一个正整数"), "{o:?}");
    sb.aca(&["stop", &id]);
    let o = sb.run(&["screen", &id]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(o.stdout.is_empty() && String::from_utf8_lossy(&o.stderr).contains(&format!("{id} 未在运行")), "{o:?}");
    let o = sb.cmd().env("ACA_LANG", "en").args(["screen", &id]).output().unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains(&format!("{id} isn't running")), "{o:?}");
}
