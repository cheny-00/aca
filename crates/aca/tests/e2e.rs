//! Runs it all end to end from the command line: starts real tmux sessions (with a fake agent inside), sends hooks, and checks
//! states, titles and events.
//!
//! Each test has its own `ACA_HOME` and its own tmux server (`-L`): they don't affect each other and can't touch real sessions.
//! Skipped when the machine has no tmux.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

mod compact;
mod context;
mod discord_threads;
mod gateway_auth;
mod mounts;
mod services;
mod x1_context;
mod x2_basket;

struct Sandbox {
    home: PathBuf,
    socket: String,
}

/// The directory in each sandbox, first in [`Sandbox::path`], with a curl that never reaches Discord. aca.discord's event
/// handlers run detached with the PATH of whoever emitted the event: without it, an event from `sb.aca` or `sb.hook` in a
/// sandbox with the plugin on goes to the real Discord (the stand-in curl of discord_threads is only in `discord.run`'s PATH)
const NO_DISCORD: &str = "no-discord";

/// That curl: anything for Discord fails as if it couldn't connect (curl's 7), the rest goes to the next curl in PATH
const NO_DISCORD_CURL: &str = r#"#!/bin/sh
for a in "$@"; do
  case "$a" in *discord.com*|*discordapp.com*) echo "e2e: no real Discord in tests: $a" >&2; exit 7 ;; esac
done
me=$(dirname "$0")
IFS=:
for d in $PATH; do
  if [ "$d" != "$me" ] && [ -x "$d/curl" ]; then exec "$d/curl" "$@"; fi
done
echo "e2e: no curl in PATH" >&2
exit 127
"#;

/// Not a single identity variable of the outer session is kept: a tmux server hands every session the environment of the moment
/// it started
fn scrub(c: &mut Command) -> &mut Command {
    for (k, _) in std::env::vars() {
        // Drop everything starting with CLAUDE: it says which config directory the outer session uses and where to get login credentials
        if k.starts_with("AGENTDECK_")
            || k.starts_with("CLAUDE")
            || k.starts_with("ACA_")
            || k.starts_with("TERN_")
            || matches!(k.as_str(), "TMUX" | "TMUX_PANE")
        {
            c.env_remove(k);
        }
    }
    // aca calls git when it opens a worktree: don't read your global config (hooks, signing)
    c.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
    // The assertions below are written in Chinese (the default is English)
    c.env("ACA_LANG", "zh")
}

/// git called by the tests themselves: likewise without the global config; must succeed; returns stdout
fn git(dir: &Path, args: &[&str]) -> String {
    let mut c = Command::new("git");
    let o = scrub(&mut c).arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}:{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

impl Sandbox {
    /// None = tmux isn't installed
    fn new(name: &str) -> Option<Sandbox> {
        if Command::new("tmux").arg("-V").output().is_err() {
            eprintln!("没有 tmux,跳过");
            return None;
        }
        let home = std::env::temp_dir().join(format!("aca-e2e-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("config")).unwrap();
        std::fs::create_dir_all(home.join("user-home")).unwrap();
        std::fs::create_dir_all(home.join("proj")).unwrap();
        // The fake agent: started the Claude way (with --session-id, --settings), and does nothing itself
        std::fs::write(home.join("router.py"), include_str!("fake_router.py")).unwrap();
        std::fs::write(home.join("agent.sh"), "#!/bin/sh\nif [ -n \"$ACA_ROUTER_SHIFT\" ]; then exec python3 \"$ACA_HOME/router.py\" \"$@\"; fi\necho fake agent up\nexec sleep 600\n").unwrap();
        let cfg = format!("[tools.fake]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", home.join("agent.sh").display());
        std::fs::write(home.join("config/config.toml"), cfg).unwrap();
        let curl = home.join(NO_DISCORD).join("curl");
        std::fs::create_dir_all(curl.parent().unwrap()).unwrap();
        std::fs::write(&curl, NO_DISCORD_CURL).unwrap();
        std::fs::set_permissions(&curl, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        Some(Sandbox { socket: format!("aca-e2e-{}-{name}", std::process::id()), home })
    }

    /// PATH with the curl that refuses Discord first: what aca, its plugins and the tmux server it starts look curl up in
    fn path(&self) -> String {
        format!("{}:{}", self.home.join(NO_DISCORD).display(), std::env::var("PATH").unwrap_or_default())
    }

    // A private socket still loads the user's tmux config and plugins on every server startup.
    // Keep HOME separate from ACA_HOME so the CLI preserves absolute paths to its files.
    fn command(&self, bin: &str) -> Command {
        let mut c = Command::new(bin);
        scrub(&mut c).env("HOME", self.home.join("user-home")).env_remove("XDG_CONFIG_HOME").env("PATH", self.path());
        c
    }

    fn cmd(&self) -> Command {
        let mut c = self.command(env!("CARGO_BIN_EXE_aca"));
        c.env("ACA_HOME", &self.home).env("ACA_TMUX_SOCKET", &self.socket);
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    /// Run one command; must succeed; returns stdout
    fn aca(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "aca {args:?} 失败:{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.aca(args)).unwrap()
    }

    /// An event arrived from the agent side: as for real, the JSON goes to stdin and the session is read from environment variables
    fn hook(&self, id: &str, pane: &str, payload: &str) {
        self.hook_as("claude", id, pane, payload)
    }

    fn hook_as(&self, tool: &str, id: &str, pane: &str, payload: &str) {
        use std::io::Write;
        let mut child = self
            .cmd()
            .args(["hook", tool])
            .env("ACA_SESSION_ID", id)
            .env("TMUX_PANE", pane)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
    }

    fn tmux(&self, args: &[&str]) -> String {
        let o = self.command("tmux").args(["-u", "-L", &self.socket]).args(args).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn proj(&self) -> String {
        self.home.join("proj").to_string_lossy().into_owned()
    }

    /// Wait until this text appears on the pane (the fake agent takes a moment to start); returns the whole screen
    fn wait_screen(&self, pane: &str, want: &str) -> String {
        let mut screen = String::new();
        for _ in 0..50 {
            screen = self.tmux(&["capture-pane", "-p", "-t", pane]);
            if screen.contains(want) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(60));
        }
        screen
    }

    fn event_names(&self) -> Vec<String> {
        self.aca(&["events", "-n", "100"])
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["event"].as_str().unwrap().to_string())
            .collect()
    }

    /// Two fake agents whose screens are driven by files: `scr` is started the Claude way, `fcx` the Codex way. Whatever is written
    /// in `screens/<SESSION-ID>` is what its pane shows (running, waiting for you to pick, a draft in the input box… are all staged
    /// this way); when called as `codex queue`, it records the arguments it got in queued.txt, one per line (taking a second
    /// first while `slow-queue` exists)
    fn screen_tools(&self) {
        let home = self.home.display();
        write(
            &self.home.join("scr.sh"),
            &format!(
                "#!/bin/sh\n\
                 for a in \"$@\"; do [ \"$a\" = queue ] && {{ [ -f '{home}/slow-queue' ] && sleep 1; printf '%s\\n' \"$@\" '----' >> '{home}/queued.txt'; echo 'Queued message.'; exit 0; }}; done\n\
                 f='{home}/screens/'\"$ACA_SESSION_ID\"\n\
                 last=''\n\
                 while :; do now=$(cat \"$f\" 2>/dev/null); [ \"$now\" != \"$last\" ] && {{ printf '\\033[H\\033[2J%s\\n' \"$now\"; last=$now; }}; sleep 0.1; done\n"
            ),
        );
        let cfg = self.home.join("config/config.toml");
        let mut text = std::fs::read_to_string(&cfg).unwrap();
        let script = self.home.join("scr.sh");
        text += &format!(
            "[tools.scr]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{0}\"]\n[tools.fcx]\nkind = \"codex\"\ncmd = [\"/bin/sh\", \"{0}\"]\n[tools.fcx.env]\nCODEX_HOME = \"{home}/codex-home\"\n",
            script.display()
        );
        write(&cfg, &text);
    }

    /// Stage a session's screen; when it isn't empty, wait for it to be drawn
    fn set_screen(&self, id: &str, pane: &str, text: &str) {
        write(&self.home.join("screens").join(id), text);
        // What should appear on screen (without colors): the first few characters of the first line, colors stripped
        let mut plain = String::new();
        let mut cs = text.lines().next().unwrap_or("").chars();
        while let Some(c) = cs.next() {
            if c == '\x1b' {
                cs.by_ref().find(|d| d.is_ascii_alphabetic());
            } else {
                plain.push(c);
            }
        }
        let word = plain.split_whitespace().find(|w| w.chars().any(char::is_alphanumeric)).unwrap_or("");
        if !word.is_empty() {
            let want: String = word.chars().filter(|c| c.is_alphanumeric()).collect();
            let screen = self.wait_screen(pane, &want);
            assert!(screen.contains(&want), "屏幕没摆好:{screen}");
        }
    }

    fn pane(&self, id: &str) -> String {
        self.json(&["show", id, "--json"])["pane"].as_str().unwrap().to_string()
    }

    fn run_path(&self, id: &str) -> PathBuf {
        self.home.join(format!("state/run/{id}.json"))
    }

    fn run_json(&self, id: &str) -> Value {
        serde_json::from_slice(&std::fs::read(self.run_path(id)).unwrap()).unwrap()
    }

    fn run_state(&self, id: &str) -> aca_core::runtime::Run {
        serde_json::from_slice(&std::fs::read(self.run_path(id)).unwrap()).unwrap()
    }

    fn finish_turn(&self, id: &str, pane: &str, prompt: &str, reply: &str) {
        self.hook(id, pane, &serde_json::json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt}).to_string());
        self.hook(id, pane, &serde_json::json!({"hook_event_name": "Stop", "last_assistant_message": reply}).to_string());
    }

    /// Run as a session (called from inside that session), with some text on stdin
    fn as_session(&self, me: &str, args: &[&str], input: &str) -> Output {
        use std::io::Write;
        let mut child = self
            .cmd()
            .args(args)
            .env("ACA_SESSION_ID", me)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }

    /// Wait until it's true, at most 8 seconds (the background delivery processes take a moment)
    fn until(&self, mut ok: impl FnMut() -> bool) -> bool {
        for _ in 0..80 {
            if ok() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }

    fn queued(&self) -> String {
        std::fs::read_to_string(self.home.join("queued.txt")).unwrap_or_default()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        self.tmux(&["kill-server"]);
        // The server is gone, and tmux doesn't take the socket file. It can't be asked anymore (in tests the server may have exited long
        // ago), so build the path by tmux's rules
        if let Ok(meta) = std::fs::metadata(&self.home) {
            let tmp = std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into());
            let _ = std::fs::remove_file(Path::new(&tmp).join(format!("tmux-{}", meta.uid())).join(&self.socket));
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// The interface's bottom bar for keys written "⏎ 打开 • s 回话" ("⏎ open • s reply"), as it reads on screen: each key a cap
/// with a cell of room either side, a space, its words, three cells to the next cap; from the first key to the last word
fn caps(keys: &str) -> String {
    let items: Vec<String> = keys
        .split(" • ")
        .map(|item| match item.split_once(' ') {
            Some((k, d)) => format!(" {k}  {d}"),
            None => format!(" {item} "),
        })
        .collect();
    items.join("   ").trim_start().to_string()
}

#[test]
fn creating_two_sessions_in_the_same_directory_without_a_locale_keeps_both_live() {
    let Some(sb) = Sandbox::new("no-locale") else { return };
    let aca = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aca"));
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &sb.home)
            .env("ACA_HOME", &sb.home)
            .env("ACA_TMUX_SOCKET", &sb.socket);
        if let Some(tmp) = std::env::var_os("TMUX_TMPDIR") {
            cmd.env("TMUX_TMPDIR", tmp);
        }
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success(), "aca {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let new = ["new", "fake", &sb.proj()];
    let first = aca(&new);
    let second = aca(&new);
    let rows: Vec<Value> = serde_json::from_str(&aca(&["ls", "--json"])).unwrap();
    assert_eq!(rows.len(), 2);
    for (id, name) in [(first, "proj"), (second, "proj (2)")] {
        let row = rows.iter().find(|r| r["id"] == id).unwrap();
        assert_eq!(row["tmux"], name);
        assert_eq!(row["state"], "idle");
    }
}

#[test]
fn after_a_restart_restore_starts_the_ones_that_carry_on_and_lists_the_rest() {
    let Some(sb) = Sandbox::new("restore") else { return };
    let busy = sb.aca(&["new", "fake", &sb.proj(), "-t", "巡检"]);
    let waits = sb.aca(&["new", "fake", &sb.proj(), "-t", "等拍板"]);
    let stopped = sb.aca(&["new", "fake", &sb.proj(), "-t", "已停"]);
    // A scheduled inbox message: it has to be running when that comes due
    sb.aca(&["msg", "--in", "1h", &busy, "回来看看"]);
    // Listing notes the three running; one is stopped by hand after that
    sb.aca(&["ls"]);
    sb.aca(&["stop", &stopped]);
    // As after a restart: tmux is gone entirely
    sb.tmux(&["kill-server"]);
    let plan = sb.aca(&["restore", "ls"]);
    assert!(plan.contains("aca restore 会启动这 1 个") && plan.contains(&format!("{busy}  巡检  (收件箱里有定时消息)")), "{plan}");
    assert!(plan.contains("这 1 个在等你") && plan.contains(&format!("{waits}  等拍板")), "{plan}");
    assert!(!plan.contains(&stopped), "{plan}");
    let state = |id: &str| sb.json(&["show", id, "--json"])["state"].as_str().unwrap().to_string();
    assert_eq!((state(&busy), state(&waits)), ("stopped".into(), "stopped".into()));
    // Only the one that has to carry on is started; the waiting one is listed
    let out = sb.aca(&["restore"]);
    assert!(out.contains(&format!("▶ {busy}")), "{out}");
    assert_eq!((state(&busy) == "stopped", state(&waits), state(&stopped)), (false, "stopped".into(), "stopped".into()));
    // Named: started too; then nothing is left to bring back, and the one stopped by hand stays stopped
    sb.aca(&["restore", &waits]);
    assert_ne!(state(&waits), "stopped");
    let left = sb.aca(&["restore"]);
    assert!(left.contains("没有要恢复的"), "{left}");
    assert_eq!(state(&stopped), "stopped");
    // Restarting again: what ran on the new server (both, brought back) becomes the table from before
    sb.aca(&["ls"]);
    sb.tmux(&["kill-server"]);
    let again = sb.aca(&["restore", "ls"]);
    let table = sb.json(&["restore", "ls", "--json"]);
    assert_eq!(table["start"].as_array().unwrap().len() + table["later"].as_array().unwrap().len(), 2, "{table}");
    // ls takes nothing else; --json lists only
    let err = |o: &Output| String::from_utf8_lossy(&o.stderr).to_string();
    assert!(err(&sb.run(&["restore", "ls", "--all"])).contains("只能用其中一个"));
    assert!(err(&sb.run(&["restore", "--json"])).contains("restore ls"));
    assert!(again.contains(&busy) && again.contains(&waits) && !again.contains(&stopped), "{again}");
    sb.aca(&["rm", &busy]);
    sb.aca(&["rm", &waits]);
    sb.aca(&["rm", &stopped]);
}

#[test]
fn a_session_is_a_tmux_session_named_by_its_title_and_stops_and_restarts_in_place() {
    let Some(sb) = Sandbox::new("life") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "修登录 v1.2", "-g", "work/app"]);
    // The session name is the title (`.` replaced), and the identity is kept in a tmux option
    assert_eq!(sb.tmux(&["list-sessions", "-F", "#{session_name}|#{@aca_id}"]), format!("修登录 v1_2|{id}"));
    let row = sb.json(&["show", &id, "--json"]);
    assert_eq!((row["state"].as_str(), row["group"].as_str(), row["tmux"].as_str()), (Some("idle"), Some("work/app"), Some("修登录 v1_2")));
    // A tool that keeps no record of where it is: it works where it was registered
    assert_eq!(row["work"], row["dir"]);
    let pane = row["pane"].as_str().unwrap().to_string();

    // Rename: the tmux session name and the window name change together; the first few characters of the id or the title both find it
    sb.aca(&["rename", &id[..4], "登录页改版"]);
    assert_eq!(sb.tmux(&["list-windows", "-a", "-F", "#{session_name}|#{window_name}"]), "登录页改版|登录页改版");
    assert_eq!(sb.json(&["show", "登录页改版", "--json"])["id"], id.as_str());

    // Stop: the agent is gone, the pane and the session stay; starting again uses the same pane
    sb.aca(&["stop", &id]);
    assert_eq!(sb.json(&["show", &id, "--json"])["state"], "exited");
    assert_eq!(sb.tmux(&["list-panes", "-a", "-F", "#{pane_id}|#{pane_dead}"]), format!("{pane}|1"));
    sb.aca(&["start", &id]);
    assert_eq!(sb.tmux(&["list-panes", "-a", "-F", "#{pane_id}|#{pane_dead}"]), format!("{pane}|0"));

    // tmux entirely gone (as after a reboot): the registration is still there; starting again creates it anew
    sb.tmux(&["kill-server"]);
    assert_eq!(sb.json(&["show", &id, "--json"])["state"], "stopped");
    sb.aca(&["start", &id]);
    assert_eq!(sb.tmux(&["list-sessions", "-F", "#{session_name}|#{@aca_id}"]), format!("登录页改版|{id}"));

    sb.aca(&["rm", &id]);
    assert_eq!(sb.tmux(&["list-sessions", "-F", "#{session_name}"]), "");
    assert_eq!(sb.json(&["ls", "--json"]), serde_json::json!([]));
}

/// A group names one of its own sessions as its router, for as long as that session is in it. Sessions move in a batch, with
/// what they sent out when asked, and the event says where each came from and whose command moved it
#[test]
fn a_group_names_its_router_and_sessions_move_in_a_batch_with_what_they_sent_out() {
    let Some(sb) = Sandbox::new("router") else { return };
    let new = |title: &str, group: &str, parent: &str| {
        let dir = sb.proj();
        let mut args = vec!["new", "fake", dir.as_str(), "--hold", "-t", title, "-g", group];
        if !parent.is_empty() {
            args.extend(["--parent", parent]);
        }
        sb.aca(&args)
    };
    let router = new("nuc router", "nuc", "");
    let lead = new("电压", "scratch", "");
    let kid = new("电压-测量", "scratch", &lead);
    let grandkid = new("电压-测量-画图", "scratch", &kid);
    let elsewhere = new("电压-别处", "other", &lead);
    let alone = new("功耗", "scratch", "");
    let stays = new("墨水屏", "scratch", "");
    let group = |id: &str| sb.json(&["show", id, "--json"])["group"].as_str().unwrap().to_string();

    // No router yet: nothing printed, exit 1. Only one of the group's own sessions can be named
    let none = sb.run(&["group", "router", "nuc"]);
    assert_eq!((none.status.code(), String::from_utf8_lossy(&none.stdout).trim()), (Some(1), ""));
    assert!(!sb.run(&["group", "router", "nuc", &lead]).status.success());
    assert!(!sb.run(&["group", "router", "nowhere"]).status.success());
    sb.aca(&["group", "router", "nuc", &router]);
    assert_eq!(sb.aca(&["group", "router", "nuc"]), router);
    let listed = sb.json(&["group", "ls", "--json"]);
    let of = |g: &str| listed.as_array().unwrap().iter().find(|x| x["path"] == g).unwrap()["router"].clone();
    assert_eq!((of("nuc"), of("scratch")), (Value::from(router.as_str()), Value::Null));
    assert!(sb.aca(&["group", "ls"]).lines().any(|l| l.contains("nuc") && l.ends_with(&format!("@{router}"))));

    // The router pulls two sessions over, with what they sent out: the ones in the same group follow however deep, the one put
    // elsewhere stays there, and who sent out whom is as it was
    let out = sb.as_session(&router, &["move", "--tree", &lead, &alone, "nuc"], "");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    for id in [&lead, &kid, &grandkid, &alone] {
        assert_eq!(group(id), "nuc");
    }
    assert_eq!((group(&elsewhere), group(&stays)), ("other".to_string(), "scratch".to_string()));
    assert_eq!(sb.json(&["show", &grandkid, "--json"])["parent"], kid.as_str());
    let moved: Vec<Value> = sb
        .aca(&["events", "-n", "100"])
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["event"] == "session.moved")
        .collect();
    let ids: Vec<&str> = moved.iter().map(|e| e["session"].as_str().unwrap()).collect();
    assert_eq!(ids, [lead.as_str(), kid.as_str(), grandkid.as_str(), alone.as_str()]);
    assert!(moved.iter().all(|e| e["group"] == "nuc" && e["from"] == "scratch" && e["by"] == router.as_str()), "{moved:?}");

    // Without --tree only the one named moves; one already there stays put and nothing is said about it; moved by you = no `by`
    sb.aca(&["move", &kid, &alone, "scratch"]);
    assert_eq!((group(&kid), group(&grandkid), group(&alone)), ("scratch".to_string(), "nuc".to_string(), "scratch".to_string()));
    sb.aca(&["move", &kid, "scratch"]);
    let all = sb.aca(&["events", "-n", "100"]);
    let last: Vec<Value> =
        all.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|e| e["event"] == "session.moved").skip(4).collect();
    assert_eq!(last.len(), 2, "{last:?}");
    assert!(last.iter().all(|e| e["from"] == "nuc" && e["by"].is_null()));
    // A key that finds no session moves nothing at all
    assert!(!sb.run(&["move", &stays, "no-such-session", "nuc"]).status.success());
    assert_eq!(group(&stays), "scratch");

    // The router moved away is no group's router; back, it is this one's again. Deleted, the group has none
    sb.aca(&["move", &router, "other"]);
    assert_eq!(sb.run(&["group", "router", "nuc"]).status.code(), Some(1));
    assert_eq!(sb.run(&["group", "router", "other"]).status.code(), Some(1));
    sb.aca(&["move", &router, "nuc"]);
    assert_eq!(sb.aca(&["group", "router", "nuc"]), router);
    sb.aca(&["group", "router", "nuc", ""]);
    assert_eq!(sb.run(&["group", "router", "nuc"]).status.code(), Some(1));
    sb.aca(&["group", "router", "nuc", &router]);
    sb.aca(&["rm", &router]);
    assert_eq!(sb.run(&["group", "router", "nuc"]).status.code(), Some(1));
}

/// Task tickets from the command line: you and a group's router make them and hand them over, the session doing one marks
/// it done, and word is passed each time — to the session handed the ticket, and to the router when one is made with nobody
/// on it or is done. A session started for a ticket has it from the start, in the ticket's group
#[test]
fn tickets_are_made_and_handed_over_by_you_and_routers_and_marked_done_by_the_session_doing_them() {
    let Some(sb) = Sandbox::new("task") else { return };
    let new = |title: &str, group: &str| {
        let dir = sb.proj();
        sb.aca(&["new", "fake", dir.as_str(), "--hold", "-t", title, "-g", group, "--parent", "-"])
    };
    let router = new("probe router", "probe");
    let (w1, w2) = (new("fix-alert", "probe"), new("fix-panel", "probe"));
    sb.aca(&["group", "router", "probe", &router]);
    let said = |o: Output| {
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let refused = |o: Output, why: &str| {
        let err = String::from_utf8_lossy(&o.stderr).to_string();
        assert!(!o.status.success() && err.contains(why), "{err}");
    };
    // What a session was told, oldest first: (who by, the words)
    let told = |id: &str| -> Vec<(String, String)> {
        let v = sb.json(&["inbox", id, "--json"]);
        v.as_array().unwrap().iter().map(|m| (m["from"].as_str().unwrap().into(), m["text"].as_str().unwrap().into())).collect()
    };
    let task = |n: &str| sb.json(&["task", "show", n, "--json"]);

    // Made by you with nobody on it: only its number is printed, and the group's router hears of it
    assert_eq!(sb.aca(&["task", "add", "-g", "probe", "-t", "告警规则上测试集群", "--criteria", "造一次延迟,告警响"]), "#1");
    assert_eq!(told(&router), [("you".to_string(), "#1 新任务:告警规则上测试集群\n完成标准:造一次延迟,告警响\n还没有会话在做。".to_string())]);
    assert_eq!((task("1")["state"].as_str(), task("#1")["by"].as_str()), (Some("todo"), Some("")));
    // A session that is no router makes none and hands none over; the router does both, in its own group by default
    refused(sb.as_session(&w1, &["task", "add", "-t", "x"], ""), "router");
    refused(sb.as_session(&w1, &["task", "give", "1", &w1], ""), "router");
    assert_eq!(said(sb.as_session(&router, &["task", "add", "-t", "面板加三张图", "--note", "等 #1:改同一个文件"], "")), "#2");
    assert_eq!((task("2")["group"].as_str(), task("2")["by"].as_str()), (Some("probe"), Some(router.as_str())));
    let line = said(sb.as_session(&router, &["task", "give", "1", &w1, "这块你昨天改过"], ""));
    assert!(line.starts_with("#1  ● 告警规则上测试集群  probe  ·  fix-alert"), "{line}");
    let want = "任务 #1:告警规则上测试集群\n完成标准:造一次延迟,告警响\n这块你昨天改过\n做完后运行:aca task done 1 \"一句话说结果\"";
    assert_eq!(told(&w1), [(router.clone(), want.to_string())]);
    let t = task("1");
    assert_eq!((t["state"].as_str(), t["session"].as_str(), t["given_by"].as_str()), (Some("doing"), Some(w1.as_str()), Some(router.as_str())));

    // The list: the ones not done, every group's or one's; its line on a ticket is the router's to write, and the doer's own
    let ls = sb.aca(&["task", "ls"]);
    assert!(ls.lines().count() == 2 && ls.contains("#2  · 面板加三张图  probe"), "{ls}");
    assert_eq!(sb.aca(&["task", "ls", "-g", "probe"]).lines().count(), 2);
    assert!(!sb.run(&["task", "ls", "-g", "nope"]).status.success());
    said(sb.as_session(&w1, &["task", "set", "1", "--note", "卡在集群权限"], ""));
    refused(sb.as_session(&w2, &["task", "set", "1", "--note", "x"], ""), "router");
    refused(sb.as_session(&w1, &["task", "set", "1", "-t", "改个名"], ""), "router");
    assert_eq!(task("1")["note"], "卡在集群权限");
    assert!(sb.aca(&["task", "show", "1"]).contains("完成标准  造一次延迟,告警响"));

    // Done: not by the router, not by another session; the one doing it needs no number, and the router hears the result
    refused(sb.as_session(&router, &["task", "done", "1"], ""), "做它的会话");
    refused(sb.as_session(&w2, &["task", "done", "1", "好了"], ""), "做它的会话");
    let line = said(sb.as_session(&w1, &["task", "done", "测试集群上响了"], ""));
    assert!(line.starts_with("#1  ✓ 告警规则上测试集群"), "{line}");
    assert_eq!(told(&router).last().unwrap(), &(w1.clone(), "#1 完成:告警规则上测试集群\n测试集群上响了".to_string()));
    assert_eq!((task("1")["state"].as_str(), task("1")["result"].as_str()), (Some("done"), Some("测试集群上响了")));
    assert_eq!(sb.aca(&["task", "ls"]).lines().count(), 1);
    assert_eq!(sb.json(&["task", "ls", "--all", "--json"]).as_array().unwrap().len(), 2);

    // A session started for a ticket: it's the ticket's doer at once, in the ticket's group, with nothing sent after
    let dir = sb.proj();
    let w3 = said(sb.as_session(&router, &["new", "fake", &dir, "--hold", "--parent", "-", "-t", "fix-panel-2", "--task", "2", "--say", "照这个做"], ""));
    let t = task("2");
    assert_eq!((t["state"].as_str(), t["session"].as_str(), t["say"].as_str()), (Some("doing"), Some(w3.as_str()), Some("照这个做")));
    assert_eq!(sb.json(&["show", &w3, "--json"])["group"], "probe");
    assert!(told(&w3).is_empty());
    refused(sb.as_session(&w1, &["new", "fake", &dir, "--hold", "--task", "2"], ""), "router");

    // Handed on by you: the one that had it is told to stop. Taken back, it waits again; only you delete
    sb.aca(&["task", "give", "2", &w2]);
    assert_eq!(told(&w3), [("you".to_string(), "任务 #2 已交给「fix-panel」,不用再做。".to_string())]);
    sb.aca(&["task", "give", "2", "-"]);
    assert_eq!(task("2")["state"], "todo");
    refused(sb.as_session(&router, &["task", "rm", "2"], ""), "只有你");
    assert_eq!(sb.aca(&["task", "rm", "#2"]), "已删除任务 #2「面板加三张图」");
    assert!(!sb.run(&["task", "show", "2"]).status.success());
    // The next one doesn't take the deleted one's number; what happened is all in the events
    assert_eq!(sb.aca(&["task", "add", "-g", "probe", "-t", "下一张", "--to", &w2]), "#3");
    let names: Vec<String> = sb.event_names().into_iter().filter(|n| n.starts_with("task.")).collect();
    let want = ["added", "added", "given", "changed", "done", "given", "given", "given", "removed", "added", "given"];
    assert_eq!(names, want.map(|n| format!("task.{n}")));
}

/// The tasks page in the real interface: a group with a ticket to finish opens on its tasks; n makes one, m hands one to a
/// session (which is sent the ticket), c marks it done, d deletes one — each in the registry `aca task` reads, and each
/// back on the page without a key pressed
#[test]
fn the_tasks_page_makes_hands_over_finishes_and_deletes_tickets_in_the_real_interface() {
    let Some(sb) = Sandbox::new("task-ui") else { return };
    let dir = sb.proj();
    let w1 = sb.aca(&["new", "fake", &dir, "--hold", "-g", "probe", "-t", "fix-alert", "--parent", "-"]);
    assert_eq!(sb.aca(&["task", "add", "-g", "probe", "-t", "告警规则上测试集群", "--criteria", "告警响"]), "#1");
    let task = |n: &str| sb.json(&["task", "show", n, "--json"]);
    let ui = Ui::open_sized(&sb, "", 150, 40);
    // Into probe from the rail: its tasks page, with the ticket under the cursor beside it
    ui.keys(&["h", "j", "l"]);
    let on_page = || {
        let s = ui.screen();
        s.contains("任务 1   会话 ") && s.contains("· 告警规则上测试集群  #1") && s.contains("#1 · 待办") && s.contains("完成标准  告警响")
    };
    assert!(sb.until(on_page), "{}", ui.screen());
    assert!(ui.screen().contains(&caps("m 交给 • c 完成 • n 新任务")), "{}", ui.screen());
    // n: its title, then what counts as done; it's yours, and nobody's yet
    ui.keys(&["n", "text:面板加三张图", "Enter"]);
    assert!(sb.until(|| ui.screen().contains("新任务 · 面板加三张图 · 完成标准")), "{}", ui.screen());
    ui.keys(&["text:三张都有数据", "Enter"]);
    assert!(sb.until(|| ui.screen().contains("· 面板加三张图  #2") && ui.screen().contains("任务 2   会话 ")), "{}", ui.screen());
    let t = task("2");
    assert_eq!((t["criteria"].as_str(), t["by"].as_str(), t["state"].as_str()), (Some("三张都有数据"), Some(""), Some("todo")));
    // m: the group's sessions; ⏎ hands the ticket under the cursor to the one highlighted, which is sent the ticket
    ui.keys(&["m"]);
    assert!(sb.until(|| ui.screen().contains("交给 · #1") && ui.screen().contains("fix-alert")), "{}", ui.screen());
    ui.keys(&["Enter"]);
    assert!(sb.until(|| task("1")["session"] == w1.as_str()), "{}", ui.screen());
    let inbox = sb.json(&["inbox", &w1, "--json"]);
    let got = inbox.as_array().unwrap().last().unwrap().clone();
    assert_eq!(got["from"], "you");
    assert!(got["text"].as_str().unwrap().starts_with("任务 #1:告警规则上测试集群\n完成标准:告警响\n做完后运行:aca task done 1"), "{got}");
    assert!(sb.until(|| ui.screen().contains("你 → fix-alert")), "{}", ui.screen());
    // c: done; the page lists it first now, and the cursor is on the one still to finish
    ui.keys(&["c"]);
    assert!(sb.until(|| task("1")["state"] == "done"), "{}", ui.screen());
    assert!(sb.until(|| ui.screen().contains("✓ 告警规则上测试集群  #1") && ui.screen().contains("任务 1   会话 ")), "{}", ui.screen());
    // Include recently stopped sessions. The held worker has no visits to list under w.
    ui.keys(&["Tab", "C-w"]);
    assert!(sb.until(|| ui.screen().contains("fix-alert  ✓ #1")), "{}", ui.screen());
    ui.keys(&["Tab", "Tab"]);
    // d asks; y deletes the one under the cursor (#2: the first not done)
    assert!(sb.until(|| ui.screen().contains("#2 · 待办")), "{}", ui.screen());
    ui.keys(&["d"]);
    assert!(sb.until(|| ui.screen().contains("删除任务？") && ui.screen().contains("面板加三张图  #2")), "{}", ui.screen());
    ui.keys(&["y"]);
    assert!(sb.until(|| !sb.run(&["task", "show", "2"]).status.success()), "{}", ui.screen());
    assert!(sb.until(|| !ui.screen().contains("面板加三张图")), "{}", ui.screen());
}

#[test]
fn stop_idle_stops_only_sessions_really_idle_long_enough_and_marks_them_apart() {
    let Some(sb) = Sandbox::new("idle") else { return };
    // The fake agents are started the Claude way and draw an input box on screen; draft's input box holds unsent text, and ticker
    // keeps refreshing at the bottom (like the spinner and timer while working)
    let mut cfg = std::fs::read_to_string(sb.home.join("config/config.toml")).unwrap();
    for (tool, script) in [
        ("box", "printf '────\\n❯ \\n────\\n'; exec sleep 600"),
        ("draft", "printf '────\\n❯ 写了一半的话\\n────\\n'; exec sleep 600"),
        ("ticker", "printf '────\\n❯ \\n────\\n'; while :; do printf '\\r%s' \"$(date +%s%N)\"; sleep 0.3; done"),
    ] {
        let path = sb.home.join(format!("{tool}.sh"));
        write(&path, &format!("#!/bin/sh\n{script}\n"));
        cfg.push_str(&format!("[tools.{tool}]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", path.display()));
    }
    write(&sb.home.join("config/config.toml"), &cfg);
    // All have talked (have a transcript, so starting again resumes). finish: this turn ran to the end (Stop); unfinished ones only
    // reported the start; seen: looked at;
    // record: extra lines written in the transcript (Claude scheduling itself to come back; written after the session started —
    // anything before the second of this start doesn't count); then: hooks reported after finishing
    let now_iso = || {
        let o = Command::new("date").args(["-u", "+%Y-%m-%dT%H:%M:%S.000Z"]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let call = |name: &str, id: &str, input: &str| {
        format!(
            "{{\"timestamp\":\"{}\",\"message\":{{\"content\":[{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"{name}\",\"input\":{input}}}]}}}}\n",
            now_iso()
        )
    };
    let reply = |id: &str, text: &str| {
        format!(
            "{{\"timestamp\":\"{}\",\"message\":{{\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"{id}\",\"content\":\"{text}\"}}]}}}}\n",
            now_iso()
        )
    };
    let cron = |job: &str| {
        call("CronCreate", &format!("u-{job}"), "{\"cron\":\"57 8 * * *\",\"prompt\":\"看一眼\",\"recurring\":true}")
            + &reply(&format!("u-{job}"), &format!("Scheduled recurring task {job} (57 8 * * *). Next run: Oct 16 8:57am."))
    };
    let talk_with =
        |tool: &str, title: &str, conv: &str, finish: Option<&str>, seen: bool, record: &dyn Fn() -> String, then: &[(&str, &str)]| {
            let id = sb.aca(&["new", tool, &sb.proj(), "-t", title]);
            let pane = sb.json(&["show", &id, "--json"])["pane"].as_str().unwrap().to_string();
            sb.wait_screen(&pane, "❯");
            let t = sb.home.join(format!("{conv}.jsonl"));
            write(&t, &format!("{{\"type\":\"user\"}}\n{}", record()));
            let common = format!("\"session_id\":\"{conv}\",\"transcript_path\":\"{}\"", t.display());
            let hook = |ev: &str, more: &str| sb.hook(&id, &pane, &format!("{{\"hook_event_name\":\"{ev}\",{common}{more}}}"));
            hook("SessionStart", ",\"source\":\"startup\"");
            hook("UserPromptSubmit", ",\"prompt\":\"在吗\"");
            if let Some(bg) = finish {
                hook("Stop", &format!(",\"last_assistant_message\":\"在\",\"background_tasks\":{bg}"));
            }
            for (ev, more) in then {
                hook(ev, more);
            }
            if seen {
                sb.aca(&["seen", &id]);
            }
            id
        };
    let talk = |tool: &str, title: &str, conv: &str, finish: Option<&str>, seen: bool| {
        talk_with(tool, title, conv, finish, seen, &String::new, &[])
    };
    let idle = talk("box", "甲", "c1", Some("[]"), true);
    let unread = talk("box", "跑完没看", "c2", Some("[]"), false);
    let bg = talk("box", "有后台任务", "c3", Some("[{\"id\":1}]"), true);
    // Halfway through a turn: the hook only reported the start. The fake agent's screen has no spinner, so reading the screen takes
    // it as idle — even with the screen misread, it must not be stopped
    let half = talk("box", "跑到一半", "c4", None, false);
    let half_at = std::time::Instant::now();
    let draft = talk("draft", "有草稿", "c5", Some("[]"), true);
    let ticking = talk("ticker", "屏幕在刷", "c6", Some("[]"), true);
    let subs = talk("box", "子代理在写", "c7", Some("[]"), true);
    // A daily schedule it set itself, a /loop whose next run hasn't come yet: they live only in its process and are lost if it stops;
    // one set and then deleted is stopped as usual
    let cron_on = talk_with("box", "有定时", "c8", Some("[]"), true, &|| cron("aa11"), &[]);
    let looping = talk_with("box", "loop 在等", "c9", Some("[]"), true, &|| call("ScheduleWakeup", "u-w", "{\"delaySeconds\":3600}"), &[]);
    let cron_off =
        talk_with("box", "定时删掉了", "c10", Some("[]"), true, &|| cron("bb22") + &call("CronDelete", "u-d", "{\"id\":\"bb22\"}"), &[]);
    // Idle for nearly an hour, Claude compacts the conversation by itself: there's no turn, the hook state stays finished, and only
    // the start of compacting was reported; one done compacting is stopped as usual
    let auto = ",\"trigger\":\"auto\"";
    let compacting = talk_with("box", "在压缩", "c11", Some("[]"), true, &String::new, &[("PreCompact", auto)]);
    let compacted = talk_with("box", "压完了", "c12", Some("[]"), true, &String::new, &[("PreCompact", auto), ("PostCompact", auto)]);
    let show = |id: &str| sb.json(&["show", id, "--json"]);
    let state = |id: &str| show(id)["state"].as_str().unwrap().to_string();

    // Not idle long enough yet: not stopped
    assert_eq!(sb.aca(&["stop", "--idle", "1h"]), "没有空闲超过 1h 且可停止的会话");
    std::thread::sleep(std::time::Duration::from_millis(2100));
    // For the first 3 seconds after a turn reports its start, the list trusts the hook (running); after that, the one halfway through
    // looks idle on screen
    std::thread::sleep(std::time::Duration::from_millis(3200).saturating_sub(half_at.elapsed()));
    assert_eq!([state(&idle), state(&unread), state(&half), state(&draft)], ["idle", "unread", "idle", "idle"]);
    // The main thread has finished, a background subagent is still writing to its record
    write(&sb.home.join("c7/subagents/agent-a1.jsonl"), "{}\n");
    let out = sb.aca(&["stop", "--idle", "2s"]);
    let mut titles: Vec<&str> = out.lines().map(|l| l.split("  ").nth(1).unwrap_or("").split('(').next().unwrap()).collect();
    titles.sort();
    assert_eq!(titles, ["压完了", "定时删掉了", "甲"], "{out}");
    assert!(out.contains(&format!("☾ {idle}  甲(已空闲 ")) && out.contains(&format!("☾ {cron_off}  ")), "{out}");
    assert_eq!(state(&idle), "exited");
    assert_eq!(state(&compacted), "exited");
    for id in [&unread, &bg, &half, &draft, &ticking, &subs, &cron_on, &looping, &compacting] {
        assert_ne!(state(id), "exited", "{}", show(id));
        assert_eq!(show(id)["idle_stopped"], 0);
    }
    assert!(show(&idle)["idle_stopped"].as_u64().unwrap() > 0);
    // The list draws ☾; the event carries how many seconds it was idle before stopping
    assert!(sb.aca(&["ls"]).contains(&format!("☾ {idle}")));
    let ev = sb.aca(&["events", "-n", "200"]).lines().find(|l| l.contains("session.stopped")).unwrap().to_string();
    assert!(serde_json::from_str::<Value>(&ev).unwrap()["idle"].as_u64().unwrap() >= 2, "{ev}");

    // Start again: it resumes the original conversation and the mark is cleared; stopped once more by a person, it's ■
    assert_eq!(sb.aca(&["start", &idle]), "已启动,继续原对话");
    assert_eq!(show(&idle)["idle_stopped"], 0);
    sb.aca(&["stop", &idle]);
    assert!(sb.aca(&["ls"]).contains(&format!("■ {idle}")));
    // A badly written duration
    let o = sb.run(&["stop", "--idle", "3"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("30m、3h、1d、1h30m"));
}

#[test]
fn hooks_move_the_status_and_the_agents_own_title_becomes_the_session_name() {
    let Some(sb) = Sandbox::new("hooks") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let show = |sb: &Sandbox| sb.json(&["show", &id, "--json"]);
    let pane = show(&sb)["pane"].as_str().unwrap().to_string();
    assert_eq!(show(&sb)["title"], "proj");

    let transcript = sb.home.join("c1.jsonl");
    write(&transcript, "{\"type\":\"user\"}\n");
    let common = format!("\"session_id\":\"c1\",\"transcript_path\":\"{}\"", transcript.display());
    let hook = |ev: &str, more: &str| sb.hook(&id, &pane, &format!("{{\"hook_event_name\":\"{ev}\",{common}{more}}}"));

    hook("SessionStart", ",\"source\":\"startup\"");
    hook("UserPromptSubmit", ",\"prompt\":\"登录页 500 了\"");
    // The fake agent's screen shows nothing, so only what the hooks say is looked at here (--no-screen)
    let state = |sb: &Sandbox| sb.json(&["ls", "--json", "--no-screen"])[0]["state"].clone();
    assert_eq!(state(&sb), "running");
    hook("PermissionRequest", ",\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"kubectl logs web-1\"}");
    let row = &sb.json(&["ls", "--json", "--no-screen"])[0];
    assert_eq!((row["state"].as_str(), row["ask"].as_str()), (Some("ask"), Some("Bash:kubectl logs web-1")));

    // When the turn finishes, the transcript already has a title it gave itself: the session name follows, the last reply is kept,
    // and nobody has looked yet, so it's unread
    write(&transcript, "{\"type\":\"user\"}\n{\"type\":\"ai-title\",\"aiTitle\":\"登录页 500 排查\",\"sessionId\":\"c1\"}\n");
    hook("Stop", ",\"last_assistant_message\":\"是 session 过期,已修。\",\"background_tasks\":[]");
    let row = show(&sb);
    assert_eq!(
        (row["title"].as_str(), row["tmux"].as_str(), row["conv"].as_str()),
        (Some("登录页 500 排查"), Some("登录页 500 排查"), Some("c1"))
    );
    assert_eq!(state(&sb), "unread");
    assert_eq!(sb.aca(&["output", &id]), "是 session 过期,已修。");
    sb.aca(&["seen", &id]);
    assert_eq!(state(&sb), "idle");

    // Once a person has renamed it, it no longer follows the agent's title; unlocked, it follows again
    sb.aca(&["rename", &id, "我起的名字"]);
    write(&transcript, "{\"type\":\"ai-title\",\"aiTitle\":\"换了个标题\",\"sessionId\":\"c1\"}\n");
    hook("Stop", ",\"last_assistant_message\":\"好\",\"background_tasks\":[]");
    assert_eq!(show(&sb)["tmux"], "我起的名字");
    sb.aca(&["rename", &id, "--auto"]);
    assert_eq!(show(&sb)["tmux"], "换了个标题");

    let names = sb.event_names();
    for want in ["session.created", "session.started", "turn.started", "agent.waiting", "turn.done", "session.titled", "session.renamed"] {
        assert!(names.iter().any(|n| n == want), "事件流里没有 {want}:{names:?}");
    }
}

#[test]
fn agy_changed_and_delayed_first_turn_titles_reach_the_event_stream() {
    use std::io::Write;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let Some(sb) = Sandbox::new("agy-title") else { return };
    let dir = sb.home.join(".gemini/antigravity-cli");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("conversation_summaries.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT);")
        .unwrap();
    let frame = |id: &str, conv: &str, state: &str| {
        let mut child = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("HOME", &sb.home)
            .env("ACA_SESSION_ID", id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = serde_json::json!({"conversation_id":conv, "agent_state":state});
        child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    // Resuming work after review schedules no submit timer: only the changed frame can find the first title.
    assert_eq!(frame(&id, "busy", "reviewing"), "proj\n");
    assert_eq!(frame(&id, "busy", "working"), "proj\n");
    db.execute("INSERT INTO conversation_summaries VALUES ('busy', 'New title')", []).unwrap();
    let mut expected = sb.event_names();
    assert_eq!(frame(&id, "busy", "working"), "proj\n");
    assert_eq!(sb.event_names(), expected);
    assert_eq!(frame(&id, "busy", "tool_use"), "New title\n");
    expected.push("session.titled".into());
    assert_eq!(sb.event_names(), expected);
    let run = |id: &str| serde_json::from_slice::<Value>(&std::fs::read(sb.home.join(format!("state/run/{id}.json"))).unwrap()).unwrap();
    assert_eq!(run(&id)["auto_title"], "New title");

    db.execute("INSERT INTO conversation_summaries VALUES ('closed', 'Checkpointed title')", []).unwrap();
    drop(db);
    let closed = sb.aca(&["new", "fake", &sb.proj()]);
    assert!(!path.with_extension("db-wal").exists() && !path.with_extension("db-shm").exists());
    assert_eq!(frame(&closed, "closed", "working"), "Checkpointed title\n");
    let event = sb.json(&["events", "-n", "1"]);
    assert_eq!(event["event"], "session.titled");
    assert_eq!(event["session"], closed);
    assert_eq!(event["title"], "Checkpointed title");
    assert_eq!(run(&closed)["auto_title"], "Checkpointed title");
    assert!(!path.with_extension("db-wal").exists() && !path.with_extension("db-shm").exists());

    let db = rusqlite::Connection::open(&path).unwrap();
    let quiet = sb.aca(&["new", "fake", &sb.proj()]);
    assert_eq!(frame(&quiet, "quiet", "working"), "proj\n");
    db.execute("INSERT INTO conversation_summaries VALUES ('quiet', 'Delayed title')", []).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while run(&quiet)["auto_title"] != "Delayed title" {
        assert!(Instant::now() < deadline, "the first submit did not pick up the title");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(frame(&quiet, "quiet", "working"), "Delayed title\n");
}

#[test]
fn output_folded_summaries_reopen_only_the_original_passage() {
    let Some(sb) = Sandbox::new("folded-summaries") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let log = sb.home.join("first.jsonl");
    let point_at = |log: &Path| {
        let conv = log.file_stem().unwrap().to_str().unwrap();
        let start = serde_json::json!({"hook_event_name":"SessionStart","session_id":conv,"transcript_path":log});
        sb.hook(&id, "", &start.to_string());
    };
    let original = [
        r#"{"type":"user","message":{"content":"what happened?"}}"#,
        r#"{"type":"user","isCompactSummary":true,"message":{"content":"older\nfirst body"}}"#,
        r#"{"type":"assistant","message":{"content":"a normal summary stays visible"}}"#,
        r#"{"type":"user","isCompactSummary":true,"message":{"content":"second body"}}"#,
    ]
    .join("\n");
    write(&log, &original);
    point_at(&log);
    let folded = sb.aca(&["output", &id, "--turns", "1", "--fold-summaries"]);
    let keys: Vec<_> = folded.lines().filter_map(|l| l.split_once(" --summary ").map(|(_, key)| key)).collect();
    assert_eq!(keys.len(), 2, "{folded}");
    assert!(folded.contains("what happened?") && folded.contains("a normal summary stays visible"));
    assert!(!folded.contains("first body") && !folded.contains("second body"));
    assert!(sb.aca(&["output", &id, "--turns", "1"]).contains("older\nfirst body"));
    assert_eq!(sb.aca(&["output", &id, "--summary", keys[0]]), "older\nfirst body");
    assert_eq!(sb.aca(&["output", &id, "--summary", keys[1]]), "second body");

    let later = format!("{original}\n{}", r#"{"type":"user","message":{"content":"next turn"}}"#);
    write(&log, &later);
    assert!(!sb.aca(&["output", &id, "--turns", "1", "--fold-summaries"]).contains("--summary "));
    for selector in [&["--first", "1", "--fold-summaries"], &["--turns", "1..1", "--fold-summaries"]] {
        let part = sb.aca(&["output", &id, selector[0], selector[1], selector[2]]);
        assert!(part.contains(keys[0]) && part.contains(keys[1]) && !part.contains("next turn"), "{part}");
    }
    let recent = sb.aca(&["output", &id, "--recent"]);
    assert!(recent.contains(keys[0]) && !recent.contains("first body") && recent.contains("next turn"), "{recent}");
    assert_eq!(sb.aca(&["output", &id, "--summary", keys[0]]), "older\nfirst body");
    write(&log, &later.replace("first body", "rewritten body"));
    assert!(!sb.run(&["output", &id, "--summary", keys[0]]).status.success());
    let other = sb.home.join("second.jsonl");
    write(&other, &original);
    point_at(&other);
    assert!(!sb.run(&["output", &id, "--summary", keys[0]]).status.success());
    assert!(!sb.run(&["output", &id, "--fold-summaries"]).status.success());
    assert!(!sb.run(&["output", &id, "--file", "--summary", keys[1]]).status.success());
}

/// Another agent reads a session with `aca output --turns N` / `--file`: found through the transcript the hook reported, a line
/// on where it is now first, then what both sides said (a message another Claude session sent it counts as something said to
/// it); --file writes the whole text version and says where
#[test]
fn output_turns_and_file_read_the_conversation_the_hook_pointed_at() {
    let Some(sb) = Sandbox::new("output-turns") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let pane = sb.json(&["show", &id, "--json"])["pane"].as_str().unwrap().to_string();
    let transcript = sb.home.join("c9.jsonl");
    let lines = [
        r#"{"type":"user","message":{"content":"登录页 500 了"},"timestamp":"2026-11-02T01:00:00Z"}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"是 session 过期"}]},"timestamp":"2026-11-02T01:01:00Z"}"#,
        r#"{"type":"user","isMeta":true,"message":{"content":"Another Claude session sent a message: …"},"origin":{"kind":"peer","name":"api-worker","body":"迁移跑完了"},"timestamp":"2026-11-02T01:02:00Z"}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"收到,接着改"}]},"timestamp":"2026-11-02T01:03:00Z"}"#,
    ];
    write(&transcript, &(lines.join("\n") + "\n"));
    let common = format!("\"session_id\":\"c9\",\"transcript_path\":\"{}\"", transcript.display());
    // Claude hands its hooks its own inbox socket for messages from other sessions: kept, and shown while it's there
    let sock = sb.home.join("cc-socks/4242.sock");
    write(&sock, "");
    let mut child = sb
        .cmd()
        .args(["hook", "claude"])
        .env("ACA_SESSION_ID", &id)
        .env("TMUX_PANE", &pane)
        .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = format!("{{\"hook_event_name\":\"SessionStart\",\"source\":\"startup\",{common}}}");
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), start.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success());
    sb.hook(&id, &pane, &format!("{{\"hook_event_name\":\"Stop\",\"last_assistant_message\":\"收到,接着改\",{common}}}"));
    let show = sb.json(&["show", &id, "--json"]);
    assert_eq!((show["transcript"].as_str(), show["peer"].as_str()), (transcript.to_str(), sock.to_str()), "{show}");
    assert!(show["home"].as_str().is_some_and(|h| h.ends_with(".claude")), "{show}");
    std::fs::remove_file(&sock).unwrap();
    assert_eq!(sb.json(&["show", &id, "--json"])["peer"], "");

    let one = sb.aca(&["output", &id, "--turns", "1"]);
    let mut it = one.lines();
    let head = it.next().unwrap();
    // A tool with no account is labelled by its name; the directory is the real path it's working in
    assert!(head.starts_with(&format!("{id}「proj」· Claude·fake · 未读 · /")) && head.ends_with("/proj"), "{one}");
    assert_eq!(it.next(), Some(format!("最近 1 轮(共 2 轮;整段:aca output {id} --file)").as_str()), "{one}");
    assert!(one.contains("=== 别的会话发来 · api-worker · ") && one.contains("迁移跑完了") && one.ends_with("收到,接着改"), "{one}");
    assert!(!one.contains("登录页 500 了"), "{one}");
    let all = sb.aca(&["output", &id, "--turns", "5"]);
    assert!(all.lines().nth(1) == Some("全部 2 轮") && all.contains("登录页 500 了") && all.contains("是 session 过期"), "{all}");

    assert_eq!(sb.aca(&["output", &id, "--recent"]), all);
    let first = sb.aca(&["output", &id, "--first", "1"]);
    assert!(first.contains("登录页 500") && !first.contains("迁移跑完了"), "{first}");
    let second = sb.aca(&["output", &id, "--turns", "2..2"]);
    assert!(second.contains("迁移跑完了") && !second.contains("登录页 500"), "{second}");
    let hit = sb.aca(&["output", &id, "--search", "SESSION 过期"]);
    assert!(hit.contains("第 1 轮") && hit.contains("是 session 过期") && !hit.contains("迁移跑完了"), "{hit}");
    assert!(sb.aca(&["output", &id, "--search", "--file"]).contains("没有匹配"));
    assert!(!sb.home.join("state/ui/handoff").exists());
    for range in ["2..1", "1..3", "0..1", "..", "1..", "1..2..3"] {
        assert!(!sb.run(&["output", &id, "--turns", range]).status.success(), "{range}");
    }
    assert!(!sb.run(&["output", &id, "--first", "1", "--files"]).status.success());

    let file = sb.aca(&["output", &id, "--file"]);
    let at = file.lines().nth(1).and_then(|l| l.strip_prefix("文字版:")).and_then(|l| l.split('(').next()).unwrap();
    assert!(at.ends_with("/handoff/c9.md"), "{file}");
    let text = std::fs::read_to_string(at).unwrap();
    assert!(text.starts_with("# 「proj」的对话(文字版)") && text.contains("迁移跑完了") && text.contains("=== 它改过的文件 ==="), "{text}");

    // Without the flags it's still the last reply; a count that isn't a positive number is refused
    assert_eq!(sb.aca(&["output", &id]), "收到,接着改");
    let o = sb.run(&["output", &id, "--turns", "0"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("--turns 要一个正整数"));
}

/// Antigravity's record (brain/<conversation id>/…/transcript_full.jsonl, found from the title frames) reads like Claude's
/// and Codex's: the reference offers --turns / --file, and they give whole replies, not the hook's clipped last one
#[test]
fn agy_references_offer_turns_and_file_read_from_its_full_record() {
    use std::io::Write;
    let Some(sb) = Sandbox::new("agy-output") else { return };
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    write(&cfg, &format!("{base}\n[tools.fakeagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("agent.sh").display()));
    let id = sb.aca(&["new", "fakeagy", &sb.proj(), "-t", "修登录"]);
    let log = sb.home.join(".gemini/antigravity-cli/brain/g1/.system_generated/logs/transcript_full.jsonl");
    let long = "长".repeat(5000);
    let lines = [
        r#"{"type":"USER_INPUT","created_at":"2026-11-02T01:00:00Z","content":"<USER_REQUEST>\n登录页 500 了\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\n…\n</ADDITIONAL_METADATA>"}"#.to_string(),
        r#"{"type":"PLANNER_RESPONSE","created_at":"2026-11-02T01:01:00Z","content":"是 session 过期"}"#.to_string(),
        r#"{"type":"USER_INPUT","created_at":"2026-11-02T01:02:00Z","content":"<USER_REQUEST>\n修吧\n</USER_REQUEST>"}"#.to_string(),
        format!(r#"{{"type":"PLANNER_RESPONSE","created_at":"2026-11-02T01:03:00Z","content":"{long}","tool_calls":[{{"name":"write_file","args":{{"Path":"/r/login.rs"}}}}]}}"#),
        r#"{"type":"GENERIC","status":"DONE","created_at":"2026-11-02T01:03:01Z","content":"Created file."}"#.to_string(),
    ];
    write(&log, &(lines.join("\n") + "\n"));
    // The first title frame carrying the conversation id points the session at its record
    let mut child = sb
        .cmd()
        .args(["hook-title", "agy"])
        .env("HOME", &sb.home)
        .env("ACA_SESSION_ID", &id)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(br#"{"conversation_id":"g1","agent_state":"idle"}"#).unwrap();
    assert!(child.wait().unwrap().success());

    let out = sb.aca(&["ref", &id]);
    assert_eq!(out, format!("[aca:{id} 修登录] (aca output '{id}' --recent)"));
    let paths = sb.aca(&["output", &id, "--files"]);
    assert!(paths.contains("/r/login.rs") && !paths.contains("登录页 500") && !paths.contains(&long), "{paths}");
    let one = sb.aca(&["output", &id, "--turns", "1"]);
    let mut it = one.lines();
    assert!(it.next().unwrap().starts_with(&format!("{id}「修登录」· Antigravity")), "{one}");
    assert_eq!(it.next(), Some(format!("最近 1 轮(共 2 轮;整段:aca output {id} --file)").as_str()), "{one}");
    assert!(one.contains("=== 用户 · ") && one.contains("修吧") && one.contains("=== Antigravity · ") && one.ends_with(&long), "{one}");
    assert!(!one.contains("登录页 500 了"), "{one}");
    let file = sb.aca(&["output", &id, "--file"]);
    let at = file.lines().nth(1).and_then(|l| l.strip_prefix("文字版:")).and_then(|l| l.split('(').next()).unwrap();
    assert!(at.ends_with("/handoff/g1.md"), "{file}");
    let text = std::fs::read_to_string(at).unwrap();
    assert!(text.contains("登录页 500 了") && text.contains(&long) && text.contains(" /r/login.rs\n"), "{text}");
}

#[test]
fn messages_claude_passed_from_other_claude_sessions_land_in_the_inbox_once_with_who_sent_them() {
    let Some(sb) = Sandbox::new("native-msg") else { return };
    let spawn_hook = |id: &str, payload: &str, sock: Option<&std::path::Path>| {
        let pane = sb.json(&["show", id, "--json"])["pane"].as_str().unwrap().to_string();
        let mut c = sb.cmd();
        c.args(["hook", "claude"]).env("ACA_SESSION_ID", id).env("TMUX_PANE", &pane).stdin(std::process::Stdio::piped());
        if let Some(sock) = sock {
            c.env("CLAUDE_CODE_MESSAGING_SOCKET", sock);
        }
        let mut child = c.spawn().unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), payload.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
    };
    // The sender: its Claude tells aca its inbox socket (the file name is its process id)
    let api = sb.aca(&["new", "fake", &sb.proj(), "-t", "api"]);
    let sock = sb.home.join("cc-socks/4242.sock");
    spawn_hook(&api, r#"{"hook_event_name":"SessionStart","source":"startup","session_id":"s1"}"#, Some(&sock));
    // The receiver: you said something earlier; then a message from api opened a turn, and one from a Claude aca doesn't know
    // came in mid-turn
    let web = sb.aca(&["new", "fake", &sb.proj(), "-t", "web"]);
    let transcript = sb.home.join("r1.jsonl");
    let lines = [
        r#"{"type":"user","promptId":"p1","origin":{"kind":"human"},"message":{"content":"修一下登录"},"timestamp":"2026-11-02T01:00:00.000Z"}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"好了"}]},"timestamp":"2026-11-02T01:01:00.000Z"}"#,
        r#"{"type":"user","isMeta":true,"promptId":"p2","origin":{"kind":"peer","from":"uds:/tmp/cc-socks/4242.sock","verifiedPeerPid":4242,"msg_id":"bbbb2222-0000-4000-8000-000000000002","name":"api","body":"迁移跑完了"},"message":{"content":"Another Claude session sent a message: …"},"timestamp":"2099-01-01T00:00:00.000Z"}"#,
        r#"{"type":"attachment","attachment":{"type":"queued_command","prompt":"…","origin":{"kind":"peer","from":"uds:/tmp/cc-socks/999.sock","verifiedPeerPid":999,"msg_id":"9999aaaa-0000-4000-8000-000000000009","name":"outsider","body":"顺便说一声"}},"timestamp":"2099-01-01T00:00:10.000Z"}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"收到"}]},"timestamp":"2099-01-01T00:00:20.000Z"}"#,
    ];
    write(&transcript, &(lines.join("\n") + "\n"));
    let common = format!("\"session_id\":\"r1\",\"transcript_path\":\"{}\"", transcript.display());
    spawn_hook(
        &web,
        &format!(
            "{{\"hook_event_name\":\"UserPromptSubmit\",\"prompt\":\"Another Claude session sent a message: …\",\"prompt_id\":\"p2\",{common}}}"
        ),
        None,
    );
    let stop = format!("{{\"hook_event_name\":\"Stop\",\"last_assistant_message\":\"收到\",{common}}}");
    spawn_hook(&web, &stop, None);
    // Taken once each, even when the next turn's end reads the same lines again
    spawn_hook(&web, &stop, None);
    let inbox = sb.json(&["inbox", &web, "--json"]);
    let got: Vec<(&str, &str, &str, &str, &str)> = inbox
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["id"].as_str().unwrap(),
                m["from"].as_str().unwrap(),
                m["via"].as_str().unwrap(),
                m["stage"].as_str().unwrap(),
                m["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [("cbbbb2222", api.as_str(), "claude", "got", "迁移跑完了"), ("c9999aaaa", "", "claude", "got", "顺便说一声")],
        "{inbox}"
    );
    assert!(inbox[0]["who"].as_str().unwrap().starts_with(&format!("{api}「api」")), "{inbox}");
    assert_eq!(inbox[1]["who"], "「outsider」claude");
    let text = sb.aca(&["inbox", &web]);
    assert!(text.contains("[已送达] cbbbb2222") && text.contains("说(SendMessage):迁移跑完了"), "{text}");
    // The turn was opened by api's message: what the session says you said is still yours
    assert_eq!(sb.json(&["show", &web, "--json"])["run"]["prompt"], "修一下登录");
}

#[test]
fn a_tool_declared_only_in_config_starts_reports_through_the_hook_protocol_and_resumes() {
    let Some(sb) = Sandbox::new("declared") else { return };
    // A tool with no kind: the fake agent prints on screen the arguments it got and the tool name aca put in its environment, plus
    // a "busy" line when TOY_BUSY has a value
    write(
        &sb.home.join("toy.sh"),
        "#!/bin/sh\necho \"args:[$*]\"\necho \"tool:$ACA_TOOL\"\n[ -n \"$TOY_BUSY\" ] && echo 'Working...'\nexec sleep 600\n",
    );
    let cfg = sb.home.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text += &format!(
        "[tools.toy]\ncmd = [\"/bin/sh\", \"{}\"]\nresume = [\"--session\", \"{{conv}}\"]\nbusy = ['^Working\\.\\.\\.$']\nenv = {{ TOY_BUSY = \"1\" }}\n",
        sb.home.join("toy.sh").display()
    );
    write(&cfg, &text);
    assert!(sb.aca(&["names"]).lines().any(|l| l == "toy"));

    let id = sb.aca(&["new", "toy", &sb.proj()]);
    let pane = sb.json(&["show", &id, "--json"])["pane"].as_str().unwrap().to_string();
    let screen = sb.wait_screen(&pane, "Working...");
    assert!(screen.contains("args:[]") && screen.contains("tool:toy"), "{screen}");
    // Recognized as busy from the screen (the regex in the config)
    assert_eq!(sb.json(&["show", &id, "--json"])["state"], "running");

    // The forwarding script reports events by the protocol: `aca hook <TOOL-NAME>`. The conversation id, the last reply and the
    // title it gave itself are all picked up
    let hook = |json: &str| sb.hook_as("toy", &id, &pane, json);
    hook(r#"{"hook_event_name":"SessionStart","session_id":"t-1"}"#);
    hook(r#"{"hook_event_name":"UserPromptSubmit","session_id":"t-1","prompt":"改一下"}"#);
    hook(r#"{"hook_event_name":"Stop","session_id":"t-1","last_assistant_message":"改好了","title":"玩具标题"}"#);
    let row = sb.json(&["ls", "--json", "--no-screen"])[0].clone();
    assert_eq!(
        (row["state"].as_str(), row["conv"].as_str(), row["title"].as_str(), row["tmux"].as_str()),
        (Some("unread"), Some("t-1"), Some("玩具标题"), Some("玩具标题"))
    );
    assert_eq!(sb.aca(&["output", &id]), "改好了");

    // Stopped and started again: resumes that conversation by the resume template
    sb.aca(&["stop", &id]);
    sb.aca(&["start", &id]);
    let screen = sb.wait_screen(&pane, "args:[--session t-1]");
    assert!(screen.contains("args:[--session t-1]"), "{screen}");
    // No fork written: it can't fork
    assert!(!sb.run(&["fork", &id]).status.success());
}

#[test]
fn an_account_is_a_layer_on_the_launch_and_run_hands_it_to_the_tools_own_commands() {
    let Some(sb) = Sandbox::new("account") else { return };
    // The fake agent prints the account layer on screen (only the last part of directories, so lines don't wrap); given login, it
    // takes it as its own subcommand and exits after printing
    write(
        &sb.home.join("toy.sh"),
        "#!/bin/sh\necho \"args:[$*]\"\necho \"home:[${TOY_HOME##*/}]\"\necho \"key:[$TOY_KEY]\"\necho \"sess:[$ACA_SESSION_ID]\"\n\
         case \"$*\" in *login*) exit 0 ;; esac\nexec sleep 600\n",
    );
    write(&sb.home.join("k.env"), "# 这个账号的 key\nexport TOY_KEY=\"k-1\"\n");
    let at = |name: &str| sb.home.join(name).to_string_lossy().into_owned();
    let cfg = sb.home.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text += &format!(
        "[tools.toy]\ncmd = [\"/bin/sh\", \"{}\"]\nhome_var = \"TOY_HOME\"\nargs = [\"--yolo\"]\n\
         [accounts.toy]\nplain = \"{}\"\nwork = {{ home = \"{}\", env_file = \"{}\", args = [\"--profile\", \"w\"] }}\n",
        at("toy.sh"),
        at("toy-plain"),
        at("toy-work"),
        at("k.env")
    );
    write(&cfg, &text);
    assert!(sb.aca(&["names"]).lines().any(|l| l == "toy:work"));
    let screen_of = |id: &str, want: &str| {
        let pane = sb.json(&["show", id, "--json"])["pane"].as_str().unwrap().to_string();
        sb.wait_screen(&pane, want)
    };

    // A registered account: its directory, the key from env_file and its arguments are all passed, the arguments after the tool's
    let work = sb.aca(&["new", "toy:work", &sb.proj()]);
    let screen = screen_of(&work, "sess:[");
    assert!(screen.contains("args:[--yolo --profile w]") && screen.contains("home:[toy-work]") && screen.contains("key:[k-1]"), "{screen}");
    // The account is passed only to the agent's pane: another window opened in the same tmux session (prefix c, other agents put
    // in later) gets none of it
    let pane = sb.json(&["show", &work, "--json"])["pane"].as_str().unwrap().to_string();
    let sid = sb.tmux(&["display-message", "-p", "-t", &pane, "#{session_id}"]);
    let side = sb.tmux(&[
        "new-window",
        "-t",
        &format!("{sid}:"),
        "-P",
        "-F",
        "#{pane_id}",
        "sh",
        "-c",
        "echo \"side:[$TOY_HOME][$TOY_KEY][$ACA_SESSION_ID]\"; exec sleep 600",
    ]);
    let screen = sb.wait_screen(&side, "side:[");
    assert!(screen.contains("side:[][][]"), "{screen}");

    // No account given: aca adds nothing
    let bare = sb.aca(&["new", "toy", &sb.proj()]);
    let screen = screen_of(&bare, "sess:[");
    assert!(screen.contains("args:[--yolo]") && screen.contains("home:[]") && screen.contains("key:[]"), "{screen}");

    // An unregistered directory used directly: the full path is recorded and the list shows the directory name; if it happens to
    // be a registered directory, it's called by that name
    let adhoc = sb.aca(&["new", &format!("toy:{}/", at("toy-new")), &sb.proj()]);
    assert!(screen_of(&adhoc, "sess:[").contains("home:[toy-new]"));
    assert_eq!(sb.json(&["show", &adhoc, "--json"])["account"], at("toy-new").as_str());
    assert!(sb.aca(&["ls", "--no-screen"]).contains("toy:toy-new"));
    let plain = sb.aca(&["new", &format!("toy:{}", at("toy-plain")), &sb.proj(), "--hold"]);
    assert_eq!(sb.json(&["show", &plain, "--json"])["account"], "plain");

    // No session created; the tool's own command runs as is, with the account: the account's environment is there, the arguments
    // are only yours, and the session identity isn't passed
    let o = sb.cmd().args(["run", "toy:work", "--", "login", "--device"]).env("ACA_SESSION_ID", &work).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "args:[login --device]\nhome:[toy-work]\nkey:[k-1]\nsess:[]\n");
    assert_eq!(sb.json(&["ls", "--json", "--no-screen"]).as_array().unwrap().len(), 4);

    // A broken config: the command line says where it's broken
    write(&cfg, "[accounts.toy]\nwork = { home = 1 }\n");
    let o = sb.run(&["names"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("config.toml"), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn a_plugin_hears_events_and_can_put_a_token_on_the_row() {
    let Some(sb) = Sandbox::new("plugin") else { return };
    let dir = sb.home.join("my-plugin");
    write(
        &dir.join("aca-plugin.toml"),
        "id = \"test.mark\"\nname = \"Mark\"\nversion = \"0.1.0\"\n\
         [[events]]\non = \"turn.done\"\ncommand = [\"sh\", \"mark.sh\"]\n\
         [[actions]]\nid = \"hello\"\ntitle = \"打招呼\"\ncontexts = [\"session\"]\ncommand = [\"sh\", \"-c\", \"echo hi $ACA_SESSION_ID from $ACA_PLUGIN_ID\"]\n",
    );
    // An event hook: it calls back into aca to attach some text to this row, then leaves a mark saying it ran
    write(
        &dir.join("mark.sh"),
        "\"$ACA_BIN\" meta set \"$ACA_SESSION_ID\" mark \"$ACA_PLUGIN_EVENT\"\ntouch \"$ACA_PLUGIN_STATE_DIR/ran\"\n",
    );
    assert!(sb.aca(&["plugin", "link", &dir.to_string_lossy()]).contains("test.mark"));

    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let pane = sb.json(&["show", &id, "--json"])["pane"].as_str().unwrap().to_string();
    sb.hook(&id, &pane, "{\"hook_event_name\":\"Stop\",\"session_id\":\"c1\",\"last_assistant_message\":\"好\"}");
    // Hooks aren't waited for: give it a moment
    let ran = sb.home.join("state/plugins/test.mark/ran");
    for _ in 0..50 {
        if ran.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(ran.exists(), "插件的事件钩子没跑:{}", sb.aca(&["plugin", "log", "test.mark"]));
    assert_eq!(sb.json(&["show", &id, "--json"])["tokens"]["mark"], "turn.done");

    // Actions run in the foreground and know which session they're for
    assert_eq!(sb.aca(&["plugin", "run", "test.mark.hello", "--session", &id]), format!("hi {id} from test.mark"));
    // Once disabled, it gets no more events and its actions can't be called
    sb.aca(&["plugin", "disable", "test.mark"]);
    assert!(!sb.run(&["plugin", "run", "test.mark.hello"]).status.success());
}

/// A "Claude" not started by aca: the process name is claude, it takes any arguments and just hangs around; wrapped in a
/// shell (that's what agent-deck starts look like), with its own config directory. Returns (tmux session number, pane,
/// agent pid); None = the fake program can't be compiled on this machine.
/// It must be a program really called that: the system takes the process name from the file itself, so links and scripts
/// can't fool it, and system programs copied out aren't allowed to run. So one is compiled on the spot
fn foreign_claude(sb: &Sandbox, name: Option<&str>, env: &str) -> Option<(String, String, String)> {
    let bin = sb.home.join("bin/claude");
    if !bin.exists() {
        let src = sb.home.join("bin/fake.rs");
        write(&src, "fn main() {\n    loop {\n        std::thread::sleep(std::time::Duration::from_secs(3600));\n    }\n}\n");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        if !Command::new(rustc).arg("-o").arg(&bin).arg(&src).status().is_ok_and(|s| s.success()) {
            eprintln!("编不出假的 claude,跳过");
            return None;
        }
    }
    let cmd = format!(
        "{env} CLAUDE_CONFIG_DIR={} {} --session-id c-old --dangerously-skip-permissions; true",
        sb.home.join("cc").display(),
        bin.display()
    );
    let mut args = vec!["new-session", "-d", "-P", "-F", "#{session_id} #{pane_id} #{pane_pid}", "-c"];
    let proj = sb.proj();
    args.push(&proj);
    if let Some(n) = name {
        args.extend(["-s", n]);
    }
    args.push(&cmd);
    let out = sb.tmux(&args);
    let f: Vec<&str> = out.split(' ').collect();
    let mut pid = String::new();
    for _ in 0..50 {
        let o = Command::new("pgrep").args(["-P", f[2]]).output().unwrap();
        pid = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !pid.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
    assert!(!pid.is_empty(), "假的 claude 没起来:{out}");
    Some((f[0].to_string(), f[1].to_string(), pid))
}

fn alive(pid: &str) -> bool {
    Command::new("kill").args(["-0", pid]).stderr(std::process::Stdio::null()).status().unwrap().success()
}

/// Adopting reads things under `~` (the default config directory, agent-deck's database): point HOME into the sandbox too
fn at_home(sb: &Sandbox, args: &[&str]) -> String {
    let o = sb.cmd().env("HOME", &sb.home).args(args).output().unwrap();
    assert!(o.status.success(), "aca {args:?} 失败:{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn a_running_session_aca_did_not_start_is_adopted_in_place_restarted_and_released() {
    let Some(sb) = Sandbox::new("adopt") else { return };
    // After a restart, what aca starts is that fake claude too (takes any arguments); what it started as is read from the
    // process's command line
    let cfg = sb.home.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text += &format!(
        "[tools.claude]\ncmd = [\"{}\"]\n[accounts.claude]\nsub = \"{}\"\n",
        sb.home.join("bin/claude").display(),
        sb.home.join("cc").display()
    );
    write(&cfg, &text);
    let Some((sid, pane, pid)) = foreign_claude(&sb, None, "") else { return };
    let tmux_name = sb.tmux(&["display-message", "-p", "-t", &pane, "#{session_name}"]);
    // What the real Claude records itself: which conversation it's on now, the title; the transcript is in its config directory
    write(
        &sb.home.join(format!("cc/sessions/{pid}.json")),
        &format!(r#"{{"pid":{pid},"sessionId":"c-live","cwd":"{}","name":"修登录"}}"#, sb.proj()),
    );
    write(&sb.home.join("cc/projects/p/c-live.jsonl"), "{\"type\":\"user\"}\n");
    let aca = |args: &[&str]| at_home(&sb, args);
    let ls = || serde_json::from_str::<Value>(&aca(&["ls", "--json"])).unwrap();
    let panes = || sb.tmux(&["list-panes", "-a", "-F", "#{session_name}|#{@aca_id}|#{@aca_agent}|#{remain-on-exit}|#{pane_dead}"]);

    // No arguments: list them to look at, change nothing. Which harness, which account, which conversation, which arguments to
    // carry over were recognized
    let listed = aca(&["adopt"]);
    assert!(
        listed.contains("「修登录」 claude:sub")
            && listed.contains("对话 c-live")
            && listed.contains("参数 --dangerously-skip-permissions"),
        "{listed}"
    );
    assert!(aca(&["adopt", &sid, "-n"]).contains("将接管"));
    assert_eq!(ls(), serde_json::json!([]));
    assert_eq!(panes(), format!("{tmux_name}|||off|0"));

    // Adopt: registered, the tmux session renamed to the title, the agent's pane recorded; the process is the original one,
    // untouched
    let said = aca(&["adopt", &tmux_name, "-g", "work"]);
    assert!(said.contains("已接管「修登录」") && said.contains(&format!("{tmux_name} → 修登录")), "{said}");
    let row = ls()[0].clone();
    let id = row["id"].as_str().unwrap().to_string();
    assert_eq!(
        (
            row["title"].as_str(),
            row["tool"].as_str(),
            row["account"].as_str(),
            row["group"].as_str(),
            row["conv"].as_str(),
            row["state"].as_str()
        ),
        (Some("修登录"), Some("claude"), Some("sub"), Some("work"), Some("c-live"), Some("idle"))
    );
    assert_eq!(row["pane"].as_str(), Some(pane.as_str()));
    assert_eq!(panes(), format!("修登录|{id}|1|on|0"));
    // The carried-over arguments don't include the two words for "which conversation to resume"
    assert!(aca(&["show", &id, "--json"]).contains("\"args\":[\"--dangerously-skip-permissions\"]"));
    assert!(alive(&pid), "接管不该动那个进程");
    // Adopting again: it's already aca's
    let again = sb.cmd().env("HOME", &sb.home).args(["adopt", "修登录"]).output().unwrap();
    assert!(!again.status.success() && String::from_utf8_lossy(&again.stderr).contains("已是 aca 会话"));

    // Restart: the original process exits cleanly (it isn't the pane's root process; there's a shell around it), and aca starts
    // it in the same pane: resuming that conversation,
    // with hooks, and the carried-over arguments still there
    aca(&["restart", &id]);
    assert!(!alive(&pid), "原来的进程还在");
    assert_eq!(sb.tmux(&["list-panes", "-a", "-F", "#{pane_id}|#{pane_dead}"]), format!("{pane}|0"));
    let now = sb.tmux(&["display-message", "-p", "-t", &pane, "#{pane_pid}"]);
    let o = Command::new("ps").args(["-ww", "-o", "args=", "-p", &now]).output().unwrap();
    let line = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert!(
        line.contains("claude --resume c-live --settings ") && line.ends_with("hooks/claude.json --dangerously-skip-permissions"),
        "{line}"
    );

    // Release: the registration is gone, the tmux session and the process in it stay, back to an ordinary session
    // (remain-on-exit is taken back too)
    assert!(aca(&["release", &id]).contains("已将「修登录」移出 aca"));
    assert_eq!(ls(), serde_json::json!([]));
    assert_eq!(panes(), "修登录|||off|0");
    assert!(alive(&now));

    // Adopt it back: this process was started by aca and its hooks still report to the original id — keep that id; the account
    // is recognized from its environment;
    // what aca itself passed in (--resume, its --settings) isn't taken as arguments to carry over
    write(&sb.home.join(format!("cc/sessions/{now}.json")), &format!(r#"{{"pid":{now},"sessionId":"c-live","cwd":"{}"}}"#, sb.proj()));
    let said = aca(&["adopt", &pane]);
    assert!(said.contains(&format!("已接管「修登录」 {id}")) && !said.contains("重启前"), "{said}");
    let row = ls()[0].clone();
    assert_eq!((row["id"].as_str(), row["account"].as_str(), row["conv"].as_str()), (Some(id.as_str()), Some("sub"), Some("c-live")));
    assert!(aca(&["show", &id, "--json"]).contains("\"args\":[\"--dangerously-skip-permissions\"]"));

    // A program it can't recognize (a sleep): registered as --as says; title, conversation and arguments given by hand
    let other = sb.tmux(&["new-session", "-d", "-P", "-F", "#{pane_id}", "-s", "杂项", "-c", &sb.proj(), "sleep 600"]);
    assert!(aca(&["adopt", "杂项", "-n"]).contains("shell"));
    let said = aca(&["adopt", &other, "--as", "fake:sub", "-t", "又一个", "--conv", "c-9", "--", "--mine"]);
    assert!(said.contains("已接管「又一个」"), "{said}");
    let row = serde_json::from_str::<Value>(&aca(&["show", "又一个", "--json"])).unwrap();
    assert_eq!(
        (row["tool"].as_str(), row["account"].as_str(), row["conv"].as_str(), row["locked"].as_bool(), row["tmux"].as_str()),
        (Some("fake"), Some("sub"), Some("c-9"), Some(true), Some("又一个"))
    );
    assert_eq!(row["args"], serde_json::json!(["--mine"]));
    let names = sb.event_names();
    assert!(names.iter().filter(|n| *n == "session.created").count() == 3 && names.iter().any(|n| n == "session.removed"), "{names:?}");
}

#[test]
fn the_title_an_agent_writes_on_its_pane_is_followed_without_any_hook() {
    let Some(sb) = Sandbox::new("pane-title") else { return };
    let Some((_, pane, pid)) = foreign_claude(&sb, None, "") else { return };
    // When the real Claude hasn't named it, it makes up a placeholder itself (nameSource is derived): that isn't a title. The
    // title it writes on the pane title
    write(
        &sb.home.join(format!("cc/sessions/{pid}.json")),
        &format!(r#"{{"pid":{pid},"sessionId":"c-live","cwd":"{}","name":"proj-5e","nameSource":"derived"}}"#, sb.proj()),
    );
    let on_pane = |pane: &str, title: &str| sb.tmux(&["select-pane", "-t", pane, "-T", title]);
    on_pane(&pane, "✳ 登录页 500 排查");
    let aca = |args: &[&str]| at_home(&sb, args);
    let said = aca(&["adopt", &pane]);
    assert!(said.contains("已接管「登录页 500 排查」"), "{said}");
    let row = |id: &str| {
        let all = serde_json::from_str::<Value>(&aca(&["ls", "--json", "--no-screen"])).unwrap();
        all.as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone()
    };
    let names = |id: &str| {
        let r = row(id);
        (r["title"].as_str().unwrap().to_string(), r["tmux"].as_str().unwrap().to_string())
    };
    let id = serde_json::from_str::<Value>(&aca(&["ls", "--json", "--no-screen"])).unwrap()[0]["id"].as_str().unwrap().to_string();

    // Adopted and not restarted, so no hooks: it changed its title, and one listing catches up, the tmux session name too
    on_pane(&pane, "✳ 换了个标题");
    assert_eq!(names(&id), ("换了个标题".into(), "换了个标题".into()));
    // When it starts a new conversation it writes back the "no title yet" one: doesn't count, the original is kept
    on_pane(&pane, "✳ Claude Code");
    assert_eq!(names(&id).0, "换了个标题");
    // One renamed by a person doesn't follow; unlocked, it follows again
    aca(&["rename", &id, "我起的名字"]);
    on_pane(&pane, "◐ 又换了");
    assert_eq!(names(&id), ("我起的名字".into(), "我起的名字".into()));
    aca(&["rename", &id, "--auto"]);
    assert_eq!(names(&id), ("又换了".into(), "又换了".into()));

    // The same for one aca started itself: this turn hasn't finished, the title is already on the pane, no need to wait for the
    // finishing event
    let own = aca(&["new", "fake", &sb.proj()]);
    let own_pane = row(&own)["pane"].as_str().unwrap().to_string();
    assert_eq!(names(&own).0, "proj");
    on_pane(&own_pane, "✳ 第一轮就有的标题");
    assert_eq!(names(&own), ("第一轮就有的标题".into(), "第一轮就有的标题".into()));
    // When the turn finishes, the transcript has a different one: go by the pane (that's what it shows itself), no flip-flopping
    let transcript = sb.home.join("c1.jsonl");
    write(&transcript, "{\"type\":\"ai-title\",\"aiTitle\":\"记录里的\",\"sessionId\":\"c1\"}\n");
    sb.hook(
        &own,
        &own_pane,
        &format!("{{\"hook_event_name\":\"Stop\",\"session_id\":\"c1\",\"transcript_path\":\"{}\"}}", transcript.display()),
    );
    assert_eq!(names(&own), ("第一轮就有的标题".into(), "第一轮就有的标题".into()));
    // Events are sent only for the two times it really followed: placeholder, locked and unchanged ones send none
    let titled = sb.event_names().iter().filter(|n| *n == "session.titled").count();
    assert_eq!(titled, 2, "{:?}", sb.event_names());
}

#[test]
fn a_session_agent_deck_started_keeps_its_title_group_and_id_when_adopted() {
    let Some(sb) = Sandbox::new("adopt-deck") else { return };
    if Command::new("sqlite3").arg("-version").output().is_err() {
        eprintln!("没有 sqlite3,跳过");
        return;
    }
    // agent-deck's database: only the few columns adopting reads
    let db = sb.home.join(".local/share/agent-deck/profiles/default/state.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let sql = "create table instances(id text, title text, title_locked integer, group_path text, sort_order integer, tool text, account text, \
               project_path text, tool_data text, tmux_session text, archived_at integer, parent_session_id text, created_at integer); \
               insert into instances values('ad-77', '架构替换方案', 0, 'runtime', 4, 'claude', 'sub', '/p', \
               '{\"claude_session_id\":\"c-deck\"}', 'agentdeck_iron-dune_92cb', 0, '', 1790000000);";
    assert!(Command::new("sqlite3").arg(&db).arg(sql).status().unwrap().success());
    // A session it started: the session name is one it made up, and the process environment carries its id. This fake left no
    // "which conversation is it on now" file: go by the one on the command line
    let Some((_, pane, pid)) = foreign_claude(&sb, Some("agentdeck_iron-dune_92cb"), "AGENTDECK_INSTANCE_ID=ad-77") else { return };
    let aca = |args: &[&str]| at_home(&sb, args);

    // Part of the name is enough
    let said = aca(&["adopt", "iron-dune"]);
    assert!(said.contains("已接管「架构替换方案」 ad-77") && said.contains("agent-deck -p default remove ad-77"), "{said}");
    let row = serde_json::from_str::<Value>(&aca(&["show", "ad-77", "--json"])).unwrap();
    assert_eq!(
        (row["title"].as_str(), row["group"].as_str(), row["conv"].as_str(), row["tmux"].as_str(), row["created"].as_u64()),
        (Some("架构替换方案"), Some("runtime"), Some("c-old"), Some("架构替换方案"), Some(1_790_000_000))
    );
    // An unregistered config directory: the account records that directory directly
    assert_eq!(row["account"].as_str(), sb.home.join("cc").to_str());
    // The database is read-only: the records there are unchanged
    let o = Command::new("sqlite3").arg(&db).arg("select tmux_session from instances").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "agentdeck_iron-dune_92cb");

    // Before the restart it doesn't carry aca's hooks, but carries agent-deck's, which keep reporting: borrow what that side
    // records, so "running" and "unread" are there without waiting for a restart
    let hook = sb.home.join(".local/share/agent-deck/hooks/ad-77.json");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let state = || serde_json::from_str::<Value>(&aca(&["ls", "--json", "--no-screen"])).unwrap()[0]["state"].clone();
    assert_eq!(state(), "idle");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    std::fs::write(&hook, format!(r#"{{"status":"waiting","session_id":"c-old","event":"Stop","ts":{now}}}"#)).unwrap();
    assert_eq!(state(), "unread");
    aca(&["seen", "ad-77"]);
    assert_eq!(state(), "idle");
    std::fs::write(&hook, format!(r#"{{"status":"running","session_id":"c-old","event":"UserPromptSubmit","ts":{now}}}"#)).unwrap();
    assert_eq!(state(), "running");

    // Stop: the agent inside and the shell around it both exit, the pane stays
    aca(&["stop", "ad-77"]);
    assert_eq!(sb.tmux(&["list-panes", "-a", "-F", "#{pane_id}|#{pane_dead}"]), format!("{pane}|1"));
    assert!(!alive(&pid));
}

#[test]
fn a_session_imported_while_running_is_attached_to_its_registration_and_the_rest_come_with_all() {
    let Some(sb) = Sandbox::new("adopt-known") else { return };
    if Command::new("sqlite3").arg("-version").output().is_err() {
        eprintln!("没有 sqlite3,跳过");
        return;
    }
    let cfg = sb.home.join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text += &format!("[accounts.claude]\nsub = \"{}\"\n", sb.home.join("cc").display());
    write(&cfg, &text);
    let db = sb.home.join(".local/share/agent-deck/profiles/default/state.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let sql = "create table groups(path text, sort_order integer, default_path text); insert into groups values('g', 1, ''); \
               create table instances(id text, title text, title_locked integer, group_path text, sort_order integer, tool text, account text, \
               project_path text, tool_data text, tmux_session text, archived_at integer, parent_session_id text, created_at integer); \
               insert into instances values('ad-5', '导入过的', 1, 'g', 2, 'claude', 'sub', '/p', \
               '{\"claude_session_id\":\"c-deck\"}', 'agentdeck_k_5', 0, '', 1790000000);";
    assert!(Command::new("sqlite3").arg(&db).arg(sql).status().unwrap().success());
    let aca = |args: &[&str]| at_home(&sb, args);
    let ls = || serde_json::from_str::<Value>(&aca(&["ls", "--json"])).unwrap();

    // First move all of them over in one batch (the running one registered too): registered, and stopped as far as aca can tell
    assert!(aca(&["import", "agent-deck", "--apply", "--all"]).contains("已导入 1 个"));
    assert_eq!(ls()[0]["state"], "stopped");
    let Some((_, pane, _)) = foreign_claude(&sb, Some("agentdeck_k_5"), "AGENTDECK_INSTANCE_ID=ad-5") else { return };

    // Adopt: no new registration; this tmux session is attached to that one. Conversation and arguments follow what's on the
    // process now, the rest follows the registration
    let said = aca(&["adopt", "k_5"]);
    assert!(said.contains("已接管「导入过的」 ad-5"), "{said}");
    let rows = ls();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(
        (rows[0]["id"].as_str(), rows[0]["state"].as_str(), rows[0]["conv"].as_str(), rows[0]["tmux"].as_str(), rows[0]["pane"].as_str()),
        (Some("ad-5"), Some("idle"), Some("c-old"), Some("导入过的"), Some(pane.as_str()))
    );
    assert_eq!(
        serde_json::from_str::<Value>(&aca(&["show", "ad-5", "--json"])).unwrap()["args"],
        serde_json::json!(["--dangerously-skip-permissions"])
    );

    // Two more unregistered ones: --all adopts only the one with a recognizable agent, and doesn't adopt again what's already aca's
    foreign_claude(&sb, None, "").unwrap();
    sb.tmux(&["new-session", "-d", "-s", "只是个壳", "-c", &sb.proj(), "sleep 600"]);
    let listed = aca(&["adopt"]);
    assert!(
        listed.contains("另有 1 个 tmux 会话未识别到 agent") && listed.contains("只是个壳") && !listed.contains("导入过的"),
        "{listed}"
    );
    let said = aca(&["adopt", "--all", "-g", "批量"]);
    assert_eq!(said.matches("已接管").count(), 1, "{said}");
    let rows = ls();
    let groups: Vec<&str> = rows.as_array().unwrap().iter().map(|r| r["group"].as_str().unwrap()).collect();
    assert_eq!(groups, ["g", "批量"]);
    assert_eq!(aca(&["adopt", "--all"]), "没有可直接接管的 tmux 会话");
}

#[test]
fn a_dir_becomes_a_group_named_after_it_and_the_group_can_be_renamed_and_rehomed() {
    let Some(sb) = Sandbox::new("groups") else { return };
    let dir = |p: &str| {
        let d = sb.home.join(p);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap().to_string_lossy().into_owned()
    };
    let (a, b, c) = (dir("x/aca"), dir("y/aca"), dir("z/home"));
    // Register a directory as a group: the name is the directory name, and doing it again gives the same one
    assert_eq!(sb.aca(&["group", "add", &a]), "aca");
    assert_eq!(sb.aca(&["group", "add", &a]), "aca");
    // The same name already has another directory: number onward. new -g . goes into the group decided by directory, with the
    // directory recorded as its default directory
    let id = sb.aca(&["new", "fake", &b, "--hold", "-g", "."]);
    assert_eq!(sb.json(&["show", &id, "--json"])["group"], "aca-2");
    assert_eq!(sb.aca(&["group", "dir", "aca-2"]), b);

    // Rename (under another parent): the sessions move along, and what the UI remembers about it (workspace, the group being
    // viewed) changes with it. A view file from when groups could fold still reads; that line isn't written back
    let ui = sb.home.join("state/ui");
    write(&ui.join("spaces"), "group\tdefault\taca-2\th\ngroup\tdefault\taca\t2\n");
    write(&ui.join("view"), "group=aca-2\nfolded=aca-2\tother\n");
    assert_eq!(sb.aca(&["group", "rename", "aca-2", "lab/aca"]), "aca-2 → lab/aca,1 个会话一并移动");
    assert_eq!(sb.json(&["show", &id, "--json"])["group"], "lab/aca");
    let spaces = std::fs::read_to_string(ui.join("spaces")).unwrap();
    assert!(spaces.contains("group\tdefault\tlab/aca\th\n") && spaces.contains("group\tdefault\taca\t2\n"), "{spaces}");
    let view = std::fs::read_to_string(ui.join("view")).unwrap();
    assert!(view.contains("group=lab/aca\n") && !view.contains("folded="), "{view}");
    // Clashes with an existing one: not changed
    let o = sb.run(&["group", "rename", "lab/aca", "ACA"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("aca 已存在"));

    // Default directory: change it; one belonging to another group isn't accepted; '' = none
    sb.aca(&["group", "dir", "lab/aca", &c]);
    assert_eq!(sb.aca(&["group", "dir", "lab/aca"]), c);
    let o = sb.run(&["group", "dir", "lab/aca", &a]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("分组 aca"));
    sb.aca(&["group", "dir", "lab/aca", ""]);
    assert_eq!(sb.aca(&["group", "dir", "lab/aca"]), "");
    // move .: b is no longer anyone's default directory, so it's decided by name again (aca has another directory → aca-2), and
    // it says which one it went into
    assert_eq!(sb.aca(&["move", &id, "."]), "aca-2");
    assert_eq!(sb.aca(&["group", "dir", "aca-2"]), b);
    // The parent directory's name is an existing group: nest under it (the same rules as N in the UI), with the directory recorded
    // as the new group's default directory
    sb.aca(&["group", "create", "work"]);
    let d = dir("w/work/new thing");
    let id = sb.aca(&["new", "fake", &d, "--hold", "-g", "."]);
    assert_eq!(sb.json(&["show", &id, "--json"])["group"], "work/new-thing");
    assert_eq!(sb.aca(&["group", "dir", "work/new-thing"]), d);
}

#[test]
fn the_mod_rides_along_only_on_a_claude_build_that_takes_it_and_keeps_reporting() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let Some(sb) = Sandbox::new("mod") else { return };
    let cfg = sb.home.join("config/config.toml");
    write(&cfg, &(std::fs::read_to_string(&cfg).unwrap() + "[tools.claude]\nmod = true\n"));
    // A fake claude: on `plugin validate` it prints report.json (the real one has this build check the mod itself), otherwise it's
    // a fake agent that records the arguments it got.
    // Every "installed" build changes the file (one more #), so the verdict is made again per build
    let bin = sb.home.join("bin");
    let install = |build: usize, report: &str| {
        write(&bin.join("report.json"), report);
        let script = format!(
            "#!/bin/sh\n{}\nhere=\"$(dirname \"$0\")\"\nif [ \"$1\" = plugin ]; then cat \"$here/report.json\"; exit 0; fi\n\
             echo \"$*\" > \"$here/argv.$ACA_SESSION_ID\"\nexec sleep 600\n",
            "#".repeat(build)
        );
        write(&bin.join("claude"), &script);
        std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let start = || {
        let o = sb.cmd().env("PATH", &path).args(["new", "claude", &sb.proj()]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let id = String::from_utf8_lossy(&o.stdout).trim().to_string();
        let argv = bin.join(format!("argv.{id}"));
        for _ in 0..50 {
            if argv.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(60));
        }
        (id, std::fs::read_to_string(argv).unwrap())
    };
    let hands_over = |id: &str, measure: &str| {
        let mut c = sb.cmd();
        c.args(["limits", "--mod"]).env("ACA_SESSION_ID", id).env("CLAUDE_CONFIG_DIR", sb.home.join("acct"));
        let mut child = c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(measure.as_bytes()).unwrap();
        let o = child.wait_with_output().unwrap();
        assert!(o.status.success() && o.stdout.is_empty());
    };
    let state = sb.home.join("state");
    let whys = || -> String {
        let all = std::fs::read_dir(state.join("mod/builds")).unwrap().flatten();
        all.map(|e| {
            serde_json::from_str::<Value>(&std::fs::read_to_string(e.path()).unwrap()).unwrap()["why"].as_str().unwrap().to_string()
        })
        .collect::<Vec<_>>()
        .join("|")
    };
    let passes = r#"{"success":true,"manifest":{"errors":[]},"contents":[{"errors":[],"notes":["./register.js hooks: session.measure","./register.js calls: $.process.run"]}]}"#;
    let mods = state.join("hooks/claude-mod/aca");
    let carried = format!("--plugin-dir {}", mods.display());

    // This build passes the check: the mod is passed at start, like hooks, with the files in aca's own state directory
    install(1, passes);
    let (one, argv) = start();
    assert!(argv.contains(&carried) && argv.contains("--settings"), "{argv}");
    assert!(mods.join("hooks/register.js").is_file() && mods.join(".claude-plugin/plugin.json").is_file());
    // It hands in usage once: recorded in this session's own file, with the account being the config directory in its environment
    let measure = r#"{"context":{"window":1000000},"rateLimits":[{"kind":"five_hour","percentUsed":6,"resetsAt":"2026-10-09T11:40:00.000Z"}],"cost":{"usd":0},"changed":["rateLimits"]}"#;
    hands_over(&one, measure);
    let rec: Value = serde_json::from_str(&std::fs::read_to_string(state.join(format!("ui/limits/mod-{one}.json"))).unwrap()).unwrap();
    assert_eq!(rec["dir"].as_str().unwrap(), sb.home.join("acct").to_string_lossy());
    assert_eq!((rec["wins"][0]["label"].as_str(), rec["wins"][0]["used"].as_f64()), (Some("5h"), Some(6.0)));
    assert!(state.join(format!("mod/heard/{one}")).is_file());
    // What it hands in can't be recognized (the event's shape changed): not passed after this build
    hands_over(&one, r#"{"context":{"window":1000000},"limits":[]}"#);
    let (two, argv) = start();
    assert!(!argv.contains("--plugin-dir"), "{argv}");
    assert!(whys().contains("无法识别") && !state.join(format!("mod/up/{two}")).exists());

    // Another build, and it says itself that it doesn't know this event: not passed
    install(
        2,
        r#"{"success":false,"manifest":{"errors":[]},"contents":[{"errors":[{"path":"modules../register.js","message":"aca: /x/register.js:5: \"session.measure\" is not an event; $ is always spelled $.noun.event(...)"}],"notes":[]}]}"#,
    );
    assert!(!start().1.contains("--plugin-dir"));
    assert!(whys().contains("is not an event"));

    // Yet another build: passes the check and is passed, but hands in nothing during a whole turn (the call on `$` was renamed, which
    // the check can't catch): not passed on the next start
    install(3, passes);
    let (four, argv) = start();
    assert!(argv.contains(&carried), "{argv}");
    // It has been up a minute (turn the recorded time back), and a turn finishes
    let up = state.join(format!("mod/up/{four}"));
    let (key, at) =
        std::fs::read_to_string(&up).unwrap().trim().split_once(' ').map(|(k, t)| (k.to_string(), t.parse::<u64>().unwrap())).unwrap();
    write(&up, &format!("{key} {}\n", at - 60));
    let pane = sb.json(&["show", &four, "--json"])["pane"].as_str().unwrap().to_string();
    sb.hook(&four, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c4","prompt":"hi"}"#);
    sb.hook(&four, &pane, r#"{"hook_event_name":"Stop","session_id":"c4"}"#);
    assert!(!start().1.contains("--plugin-dir"));
    assert!(whys().contains("未收到任何用量"), "{}", whys());
}

#[test]
fn a_finished_worker_rings_its_parents_doorbell_and_claude_takes_the_notice_itself() {
    let Some(sb) = Sandbox::new("bell") else { return };
    let lead = sb.aca(&["new", "fake", &sb.proj(), "-t", "主线"]);
    // Nobody asked to be notified: finishing wakes no one
    let quiet = sb.aca(&["new", "fake", &sb.proj(), "-t", "安静", "--parent", &lead]);
    sb.hook(&quiet, &sb.pane(&quiet), r#"{"hook_event_name":"Stop","session_id":"c9","last_assistant_message":"好"}"#);
    assert_eq!(sb.json(&["inbox", &lead, "--json"]), serde_json::json!([]));
    let w = sb.aca(&["new", "fake", &sb.proj(), "-t", "读文档", "--parent", &lead, "--notify", "all"]);
    // The lead's Claude has started: the extra command run on SessionStart answers with a file for it to watch (its doorbell), and
    // stdout holds only that
    let o = sb.as_session(&lead, &["inbox", "watch"], r#"{"hook_event_name":"SessionStart","source":"startup"}"#);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let bell = v["hookSpecificOutput"]["watchPaths"][0].as_str().unwrap().to_string();
    assert!(bell.ends_with(&format!("inbox/{lead}.bell")), "{v}");
    // Its working directory changed: Claude swaps its watch list for what CwdChanged returns, so the same file is reported
    // again, under that event's name
    let o = sb.as_session(&lead, &["inbox", "watch"], r#"{"hook_event_name":"CwdChanged","old_cwd":"/a","new_cwd":"/tmp"}"#);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "CwdChanged");
    assert_eq!(v["hookSpecificOutput"]["watchPaths"][0].as_str(), Some(bell.as_str()));
    let before = std::fs::read_to_string(&bell).unwrap();

    // The worker finished a turn: its own hook puts a notice in the lead's inbox, then rings the doorbell
    sb.hook(&w, &sb.pane(&w), r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"整理好了,\n结论写在 notes.md"}"#);
    assert!(sb.until(|| std::fs::read_to_string(&bell).unwrap() != before), "门铃没响");
    let inbox = sb.json(&["inbox", &lead, "--json"]);
    assert_eq!(
        (inbox[0]["kind"].as_str(), inbox[0]["what"].as_str(), inbox[0]["from"].as_str(), inbox[0]["stage"].as_str()),
        (Some("notice"), Some("turn.done"), Some(w.as_str()), Some("pending"))
    );

    // Claude sees the doorbell change and runs the fetching hook in the background: written to stderr with exit code 2, it gives
    // that text to the model as a system reminder
    let take = || {
        sb.as_session(&lead, &["inbox", "take"], &format!(r#"{{"hook_event_name":"FileChanged","file_path":"{bell}","event":"change"}}"#))
    };
    let o = take();
    let said = String::from_utf8_lossy(&o.stderr).to_string();
    assert_eq!(o.status.code(), Some(2), "{said}");
    assert!(
        said.starts_with("1 条新消息(")
            && said.contains(&format!("{w}「读文档」fake · 跑完一轮"))
            && said.contains("最后一句:「整理好了, 结论写在 notes.md」")
            && said.contains(&format!("全文:aca output {w}")),
        "{said}"
    );
    assert!(o.stdout.is_empty());
    // Already fetched: ringing again does nothing
    assert_eq!(take().status.code(), Some(0));
    assert_eq!(sb.json(&["inbox", &lead, "--json"])[0]["stage"], "got");

    // A session you started yourself (no parent) finished: nobody is notified
    sb.hook(&lead, &sb.pane(&lead), r#"{"hook_event_name":"Stop","session_id":"c0","last_assistant_message":"好"}"#);
    let names = sb.event_names();
    assert_eq!(names.iter().filter(|n| *n == "message.sent").count(), 1, "{names:?}");
    assert_eq!(names.iter().filter(|n| *n == "message.delivered").count(), 1, "{names:?}");
    // Deleting the session removes its inbox too
    sb.aca(&["rm", &lead]);
    assert!(!Path::new(&bell).exists());
}

/// A fork is another path you continue yourself: a peer of the original session (no parent; who it forked from is in fork_of),
/// listed right after the original session's family;
/// when it finishes it doesn't notify the original session, and the original session can't answer for it
#[test]
fn a_fork_is_a_peer_listed_right_after_the_original_and_not_one_it_dispatched() {
    let Some(sb) = Sandbox::new("fork-peer") else { return };
    // The config has workers notify whoever sent them out whenever they finish: a fork shouldn't notify too
    let cfg = sb.home.join("config/config.toml");
    write(&cfg, &format!("{}[inbox]\nnotify = [\"done\"]\n", std::fs::read_to_string(&cfg).unwrap()));
    let lead = sb.aca(&["new", "fake", &sb.proj(), "-t", "主线"]);
    let worker = sb.aca(&["new", "fake", &sb.proj(), "-t", "读文档", "--parent", &lead]);
    let other = sb.aca(&["new", "fake", &sb.proj(), "-t", "别的事"]);
    let fork = sb.aca(&["fork", &lead]);
    // A fork of the worker: also top-level, listed after the one that sent out the worker
    let wfork = sb.aca(&["fork", &worker, "-t", "换个读法"]);

    let rows = sb.json(&["ls", "--json", "--no-screen"]);
    let row = |id: &str| rows.as_array().unwrap().iter().find(|r| r["id"] == id).unwrap_or_else(|| panic!("{id}:{rows}")).clone();
    let of = |id: &str| (row(id)["parent"].as_str().map(String::from), row(id)["fork_of"].as_str().map(String::from));
    assert_eq!(of(&fork), (Some(String::new()), Some(lead.clone())));
    assert_eq!(of(&wfork), (Some(String::new()), Some(worker.clone())));
    assert_eq!(of(&worker), (Some(lead.clone()), Some(String::new())));
    assert_eq!((row(&fork)["title"].as_str(), row(&wfork)["title"].as_str()), (Some("主线 (分叉)"), Some("换个读法")));
    let mut by_order: Vec<(i64, String)> =
        rows.as_array().unwrap().iter().map(|r| (r["order"].as_i64().unwrap(), r["id"].as_str().unwrap().to_string())).collect();
    by_order.sort();
    let ids: Vec<String> = by_order.into_iter().map(|x| x.1).collect();
    assert_eq!(ids, [lead.clone(), wfork.clone(), fork.clone(), worker.clone(), other]);

    // In the events: who it forked from, no parent
    let made: Vec<Value> = sb.aca(&["events", "-n", "100"]).lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).collect();
    let made = made.iter().find(|e| e["event"] == "session.created" && e["session"] == fork.as_str()).unwrap();
    assert_eq!((made["fork"].as_bool(), made["fork_of"].as_str(), made["parent"].as_str()), (Some(true), Some(lead.as_str()), Some("")));

    // The fork finishes a turn: it isn't in the lead's inbox; the worker finishing still notifies
    sb.hook(&fork, &sb.pane(&fork), r#"{"hook_event_name":"Stop","session_id":"f1","last_assistant_message":"好"}"#);
    assert_eq!(sb.json(&["inbox", &lead, "--json"]), serde_json::json!([]));
    sb.hook(&worker, &sb.pane(&worker), r#"{"hook_event_name":"Stop","session_id":"w1","last_assistant_message":"读完了"}"#);
    assert_eq!(sb.json(&["inbox", &lead, "--json"])[0]["from"], worker.as_str());
    // Sending to parent from the fork: it has none
    assert!(!sb.as_session(&fork, &["msg", "parent", "在吗"], "").status.success());
}

#[test]
fn a_message_to_codex_goes_into_its_own_queue_and_waits_while_it_is_busy() {
    let Some(sb) = Sandbox::new("queue") else { return };
    sb.screen_tools();
    let cx = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&cx);
    let hook = |json: &str| sb.hook_as("codex", &cx, &pane, json);
    let stage = |n: usize| sb.json(&["inbox", &cx, "--json"])[n]["stage"].as_str().unwrap().to_string();

    // It hasn't talked yet: with no conversation id it can't be queued; there's no input box on screen either, so nothing is typed.
    // Hold it for now
    let said = sb.aca(&["msg", &cx, "先看看 README"]);
    assert!(said.contains("暂存"), "{said}");
    assert_eq!(sb.queued(), "");
    // It said something and this turn finished: its own Stop hook queues the held one
    hook(r#"{"hook_event_name":"SessionStart","session_id":"th-1","source":"startup"}"#);
    hook(r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":"第一句"}"#);
    hook(r#"{"hook_event_name":"Stop","session_id":"th-1","last_assistant_message":"好"}"#);
    assert!(sb.until(|| sb.queued().contains("先看看 README")), "没排进去:{}", sb.queued());
    // With a -c (writes within its own process and leaves, without bringing up the background server), the conversation id, the text
    let q = sb.queued();
    let args: Vec<&str> = q.lines().collect();
    assert_eq!(args[..6], ["-c", "notify=[]", "queue", "--thread", "th-1", "--message"]);
    // Sent by you: queued as is, without the "forwarded from another session" wrapper (Codex would take that as an injection)
    assert_eq!(args[6], "先看看 README", "{q}");
    assert!(sb.until(|| stage(0) == "queued"), "{}", stage(0));
    // The hook must echo the queue payload including the batch identifier.
    let wire = q.split_once("--message\n").unwrap().1.strip_suffix("\n----\n").unwrap();
    hook(&serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":wire}).to_string());
    assert_eq!(stage(0), "got");

    // It's running: another message is held first, and queued as soon as this turn finishes
    sb.set_screen(&cx, &pane, "• Working (5s • esc to interrupt)");
    let said = sb.aca(&["msg", &cx, "再补一句"]);
    assert!(said.contains("它正在运行"), "{said}");
    sb.set_screen(&cx, &pane, "• 好了");
    hook(r#"{"hook_event_name":"Stop","session_id":"th-1","last_assistant_message":"好了"}"#);
    assert!(sb.until(|| sb.queued().contains("再补一句")), "{}", sb.queued());

    // You just interrupted it with Esc: don't push, wait for your next turn to finish
    hook(r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":"写一篇长文"}"#);
    hook(r#"{"hook_event_name":"Interrupt","session_id":"th-1"}"#);
    let said = sb.aca(&["msg", &cx, "第三句"]);
    assert!(said.contains("中断"), "{said}");
    assert!(!sb.queued().contains("第三句"));
}

#[test]
fn two_senders_at_once_queue_each_message_to_codex_only_once() {
    let Some(sb) = Sandbox::new("queue2") else { return };
    sb.screen_tools();
    let cx = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&cx);
    let hook = |json: &str| sb.hook_as("codex", &cx, &pane, json);
    hook(r#"{"hook_event_name":"SessionStart","session_id":"th-1","source":"startup"}"#);
    hook(r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":"第一句"}"#);
    hook(r#"{"hook_event_name":"Stop","session_id":"th-1","last_assistant_message":"好"}"#);
    // `codex queue` takes a second: the second sender's delivery runs while the first one is still queueing, and both read the
    // first message as undelivered
    write(&sb.home.join("slow-queue"), "");
    let first =
        sb.cmd().args(["msg", &cx, "第一条"]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    sb.aca(&["msg", &cx, "第二条"]);
    first.wait_with_output().unwrap();
    assert!(sb.until(|| sb.queued().contains("第二条")), "{}", sb.queued());
    let q = sb.queued();
    assert_eq!((q.matches("第一条").count(), q.matches("第二条").count()), (1, 1), "{q}");
    let stages: Vec<Value> = sb.json(&["inbox", &cx, "--json"]).as_array().unwrap().iter().map(|m| m["stage"].clone()).collect();
    assert_eq!(stages, ["queued", "queued"]);
}

#[test]
fn an_argument_that_is_not_utf8_is_reported_instead_of_a_panic() {
    use std::os::unix::ffi::OsStrExt;
    let Some(sb) = Sandbox::new("badarg") else { return };
    // What a real Codex once wrote: sh swallowed the first byte of a full-width comma into the variable name (`PID=$pid,`),
    // leaving half a character
    let o = sb.cmd().args(["msg", "x"]).arg(std::ffi::OsStr::from_bytes(b"PID=\xBC\x8C log")).output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{err}");
    assert!(err.contains("参数不是合法的 UTF-8") && !err.contains("panicked"), "{err}");
}

#[test]
fn a_scheduled_message_waits_until_it_is_due_and_one_can_go_to_yourself() {
    let Some(sb) = Sandbox::new("later") else { return };
    sb.screen_tools();
    let cx = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&cx);
    let hook = |json: &str| sb.hook_as("codex", &cx, &pane, json);
    hook(r#"{"hook_event_name":"SessionStart","session_id":"th-1","source":"startup"}"#);
    hook(r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":"第一句"}"#);
    hook(r#"{"hook_event_name":"Stop","session_id":"th-1","last_assistant_message":"好"}"#);
    let inbox = || sb.json(&["inbox", &cx, "--json"]);

    // Scheduled: put in but not delivered yet, it's 「定时」 (scheduled); delivering another message doesn't bring it along
    let said = sb.aca(&["msg", "--in", "2s", &cx, "看一下 CI"]);
    assert!(said.contains("送达"), "{said}");
    assert_eq!(inbox()[0]["stage"], "scheduled");
    assert!(inbox()[0]["at"].as_u64().unwrap() > 0);
    assert!(sb.aca(&["inbox", &cx]).contains("[定时 "), "{}", sb.aca(&["inbox", &cx]));
    sb.aca(&["msg", &cx, "先看 README"]);
    assert!(sb.until(|| sb.queued().contains("先看 README")));
    assert!(!sb.queued().contains("看一下 CI"), "{}", sb.queued());
    // Due: goes into its queue as usual
    assert!(sb.until(|| sb.queued().contains("看一下 CI")), "到点没送:{}", sb.queued());
    assert!(sb.until(|| inbox()[0]["stage"] == "queued"), "{}", inbox()[0]);

    // One that isn't scheduled can't be sent to yourself; a scheduled one can, waking it when due and saying it scheduled it itself
    let err = |o: &Output| String::from_utf8_lossy(&o.stderr).to_string();
    assert!(err(&sb.as_session(&cx, &["msg", &cx, "x"], "")).contains("不能发送给自己"));
    let o = sb.as_session(&cx, &["msg", "--in", "1s", &cx, "回来看看测试"], "");
    assert!(o.status.success(), "{}", err(&o));
    assert!(sb.until(|| sb.queued().contains("回来看看测试")), "{}", sb.queued());
    let q = sb.queued();
    let last = q.split("----\n").filter(|b| b.contains("回来看看测试")).last().unwrap();
    assert!(last.contains("[aca] 定时到点了(你 刚刚定的):\n回来看看测试"), "{last}");

    // A duration written wrong, or too long
    assert!(err(&sb.run(&["msg", "--in", "soon", &cx, "x"])).contains("--in"));
    assert!(!sb.run(&["msg", "--in", "8d", &cx, "x"]).status.success());
}

#[test]
fn without_a_doorbell_a_message_is_typed_in_only_when_the_input_box_is_empty() {
    let Some(sb) = Sandbox::new("type") else { return };
    sb.screen_tools();
    // Started the Claude way, but not hooked to the doorbell this time (like one adopted and not restarted yet): typing is the only way
    let id = sb.aca(&["new", "scr", &sb.proj()]);
    let pane = sb.pane(&id);
    // The input box has something you haven't sent: don't type, look again in a while
    sb.set_screen(&id, &pane, "❯ 人打的草稿");
    let said = sb.aca(&["msg", &id, "补一下测试"]);
    assert!(said.contains("输入框中有你未发送的内容"), "{said}");
    // Only a gray placeholder hint: type it in, together with the held one
    sb.set_screen(&id, &pane, "❯ \x1b[2mTry \"fix typecheck errors\"\x1b[0m");
    let said = sb.aca(&["msg", &id, "跑一下 e2e"]);
    assert!(said.contains("已按回车,收件未确认"), "{said}");
    let screen = sb.wait_screen(&pane, "跑一下 e2e");
    assert!(screen.contains("补一下测试") && screen.contains("跑一下 e2e") && !screen.contains("[aca]"), "{screen}");
    let inbox = sb.json(&["inbox", &id, "--json"]);
    assert!(inbox.as_array().unwrap().iter().all(|m| m["stage"] == "unconfirmed"), "{inbox}");
    // A shell session doesn't take it: typed in, it would become a command
    let sh = sb.aca(&["new", "shell", &sb.proj()]);
    assert!(sb.aca(&["msg", &sh, "ls"]).contains("shell"));
    // No such session, no message given
    assert!(!sb.run(&["msg", "nope", "x"]).status.success());
    assert!(!sb.run(&["msg", &id, "  "]).status.success());
}

#[test]
fn a_waiting_worker_is_answered_by_number_and_only_by_the_one_that_sent_it_out() {
    let Some(sb) = Sandbox::new("answer") else { return };
    sb.screen_tools();
    let lead = sb.aca(&["new", "fake", &sb.proj()]);
    let other = sb.aca(&["new", "fake", &sb.proj()]);
    let w = sb.aca(&["new", "scr", &sb.proj(), "--parent", &lead, "--notify", "waiting"]);
    let pane = sb.pane(&w);
    // It asked a multiple-choice question (as in 2.1.294)
    sb.set_screen(&w, &pane, " ☐ 测试选择\n测试选 A 还是 B？\n❯ 1. A\n  2. B\nEnter to select · ↑/↓ to navigate · Esc to cancel");
    sb.hook(
        &w,
        &pane,
        r#"{"hook_event_name":"PreToolUse","session_id":"c1","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"测试选 A 还是 B？","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]}]}}"#,
    );
    // The one that sent it out gets a notice: what was asked, which options there are, how to answer
    let notice = sb.json(&["inbox", &lead, "--json"])[0]["text"].as_str().unwrap().to_string();
    assert_eq!(notice, format!("在问:「测试选 A 还是 B？」\n选项:1 A  2 B  回答:aca answer {w} <选项号>"));
    let shown = sb.aca(&["answer", &w]);
    assert!(shown.contains("  1 A\n  2 B") && shown.contains("aca answer"), "{shown}");

    // A plain send doesn't type into a confirmation box
    let o = sb.run(&["send", &w, "-m", "hi"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("aca answer"));
    // Other sessions can't answer for it; the option number has to match
    let o = sb.as_session(&other, &["answer", &w, "2"], "");
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("不是你派出的会话"));
    assert!(!sb.as_session(&lead, &["answer", &w, "3"], "").status.success());
    // The one that sent it out can: presses 2 (the fake agent doesn't read keys, the terminal echoes it on screen)
    let o = sb.as_session(&lead, &["answer", &w, "2"], "");
    assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("2 B"), "{}", String::from_utf8_lossy(&o.stderr));
    let screen = sb.wait_screen(&pane, "cancel\n2");
    assert!(screen.ends_with("Esc to cancel\n2"), "{screen}");
    let answered = sb.aca(&["events", "-n", "100"]).lines().find(|l| l.contains("ask.answered")).unwrap().to_string();
    assert!(answered.contains(&format!("\"by\":\"{lead}\"")) && answered.contains("\"answer\":\"2 B\""), "{answered}");
    // Answered: the question is cleared
    assert_eq!(sb.json(&["show", &w, "--json"])["run"]["ask"], "");
}

/// The gate at start (Codex's trust box) exists only on screen: numbered options are listed, and answering moves there with
/// arrow keys, then presses Enter
#[test]
fn a_startup_gate_seen_only_on_screen_is_answered_by_walking_to_the_option() {
    let Some(sb) = Sandbox::new("gate") else { return };
    sb.screen_tools();
    let lead = sb.aca(&["new", "fake", &sb.proj()]);
    let w = sb.aca(&["new", "fcx", &sb.proj(), "--parent", &lead]);
    let pane = sb.pane(&w);
    sb.set_screen(
        &w,
        &pane,
        "Folder access\n  /p/api\n  Trust this folder? Codex can read, edit, and run files here.\n› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit",
    );
    let shown = sb.aca(&["answer", &w]);
    assert!(
        shown.contains("正在询问:Folder access · /p/api · Trust this folder?") && shown.contains("  1 Trust and continue\n  2 Quit"),
        "{shown}"
    );
    assert!(!sb.as_session(&lead, &["answer", &w, "3"], "").status.success());
    // Pick 2: one down, then Enter (the fake agent doesn't read keys, the terminal echoes the arrow key as ^[[B)
    let o = sb.as_session(&lead, &["answer", &w, "2"], "");
    assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("2 Quit"), "{}", String::from_utf8_lossy(&o.stderr));
    let screen = sb.wait_screen(&pane, "^[[B");
    assert!(screen.contains("esc quit\n^[[B"), "{screen}");
    let answered = sb.aca(&["events", "-n", "100"]).lines().find(|l| l.contains("ask.answered")).unwrap().to_string();
    assert!(answered.contains("\"kind\":\"gate\"") && answered.contains("\"answer\":\"2 Quit\""), "{answered}");
}

#[test]
fn waiting_for_a_worker_returns_when_its_turn_ends_and_its_notice_does_not_wake_again() {
    let Some(sb) = Sandbox::new("wait") else { return };
    sb.screen_tools();
    let lead = sb.aca(&["new", "fake", &sb.proj()]);
    sb.as_session(&lead, &["inbox", "watch"], "{}");
    let w = sb.aca(&["new", "scr", &sb.proj(), "--parent", &lead, "--notify", "done"]);
    let pane = sb.pane(&w);
    sb.set_screen(&w, &pane, "✻ Pondering… (3s · ↓ 1k tokens)");
    sb.hook(&w, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"读文档"}"#);

    // The lead hangs on, waiting for it
    let mut child =
        sb.cmd().args(["wait", &w, "--timeout", "20"]).env("ACA_SESSION_ID", &lead).stdout(std::process::Stdio::piped()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(child.try_wait().unwrap().is_none(), "它还在跑,不该等到");
    sb.set_screen(&w, &pane, "❯ ");
    sb.hook(&w, &pane, r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"读完了"}"#);
    let o = child.wait_with_output().unwrap();
    assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).trim()), (Some(0), format!("{w} 完成一轮:「读完了」").as_str()));
    // Its notice is already recorded as delivered: the doorbell ringing won't wake anyone for it again
    assert_eq!(sb.json(&["inbox", &lead, "--json"])[0]["stage"], "got");
    assert_eq!(sb.as_session(&lead, &["inbox", "take"], "{}").status.code(), Some(0));

    // One that never starts working: returns when time is up, exit code 124
    let idle = sb.aca(&["new", "scr", &sb.proj()]);
    let o = sb.run(&["wait", &idle, "--timeout", "1"]);
    assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).trim()), (Some(124), format!("{idle} 尚未完成(已超时)").as_str()));
}

#[test]
fn queue_wait_only_acknowledges_the_returned_workers_notice() {
    let Some(sb) = Sandbox::new("queuewait") else { return };
    sb.screen_tools();
    let lead = sb.aca(&["new", "fcx", &sb.proj()]);
    let caller = sb.pane(&lead);
    let hook = |json| sb.hook_as("codex", &lead, &caller, json);
    hook(r#"{"hook_event_name":"SessionStart","session_id":"lead-thread"}"#);
    hook(r#"{"hook_event_name":"UserPromptSubmit","session_id":"lead-thread","prompt":"wait"}"#);
    sb.set_screen(&lead, &caller, "• Working (5s • esc to interrupt)");
    sb.aca(&["msg", &lead, "UNRELATED"]);
    let w = sb.aca(&["new", "scr", &sb.proj(), "--parent", &lead, "--notify", "done"]);
    let pane = sb.pane(&w);
    sb.hook(&w, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"read"}"#);
    let mut child = sb
        .cmd()
        .args(["wait", &w, "--timeout", "15"])
        .env("ACA_SESSION_ID", &lead)
        .env("TMUX_PANE", &caller)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(child.try_wait().unwrap().is_none());
    sb.set_screen(&w, &pane, "❯ ");
    sb.hook(&w, &pane, r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"RESULT"}"#);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("RESULT"), "{out:?}");
    let mail = sb.json(&["inbox", &lead, "--json"]);
    assert_eq!(mail[0]["stage"], "pending", "{mail}");
    assert_eq!(mail[1]["stage"], "got", "{mail}");
    sb.set_screen(&lead, &caller, "• Done");
    hook(r#"{"hook_event_name":"Stop","session_id":"lead-thread","last_assistant_message":"ok"}"#);
    assert!(sb.until(|| sb.queued().contains("UNRELATED")));
    assert!(!sb.queued().contains("RESULT"));
}

#[test]
fn a_turn_ended_with_background_tasks_still_running_is_not_what_wait_returns_on() {
    let Some(sb) = Sandbox::new("waitbg") else { return };
    sb.screen_tools();
    let w = sb.aca(&["new", "scr", &sb.proj()]);
    let pane = sb.pane(&w);
    sb.set_screen(&w, &pane, "✻ Pondering… (3s · ↓ 1k tokens)");
    sb.hook(&w, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"录屏"}"#);
    let mut child = sb.cmd().args(["wait", &w, "--timeout", "20"]).stdout(std::process::Stdio::piped()).spawn().unwrap();

    // Claude ends the turn while its own background task runs: it'll be woken when the task ends, so keep waiting
    sb.set_screen(&w, &pane, "❯ ");
    sb.hook(&w, &pane, r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"等录完","background_tasks":[{"id":"b1"}]}"#);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(child.try_wait().unwrap().is_none(), "后台任务还在跑,不该等到");

    // The task ends and wakes it for a new turn; this one ends with nothing left in the background
    sb.set_screen(&w, &pane, "✻ Pondering… (1s · ↓ 1k tokens)");
    sb.hook(&w, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"<task-notification>"}"#);
    sb.set_screen(&w, &pane, "❯ ");
    sb.hook(&w, &pane, r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"录好了","background_tasks":[]}"#);
    let o = child.wait_with_output().unwrap();
    assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).trim()), (Some(0), format!("{w} 完成一轮:「录好了」").as_str()));
}

#[test]
fn a_plugin_installed_from_git_brings_its_claude_plugin_while_enabled_and_goes_away_cleanly() {
    let Some(sb) = Sandbox::new("plugins") else { return };
    // A plugin repo: the manifest says to pass Claude the plugin directory claude/
    let src = sb.home.join("src");
    std::fs::create_dir_all(src.join("claude/.claude-plugin")).unwrap();
    std::fs::create_dir_all(src.join("claude/commands")).unwrap();
    let manifest = |v: &str| format!("id = \"t.deleg\"\nname = \"Deleg\"\nversion = \"{v}\"\n[agents.claude]\nplugin_dir = \"claude\"\n");
    std::fs::write(src.join("aca-plugin.toml"), manifest("0.1.0")).unwrap();
    std::fs::write(src.join("claude/.claude-plugin/plugin.json"), r#"{"name":"deleg"}"#).unwrap();
    std::fs::write(src.join("claude/commands/hello.md"), "---\ndisable-model-invocation: true\n---\nhi\n").unwrap();
    git(&src, &["init", "-q"]);
    git(&src, &["add", "."]);
    git(&src, &["commit", "-q", "-m", "v1"]);
    let v1 = git(&src, &["rev-parse", "HEAD"]);
    // A fake agent started the Claude way that prints its arguments on screen
    let cfg = sb.home.join("config/config.toml");
    std::fs::write(sb.home.join("args.sh"), "#!/bin/sh\necho \"args:[$*]\"\nexec sleep 600\n").unwrap();
    let text = std::fs::read_to_string(&cfg).unwrap()
        + &format!("[tools.argc]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("args.sh").display());
    std::fs::write(&cfg, text).unwrap();
    // The pane is 80 columns, so long arguments wrap: join them back before looking
    let args_of = |id: &str| sb.wait_screen(&sb.pane(id), "]").replace('\n', "");

    // Install from git: cloned into aca's data directory, where it came from is recorded, passed to Claude
    let url = format!("file://{}", src.display());
    assert!(sb.aca(&["plugin", "install", &url]).contains("已安装 t.deleg(Deleg 0.1.0)"));
    let dir = sb.home.join("data/plugins/t.deleg");
    assert!(dir.join("claude/commands/hello.md").is_file());
    let ls = sb.aca(&["plugin", "ls"]);
    assert!(ls.contains("● t.deleg  Deleg 0.1.0") && ls.contains(&format!("安装自 {url}")) && ls.contains("提供给 claude"), "{ls}");
    // Enabled: when Claude starts, its plugin directory is passed (for that one start only)
    let a = sb.aca(&["new", "argc", &sb.proj()]);
    let want = format!("--plugin-dir {}", dir.join("claude").canonicalize().unwrap().display());
    assert!(args_of(&a).contains(&want), "{}", args_of(&a));
    // Disabled: new starts don't get it
    sb.aca(&["plugin", "disable", "t.deleg"]);
    let b = sb.aca(&["new", "argc", &sb.proj()]);
    assert!(!args_of(&b).contains("--plugin-dir"), "{}", args_of(&b));
    sb.aca(&["plugin", "enable", "t.deleg"]);
    // Installing the same one again: no overwrite
    assert!(!sb.run(&["plugin", "install", &url]).status.success());
    // A new version in the repo: update pulls it and rereads the manifest
    std::fs::write(src.join("aca-plugin.toml"), manifest("0.2.0")).unwrap();
    git(&src, &["commit", "-q", "-am", "v2"]);
    let said = sb.aca(&["plugin", "update"]);
    assert!(said.contains("t.deleg:") && said.contains("→") && said.contains("Deleg 0.2.0"), "{said}");
    assert!(sb.aca(&["plugin", "update", "t.deleg"]).contains("已是最新版本"));
    // Remove: deleted along with its directory, the registration gone; the plugin's own config stays (the directory aca made for it
    // doesn't stay if it's empty, see the aca.copy test)
    write(&sb.home.join("config/plugins/t.deleg/mine.toml"), "x = 1\n");
    assert!(sb.aca(&["plugin", "remove", "t.deleg"]).contains("已删除 t.deleg"));
    // No plugin is listed anymore; the session that started with it is named: it needs a restart to drop it
    let ls = sb.aca(&["plugin", "ls"]);
    assert!(!dir.exists() && !ls.lines().any(|l| l.starts_with(['●', '○'])) && ls.contains("重启"), "{ls}");
    assert!(sb.home.join("config/plugins/t.deleg/mine.toml").is_file());
    // Pinned to a version: update leaves it alone
    sb.aca(&["plugin", "install", &url, "--ref", &v1]);
    assert!(sb.aca(&["plugin", "update", "t.deleg"]).contains("固定在"));
    assert!(sb.aca(&["plugin", "ls"]).contains("Deleg 0.1.0"));
    sb.aca(&["plugin", "remove", "t.deleg"]);
    // A local directory: just a link; removing leaves the directory alone
    assert!(sb.aca(&["plugin", "install", &src.to_string_lossy()]).contains("已安装 t.deleg"));
    assert!(sb.aca(&["plugin", "remove", "t.deleg"]).contains("未删除"));
    assert!(src.join("aca-plugin.toml").is_file());
}

#[test]
fn a_plugin_whose_auto_setting_is_on_gives_claude_its_commands_without_the_only_when_typed_line() {
    let Some(sb) = Sandbox::new("auto") else { return };
    // The manifest: the auto setting decides whether the agent may use the commands in claude/ by itself; the command file says
    // "only enters the context when you type it"
    let dir = sb.home.join("autop");
    write(
        &dir.join("aca-plugin.toml"),
        "id = \"t.auto\"\nname = \"Auto\"\nversion = \"1\"\n[settings.auto]\ndefault = true\n[agent]\nfor = [\"claude\"]\ndir = \"claude\"\nauto = \"auto\"\n",
    );
    write(&dir.join("claude/.claude-plugin/plugin.json"), r#"{"name":"auto"}"#);
    let cmd = "---\ndescription: go\ndisable-model-invocation: true\n---\ngo $ARGUMENTS\n";
    write(&dir.join("claude/commands/go.md"), cmd);
    sb.aca(&["plugin", "link", &dir.to_string_lossy()]);
    // A fake agent started the Claude way that writes its arguments into a file, one per line
    write(
        &sb.home.join("args.sh"),
        &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}/args-'\"$ACA_SESSION_ID\"\nexec sleep 600\n", sb.home.display()),
    );
    let cfg = sb.home.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap()
        + &format!("[tools.argc]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("args.sh").display());
    std::fs::write(&cfg, text).unwrap();
    let plugin_dirs = |id: &str| -> Vec<PathBuf> {
        let f = sb.home.join(format!("args-{id}"));
        for _ in 0..50 {
            if let Ok(t) = std::fs::read_to_string(&f) {
                let args: Vec<&str> = t.lines().collect();
                return args.windows(2).filter(|w| w[0] == "--plugin-dir").map(|w| Path::new(w[1]).canonicalize().unwrap()).collect();
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("{id} 没起来");
    };

    // On (the default): Claude gets a copy in aca's data directory, with that line gone; the files in the plugin directory are untouched
    let a = sb.aca(&["new", "argc", &sb.proj(), "-t", "开着起的"]);
    let copy = sb.home.join("data/claude-plugins/t-auto/local");
    assert_eq!(plugin_dirs(&a), [copy.canonicalize().unwrap()]);
    assert_eq!(std::fs::read_to_string(copy.join("commands/go.md")).unwrap(), "---\ndescription: go\n---\ngo $ARGUMENTS\n");
    assert!(copy.join(".claude-plugin/plugin.json").is_file());
    assert_eq!(std::fs::read_to_string(dir.join("claude/commands/go.md")).unwrap(), cmd);
    assert!(!sb.aca(&["plugin", "ls"]).contains("重启"));
    // Off: new starts take the plugin directory directly; the one started while on changes only after a restart
    sb.aca(&["plugin", "setting", "t.auto", "auto", "off"]);
    let b = sb.aca(&["new", "argc", &sb.proj(), "-t", "关着起的"]);
    assert_eq!(plugin_dirs(&b), [dir.join("claude").canonicalize().unwrap()]);
    let ls = sb.aca(&["plugin", "ls"]);
    assert!(ls.contains("「开着起的」") && !ls.contains("「关着起的」") && ls.contains("重启"), "{ls}");
    // Back to the default (on): the other way around
    sb.aca(&["plugin", "setting", "t.auto", "auto", "--reset"]);
    let ls = sb.aca(&["plugin", "ls"]);
    assert!(!ls.contains("「开着起的」") && ls.contains("「关着起的」"), "{ls}");
}

#[test]
fn the_delegate_plugin_says_continue_to_a_worker_whose_turn_failed_for_a_transient_reason() {
    let Some(sb) = Sandbox::new("delegate") else { return };
    sb.screen_tools();
    let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/delegate").canonicalize().unwrap();
    assert!(sb.aca(&["plugin", "link", &plugin.to_string_lossy()]).contains("已链接 aca.delegate"));
    // It passes Claude and Codex the same plugin directory, which holds /delegate. The file says the model doesn't call it by
    // itself, which doesn't hold while the auto setting (on by default) is on
    let ls = sb.aca(&["plugin", "ls"]);
    assert!(ls.contains("● aca.delegate") && ls.contains("提供给 claude、codex"), "{ls}");
    let cmd = std::fs::read_to_string(plugin.join("claude/commands/delegate.md")).unwrap();
    assert!(cmd.starts_with("---\n") && cmd.contains("\ndisable-model-invocation: true\n"));
    assert_eq!(sb.aca(&["plugin", "setting", "aca.delegate", "auto"]), "true");
    // Settings: the default value, a change recorded in plugins.toml and read back; what it says for the worker changed to 「继续」
    // ("continue" in Chinese)
    assert_eq!(sb.aca(&["plugin", "setting", "aca.delegate", "worker"]), "codex");
    sb.aca(&["plugin", "setting", "aca.delegate", "say", "继续"]);
    assert_eq!(sb.aca(&["plugin", "setting", "aca.delegate", "say"]), "继续");
    assert!(sb.aca(&["plugin", "setting", "aca.delegate"]).contains("say = 继续(已修改)"));
    assert!(!sb.run(&["plugin", "setting", "aca.delegate", "nope", "1"]).status.success());
    // Read by the type of the default value: an integer one won't take text; a text one given true is still text
    let o = sb.run(&["plugin", "setting", "aca.delegate", "max_continue", "many"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("应为整数"));
    sb.aca(&["plugin", "setting", "aca.delegate", "say", "true"]);
    assert!(std::fs::read_to_string(sb.home.join("config/plugins.toml")).unwrap().contains("say = \"true\""));
    sb.aca(&["plugin", "setting", "aca.delegate", "say", "继续"]);

    let lead = sb.aca(&["new", "fake", &sb.proj()]);
    let w = sb.aca(&["new", "scr", &sb.proj(), "--parent", &lead]);
    let mine = sb.aca(&["new", "scr", &sb.proj(), "--parent", "-"]);
    // Hooks are started by the hook process and inherit its environment: the test doesn't wait 30 seconds
    let fail = |id: &str, error: &str| {
        let pane = sb.pane(id);
        sb.set_screen(id, &pane, "❯ ");
        // Wait for the fake agent to draw this screen: otherwise its clear-and-redraw would wipe out the 「继续」 typed in for it too
        sb.wait_screen(&pane, "❯");
        let payload = serde_json::json!({ "hook_event_name": "StopFailure", "session_id": "c1", "error": error }).to_string();
        let mut child = sb
            .cmd()
            .args(["hook", "claude"])
            .env("ACA_SESSION_ID", id)
            .env("TMUX_PANE", &pane)
            .env("ACA_DELEGATE_DELAY", "0")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
        pane
    };
    // A worker that was sent out, a transient error: say 「继续」 for it
    let pane = fail(&w, "API Error: 529 Overloaded");
    let log = || std::fs::read_to_string(sb.home.join("state/plugin-logs/aca.delegate.log")).unwrap_or_default();
    assert!(sb.wait_screen(&pane, "继续").contains("继续"), "{}\n{}", sb.tmux(&["capture-pane", "-p", "-t", &pane]), log());
    let log = log();
    assert!(log.contains("第 1 次代为发送「继续」"), "{log}");
    // Errors a retry won't fix, sessions you started yourself (no parent): left alone
    let other = sb.aca(&["new", "scr", &sb.proj(), "--parent", &lead]);
    let p2 = fail(&other, "prompt is too long");
    let p3 = fail(&mine, "API Error: 529 Overloaded");
    std::thread::sleep(std::time::Duration::from_millis(1500));
    for p in [p2, p3] {
        assert!(!sb.tmux(&["capture-pane", "-p", "-t", &p]).contains("继续"));
    }
}

#[test]
fn a_codex_turn_that_ends_in_an_error_without_a_hook_is_found_in_its_rollout() {
    let Some(sb) = Sandbox::new("codexfail") else { return };
    sb.screen_tools();
    let lead = sb.aca(&["new", "fake", &sb.proj()]);
    let w = sb.aca(&["new", "fcx", &sb.proj(), "--parent", &lead, "--notify", "failed"]);
    let pane = sb.pane(&w);
    let hook = |json: &str| sb.hook_as("codex", &w, &pane, json);
    let rollout = sb.home.join("rollout.jsonl");
    let started = r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#;
    std::fs::write(&rollout, format!("{started}\n")).unwrap();
    hook(&serde_json::json!({"hook_event_name": "SessionStart", "session_id": "th-1", "transcript_path": rollout}).to_string());
    hook(r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":"改登录页"}"#);
    sb.set_screen(&w, &pane, "• Working (5s • esc to interrupt)");

    let child = sb.cmd().args(["wait", &w, "--timeout", "20"]).stdout(std::process::Stdio::piped()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    // Its own few retries don't help, and this turn ends with the error: no hooks run at all, just one entry in the record, and the
    // screen has stopped
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 1;
    let failed = format!(
        r#"{{"type":"event_msg","payload":{{"type":"task_complete","turn_id":"t1","completed_at":{now},"error":{{"message":"stream disconnected before completion: Our servers are currently overloaded.","codex_error_info":{{"response_stream_disconnected":{{"http_status_code":null}}}}}}}}}}"#
    );
    std::fs::write(&rollout, format!("{started}\n{failed}\n")).unwrap();
    sb.set_screen(&w, &pane, "› ");
    // The one waiting on it can tell: an error, which kind, the original text (not passing off the last turn's reply as finished)
    let o = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&o.stdout).to_string();
    assert_eq!(o.status.code(), Some(3), "{said}");
    assert!(said.contains("出错(临时错误") && said.contains("Our servers are currently overloaded"), "{said}");
    let is_failed = |l: &&str| l.contains(r#""event":"turn.failed""#);
    let ev = sb.aca(&["events", "-n", "100"]).lines().find(is_failed).unwrap().to_string();
    assert!(ev.contains("\"kind\":\"transient\""), "{ev}");
    // The one that sent it out asked for failed notices: got one, saying which kind
    let notice = sb.json(&["inbox", &lead, "--json"]);
    assert_eq!(notice[0]["what"], "turn.failed");
    assert!(notice[0]["text"].as_str().unwrap().contains("临时错误"), "{notice}");
    // Filled in only once: another look doesn't send it again
    sb.aca(&["ls"]);
    let all = sb.aca(&["events", "-n", "100"]);
    assert_eq!(all.lines().filter(is_failed).count(), 1, "{all}");
    // Saying something next (it started a new turn, and the record has the start): the error is cleared, running again
    std::fs::write(&rollout, format!("{started}\n{failed}\n{}\n", started.replace("t1", "t2"))).unwrap();
    hook(r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":"继续"}"#);
    sb.set_screen(&w, &pane, "• Working (1s • esc to interrupt)");
    let run = &sb.json(&["show", &w, "--json"])["run"];
    assert_eq!((run["status"].as_str(), run["error"].as_str(), run["error_kind"].as_str()), (Some("running"), Some(""), Some("")));
}

#[test]
fn a_codex_turn_that_finishes_without_its_stop_hook_is_found_in_its_rollout() {
    let Some(sb) = Sandbox::new("codexstop") else { return };
    sb.screen_tools();
    let lead = sb.aca(&["new", "fake", &sb.proj()]);
    let w = sb.aca(&["new", "fcx", &sb.proj(), "--parent", &lead, "--notify", "done"]);
    let pane = sb.pane(&w);
    let hook = |json: &str| sb.hook_as("codex", &w, &pane, json);
    let show = || sb.json(&["show", &w, "--json"]);
    let rollout = sb.home.join("rollout.jsonl");
    let started = r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#;
    std::fs::write(&rollout, format!("{started}\n")).unwrap();
    // This account trusts only the SessionStart and UserPromptSubmit hooks, not Stop: each turn reports only its start
    hook(&serde_json::json!({"hook_event_name": "SessionStart", "session_id": "th-1", "transcript_path": rollout}).to_string());
    hook(r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":"改登录页"}"#);
    sb.set_screen(&w, &pane, "• Working (5s • esc to interrupt)");
    assert_eq!(show()["state"], "running");
    // The screen has stopped but the record has no end yet (the moment right after stopping, or interrupted with Esc): not taken as
    // finished
    sb.set_screen(&w, &pane, "› ");
    assert!(sb.until(|| show()["state"] == "idle"), "{}", show());
    // Finished: Codex doesn't run the untrusted Stop hook and doesn't say so either, it just leaves an entry in the record
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let done = format!(
        r#"{{"type":"event_msg","payload":{{"type":"task_complete","turn_id":"t1","completed_at":{at},"last_agent_message":"登录页改好了","error":null}}}}"#
    );
    std::fs::write(&rollout, format!("{started}\n{done}\n")).unwrap();
    // Anyone taking a look recognizes it: finished and unread, the last reply is the one in the record, and the finishing time is
    // when it really finished (not the moment of looking)
    let v = show();
    assert_eq!(
        (v["state"].as_str(), v["run"]["status"].as_str(), v["run"]["done"].as_u64()),
        (Some("unread"), Some("done"), Some(at)),
        "{v}"
    );
    assert_eq!(sb.aca(&["output", &w]), "登录页改好了");
    // The one that sent it out asked for done notices: got one
    let notice = sb.json(&["inbox", &lead, "--json"]);
    assert_eq!(notice[0]["what"], "turn.done", "{notice}");
    // Filled in only once: more looks don't send it again
    sb.aca(&["ls"]);
    sb.aca(&["ls"]);
    let is_done = |l: &&str| l.contains(r#""event":"turn.done""#);
    let all = sb.aca(&["events", "-n", "100"]);
    assert_eq!(all.lines().filter(is_done).count(), 1, "{all}");
    // Looked at, then saying something more: while the new turn has just started and the record has nothing yet, the last turn's
    // end doesn't count for this one
    sb.aca(&["seen", &w]);
    assert_eq!(show()["state"], "idle");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    hook(r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":"再改注册页"}"#);
    let v = show();
    // For the first 3 seconds after reporting a start, trust the hook even with a quiet screen: running
    assert_eq!((v["state"].as_str(), v["run"]["status"].as_str()), (Some("running"), Some("running")), "{v}");
    let all = sb.aca(&["events", "-n", "100"]);
    assert_eq!(all.lines().filter(is_done).count(), 1, "{all}");
}

#[test]
fn a_worker_in_its_own_worktree_leaves_the_main_checkout_alone_and_rm_keeps_the_branch() {
    let Some(sb) = Sandbox::new("worktree") else { return };
    let repo = Path::new(&sb.proj()).canonicalize().unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    std::fs::write(repo.join("sub/a.txt"), "a\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);

    // Created in a subdirectory of the repo: the worktree opens under the repo's .worktrees/, the session starts in the same
    // subdirectory inside it, and the branch is named as given
    let o = sb.run(&["new", "fake", &repo.join("sub").to_string_lossy(), "-w", "feat/x"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let id = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let wt = repo.join(".worktrees/feat-x");
    assert!(String::from_utf8_lossy(&o.stderr).contains(&format!("worktree {}(分支 feat/x)", wt.display())));
    assert_eq!(sb.json(&["show", &id, "--json"])["dir"], wt.join("sub").to_string_lossy().as_ref());
    assert_eq!((git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]), git(&wt, &["rev-parse", "HEAD"])), ("feat/x".to_string(), head));
    // The main repo's git status doesn't show it
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    // Another one on the same branch: reuses that worktree
    let id2 = sb.aca(&["new", "fake", &repo.to_string_lossy(), "--worktree", "feat/x"]);
    assert_eq!(sb.json(&["show", &id2, "--json"])["dir"], wt.to_string_lossy().as_ref());

    // Another session is still in it: delete one, the worktree stays
    assert!(sb.aca(&["rm", &id]).contains("已保留"));
    // Untracked files (probe scripts and the like): kept, no --force
    std::fs::write(wt.join("probe.sh"), "echo\n").unwrap();
    assert!(sb.aca(&["rm", &id2]).contains("已保留"));
    assert!(wt.is_dir());
    // Even a clean worktree stays, including the branch and its commits
    std::fs::remove_file(wt.join("probe.sh")).unwrap();
    std::fs::write(wt.join("b.txt"), "b\n").unwrap();
    git(&wt, &["add", "b.txt"]);
    git(&wt, &["commit", "-q", "-m", "work"]);
    let id3 = sb.aca(&["new", "fake", &repo.to_string_lossy(), "-w", "feat/x"]);
    let said = sb.aca(&["rm", &id3]);
    assert!(said.contains("已保留") && said.contains("分支 feat/x"), "{said}");
    assert!(wt.join("b.txt").is_file());
    assert_eq!(git(&repo, &["log", "-1", "--format=%s", "feat/x"]), "work");

    // Not a repo, a bad branch name: not created
    let o = sb.run(&["new", "fake", &sb.home.join("config").to_string_lossy(), "-w", "x"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("不在 git 仓库中"));
    assert!(!sb.run(&["new", "fake", &repo.to_string_lossy(), "-w", "bad..name"]).status.success());
}

#[test]
fn interrupting_a_running_worker_presses_esc_only_for_the_one_that_sent_it_out() {
    let Some(sb) = Sandbox::new("interrupt") else { return };
    sb.screen_tools();
    let lead = sb.aca(&["new", "fake", &sb.proj()]);
    let other = sb.aca(&["new", "fake", &sb.proj()]);
    let w = sb.aca(&["new", "scr", &sb.proj(), "--parent", &lead]);
    let pane = sb.pane(&w);
    let err = |o: &Output| String::from_utf8_lossy(&o.stderr).to_string();
    // Not running: no key pressed
    sb.set_screen(&w, &pane, "❯ ");
    assert!(err(&sb.as_session(&lead, &["interrupt", &w], "")).contains("无需中止"));
    // Running: other sessions can't press it, the one that sent it out can
    sb.set_screen(&w, &pane, "✻ Pondering… (3s · ↓ 1k tokens)");
    sb.hook(&w, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"写一篇长文"}"#);
    assert!(err(&sb.as_session(&other, &["interrupt", &w], "")).contains("不是你派出的会话"));
    let o = sb.as_session(&lead, &["interrupt", &w], "");
    assert!(o.status.success(), "{}", err(&o));
    // What's pressed is Esc (the fake agent doesn't read keys, the terminal echoes it as ^[)
    assert!(sb.wait_screen(&pane, "^[").contains("^["));
    // Claude reports no hook when it stops: aca records it as idle itself, and the event says who pressed it
    assert_eq!(sb.json(&["show", &w, "--json"])["run"]["status"], "idle");
    let ev = sb.aca(&["events", "-n", "100"]).lines().find(|l| l.contains("turn.interrupted")).unwrap().to_string();
    assert!(ev.contains(&format!("\"by\":\"{lead}\"")), "{ev}");
}

#[test]
fn plugins_toml_says_which_plugins_with_what_settings_and_sync_makes_it_so() {
    let Some(sb) = Sandbox::new("decl") else { return };
    sb.screen_tools();
    // A local plugin: one setting, one capability with arguments, and an event hook that runs only for fake sessions
    let dir = sb.home.join("p1");
    write(
        &dir.join("aca-plugin.toml"),
        r#"id = "t.decl"
name = "Decl"
version = "0.1.0"
[settings.greeting]
default = "hi"
[[commands]]
id = "say"
title = "说一句"
args = { who = "string", n = "int?" }
command = ["sh", "-c", "echo \"$ACA_SETTING_GREETING $ACA_PLUGIN_ARGS_JSON\""]
[[events]]
on = "session.created"
if = { tool = "fake" }
command = ["sh", "-c", "echo \"$ACA_SETTING_GREETING\" >> \"$ACA_PLUGIN_STATE_DIR/seen\""]
"#,
    );
    let decl = sb.home.join("config/plugins.toml");
    // Link: plugins.toml records where it came from
    sb.aca(&["plugin", "link", &dir.to_string_lossy()]);
    let text = std::fs::read_to_string(&decl).unwrap();
    assert!(text.contains("[plugins.\"t.decl\"]") && text.contains(&dir.canonicalize().unwrap().to_string_lossy().into_owned()), "{text}");
    // The capability's arguments become JSON by the types in the manifest, and the settings are in the environment
    assert_eq!(sb.aca(&["plugin", "run", "t.decl.say", "who=me", "n=2"]), r#"hi {"n":2,"who":"me"}"#);
    let o = sb.run(&["plugin", "run", "t.decl.say", "n=2"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("who"));
    // A setting changed in plugins.toml: the new one applies next time
    std::fs::write(&decl, text.trim_end().to_string() + "\nsettings = { greeting = \"yo\" }\n").unwrap();
    assert!(sb.aca(&["plugin", "run", "t.decl.say", "who=me"]).starts_with("yo "));
    // The event hook's if: runs for sessions started by fake, not for those started by scr
    sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    sb.aca(&["new", "scr", &sb.proj(), "--hold"]);
    let seen = sb.home.join("state/plugins/t.decl/seen");
    let mut got = String::new();
    for _ in 0..50 {
        got = std::fs::read_to_string(&seen).unwrap_or_default();
        if !got.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(std::fs::read_to_string(&seen).unwrap_or_default(), "yo\n", "{got}");
    // Disabled from the command line: plugins.toml records it as disabled, with other lines and settings unchanged
    sb.aca(&["plugin", "disable", "t.decl"]);
    let text = std::fs::read_to_string(&decl).unwrap();
    assert!(text.contains("enabled = false") && text.contains("greeting = \"yo\""), "{text}");
    // Crossed out of plugins.toml: after sync it's gone locally too (the linked directory is untouched)
    let kept = text.lines().take_while(|l| !l.contains("t.decl")).collect::<Vec<_>>().join("\n");
    std::fs::write(&decl, kept + "\n").unwrap();
    assert!(sb.aca(&["plugin", "sync"]).contains("已移除 t.decl"));
    assert!(sb.aca(&["plugin", "ls"]).is_empty() && dir.join("aca-plugin.toml").is_file());
    // Written back: sync links it accordingly, and a disabled one stays disabled
    std::fs::write(&decl, format!("[plugins.\"t.decl\"]\nsource = \"{}\"\nenabled = false\n", dir.display())).unwrap();
    assert!(sb.aca(&["plugin", "sync"]).contains("已链接 t.decl"));
    assert!(sb.aca(&["plugin", "ls"]).starts_with("○ t.decl"));
    assert!(sb.aca(&["plugin", "sync"]).contains("无需更改"));
}

#[test]
fn a_plugin_mounts_its_directory_and_mcp_on_claude_and_codex_and_its_commands_become_tools() {
    let Some(sb) = Sandbox::new("mount") else { return };
    // A plugin: directories for both harnesses (one slash command), one MCP server, and one capability exposed to agents
    let dir = sb.home.join("both");
    write(
        &dir.join("aca-plugin.toml"),
        r#"id = "t.both"
name = "Both"
version = "0.1.0"
[agent]
dir = "agent"
[agent.mcp]
command = ["sh", "mcp.sh"]
[[commands]]
id = "hello"
title = "打个招呼"
args = { who = "string" }
expose = ["agent"]
command = ["sh", "-c", "echo \"hello $ACA_PLUGIN_ARGS_JSON from $ACA_SESSION_ID\""]
"#,
    );
    write(&dir.join("mcp.sh"), "echo \"mcp of $ACA_PLUGIN_ID for $ACA_SESSION_ID in $(pwd)\"\n");
    write(&dir.join("agent/.claude-plugin/plugin.json"), r#"{"name":"both"}"#);
    write(&dir.join("agent/commands/greet.md"), "---\ndescription: 打招呼\n---\n跟 $ARGUMENTS 打招呼\n");
    sb.aca(&["plugin", "link", &dir.to_string_lossy()]);
    // Two fake agents: started the Claude / Codex way, writing their arguments into a file, one per line; the Codex account has its
    // own config directory
    let codex_home = sb.home.join("codexhome");
    write(
        &sb.home.join("args.sh"),
        &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}/args-'\"$ACA_SESSION_ID\"\nexec sleep 600\n", sb.home.display()),
    );
    let cfg = sb.home.join("config/config.toml");
    let script = sb.home.join("args.sh");
    let text = std::fs::read_to_string(&cfg).unwrap()
        + &format!(
            "[tools.argc]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{s}\"]\n[tools.argx]\nkind = \"codex\"\ncmd = [\"/bin/sh\", \"{s}\"]\n[accounts.codex]\nt = \"{h}\"\n",
            s = script.display(),
            h = codex_home.display()
        );
    std::fs::write(&cfg, text).unwrap();
    let args_of = |id: &str| -> Vec<String> {
        let f = sb.home.join(format!("args-{id}"));
        for _ in 0..50 {
            if let Ok(t) = std::fs::read_to_string(&f) {
                return t.lines().map(String::from).collect();
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("{id} 没起来");
    };
    let after = |args: &[String], flag: &str| -> Vec<String> { args.windows(2).filter(|w| w[0] == flag).map(|w| w[1].clone()).collect() };

    // Claude: the plugin directory via --plugin-dir, and two MCP servers (the plugin's own, and aca wrapping the capabilities) in one
    // --mcp-config
    let c = sb.aca(&["new", "argc", &sb.proj()]);
    let args = args_of(&c);
    assert!(after(&args, "--plugin-dir").contains(&dir.join("agent").canonicalize().unwrap().to_string_lossy().into_owned()), "{args:?}");
    let cfg_file = after(&args, "--mcp-config");
    assert_eq!(cfg_file.len(), 1, "{args:?}");
    let mcp: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_file[0]).unwrap()).unwrap();
    assert_eq!(mcp["mcpServers"]["aca-t-both"]["args"], serde_json::json!(["plugin", "mcp", "t.both"]));
    assert_eq!(mcp["mcpServers"]["aca"]["args"], serde_json::json!(["plugin", "tools"]));

    // Codex: the plugin directory becomes a copy it recognizes, enabled per session; the plugin MCP and the capability MCP each also
    // become a copy holding only .mcp.json,
    // instead of going through -c mcp_servers (that way Codex can't produce a title), and the session id is passed through from
    // Codex's environment
    let x = sb.aca(&["new", "argx:t", &sb.proj()]);
    let flags = after(&args_of(&x), "-c");
    assert!(!flags.iter().any(|f| f.starts_with("mcp_servers.")), "{flags:?}");
    for p in ["t-both", "mcp-aca-t-both", "mcp-aca"] {
        assert!(flags.contains(&format!("plugins.{p}@aca.enabled=true")), "{p} {flags:?}");
    }
    let link = codex_home.join("plugins/cache/aca");
    assert_eq!(std::fs::read_link(&link).unwrap(), sb.home.join("data/codex-plugins"));
    let mcp: Value =
        serde_json::from_str(&std::fs::read_to_string(sb.home.join("data/codex-plugins/mcp-aca-t-both/local/.mcp.json")).unwrap()).unwrap();
    let server = &mcp["mcpServers"]["aca-t-both"];
    assert_eq!(server["args"], serde_json::json!(["plugin", "mcp", "t.both"]));
    assert!(server["env_vars"].as_array().unwrap().iter().any(|v| v == "ACA_SESSION_ID"), "{server}");
    let copy = sb.home.join("data/codex-plugins/t-both/local");
    let skill = std::fs::read_to_string(copy.join("skills/greet/SKILL.md")).unwrap();
    assert!(skill.starts_with("---\nname: greet\ndescription: 打招呼\n---\n"), "{skill}");
    assert!(std::fs::read_to_string(copy.join(".codex-plugin/plugin.json")).unwrap().contains("\"t-both\""));

    // Plugin disabled: new starts get nothing extra
    sb.aca(&["plugin", "disable", "t.both"]);
    let bare = sb.aca(&["new", "argc", &sb.proj()]);
    let args = args_of(&bare);
    assert!(!args.iter().any(|a| a == "--mcp-config" || a == "--plugin-dir"), "{args:?}");
    sb.aca(&["plugin", "enable", "t.both"]);

    // The MCP server wrapping capabilities: handshake, list the tools, call one (the session is the one in the agent's environment)
    let mut child = sb
        .cmd()
        .args(["plugin", "tools"])
        .env("ACA_SESSION_ID", &c)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        for m in [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"t-both__hello","arguments":{"who":"me"}}}"#,
        ] {
            writeln!(stdin, "{m}").unwrap();
        }
    }
    let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    let replies: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(replies.len(), 3, "{out}");
    assert_eq!(replies[1]["result"]["tools"][0]["name"], "t-both__hello");
    assert_eq!(replies[1]["result"]["tools"][0]["inputSchema"]["required"], serde_json::json!(["who"]));
    let said = replies[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(said.trim(), format!(r#"hello {{"who":"me"}} from {c}"#));

    // The plugin's own MCP server: switch to the plugin directory, with the plugin's environment, and exec its command
    let o = sb.cmd().args(["plugin", "mcp", "t.both"]).env("ACA_SESSION_ID", &x).output().unwrap();
    let said = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert_eq!(said, format!("mcp of t.both for {x} in {}", dir.canonicalize().unwrap().display()));
}

/// One connection that speaks MCP with the gateway through the relay (for tests): stays open, one question, one answer
struct GwConn {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: std::sync::mpsc::Receiver<Value>,
}

impl GwConn {
    fn open(sb: &Sandbox, session: &str) -> GwConn {
        Self::connect(sb.cmd(), session)
    }

    fn open_v2(sb: &Sandbox, session: &str) -> GwConn {
        Self::connect(Self::v2_cmd(sb, session), session)
    }

    fn v2_cmd(sb: &Sandbox, session: &str) -> Command {
        let file = sb.home.join(format!("state/mounts/{session}.json"));
        let record: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        let run = if record["pending"].is_object() { &record["pending"] } else { &record["committed"] };
        let mut cmd = sb.cmd();
        cmd.env("ACA_BACKEND", run["backend_kind"].as_str().unwrap())
            .env("ACA_RUN_GEN", run["run_gen"].as_u64().unwrap().to_string())
            .env("ACA_INSTANCE_TOKEN", run["instance_token"].as_str().unwrap());
        cmd.env("ACA_SESSION_ID", session);
        cmd
    }

    fn connect(mut cmd: Command, session: &str) -> GwConn {
        Self::start(cmd.args(["plugin", "gateway", "connect"]).env("ACA_SESSION_ID", session))
    }

    fn start(cmd: &mut Command) -> GwConn {
        let mut child = cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(v);
                }
            }
        });
        let mut c = GwConn { child, stdin, rx };
        c.ask(1, "initialize", serde_json::json!({ "protocolVersion": "2025-11-25" }));
        c.say(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        c
    }

    fn say(&mut self, v: Value) {
        use std::io::Write;
        writeln!(self.stdin, "{v}").unwrap();
    }

    /// Ask one question and wait for the answer with the matching id (notifications in between are skipped)
    fn ask(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.say(serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let v = self.rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap_or_else(|_| panic!("{method} 没回答"));
            if v["id"] == serde_json::json!(id) {
                return v;
            }
        }
    }

    fn tools(&mut self) -> Vec<String> {
        let r = self.ask(2, "tools/list", serde_json::json!({}));
        r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }

    fn call(&mut self, id: u64, name: &str) -> String {
        let r = self.ask(id, "tools/call", serde_json::json!({ "name": name, "arguments": {} }));
        r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}")).trim().to_string()
    }

    fn close(mut self) {
        drop(self.stdin);
        let _ = self.child.wait();
    }
}

#[test]
fn a_sessionless_gateway_client_can_list_and_call_plugins_with_agent_filters() {
    let Some(sb) = Sandbox::new("gw-unbound") else { return };
    let aca = env!("CARGO_BIN_EXE_aca");
    sb.aca(&["plugin", "install", "aca.gateway"]);
    for (id, capability) in [
        ("t.cmd", "[[commands]]\nid = \"ping\"\ntitle = \"Ping\"\nexpose = [\"agent\"]\ncommand = [\"echo\", \"pong\"]".into()),
        ("t.mcp", format!("[agent.mcp]\ncommand = [\"{aca}\", \"plugin\", \"tools\"]")),
    ] {
        let dir = sb.home.join(id);
        write(&dir.join("aca-plugin.toml"), &format!("id = \"{id}\"\nname = \"{id}\"\nversion = \"0.1.0\"\n{capability}\n"));
        sb.aca(&["plugin", "link", &dir.to_string_lossy()]);
    }
    let decl = sb.home.join("config/plugins.toml");
    let mut text = std::fs::read_to_string(&decl).unwrap();
    for id in ["t.cmd", "t.mcp"] {
        let header = format!("[plugins.\"{id}\"]");
        assert!(text.contains(&header));
        text = text.replace(&header, &format!("{header}\nagents = [\"claude\"]"));
    }
    std::fs::write(decl, text).unwrap();

    let mut client = GwConn::open(&sb, "");
    let names = client.tools();
    let command = client.call(3, "t-cmd__ping");
    let mcp = client.call(4, "t-mcp__t-cmd__ping");
    client.close();
    sb.aca(&["plugin", "gateway", "stop"]);
    for name in ["t-cmd__ping", "t-mcp__t-cmd__ping"] {
        assert!(names.iter().any(|n| n == name), "{name} missing from {names:?}");
    }
    assert_eq!(command, "pong");
    assert_eq!(mcp, "pong");
}

#[test]
fn with_the_gateway_on_an_agent_mounts_one_server_and_a_shared_mcp_runs_once_for_everyone() {
    let Some(sb) = Sandbox::new("gw") else { return };
    let aca = env!("CARGO_BIN_EXE_aca");
    // The gateway plugin (from the repo), and two plugins: each has one capability exposed to agents, and both MCPs are aca's own
    // capability server (a real MCP server);
    // one shared, one per session
    let gwp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/gateway").canonicalize().unwrap();
    sb.aca(&["plugin", "link", &gwp.to_string_lossy()]);
    for (id, scope) in [("t.gw", "shared"), ("t.ses", "session")] {
        let dir = sb.home.join(id);
        write(
            &dir.join("aca-plugin.toml"),
            &format!(
                "id = \"{id}\"\nname = \"{id}\"\nversion = \"0.1.0\"\n[agent.mcp]\ncommand = [\"{aca}\", \"plugin\", \"tools\"]\nscope = \"{scope}\"\n\
                 [[commands]]\nid = \"who\"\ntitle = \"谁在调\"\nexpose = [\"agent\"]\ncommand = [\"sh\", \"-c\", \"echo \\\"$ACA_SESSION_ID\\\"\"]\n"
            ),
        );
        sb.aca(&["plugin", "link", &dir.to_string_lossy()]);
    }
    // The gateway started in the test exits by itself after a minute with nobody connected
    let decl = sb.home.join("config/plugins.toml");
    let text = std::fs::read_to_string(&decl)
        .unwrap()
        .replace("[plugins.\"aca.gateway\"]", "[plugins.\"aca.gateway\"]\nsettings = { idle_minutes = 1 }");
    std::fs::write(&decl, text).unwrap();
    // A fake agent started the Claude way that writes its arguments into a file
    write(
        &sb.home.join("args.sh"),
        &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}/args-'\"$ACA_SESSION_ID\"\nexec sleep 600\n", sb.home.display()),
    );
    let cfg = sb.home.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap()
        + &format!("[tools.argc]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("args.sh").display());
    std::fs::write(&cfg, text).unwrap();

    // The gateway is on: the agent gets only one aca, the relay to the gateway; the plugins' own MCPs are no longer attached
    // directly
    let a = sb.aca(&["new", "argc", &sb.proj()]);
    let b = sb.aca(&["new", "argc", &sb.proj()]);
    let args_file = sb.home.join(format!("args-{a}"));
    for _ in 0..50 {
        if args_file.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let args: Vec<String> = std::fs::read_to_string(&args_file).unwrap().lines().map(String::from).collect();
    let file = args.windows(2).find(|w| w[0] == "--mcp-config").map(|w| w[1].clone()).unwrap_or_else(|| panic!("{args:?}"));
    let mcp: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let servers: Vec<&String> = mcp["mcpServers"].as_object().unwrap().keys().collect();
    assert_eq!(servers, ["aca"]);
    assert_eq!(mcp["mcpServers"]["aca"]["args"], serde_json::json!(["plugin", "gateway", "connect"]));

    // Two sessions connected at once: the same tools; on a call, the plugin command gets the session that called it
    let mut ca = GwConn::open_v2(&sb, &a);
    let mut cb = GwConn::open_v2(&sb, &b);
    let names = ca.tools();
    for want in ["t-gw__who", "t-ses__who", "t-gw__t-gw__who", "t-ses__t-ses__who"] {
        assert!(names.iter().any(|n| n == want), "{want}:{names:?}");
    }
    assert_eq!(cb.tools().len(), names.len());
    assert_eq!(ca.call(10, "t-gw__who"), a);
    assert_eq!(cb.call(11, "t-gw__who"), b);
    // The shared plugin MCP: just one, both sessions' calls go through it, and it knows who from _meta
    assert_eq!(ca.call(12, "t-gw__t-gw__who"), a);
    assert_eq!(cb.call(13, "t-gw__t-gw__who"), b);
    // The per-session one: each has its own process, and the environment holds its own session
    assert_eq!(cb.call(14, "t-ses__t-ses__who"), b);
    let st = sb.aca(&["plugin", "gateway", "status"]);
    assert!(st.contains("2 个连接"), "{st}");
    assert_eq!(st.matches("服务 t-gw:ready").count(), 1, "{st}");
    assert!(st.contains(&format!("服务 t-ses(会话 {a}):ready")) && st.contains(&format!("服务 t-ses(会话 {b}):ready")), "{st}");
    assert!(st.contains("✓ t-gw t-gw__who"), "{st}");
    // Turn the per-session one off for a only: a no longer sees it, b is unchanged; turned on again, it's back
    assert!(sb.aca(&["plugin", "gateway", "off", "t-ses", "--session", &a]).contains("不再"));
    assert!(!ca.tools().iter().any(|n| n == "t-ses__t-ses__who"));
    assert!(cb.tools().iter().any(|n| n == "t-ses__t-ses__who"));
    sb.aca(&["plugin", "gateway", "on", "t-ses", "--session", &a]);
    assert!(ca.tools().iter().any(|n| n == "t-ses__t-ses__who"));
    // Anything not in [mcps.*] can't be taken in
    let o = sb.run(&["plugin", "gateway", "add", "nope"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("[mcps.nope]"));
    // One session disconnects: its per-session one is shut down, the shared one stays
    cb.close();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let st = sb.aca(&["plugin", "gateway", "status"]);
    assert!(st.contains("1 个连接") && !st.contains(&format!("会话 {b}):ready")) && st.contains("服务 t-gw:ready"), "{st}");
    ca.close();
    // Stop: no process left behind
    assert!(sb.aca(&["plugin", "gateway", "stop"]).contains("已停止"));
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(sb.aca(&["plugin", "gateway", "status"]).contains("未运行"));
}

#[test]
fn the_core_plugin_lets_an_agent_dispatch_a_worker_message_it_and_only_manage_its_own() {
    let Some(sb) = Sandbox::new("core") else { return };
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/core").canonicalize().unwrap();
    sb.aca(&["plugin", "link", &core.to_string_lossy()]);
    let lead = sb.aca(&["new", "fake", &sb.proj(), "-t", "主线"]);
    let mine = sb.aca(&["new", "fake", &sb.proj(), "--parent", "-"]);
    // The lead's agent calls aca.core's tools through the capability server (the session in its environment is the lead)
    let mut child = sb
        .cmd()
        .args(["plugin", "tools"])
        .env("ACA_SESSION_ID", &lead)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str(&line) {
                let _ = tx.send(v);
            }
        }
    });
    let mut ask = |id: u64, method: &str, params: Value| -> Value {
        use std::io::Write;
        writeln!(stdin, "{}", serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).unwrap();
        rx.recv_timeout(std::time::Duration::from_secs(90)).unwrap_or_else(|_| panic!("{method} 没回答"))
    };
    ask(1, "initialize", serde_json::json!({ "protocolVersion": "2025-11-25" }));
    let tools: Vec<String> = ask(2, "tools/list", serde_json::json!({}))["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(tools.len(), 7, "{tools:?}");
    assert!(!tools.iter().any(|t| t.ends_with("__read_ref") || t.ends_with("__find_sessions")));
    assert!(tools.contains(&"aca-core__dispatch".to_string()) && tools.contains(&"aca-core__interrupt".to_string()));
    let mut call = |id: u64, name: &str, args: Value| -> (bool, String) {
        let r = ask(id, "tools/call", serde_json::json!({ "name": name, "arguments": args }));
        (r["result"]["isError"].as_bool() == Some(true), r["result"]["content"][0]["text"].as_str().unwrap_or("").trim().to_string())
    };
    // Dispatch a worker: it goes under the lead, and the message got in too
    let (err, w) = call(3, "aca-core__dispatch", serde_json::json!({ "tool": "fake", "task": "看看登录页", "title": "读登录" }));
    assert!(!err, "{w}");
    let w = w.lines().last().unwrap().to_string();
    let (_, shown) = call(4, "aca-core__sessions", serde_json::json!({ "id": w }));
    let v: Value = serde_json::from_str(&shown).unwrap();
    assert_eq!((v["parent"].as_str(), v["title"].as_str()), (Some(lead.as_str()), Some("读登录")));
    // Pass a message: it went into its inbox
    let (err, said) = call(5, "aca-core__message", serde_json::json!({ "to": w, "text": "顺便看一下注册页" }));
    assert!(!err, "{said}");
    assert!(sb.aca(&["inbox", &w]).contains("顺便看一下注册页"));
    // Not one it sent out: can't interrupt it
    let (err, said) = call(6, "aca-core__interrupt", serde_json::json!({ "id": mine }));
    assert!(err, "{said}");
    // List sessions
    let (_, all) = call(7, "aca-core__sessions", serde_json::json!({}));
    assert!(all.contains(&lead) && all.contains(&w), "{all}");
    // Wake itself up in a while: the scheduled message goes into the lead's own inbox
    let (err, said) = call(8, "aca-core__wakeup", serde_json::json!({ "after": "10m", "text": "回来看看 CI" }));
    assert!(!err, "{said}");
    let inbox = sb.aca(&["inbox", &lead]);
    assert!(inbox.contains("[定时 ") && inbox.contains("回来看看 CI"), "{inbox}");
    drop(stdin);
    let _ = child.wait();
}

#[test]
fn standalone_refs_mcp_uses_scoped_cli_without_the_core_plugin() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("refs-stdio") else { return };
    let lead = sb.aca(&["new", "fake", &sb.proj(), "--hold", "-g", "public"]);
    let w = sb.aca(&["new", "fake", &sb.proj(), "-g", "work", "-t", "读登录"]);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../integrations/aca-refs");
    let server = |id: &str, lang: &str| {
        GwConn::start(
            sb.command("python3")
                .arg("-I")
                .arg(dir.join("server.py"))
                .env("ACA_BIN", env!("CARGO_BIN_EXE_aca"))
                .env("ACA_HOME", &sb.home)
                .env("ACA_TMUX_SOCKET", &sb.socket)
                .env("ACA_LANG", lang)
                .env("ACA_SESSION_ID", id),
        )
    };
    let mut client = server(&lead, "zh");
    assert_eq!(client.tools(), ["find_sessions", "read_ref"]);
    let list = client.ask(3, "tools/list", json!({}));
    assert!(list["result"]["tools"][0]["description"].as_str().unwrap().contains("关键词"));
    let mut call = |id: u64, name: &str, args: Value| {
        let r = client.ask(id, "tools/call", json!({"name": name, "arguments": args}));
        let result = &r["result"];
        (result["isError"].as_bool().unwrap(), result["content"][0]["text"].as_str().unwrap().trim().to_owned())
    };
    // Discovery only returns identifiers and basic metadata. Reading requires a separate, scoped call.
    sb.finish_turn(&w, &sb.pane(&w), "只给接手方", "测试已跑完");
    let (err, found) = call(9, "find_sessions", json!({"query": "读登录"}));
    assert!(!err, "{found}");
    let rows: Value = serde_json::from_str(&found).unwrap();
    assert_eq!(rows[0]["id"], w);
    assert_eq!(rows[0].as_object().unwrap().len(), 5);
    assert!(!found.contains("测试已跑完") && !found.contains("只给接手方"));
    let (err, reply) = call(10, "read_ref", json!({"id": w}));
    assert!(!err && reply.contains("测试已跑完") && reply.contains("仅有最后回复"), "{reply}");
    let (err, reply) = call(11, "read_ref", json!({"id": w, "last": true}));
    assert!(!err && reply == "测试已跑完", "{reply}");
    let (err, detail) = call(12, "read_ref", json!({"id": w, "first": 1, "files": true}));
    assert!(err && detail.contains("读取方式"), "{detail}");
    // A verified conversation can be read by turn without starting the session or exporting a file.
    let record = sb.home.join("user-home/.claude/projects/test/ref-conv.jsonl");
    let lines = [
        json!({"type":"user","sessionId":"ref-conv","cwd": sb.proj(),"message":{"content":"最初需求"}}),
        json!({"type":"assistant","message":{"content":"第一条回复"}}),
        json!({"type":"user","message":{"content":"继续修复"}}),
        json!({"type":"assistant","message":{"content":"登录页修好了"}}),
    ];
    write(&record, &lines.map(|line| line.to_string()).join("\n"));
    let start = json!({"hook_event_name":"SessionStart","session_id":"ref-conv","transcript_path":record});
    sb.hook(&w, &sb.pane(&w), &start.to_string());
    let (err, hit) = call(13, "read_ref", json!({"id": w, "search":"登录页"}));
    assert!(!err && hit.contains("第 2 轮") && !hit.contains("最初需求"), "{hit}");
    let (err, first) = call(14, "read_ref", json!({"id": w, "turns":"1..1"}));
    assert!(!err && first.contains("最初需求") && !first.contains("登录页修好了"), "{first}");
    let (err, hit) = call(15, "read_ref", json!({"id": w, "search":"--file"}));
    assert!(!err && hit.contains("没有匹配") && !sb.home.join("state/ui/handoff").exists(), "{hit}");
    assert!(call(16, "read_ref", json!({"id": w, "first": true})).0);
    assert!(call(17, "read_ref", json!({"id": w, "file": true})).0);
    assert!(call(18, "find_sessions", json!({"query": "--full"})).0);
    assert_eq!(call(19, "find_sessions", json!({"query":"读登录", "group":"public"})), (false, "[]".into()));
    sb.aca(&["group", "visibility", "work", "private"]);
    assert_eq!(call(20, "find_sessions", json!({"query":"读登录"})), (false, "[]".into()));
    assert!(call(21, "read_ref", json!({"id": w})).0);
    client.close();

    let mut unscoped = server("", "en");
    let request = json!({"name":"read_ref", "arguments":{"id":w}, "_meta":{"dev.aca/session":w}});
    let denied = unscoped.ask(2, "tools/call", request);
    assert_eq!(denied["result"]["isError"], true);
    assert!(denied["result"]["content"][0]["text"].as_str().unwrap().contains("Set the caller"));
    unscoped.close();

    // The optional launcher supplies language and caller identity without installing aca.core.
    sb.aca(&["plugin", "link", dir.to_str().unwrap()]);
    let mut linked = GwConn::start(sb.cmd().args(["plugin", "mcp", "aca.refs"]).env("ACA_SESSION_ID", &w).env("ACA_LANG", "en"));
    let list = linked.ask(2, "tools/list", json!({}));
    assert!(list["result"]["tools"][0]["description"].as_str().unwrap().starts_with("Find visible"));
    let r = linked.ask(3, "tools/call", json!({"name":"read_ref", "arguments":{"id":w,"first":1}}));
    assert_eq!(r["result"]["isError"], false, "{r}");
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("turns 1..1 of 2") && text.contains("最初需求"), "{text}");
    linked.close();
}

#[test]
fn first_party_plugins_install_by_name_bring_what_they_need_and_running_sessions_hear_they_need_a_restart() {
    let Some(sb) = Sandbox::new("bundled") else { return };
    sb.aca(&["new", "fake", &sb.proj(), "-t", "主线"]);
    // Started while there was no plugin: no restart needed
    assert!(!sb.aca(&["plugin", "ls"]).contains("主线"));
    // Built-in ones need no path; after installing it says what it brings
    let out = sb.aca(&["plugin", "install", "aca.delegate"]);
    assert!(out.contains("已安装 aca.delegate") && out.contains("提供给 agent:claude、codex 的插件目录"), "{out}");
    let copy = sb.home.join("data/first-party/delegate");
    assert!(copy.join("aca-plugin.toml").exists() && copy.join("claude/commands/delegate.md").exists());
    let decl = std::fs::read_to_string(sb.home.join("config/plugins.toml")).unwrap();
    assert!(decl.contains("[plugins.\"aca.delegate\"]") && !decl.contains("source"), "{decl}");
    // It brings something to Claude: the open 「主线」 (the lead) didn't have it at start, so it needs a restart
    let ls = sb.aca(&["plugin", "ls"]);
    assert!(ls.contains("aca.delegate") && ls.contains("aca 自带") && ls.contains("「主线」") && ls.contains("重启"), "{ls}");
    // A plugin that declares requires: the first-party plugins it needs are installed along with it
    let mine = sb.home.join("needs-core");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::write(mine.join("aca-plugin.toml"), "id = \"my.needs\"\nname = \"N\"\nversion = \"1\"\nrequires = [\"aca.core\"]\n").unwrap();
    let out = sb.aca(&["plugin", "install", &mine.to_string_lossy()]);
    assert!(out.contains("aca.core") && sb.aca(&["plugin", "ls"]).contains("aca.core"), "{out}");
    // With only a table header in plugins.toml, sync installs built-in ones too
    let mut decl = std::fs::read_to_string(sb.home.join("config/plugins.toml")).unwrap();
    decl.push_str("\n[plugins.\"aca.remote\"]\n");
    std::fs::write(sb.home.join("config/plugins.toml"), decl).unwrap();
    assert!(sb.aca(&["plugin", "sync"]).contains("已安装 aca.remote"));
    // A view: the command line prints its output
    assert!(sb.aca(&["plugin", "view", "aca.remote.tasks"]).contains("暂无远端任务"));
    assert!(sb.aca(&["plugin", "actions"]).contains("aca.remote.tasks  视图  远端任务"));
    // Remove: the copy aca wrote out is deleted too
    sb.aca(&["plugin", "remove", "aca.remote"]);
    assert!(!sb.home.join("data/first-party/remote").exists());
    // Installing a built-in one again: rewritten in place and registered again, no "already there" error
    let o = sb.run(&["plugin", "install", "aca.delegate"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

/// An aca whose program file changed after it started (a newer one was installed while the interface, a session's
/// `aca plugin tools` or `aca pty` kept running) leaves a built-in plugin's copy on disk alone instead of putting its own,
/// older one back; one that wasn't replaced rewrites a copy that differs, as before
#[test]
fn an_aca_replaced_while_it_runs_leaves_the_built_in_plugins_copy_alone() {
    let Some(sb) = Sandbox::new("bundled-replaced") else { return };
    sb.aca(&["plugin", "install", "aca.bark"]);
    let script = sb.home.join("data/first-party/bark/push.sh");
    let shipped = std::fs::read_to_string(&script).unwrap();
    let newer = format!("{shipped}# as a newer aca wrote it\n");
    for replaced in [true, false] {
        let exe = sb.home.join(if replaced { "replaced" } else { "current" }).join("aca");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_aca"), &exe).unwrap();
        if replaced {
            // Its file changes after the process below starts: as if a newer aca were installed over it then
            let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
            std::fs::File::options().write(true).open(&exe).unwrap().set_modified(later).unwrap();
        }
        write(&script, &newer);
        let mut c = Command::new(&exe);
        scrub(&mut c).env("ACA_HOME", &sb.home).env("ACA_TMUX_SOCKET", &sb.socket);
        let o = c.args(["plugin", "run", "aca.bark.test"]).output().unwrap();
        assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("aca.bark: no url set"), "{o:?}");
        let now = std::fs::read_to_string(&script).unwrap();
        if replaced {
            assert_eq!(now, newer, "the replaced aca put its own copy back");
        } else {
            assert_eq!(now, shipped, "the current aca didn't rewrite a copy that differs");
        }
    }
}

#[test]
fn mcps_scattered_in_accounts_are_listed_and_taken_into_the_gateway_without_touching_the_accounts() {
    let Some(sb) = Sandbox::new("import") else { return };
    let gwp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/gateway").canonicalize().unwrap();
    sb.aca(&["plugin", "link", &gwp.to_string_lossy()]);
    // A fake home directory: the default Claude, the registered claude:sub and the default Codex each have a few MCPs
    let home = sb.home.join("h");
    let gh = r#"{ "command": "npx", "args": ["-y", "gh"], "env": { "TOKEN": "s3cret" } }"#;
    write(
        &home.join(".claude.json"),
        &format!(r#"{{ "mcpServers": {{ "github": {gh}, "web": {{ "type": "http", "url": "https://x" }} }} }}"#),
    );
    write(&home.join("sub/.claude.json"), &format!(r#"{{ "mcpServers": {{ "github": {gh} }} }}"#));
    write(&home.join(".codex/config.toml"), "[mcp_servers.fs]\ncommand = \"fs-mcp\"\n");
    let cfg = sb.home.join("config/config.toml");
    let text =
        std::fs::read_to_string(&cfg).unwrap() + &format!("[accounts.claude]\nsub = {{ home = \"{}\" }}\n", home.join("sub").display());
    std::fs::write(&cfg, text).unwrap();
    let run = |args: &[&str]| {
        let o = sb.cmd().env("HOME", &home).args(args).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).to_string()
    };
    let before = std::fs::read_to_string(home.join(".claude.json")).unwrap();
    // List only: same name with the same definition merged into one, HTTP ones marked; key values aren't printed
    let out = run(&["plugin", "gateway", "import"]);
    assert!(out.contains("github  [claude claude:sub]  npx -y gh  env TOKEN") && !out.contains("s3cret"), "{out}");
    assert!(
        out.contains("web  [claude]") && out.contains("HTTP") && out.contains("fs  [codex]  fs-mcp") && out.contains("--apply"),
        "{out}"
    );
    assert!(!std::fs::read_to_string(&cfg).unwrap().contains("[mcps."));
    // Take them in: written into aca's config.toml and the gateway's servers; the ones in accounts stay as they are
    let out = run(&["plugin", "gateway", "import", "--apply"]);
    assert!(out.contains("已导入 gateway:fs github") && out.contains("账号中的配置仍保留"), "{out}");
    let conf = std::fs::read_to_string(&cfg).unwrap();
    assert!(
        conf.contains("[mcps.github]") && conf.contains("TOKEN = \"s3cret\"") && conf.contains("[mcps.fs]") && !conf.contains("[mcps.web]"),
        "{conf}"
    );
    assert!(std::fs::read_to_string(sb.home.join("config/plugins.toml")).unwrap().contains("servers = [\"fs\", \"github\"]"));
    assert_eq!(std::fs::read_to_string(home.join(".claude.json")).unwrap(), before);
    // Once more: what's already there isn't written again
    run(&["plugin", "gateway", "import", "--apply"]);
    assert_eq!(std::fs::read_to_string(&cfg).unwrap().matches("[mcps.github]").count(), 1);
    // drop moves it out of the gateway
    assert!(run(&["plugin", "gateway", "drop", "fs"]).contains("不再通过 gateway"));
    assert!(std::fs::read_to_string(sb.home.join("config/plugins.toml")).unwrap().contains("servers = [\"github\"]"));
}

/// A list view: aca plugin view prints one row per line, --json as is; the capability its key runs can be run from the view even
/// when it isn't exposed to the menu
#[test]
fn a_list_view_prints_as_rows_and_its_keys_commands_run_though_not_in_the_menu() {
    let Some(sb) = Sandbox::new("listview") else { return };
    sb.aca(&["plugin", "install", "aca.remote"]);
    let text = sb.aca(&["plugin", "view", "aca.remote.tasks"]);
    assert!(text.contains("尚未配置 server") && text.contains("暂无远端任务"), "{text}");
    let raw: Value = serde_json::from_str(&sb.aca(&["plugin", "view", "--json", "aca.remote.tasks"])).unwrap();
    assert_eq!(raw["rows"], serde_json::json!([]));
    // collect is exposed only to cli, not in the menu; the key r runs it
    let actions = sb.aca(&["plugin", "actions"]);
    assert!(actions.contains("aca.remote.tasks"), "{actions}");
    // --json: one capability per line (the global --json is taken out before dispatching to plugin, and still understood)
    let ids: Vec<String> = sb
        .aca(&["plugin", "actions", "--json"])
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, ["aca.remote.run", "aca.remote.new", "aca.remote.list", "aca.remote.rm", "aca.remote.collect", "aca.remote.check"]);
    assert!(sb.aca(&["plugin", "run", "aca.remote.collect"]).contains("已获取,没有新结果"));
    // aca mounts and aca remote moved into plugins: point the way
    let o = sb.run(&["mounts", "nope"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("已移到插件 aca.tailnet"));
    let o = sb.run(&["remote", "run", "gpu1", "--", "make"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("已移到插件 aca.remote"));
}

/// aca.remote lives entirely in its plugin (remote.sh, sh + jq + curl + ssh): run it through with a fake server (curl) and a
/// fake remote (ssh running locally) —
/// sent out, the remote finishes and calls back, fetched when the time comes, the result put in the inbox of the session that
/// sent it, the timer turned on and off again; lost, the session gone, registered outside a session,
/// the server unreachable, removed
#[test]
fn the_remote_plugin_sends_a_task_off_and_its_result_lands_in_the_sessions_inbox() {
    let Some(sb) = Sandbox::new("remote") else { return };
    if Command::new("jq").arg("--version").output().is_err() {
        eprintln!("没有 jq,跳过");
        return;
    }
    let fake = sb.home.join("fake");
    let bin = fake.join("bin");
    for (name, body) in [("curl", include_str!("fake_remote/curl")), ("ssh", include_str!("fake_remote/ssh"))] {
        write(&bin.join(name), body);
        Command::new("chmod").arg("+x").arg(bin.join(name)).status().unwrap();
    }
    // PATH: the fakes first (the real curl and ssh are in /usr/bin); jq and tmux brought in separately
    let tools = fake.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    for prog in ["jq", "tmux"] {
        let at = String::from_utf8_lossy(&Command::new("sh").args(["-c", &format!("command -v {prog}")]).output().unwrap().stdout)
            .trim()
            .to_string();
        std::os::unix::fs::symlink(&at, tools.join(prog)).unwrap();
    }
    let path = format!("{}:{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display(), tools.display());
    let run = |args: &[&str]| {
        let o = sb.cmd().env("PATH", &path).env("FAKE", &fake).args(args).output().unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };
    let ok = |args: &[&str]| {
        let (good, out) = run(args);
        assert!(good, "aca {args:?}:{out}");
        out
    };
    let proj = sb.proj();
    let new_session = |title: &str| sb.json(&["new", "fake", &proj, "-t", title, "--hold", "--json"])["id"].as_str().unwrap().to_string();
    let lead = new_session("lead");
    let inbox = |id: &str| std::fs::read_to_string(sb.home.join(format!("state/inbox/{id}.jsonl"))).unwrap_or_default();
    let hub = fake.join("hub");
    let tasks = sb.home.join("state/plugins/aca.remote/tasks");
    let task = |id: &str| -> Value { serde_json::from_str(&std::fs::read_to_string(tasks.join(format!("{id}.json"))).unwrap()).unwrap() };
    let timer = || -> Value {
        let out = ok(&["plugin", "timer", "--json"]);
        out.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|r| r["id"] == "aca.remote.collect").unwrap()
    };
    let set_hub = |id: &str, f: &dyn Fn(&mut Value)| {
        let file = hub.join(format!("{id}.json"));
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        f(&mut v);
        std::fs::write(&file, v.to_string()).unwrap();
    };
    sb.aca(&["plugin", "install", "aca.remote"]);

    // No server set up yet: say where to set it up
    let (good, out) = run(&["plugin", "run", "aca.remote.run", "--session", &lead, "host=gpu1", "command=true"]);
    assert!(!good && out.contains("尚未配置 server") && out.contains("aca plugin setting aca.remote url"), "{out}");
    sb.aca(&["plugin", "setting", "aca.remote", "url", "https://hook.test/"]);
    sb.aca(&["plugin", "setting", "aca.remote", "token", "right-token-0123456789"]);
    // The token is listed masked; the plugins.toml recording it is readable only by its owner
    assert!(!sb.aca(&["plugin", "setting", "aca.remote"]).contains("right-token"));
    let decl = std::fs::metadata(sb.home.join("config/plugins.toml")).unwrap();
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&decl.permissions()) & 0o777, 0o600);
    write(&fake.join("token"), "wrong-token-0123456789");
    let (good, out) = run(&["plugin", "run", "aca.remote.check"]);
    assert!(!good && out.contains("口令不正确"), "{out}");
    write(&fake.join("token"), "right-token-0123456789");
    let out = ok(&["plugin", "run", "aca.remote.check"]);
    assert!(out.contains("已连接,口令正确 · jobhook 0.1.0"), "{out}");

    // The machine can't be reached: say why, undo the registration just made (nothing left on the server or locally), the timer
    // isn't on
    let (good, out) = run(&["plugin", "run", "aca.remote.run", "--session", &lead, "host=nohost", "command=true"]);
    assert!(!good && out.contains("无法在 nohost 上启动:ssh: Could not resolve hostname nohost"), "{out}");
    assert_eq!(std::fs::read_dir(&hub).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(&tasks).map(|d| d.count()).unwrap_or(0), 0);
    assert_eq!(timer()["on"], false);

    // Send it out: it starts in the background on the remote and returns at once; the timer is on
    let out = ok(&[
        "plugin",
        "run",
        "aca.remote.run",
        "--session",
        &lead,
        "host=gpu1",
        "command=echo 第一行; echo 最后一行; exit 3",
        "note=训练",
        "within=6h",
    ]);
    assert!(out.contains("已在 gpu1 后台跑起来") && out.contains("日志:gpu1:~/.aca-hooks/") && !out.contains("不在 aca 的会话中"), "{out}");
    let id =
        std::fs::read_dir(&tasks).unwrap().flatten().find_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(String::from)).unwrap();
    assert_eq!(id.len(), 32);
    let t = task(&id);
    assert_eq!((t["session"].as_str(), t["title"].as_str(), t["within"].as_i64()), (Some(lead.as_str()), Some("lead"), Some(21600)), "{t}");
    let tm = timer();
    assert_eq!((tm["on"].as_bool(), tm["scheduled"].as_bool()), (Some(true), Some(true)), "{tm}");
    assert!(ok(&["plugin", "run", "aca.remote.list"]).contains("gpu1 上的「训练」  等待中 · 已等"));
    // The remote finishes and calls back to the server (the fake remote runs in the background locally; wait for it)
    let rec = hub.join(format!("{id}.json"));
    assert!(sb.until(|| std::fs::read_to_string(&rec).is_ok_and(|t| t.contains("\"done\""))), "没回调");
    assert!(std::fs::read_to_string(fake.join(format!("remote/.aca-hooks/{id}.log"))).unwrap().contains("第一行"));

    // Fetch when the time comes: the result goes into lead's inbox (the sender is you), and is taken off the server; all settled,
    // so the timer turns off after this run
    assert_eq!(ok(&["plugin", "timer", "tick", "aca.remote.collect"]), "");
    let got = inbox(&lead);
    assert!(got.contains("[aca 远端任务] gpu1 上的「训练」结束了:失败了,退出码 3") && got.contains("最后一行"), "{got}");
    assert!(got.contains("\"from\":\"you\""), "{got}");
    assert!(!rec.exists());
    assert_eq!(task(&id)["state"], "sent");
    let tm = timer();
    assert_eq!((tm["on"].as_bool(), tm["scheduled"].as_bool(), tm["rc"].as_i64()), (Some(false), Some(false), Some(0)), "{tm}");
    assert!(ok(&["plugin", "log", "aca.remote"]).contains("gpu1 上的「训练」:已发送到会话"));
    // The list: ✕ exit code, ⏎ copies the command for viewing the log
    let v: Value = serde_json::from_str(&ok(&["plugin", "view", "--json", "aca.remote.tasks"])).unwrap();
    let row = &v["rows"][0];
    assert_eq!((row["mark"].as_str(), row["tone"].as_str()), (Some("✕"), Some("bad")), "{v}");
    assert!(row["right"].as_str().unwrap().starts_with("退出码 3 · ") && row["right"].as_str().unwrap().ends_with("已发送到会话"), "{v}");
    assert_eq!(row["fields"]["log_cmd"], format!("ssh gpu1 tail -n 50 ~/.aca-hooks/{id}.log"));
    assert!(row["detail"][0].as_str().unwrap().contains("会话「lead」"), "{v}");

    // Registered only (wiring up the callback yourself): going lost tells the session once; a callback arriving later is still sent
    let other = new_session("other");
    let out = ok(&["plugin", "run", "aca.remote.new", "--session", &other, "note=手动"]);
    let lost = out.lines().next().unwrap().strip_prefix("id ").unwrap().to_string();
    assert!(out.contains(&format!("'https://hook.test/h/{lost}?rc='$?")), "{out}");
    assert_eq!(timer()["on"], true);
    set_hub(&lost, &|v| v["state"] = "lost".into());
    assert!(ok(&["plugin", "run", "aca.remote.collect"]).contains("「手动」:失联"));
    assert!(inbox(&other).contains("「手动」过了 1d 还没有回调"));
    ok(&["plugin", "run", "aca.remote.collect"]);
    assert_eq!(inbox(&other).matches("还没有回调").count(), 1);
    assert!(ok(&["plugin", "run", "aca.remote.list"]).contains("失联 · 超过 1d 未回调"));
    set_hub(&lost, &|v| {
        v["state"] = "done".into();
        v["rc"] = 0.into();
        v["tail"] = "ok".into();
    });
    ok(&["plugin", "run", "aca.remote.collect"]);
    assert!(inbox(&other).contains("「手动」结束了:退出码 0"));

    // The session gone, registered outside a session: the result stays in the list, saying why
    let gone = new_session("gone");
    let id_gone = ok(&["plugin", "run", "aca.remote.new", "--session", &gone, "note=没人收"]).lines().next().unwrap()[3..].to_string();
    sb.aca(&["rm", &gone]);
    let out = ok(&["plugin", "run", "aca.remote.new", "note=外面"]);
    assert!(out.contains("不在 aca 的会话中"), "{out}");
    let id_out = out.lines().next().unwrap()[3..].to_string();
    for id in [&id_gone, &id_out] {
        set_hub(id, &|v| {
            v["state"] = "done".into();
            v["rc"] = 1.into();
        });
    }
    let out = ok(&["plugin", "run", "aca.remote.collect"]);
    assert!(out.contains("「没人收」:已结束,未送达(会话已不存在)") && out.contains("「外面」:已结束,未送达(登记时不在会话中)"), "{out}");
    assert_eq!(task(&id_gone)["state"], "kept");
    assert_eq!(timer()["on"], false);

    // The server unreachable: nothing fetched this time, not a failure; removing one that's waiting: deleted on the server too
    let waiting = ok(&["plugin", "run", "aca.remote.new", "--session", &lead, "note=等着"]).lines().next().unwrap()[3..].to_string();
    write(&fake.join("down"), "");
    let out = ok(&["plugin", "run", "aca.remote.collect"]);
    assert!(out.contains("本次未获取到:无法连接 server:(7) Failed to connect"), "{out}");
    let (good, out) = run(&["plugin", "run", "aca.remote.rm", &format!("id={}", &waiting[..6])]);
    assert!(!good && out.contains("无法连接 server"), "{out}");
    std::fs::remove_file(fake.join("down")).unwrap();
    // Another fetch is in progress: don't fetch this time; a lock held for very long is treated as unclaimed
    write(&tasks.join(".lock"), &format!("{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()));
    assert!(ok(&["plugin", "run", "aca.remote.collect"]).contains("另一次获取正在进行"));
    write(&tasks.join(".lock"), "1000");
    assert!(!ok(&["plugin", "run", "aca.remote.collect"]).contains("另一次获取正在进行"));
    assert!(ok(&["plugin", "run", "aca.remote.rm", &format!("id={}", &waiting[..6])]).contains("已撤销 「等着」"));
    assert!(!hub.join(format!("{waiting}.json")).exists() && !tasks.join(format!("{waiting}.json")).exists());
    let (good, out) = run(&["plugin", "run", "aca.remote.rm", "id=zz"]);
    assert!(!good && out.contains("没有以 zz 开头的 id"), "{out}");
    assert_eq!(timer()["on"], false);
}

#[test]
fn timer_plist_upgrades_from_a_login_shell_and_survives_a_locale_free_tick() {
    let Some(sb) = Sandbox::new("timer-locale") else { return };
    let dir = sb.home.join("timed");
    write(
        &dir.join("aca-plugin.toml"),
        "id='t.locale'\nname='locale'\nversion='1'\n[[commands]]\nid='probe'\ncommand=['true']\n[[timers]]\nrun='probe'\nevery='1m'\n",
    );
    let q = "t.locale.probe";
    let cmd = |args: &[&str], vars: &[(&str, &str)]| {
        let mut c = sb.cmd();
        c.env_remove("LANG").env_remove("LC_ALL").env_remove("LC_CTYPE");
        let o = c.envs(vars.iter().copied()).args(args).output().unwrap();
        assert!(o.status.success(), "{args:?}: {o:?}");
    };
    let path = sb.home.join("state/timers/com.aca.timer.t-locale.probe.plist");
    let read = || std::fs::read_to_string(&path).unwrap();
    cmd(&["plugin", "link", dir.to_str().unwrap()], &[]);
    let old = read();
    assert!(!old.contains("<key>LANG</key>"));
    let all = [("LANG", "en_US.UTF-8"), ("LC_CTYPE", "UTF-8"), ("LC_ALL", "C")];
    cmd(&["plugin", "timer", "tick", q], &all);
    assert_eq!(read(), old);
    for args in [vec!["plugin", "timer", "on", q], vec!["plugin", "sync"]] {
        write(&path, &old);
        cmd(&args, &[]);
        assert_eq!(read(), old);
        cmd(&args, &[("LC_CTYPE", "UTF-8"), ("ACA_PLUGIN_TIMER", q)]);
        assert_eq!(read(), old);
        cmd(&args, &[("LC_CTYPE", "UTF-8")]);
        let partial = read();
        assert!(partial.contains("<key>LC_CTYPE</key>\n        <string>UTF-8</string>"));
        assert!(!partial.contains("<key>LANG</key>") && !partial.contains("<key>LC_ALL</key>"));
        cmd(&args, &all);
        let upgraded = read();
        for (k, v) in all {
            assert!(upgraded.contains(&format!("<key>{k}</key>\n        <string>{v}</string>")), "{upgraded}");
        }
        let modified = path.metadata().unwrap().modified().unwrap();
        cmd(&["plugin", "timer", "tick", q], &[]);
        cmd(&args, &[]);
        cmd(&args, &all);
        assert_eq!(read(), upgraded);
        assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
    }

    let state = sb.home.join("state/timers/t.locale.probe.json");
    let record = || serde_json::from_str::<Value>(&std::fs::read_to_string(&state).unwrap()).unwrap();
    let mut changed = record();
    changed["installed"] = 120.into();
    write(&state, &changed.to_string());
    write(&path, &old);
    cmd(&["plugin", "sync"], &all);
    assert_eq!(record(), changed);
    assert_eq!(read(), old);
    cmd(&["plugin", "timer", "on", q], &all);
    assert_eq!(record()["installed"], 60);
    assert!(read().contains("<key>LC_CTYPE</key>"));
}

/// Timers: the [[timers]] in the manifest; when the time comes, launchd runs aca plugin timer tick (the test doesn't touch
/// launchd: the plists are written in state/timers, and ticks are made here).
/// Ones without manual follow the plugin's on/off; manual ones are turned on and off by the plugin itself, and one turned off
/// during its own run is removed only after the run; a changed manifest or a deleted plugin gets cleaned up to match
#[test]
fn timers_run_when_due_follow_their_plugin_and_a_manual_one_switches_itself_off_after_its_run() {
    let Some(sb) = Sandbox::new("timers") else { return };
    let dir = sb.home.join("work/timed");
    let manifest = |every: &str, poll: bool| {
        let mut m = format!(
            "id = \"t.timed\"\nname = \"Timed\"\nversion = \"1\"\n\
             [[commands]]\nid = \"tick\"\nexpose = [\"cli\"]\ncommand = [\"sh\", \"tick.sh\"]\n\
             [[commands]]\nid = \"poll\"\nexpose = [\"cli\"]\ncommand = [\"sh\", \"poll.sh\"]\n\
             [[timers]]\nrun = \"tick\"\nevery = \"{every}\"\n"
        );
        if poll {
            m.push_str("[[timers]]\nrun = \"poll\"\nevery = \"1m\"\nmanual = true\n");
        }
        write(&dir.join("aca-plugin.toml"), &m);
    };
    manifest("10m", true);
    write(
        &dir.join("tick.sh"),
        "echo ran >> \"$ACA_PLUGIN_STATE_DIR/ticks\"\necho \"tick out\"\n[ -e \"$ACA_PLUGIN_STATE_DIR/fail\" ] && exit 3\nexit 0\n",
    );
    // Turns itself off after one run (like when all remote tasks are settled)
    write(&dir.join("poll.sh"), "echo polled >> \"$ACA_PLUGIN_STATE_DIR/polls\"\n\"$ACA_BIN\" plugin timer off \"$ACA_PLUGIN_ID.poll\"\n");
    let d = dir.to_str().unwrap();
    let out = sb.aca(&["plugin", "link", d]);
    assert!(!out.contains("提醒"), "{out}");
    let timers = sb.home.join("state/timers");
    let plist = |run: &str| timers.join(format!("com.aca.timer.t-timed.{run}.plist"));
    let count = |f: &str| std::fs::read_to_string(sb.home.join("state/plugins/t.timed").join(f)).unwrap_or_default().lines().count();
    let rows = || -> Vec<Value> { sb.aca(&["plugin", "timer", "--json"]).lines().map(|l| serde_json::from_str(l).unwrap()).collect() };

    // Linked: the one following the plugin is on (the plist runs this aca's tick), the manual one is off
    let ls = sb.aca(&["plugin", "timer"]);
    assert!(ls.contains("● t.timed.tick  每 10m · 已开启") && ls.contains("○ t.timed.poll  每 1m · 由插件自行开关 · 已关闭"), "{ls}");
    let p = std::fs::read_to_string(plist("tick")).unwrap();
    assert!(p.contains("<string>tick</string>\n        <string>t.timed.tick</string>") && p.contains("<integer>600</integer>"), "{p}");
    assert!(p.contains(env!("CARGO_BIN_EXE_aca")), "{p}");
    assert!(!plist("poll").exists());
    // The time comes: it runs once, the output goes to the plugin's log, the exit code is recorded
    let o = sb.run(&["plugin", "timer", "tick", "t.timed.tick"]);
    assert!(o.status.success() && o.stdout.is_empty(), "{o:?}");
    assert_eq!(count("ticks"), 1);
    let log = sb.aca(&["plugin", "log", "t.timed"]);
    assert!(log.contains(" timer tick\ntick out"), "{log}");
    // Just ran: crossing a whole second, or a slightly busy machine, makes it 1s or 2s ago
    let ls = sb.aca(&["plugin", "timer"]);
    assert!(["上次 0s 前 ✓", "上次 1s 前 ✓", "上次 2s 前 ✓"].iter().any(|s| ls.contains(s)), "{ls}");
    write(&sb.home.join("state/plugins/t.timed/fail"), "");
    sb.aca(&["plugin", "timer", "tick", "t.timed.tick"]);
    assert_eq!(rows()[0]["rc"], 3);
    assert!(sb.aca(&["plugin", "log", "t.timed"]).contains("(退出码 3)"));
    assert!(sb.aca(&["plugin", "timer"]).contains("✕ 退出码 3"));
    // One that follows the plugin can't be turned off
    let o = sb.run(&["plugin", "timer", "off", "t.timed.tick"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("随插件开关"), "{o:?}");

    // The manual one: on only when the plugin says so; during its own run it turns itself off and is removed after the run (the
    // plist gone, recorded as off), with how the last run went still recorded
    assert!(sb.aca(&["plugin", "timer", "on", "t.timed.poll"]).contains("已开启 t.timed.poll:每 1m 运行一次"));
    assert!(plist("poll").exists());
    sb.aca(&["plugin", "timer", "tick", "t.timed.poll"]);
    assert_eq!(count("polls"), 1);
    assert!(!plist("poll").exists());
    let r = rows().into_iter().find(|r| r["id"] == "t.timed.poll").unwrap();
    assert_eq!((r["on"].as_bool(), r["scheduled"].as_bool(), r["rc"].as_i64()), (Some(false), Some(false), Some(0)), "{r}");
    // An off one whose time comes (not fully removed on the launchd side yet): doesn't run
    sb.aca(&["plugin", "timer", "tick", "t.timed.poll"]);
    assert_eq!(count("polls"), 1);
    // run: run once now and print the output, even when off
    std::fs::remove_file(sb.home.join("state/plugins/t.timed/fail")).unwrap();
    assert!(sb.aca(&["plugin", "timer", "run", "t.timed.tick"]).contains("tick out"));
    assert_eq!(count("ticks"), 3);

    // Plugin disabled: all removed, and nothing runs when the time comes; enabled again, back as before
    sb.aca(&["plugin", "disable", "t.timed"]);
    assert!(!plist("tick").exists());
    assert!(sb.aca(&["plugin", "timer"]).contains("○ t.timed.tick  每 10m · 插件已关闭"));
    sb.aca(&["plugin", "timer", "tick", "t.timed.tick"]);
    assert_eq!(count("ticks"), 3);
    sb.aca(&["plugin", "enable", "t.timed"]);
    assert!(plist("tick").exists() && !plist("poll").exists());
    // Manifest changed: every changed, so reinstalled; a deleted timer is cleaned up
    manifest("20m", false);
    sb.aca(&["plugin", "link", d]);
    assert!(std::fs::read_to_string(plist("tick")).unwrap().contains("<integer>1200</integer>"));
    assert!(!timers.join("t.timed.poll.json").exists());
    assert_eq!(rows().len(), 1);
    // Plugin deleted: its timers are all gone
    sb.aca(&["plugin", "unlink", "t.timed"]);
    assert!(!plist("tick").exists() && !timers.join("t.timed.tick.json").exists());
    assert!(sb.aca(&["plugin", "timer"]).contains("没有插件设置定时任务"));
    // One already gone whose time comes: removes itself, runs nothing
    assert!(sb.run(&["plugin", "timer", "tick", "t.timed.tick"]).status.success());
    assert_eq!(count("ticks"), 3);
}

/// aca.tailnet lives entirely in its plugin (tailnet.sh, sh + jq): run listing, removing, mounting and publishing with a fake
/// tailscale / netstat / tpub.
/// aca only runs it and makes it speak the UI's language (ACA_LANG): ACA_LANG isn't set here, and config.toml says Chinese
#[test]
fn the_tailnet_plugin_does_mounts_on_its_own_through_the_plugin_interface() {
    let Some(sb) = Sandbox::new("tailnet") else { return };
    if Command::new("jq").arg("--version").output().is_err() {
        eprintln!("没有 jq,跳过");
        return;
    }
    let fake = sb.home.join("fake");
    let (bin, pubbin) = (fake.join("bin"), fake.join("pubbin"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&pubbin).unwrap();
    std::fs::create_dir_all(sb.home.join("pub/docs")).unwrap();
    for (dir, name, body) in [
        (&bin, "tailscale", include_str!("fake_tailnet/tailscale")),
        (&bin, "netstat", include_str!("fake_tailnet/netstat")),
        (&pubbin, "tpub", include_str!("fake_tailnet/tpub")),
    ] {
        write(&dir.join(name), body);
        Command::new("chmod").arg("+x").arg(dir.join(name)).status().unwrap();
    }
    let docs = sb.home.join("pub/docs").canonicalize().unwrap();
    let serve = format!(
        r#"{{
      "TCP": {{"443": {{"HTTPS": true}}, "8443": {{"HTTPS": true}}, "8080": {{"HTTP": true}}, "2222": {{"TCPForward": "127.0.0.1:22"}}}},
      "Web": {{
        "mac.tail.ts.net:443": {{"Handlers": {{"/": {{"Proxy": "http://127.0.0.1:8420"}}}}}},
        "mac.tail.ts.net:8443": {{"Handlers": {{"/docs": {{"Path": "{}"}}, "/": {{"Proxy": "http://localhost:3000"}}}}}},
        "mac.tail.ts.net:8080": {{"Handlers": {{"/hi": {{"Text": "hello"}}}}}}
      }},
      "AllowFunnel": {{"mac.tail.ts.net:8443": true}},
      "Foreground": {{"abc": {{"TCP": {{"9000": {{"HTTPS": true}}}}, "Web": {{"mac.tail.ts.net:9000": {{"Handlers": {{"/": {{"Proxy": "http://127.0.0.1:9000"}}}}}}}}}}}}
    }}"#,
        docs.display()
    );
    // 3000 listens only on ::1, 22 on all addresses, 9000 only on the opening tailscale itself leaves, and nobody listens on 8420
    // (a connection doesn't count)
    let netstat = "Active Internet connections (including servers)
Proto Recv-Q Send-Q  Local Address          Foreign Address        (state)
tcp4       0      0  127.0.0.1.8420         127.0.0.1.51234        ESTABLISHED
tcp6       0      0  ::1.3000               *.*                    LISTEN
tcp4       0      0  *.22                   *.*                    LISTEN
tcp6       0      0  *.22                   *.*                    LISTEN
tcp46      0      0  *.5173                 *.*                    LISTEN
tcp4       0      0  100.64.0.1.9000        *.*                    LISTEN
tcp6       0      0  fd7a:115c:a1e0::.9000  *.*                    LISTEN
";
    let reset = || {
        for f in ["log", "down", "off_ignored", "off_wipes", "pub_stuck"] {
            let _ = std::fs::remove_file(fake.join(f));
        }
        write(&fake.join("serve.json"), &serve);
        write(&fake.join("netstat.txt"), netstat);
        write(&fake.join("status.json"), r#"{"BackendState": "Running", "Self": {"DNSName": "mac.tail.ts.net."}}"#);
        write(&fake.join("tpub"), "off");
    };
    let cfg = sb.home.join("config/config.toml");
    write(&cfg, &format!("{}\n[ui]\nlang = \"zh\"\n", std::fs::read_to_string(&cfg).unwrap()));
    // PATH holds only the fakes and system directories: not one of the real tailscale and tpub on the machine (in ~/.local/bin,
    // /opt/homebrew/bin) can be found,
    // so testing remove and publish can't touch real mounts. jq is brought in from a directory of its own
    let tools = fake.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let jq = String::from_utf8_lossy(&Command::new("sh").args(["-c", "command -v jq"]).output().unwrap().stdout).trim().to_string();
    std::os::unix::fs::symlink(&jq, tools.join("jq")).unwrap();
    let path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display());
    let run = |with_tpub: bool, args: &[&str]| {
        let p = if with_tpub { format!("{}:{}:{path}", bin.display(), pubbin.display()) } else { format!("{}:{path}", bin.display()) };
        let o = sb.cmd().env_remove("ACA_LANG").env("PATH", p).env("FAKE", &fake).args(args).output().unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };
    let did = || std::fs::read_to_string(fake.join("log")).unwrap_or_default();
    sb.aca(&["plugin", "install", "aca.tailnet"]);
    // As if aca had just been upgraded: what was written out is still the old one (calling the gone aca mounts). Before running it,
    // it's replaced with the new one
    write(&sb.home.join("data/first-party/tailnet/tailnet.sh"), "#!/bin/sh\nexec \"$ACA_BIN\" mounts --json\n");
    reset();

    // The list view: one row per line, whether the target is alive, public / foreground marked; the publish switch on top
    let (ok, out) = run(true, &["plugin", "view", "--json", "aca.tailnet.mounts"]);
    assert!(ok, "{out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["head"], "mac.tail.ts.net\n发布 已关闭 · 2 项");
    assert_eq!(v["fields"]["publish_to"], "on");
    let row = |id: &str| v["rows"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap_or_else(|| panic!("没有 {id}:{v}")).clone();
    let r = row("https:443/");
    assert_eq!((r["mark"].as_str(), r["tone"].as_str(), r["right"].as_str()), (Some("✕"), Some("bad"), Some("未监听")));
    assert_eq!(r["text"], ":443 /         → 127.0.0.1:8420");
    assert_eq!((r["fields"]["url"].as_str(), r["fields"]["drop"].as_str()), (Some("https://mac.tail.ts.net/"), Some("https:443/")));
    assert_eq!(row("https:8443/")["right"], "监听中 · 公网");
    assert_eq!(row("https:8443/docs")["right"], "文件存在 · 公网");
    assert_eq!(row("tcp:2222")["right"], "监听中");
    let fg = row("fg:https:9000/");
    assert!(fg["fields"].get("drop").is_none() && fg["right"] == "未监听 · 前台", "{fg}");
    // The one for people / agents to read
    let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.list"]);
    assert!(ok && out.starts_with("mac.tail.ts.net\n✕ https://mac.tail.ts.net/ "), "{out}");
    assert!(out.contains("● https://mac.tail.ts.net:8443/docs  → ") && out.contains("文件存在 · 公网"), "{out}");

    // Remove: passes the port and path; one open to the internet is removed with funnel; afterwards it writes how to add it back
    let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.drop", "target=https:8443/docs"]);
    assert!(
        ok && out.contains("已撤销 https://mac.tail.ts.net:8443/docs")
            && out.contains("如需加回:tailscale funnel --bg --https=8443 --set-path=/docs"),
        "{out}"
    );
    run(false, &["plugin", "run", "aca.tailnet.drop", "target=https://mac.tail.ts.net/"]);
    run(false, &["plugin", "run", "aca.tailnet.drop", "target=tcp:2222"]);
    assert_eq!(did(), "funnel --https=8443 --set-path=/docs off\nserve --https=443 --set-path=/ off\nserve --tcp=2222 off\n");
    // One that isn't there, a foreground one: no command is typed
    let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.drop", "target=https:443/"]);
    assert!(!ok && out.contains("没有挂载 https:443/"), "{out}");
    let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.drop", "target=fg:https:9000/"]);
    assert!(!ok && out.contains("前台挂载无法撤销"), "{out}");
    assert_eq!(did().lines().count(), 3);
    // tailscale says it removed one but didn't; removing one took others with it: both reported as they are, with how to add back
    // the ones taken along
    reset();
    write(&fake.join("off_ignored"), "");
    let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.drop", "target=https:443/"]);
    assert!(!ok && out.contains("仍在挂载中") && out.contains("tailscale serve --https=443 --set-path=/ off"), "{out}");
    reset();
    write(&fake.join("off_wipes"), "");
    let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.drop", "target=https:443/"]);
    assert!(!ok && out.contains("也一起消失了") && out.contains("tailscale serve --bg --tcp=2222 tcp://127.0.0.1:22"), "{out}");
    assert!(out.contains("http://mac.tail.ts.net:8080/hi") && !out.contains("9000"), "{out}");

    // Mount: the same port number on the tailnet; a target not listening gets a mention; a port number already taken is left alone
    reset();
    let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.add", "port=3000"]);
    assert!(ok && out.trim() == "已挂载 https://mac.tail.ts.net:3000/", "{out}");
    let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.add", "port=5174"]);
    assert!(ok && out.contains("本机 5174 当前未监听"), "{out}");
    for taken in ["443", "2222", "9000"] {
        let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.add", &format!("port={taken}")]);
        assert!(!ok && out.contains("已有其他挂载"), "{taken}: {out}");
    }
    assert_eq!(did(), "serve --bg --https=3000 http://localhost:3000\nserve --bg --https=5174 http://localhost:5174\n");
    // tailscale not running: the list still comes out, saying why; can't mount
    reset();
    write(&fake.join("down"), "");
    let (ok, out) = run(false, &["plugin", "view", "--json", "aca.tailnet.mounts"]);
    assert!(ok && out.contains("is Tailscale running"), "{out}");
    let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.add", "port=3000"]);
    assert!(!ok && out.contains("is Tailscale running"), "{out}");

    // Publish: what tpub says is passed on as is; saying on while actually not on doesn't count
    reset();
    write(&fake.join("tpub"), "busy");
    let (ok, out) = run(true, &["plugin", "run", "aca.tailnet.publish", "to=on"]);
    assert!(!ok && out.contains("无法开启:tailnet 的 :8443 上挂着别的东西"), "{out}");
    write(&fake.join("tpub"), "off");
    write(&fake.join("pub_stuck"), "");
    let (ok, out) = run(true, &["plugin", "run", "aca.tailnet.publish", "to=on"]);
    assert!(!ok && out.contains("已请求 tpub 开启,但当前状态为:已关闭 · 2 项"), "{out}");
    let _ = std::fs::remove_file(fake.join("pub_stuck"));
    let (ok, out) = run(true, &["plugin", "run", "aca.tailnet.publish", "to=on"]);
    assert!(ok && out.contains("发布已打开"), "{out}");
    let (_, out) = run(true, &["plugin", "view", "--json", "aca.tailnet.mounts"]);
    assert!(out.contains("发布 已开启 · 2 项") && out.contains(r#""publish_to":"off""#), "{out}");
    let (ok, out) = run(false, &["plugin", "run", "aca.tailnet.publish", "to=on"]);
    assert!(!ok && out.contains("未安装 tpub"), "{out}");
    // tpub not installed: no publish line, p can't be pressed
    let (_, out) = run(false, &["plugin", "view", "--json", "aca.tailnet.mounts"]);
    assert!(!out.contains("发布") && !out.contains("publish_to"), "{out}");
}

/// Writing a plugin from scratch: right after new it can be linked and run; check works without linking; emit runs an event hook
/// in the foreground and prints its output
#[test]
fn a_new_plugin_links_and_runs_check_names_problems_and_emit_runs_hooks_in_the_foreground() {
    let Some(sb) = Sandbox::new("plugdev") else { return };
    let dir = sb.home.join("work/hello");
    let d = dir.to_str().unwrap();
    let out = sb.aca(&["plugin", "new", d]);
    assert!(out.contains("(me.hello)") && out.contains("aca plugin run me.hello.hello"), "{out}");
    assert!(sb.aca(&["plugin", "check", d]).contains("✓ 未发现问题"));
    // A directory that already has things in it is left alone
    assert!(!sb.run(&["plugin", "new", d]).status.success());
    sb.aca(&["plugin", "link", d]);
    assert!(sb.aca(&["plugin", "run", "me.hello.hello"]).contains("你好!会话 (没有)"));
    // The hook is still commented out: nobody subscribes
    assert!(sb.aca(&["plugin", "emit", "turn.done"]).contains("没有已开启的插件订阅 turn.done"));
    let m = dir.join("aca-plugin.toml");
    let text = std::fs::read_to_string(&m).unwrap();
    write(&m, &text.replace("# [[events]]\n# on = \"turn.done\"\n# command = [\"sh\", \"hello.sh\"]", "[[events]]\non = \"turn.done\"\ncommand = [\"sh\", \"-c\", \"echo $ACA_PLUGIN_EVENT $ACA_PLUGIN_EVENT_JSON\"]\n\n[[events]]\non = \"turn.failed\"\nif = { kind = \"transient\" }\ncommand = [\"sh\", \"-c\", \"echo again; exit 3\"]"));
    sb.aca(&["plugin", "link", d]);
    // The event's fields go into that line by type; --plugin runs only that one
    let out = sb.aca(&["plugin", "emit", "turn.done", "secs=12", "last=好了", "--plugin", "me.hello"]);
    assert!(out.contains("--- me.hello · sh -c echo") && out.contains("退出码 0"), "{out}");
    assert!(out.contains(r#""event":"turn.done""#) && out.contains(r#""secs":12"#) && out.contains(r#""last":"好了""#), "{out}");
    // One whose if doesn't match doesn't run; when one matches and exits nonzero, emit's exit code isn't 0 either
    assert!(sb.aca(&["plugin", "emit", "turn.failed", "kind=account"]).contains("没有已开启的插件订阅"));
    let o = sb.run(&["plugin", "emit", "turn.failed", "kind=transient"]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(!o.status.success() && out.contains("退出码 3") && out.contains("again"), "{out}");
    assert!(!sb.run(&["plugin", "emit", "turn.nope"]).status.success());
    // check: a missing script, a missing program it needs, each named; with problems the exit code is 1
    let bad = sb.home.join("work/bad");
    std::fs::create_dir_all(&bad).unwrap();
    write(
        &bad.join("aca-plugin.toml"),
        "id = \"x.bad\"\nname = \"Bad\"\nversion = \"1\"\nneeds = [\"surely-missing-prog-aca\"]\n[[commands]]\nid = \"a\"\ncommand = [\"sh\", \"gone.sh\"]\n",
    );
    let o = sb.run(&["plugin", "check", bad.to_str().unwrap()]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        !o.status.success() && out.contains("✕ 命令 a:插件目录中没有 gone.sh") && out.contains("⚠ 需要 surely-missing-prog-aca"),
        "{out}"
    );
    // Linking also warns about missing programs; aca plugin ls says so too
    let out = sb.aca(&["plugin", "link", bad.to_str().unwrap()]);
    assert!(out.contains("需要 surely-missing-prog-aca"), "{out}");
    assert!(sb.aca(&["plugin", "ls"]).contains("⚠ x.bad:需要 surely-missing-prog-aca"));
}

/// The contract of the plugin interface (api 1): each way of calling hands the command exactly these environment variables, all
/// documented; a list view reads only stdout;
/// unknown fields in the manifest get a warning, one for a newer interface than aca's can't be linked, one whose name clashes on
/// the agent side can't be linked
#[test]
fn the_plugin_contract_gives_each_kind_of_call_its_documented_variables_and_guards_the_manifest() {
    let Some(sb) = Sandbox::new("contract") else { return };
    let dir = sb.home.join("work/contract");
    write(
        &dir.join("aca-plugin.toml"),
        r#"id = "t.contract"
name = "Contract"
version = "1"
api = 1
[settings.max-lines]
default = 3
[[commands]]
id = "env"
title = "交给它的环境"
args = { word = "string?" }
expose = ["menu", "cli", "agent"]
command = ["sh", "env.sh"]
[[views]]
id = "envview"
title = "环境"
command = ["sh", "env.sh"]
[[views]]
id = "rows"
title = "列表"
rows = true
command = ["sh", "rows.sh"]
[[events]]
on = "turn.done"
command = ["sh", "env.sh"]
[[timers]]
run = "env"
every = "5m"
manual = true
"#,
    );
    // What comes in from outside (ACA_HOME and ACA_TMUX_SOCKET the test gives aca) doesn't count: plugin processes inherit aca's
    // environment anyway
    write(
        &dir.join("env.sh"),
        "env | sed -n 's/^\\(ACA_[A-Z0-9_]*\\)=.*/\\1/p' | grep -v -e '^ACA_HOME$' -e '^ACA_TMUX_SOCKET$' | sort -u | tr '\\n' ' '\necho\necho \"parent=$ACA_SESSION_PARENT\"\necho \"by=$ACA_INVOKED_BY timer=$ACA_PLUGIN_TIMER\"\n",
    );
    write(
        &dir.join("rows.sh"),
        "echo 'a note on stderr' >&2\necho '{\"head\": \"h\", \"rows\": [{\"id\": \"a\", \"text\": \"第一条\"}]}'\n",
    );
    let d = dir.to_str().unwrap();
    let out = sb.aca(&["plugin", "link", d]);
    assert!(!out.contains("提醒"), "{out}");
    let proj = sb.proj();
    let lead = sb.json(&["new", "fake", &proj, "-t", "lead", "--hold", "--json"])["id"].as_str().unwrap().to_string();
    let o = sb.as_session(&lead, &["new", "fake", &proj, "-t", "worker", "--hold", "--json"], "");
    let worker = serde_json::from_slice::<Value>(&o.stdout).unwrap()["id"].as_str().unwrap().to_string();

    let always = [
        "ACA_BIN",
        "ACA_ENV",
        "ACA_INVOKED_BY",
        "ACA_LANG",
        "ACA_PLUGIN_CONFIG_DIR",
        "ACA_PLUGIN_CONTEXT_JSON",
        "ACA_PLUGIN_ID",
        "ACA_PLUGIN_ROOT",
        "ACA_PLUGIN_SETTINGS_JSON",
        "ACA_PLUGIN_STATE_DIR",
        "ACA_PLUGIN_TIMER",
        "ACA_SESSION_DIR",
        "ACA_SESSION_ID",
        "ACA_SESSION_PANE",
        "ACA_SESSION_PARENT",
        "ACA_SETTING_MAX_LINES",
    ];
    let want = |more: &[&str]| {
        let mut v: Vec<String> = always.iter().chain(more).map(|s| s.to_string()).collect();
        v.sort();
        v
    };
    let names = |out: &str| -> Vec<String> {
        let line = out.lines().find(|l| l.contains("ACA_BIN")).unwrap_or_else(|| panic!("{out}"));
        line.split_whitespace().map(String::from).collect()
    };
    let command = ["ACA_ARG_WORD", "ACA_PLUGIN_ACTION_ID", "ACA_PLUGIN_ARGS_JSON", "ACA_PLUGIN_ENTRYPOINT_ID"];
    // A capability run from the command line: aimed at the worker, and the one that sent it out is in ACA_SESSION_PARENT
    let out = sb.aca(&["plugin", "run", "t.contract.env", "--session", &worker, "word=hi"]);
    assert_eq!(names(&out), want(&command), "{out}");
    assert!(out.contains(&format!("parent={lead}")), "{out}");
    // A view
    let out = sb.aca(&["plugin", "view", "t.contract.envview"]);
    assert_eq!(names(&out), want(&["ACA_PLUGIN_ENTRYPOINT_ID"]), "{out}");
    // An event hook
    let out = sb.aca(&["plugin", "emit", "turn.done", "--plugin", "t.contract", "--session", &worker]);
    assert_eq!(names(&out), want(&["ACA_PLUGIN_EVENT", "ACA_PLUGIN_EVENT_JSON"]), "{out}");
    assert!(out.contains(&format!("parent={lead}")), "{out}");
    assert!(out.contains("by=event timer=\n") || out.ends_with("by=event timer="), "{out}");
    // A timer: the same environment as running this capability from the command line, no session, and ACA_PLUGIN_TIMER says which
    // timer
    let out = sb.aca(&["plugin", "timer", "run", "t.contract.env"]);
    assert_eq!(names(&out), want(&command[1..]), "{out}");
    assert!(out.contains("parent=\n") && out.contains("by=timer timer=t.contract.env"), "{out}");
    // A tool called by an agent (MCP)
    let mut child = sb
        .cmd()
        .args(["plugin", "tools"])
        .env("ACA_SESSION_ID", &worker)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        for m in [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"t-contract__env","arguments":{}}}"#,
        ] {
            writeln!(stdin, "{m}").unwrap();
        }
    }
    let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    let reply: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{out}"));
    assert_eq!(names(text), want(&command[1..]), "{text}");
    assert!(text.contains(&format!("parent={lead}")), "{text}");
    // Every one seen above is in the docs (the English plugins.md, the Chinese plugins.zh-CN.md) under the environment handed to
    // commands
    for file in ["plugins.md", "plugins.zh-CN.md"] {
        let docs = std::fs::read_to_string(format!("{}/../../docs/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        for n in want(&["ACA_PLUGIN_EVENT", "ACA_PLUGIN_EVENT_JSON", "ACA_INPUT_FILE"])
            .iter()
            .chain(command.iter().map(|s| s.to_string()).collect::<Vec<_>>().iter())
        {
            let n = n.strip_prefix("ACA_ARG_").map(|_| "ACA_ARG_<").or(n.strip_prefix("ACA_SETTING_").map(|_| "ACA_SETTING_<")).unwrap_or(n);
            assert!(docs.contains(&format!("`{n}")), "docs/{file} 没写 {n}");
        }
    }

    // A list view runs reading only stdout: stderr goes into the plugin's log, not mixed into the JSON
    let out = sb.aca(&["plugin", "view", "t.contract.rows"]);
    assert!(out.contains("第一条") && !out.contains("a note"), "{out}");
    let raw = sb.json(&["plugin", "view", "t.contract.rows", "--json"]);
    assert_eq!(raw["rows"][0]["id"], "a");
    assert!(sb.aca(&["plugin", "log", "t.contract"]).contains("a note on stderr"));

    // Unknown fields in the manifest: linking still links, with a warning naming them (a needs written after [[keys]] belongs to
    // that key)
    let typo = sb.home.join("work/typo");
    write(
        &typo.join("aca-plugin.toml"),
        "id = \"t.typo\"\nname = \"Typo\"\nversion = \"1\"\ndescripton = \"x\"\n[[commands]]\nid = \"go\"\ncommand = [\"true\"]\n[[keys]]\nkey = \"g\"\nrun = \"go\"\nneeds = [\"sh\"]\n",
    );
    let out = sb.aca(&["plugin", "link", typo.to_str().unwrap()]);
    assert!(out.contains("无法识别的 descripton") && out.contains("无法识别的 keys[1].needs"), "{out}");
    assert!(sb.aca(&["plugin", "check", typo.to_str().unwrap()]).contains("⚠ 清单中有无法识别的 keys[1].needs"));
    // Written for a newer interface version: can't be linked, says to upgrade aca first
    let newer = sb.home.join("work/newer");
    write(&newer.join("aca-plugin.toml"), "id = \"t.newer\"\nname = \"Newer\"\nversion = \"1\"\napi = 2\n");
    let o = sb.run(&["plugin", "link", newer.to_str().unwrap()]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("先升级 aca"), "{o:?}");
    // An id that, turned into its agent-side name, clashes with one already linked (t-contract and t.contract are both t-contract):
    // can't be linked
    let twin = sb.home.join("work/twin");
    write(&twin.join("aca-plugin.toml"), "id = \"t-contract\"\nname = \"Twin\"\nversion = \"1\"\n");
    let o = sb.run(&["plugin", "link", twin.to_str().unwrap()]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("同名"), "{o:?}");
}

/// A window you opened in some session's tmux: show / output / plugin run without an id are aimed at that session.
/// It only fills in an id that wasn't given: not for an agent itself (ACA_SESSION_ID in its environment), and new sessions don't
/// go under it because of this
#[test]
fn a_window_you_opened_in_a_sessions_tmux_needs_no_session_id() {
    let Some(sb) = Sandbox::new("here") else { return };
    let proj = sb.proj();
    let id = sb.json(&["new", "fake", &proj, "-t", "here", "--json"])["id"].as_str().unwrap().to_string();
    let other = sb.json(&["new", "fake", &proj, "-t", "other", "--json"])["id"].as_str().unwrap().to_string();
    let tmux = sb.json(&["show", &id, "--json"])["tmux"].as_str().unwrap().to_string();
    let mine = sb.tmux(&["new-window", "-d", "-P", "-F", "#{pane_id}", "-t", &format!("{tmux}:")]);
    assert!(mine.starts_with('%'), "{mine}");
    let typed = |pane: &str, agent: Option<&str>, args: &[&str]| {
        let mut c = sb.cmd();
        c.args(args).env("TMUX", "/tmp/aca-e2e-fake,1,0").env("TMUX_PANE", pane);
        if let Some(a) = agent {
            c.env("ACA_SESSION_ID", a);
        }
        c.output().unwrap()
    };
    let o = typed(&mine, None, &["show", "--json"]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(serde_json::from_slice::<Value>(&o.stdout).unwrap()["id"], id.as_str());
    assert!(typed(&mine, None, &["output"]).status.success());
    // Plugin commands are aimed at it too
    let dir = sb.home.join("work/here");
    write(
        &dir.join("aca-plugin.toml"),
        "id = \"t.here\"\nname = \"Here\"\nversion = \"1\"\n[[commands]]\nid = \"who\"\ncommand = [\"sh\", \"-c\", \"echo session=$ACA_SESSION_ID\"]\n",
    );
    sb.aca(&["plugin", "link", dir.to_str().unwrap()]);
    let o = typed(&mine, None, &["plugin", "run", "t.here.who"]);
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), format!("session={id}"));
    // A new session doesn't go under this session ("who am I" still looks only at ACA_SESSION_ID)
    let o = typed(&mine, None, &["new", "fake", &proj, "-t", "child", "--hold", "--json"]);
    assert_eq!(serde_json::from_slice::<Value>(&o.stdout).unwrap()["parent"], "", "{o:?}");
    // Called by an agent itself (ACA_SESSION_ID in its environment): not filled in, no id given means none given
    assert!(!typed(&mine, Some(&other), &["show"]).status.success());
    // Not one of aca's tmux sessions: nothing to fill in
    let plain = sb.tmux(&["new-session", "-d", "-s", "plain", "-P", "-F", "#{pane_id}"]);
    assert!(!typed(&plain, None, &["show"]).status.success());
}

/// Claude's name follows the session (`aca hook-name`): a named one hands it over at start, and says nothing more when it's
/// already called that;
/// renamed in aca, it follows; once /rename was used in Claude, it's left alone; other events and non-aca sessions write not a
/// single character
#[test]
fn claude_gets_the_session_name_as_its_own() {
    let Some(sb) = Sandbox::new("name") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "修登录"]);
    let ask = |session: &str, ev: &str, has: &str| -> String {
        use std::io::Write;
        let mut child = sb
            .cmd()
            .arg("hook-name")
            .env("ACA_SESSION_ID", session)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let payload = format!("{{\"hook_event_name\":\"{ev}\",\"session_id\":\"c1\",\"session_title\":\"{has}\"}}");
        child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
        let o = child.wait_with_output().unwrap();
        assert!(o.status.success());
        String::from_utf8(o.stdout).unwrap()
    };
    let given = |out: &str, ev: &str| -> String {
        let v: Value = serde_json::from_str(out).unwrap_or_else(|e| panic!("{e}: {out:?}"));
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], ev);
        v["hookSpecificOutput"]["sessionTitle"].as_str().unwrap().to_string()
    };
    assert_eq!(given(&ask(&id, "SessionStart", ""), "SessionStart"), "修登录");
    assert_eq!(ask(&id, "UserPromptSubmit", "修登录"), "");
    sb.aca(&["rename", &id, "修登录 2"]);
    assert_eq!(given(&ask(&id, "UserPromptSubmit", "修登录"), "UserPromptSubmit"), "修登录 2");
    assert_eq!(ask(&id, "UserPromptSubmit", "我在 Claude 里起的"), "");
    assert_eq!(ask(&id, "Stop", ""), "");
    assert_eq!(ask("", "UserPromptSubmit", ""), "");
}

/// The tmux status bar segment: how many need you and how many are finished and unread (no names), not counting the one you're
/// looking at, gone once seen; read-only, changes nothing else
#[test]
fn the_tmux_status_segment_counts_what_waits_for_you() {
    let Some(sb) = Sandbox::new("bar") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "修登录"]);
    let pane = sb.pane(&id);
    let hook = |ev: &str, more: &str| sb.hook(&id, &pane, &format!("{{\"hook_event_name\":\"{ev}\",\"session_id\":\"c1\"{more}}}"));
    assert_eq!(sb.aca(&["tmux-status"]), "");
    hook("UserPromptSubmit", ",\"prompt\":\"看看\"");
    assert_eq!(sb.aca(&["tmux-status"]), "");
    hook("PermissionRequest", ",\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"ls\"}");
    assert_eq!(sb.aca(&["tmux-status"]), "#[fg=red reverse bold] ◆ 1 #[default]");
    // Looking at it right now: doesn't count
    assert_eq!(sb.aca(&["tmux-status", &id]), "");
    hook("Stop", ",\"last_assistant_message\":\"好了\",\"background_tasks\":[]");
    assert_eq!(sb.aca(&["tmux-status"]), "#[fg=brightblack]◐ 1#[default]");
    let events = sb.event_names().len();
    sb.aca(&["seen", &id]);
    assert_eq!(sb.aca(&["tmux-status"]), "");
    // Asking several times adds no events
    assert_eq!(sb.event_names().len(), events);
}

/// A plugin's event hook failed to run: `aca plugin ls` and the status bar segment both mark it (which plugin, which hook); once
/// a later turn runs fine, it's no longer mentioned.
/// A disabled plugin isn't mentioned, and is again once enabled; linking again (the manifest may have changed, so the hook
/// numbers may not match) clears the record
#[test]
fn a_failing_hook_is_flagged_until_it_runs_fine_again() {
    let Some(sb) = Sandbox::new("health") else { return };
    let dir = sb.home.join("flaky");
    write(
        &dir.join("aca-plugin.toml"),
        "id = \"test.flaky\"\nname = \"Flaky\"\nversion = \"0.1.0\"\n[[events]]\non = \"turn.done\"\ncommand = [\"sh\", \"flaky.sh\"]\n",
    );
    // Exits 3 when the state directory has a file named fail
    write(&dir.join("flaky.sh"), "[ -e \"$ACA_PLUGIN_STATE_DIR/fail\" ] && exit 3\nexit 0\n");
    sb.aca(&["plugin", "link", &dir.to_string_lossy()]);
    let fail = sb.home.join("state/plugins/test.flaky/fail");
    write(&fail, "");
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "写文档"]);
    let pane = sb.pane(&id);
    let rec = sb.home.join("state/plugin-health/test.flaky/hook-0");
    // One turn: say something, answer; hooks aren't waited for, so wait until it records its exit code
    let turn = |want: &str| {
        sb.hook(&id, &pane, "{\"hook_event_name\":\"UserPromptSubmit\",\"session_id\":\"c1\",\"prompt\":\"再来\"}");
        sb.hook(&id, &pane, "{\"hook_event_name\":\"Stop\",\"session_id\":\"c1\",\"last_assistant_message\":\"好\"}");
        assert!(
            sb.until(|| std::fs::read_to_string(&rec).is_ok_and(|t| t.trim() == want)),
            "钩子没跑完:{:?} {}",
            std::fs::read_to_string(&rec),
            sb.aca(&["plugin", "log", "test.flaky"])
        );
    };
    // The session you're looking at isn't counted among those that need you: only the plugin half of the segment remains
    let bar = || sb.aca(&["tmux-status", &id]);
    turn("3");
    let ls = sb.aca(&["plugin", "ls"]);
    assert!(ls.contains("⚠ test.flaky:钩子 turn.done 退出码 3"), "{ls}");
    assert_eq!(bar(), "⚠ test.flaky");

    std::fs::remove_file(&fail).unwrap();
    turn("0");
    assert!(!sb.aca(&["plugin", "ls"]).contains("⚠ test.flaky"));
    assert_eq!(bar(), "");

    write(&fail, "");
    turn("3");
    sb.aca(&["plugin", "disable", "test.flaky"]);
    assert_eq!(bar(), "");
    sb.aca(&["plugin", "enable", "test.flaky"]);
    assert_eq!(bar(), "⚠ test.flaky");
    sb.aca(&["plugin", "link", &dir.to_string_lossy()]);
    assert_eq!(bar(), "");
}

/// aca tmux install / uninstall: aca's part is written in aca's own directory, your tmux.conf gains just two lines (before TPM),
/// and a running tmux uses it right away;
/// installing twice doesn't duplicate; after uninstalling, tmux.conf is back to the original character for character, and aca's
/// keys and status bar segment are taken out of the running tmux too
#[test]
fn aca_tmux_install_adds_two_lines_and_uninstall_puts_everything_back() {
    let Some(sb) = Sandbox::new("tmuxconf") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "x"]);
    let right = || sb.tmux(&["show-options", "-gv", "status-right"]);
    let ours_bound = || {
        let keys = sb.tmux(&["list-keys", "-T", "prefix"]) + &sb.tmux(&["list-keys", "-T", "root"]);
        keys.lines().filter(|l| l.contains("#{socket_path}") && l.contains(" ui --client")).count()
    };
    let before = right();
    // With ACA_HOME set, "your tmux.conf" is $ACA_HOME/tmux.conf
    let conf = sb.home.join("tmux.conf");
    let original = "set -g status-right \"MINE\"\nbind a run-shell 'tmux display-popup \"aca ui --client #{client_name}\"'\n\n# ====\n# TPM\n# ====\nrun '~/.tmux/plugins/tpm/tpm'\n";
    write(&conf, original);
    assert!(sb.aca(&["tmux"]).contains("未安装"));
    let out = sb.aca(&["tmux", "install"]);
    assert!(out.contains("第 5 行添加") && out.contains("运行中的 tmux 已生效") && out.contains("第 2 行是你自己添加的"), "{out}");
    let text = std::fs::read_to_string(&conf).unwrap();
    let ours = sb.home.join("config/tmux.conf");
    assert!(text.contains("\n# aca:") && text.contains(&format!("source-file -q {}\n\n# ====\n# TPM", ours.display())), "{text}");
    assert!(std::fs::read_to_string(&ours).unwrap().contains("tmux-status #{@aca_id}"));
    assert_eq!(ours_bound(), 2);
    assert_eq!(right().matches("tmux-status").count(), 1, "{}", right());
    // Installing again: that part is rewritten, tmux.conf gains no extra line, and the status bar segment isn't attached twice
    assert!(sb.aca(&["tmux", "install"]).contains("中已有 source 它的行"));
    assert_eq!(std::fs::read_to_string(&conf).unwrap(), text);
    assert_eq!(right().matches("tmux-status").count(), 1);
    assert!(sb.aca(&["tmux"]).contains("已安装"));
    // A session that set its own status-right (the ones agent-deck made): the global one is still what's looked at, not attached
    // again
    sb.tmux(&["set-option", "-t", &sb.pane(&id), "status-right", "这个会话自己的"]);
    assert!(!sb.aca(&["tmux", "install"]).contains("已去重"));
    assert_eq!(right().matches("tmux-status").count(), 1, "{}", right());
    // Duplicates attached earlier: folded into one when installing, with your own parts unchanged
    let file = std::fs::read_to_string(&ours).unwrap();
    let seg = file.lines().find_map(|l| l.trim().strip_prefix("set -ag status-right \"")?.strip_suffix('"')).unwrap();
    let one = right();
    sb.tmux(&["set-option", "-ag", "status-right", &seg.repeat(3 - one.matches(seg).count())]);
    let out = sb.aca(&["tmux", "install"]);
    assert!(out.contains("原先重复了 3 次,已去重"), "{out}\n{}", right());
    assert_eq!(right().matches(seg).count(), 1, "{}", right());
    assert_eq!(right().replace(seg, ""), one.replace(seg, ""));
    // Uninstall: back to the original
    let out = sb.aca(&["tmux", "uninstall"]);
    assert!(out.contains("配置的两行") && out.contains("已同时移除"), "{out}");
    assert_eq!(std::fs::read_to_string(&conf).unwrap(), original);
    assert!(!ours.exists());
    assert_eq!(ours_bound(), 0);
    assert_eq!(right(), before);
    assert!(sb.aca(&["tmux", "uninstall"]).contains("中没有 source aca 配置的行"));
}

/// aca upgraded without running install.sh (brew and the like): as soon as the UI opens, aca's tmux settings are rewritten for
/// this build, and a running tmux uses them too.
/// Left alone when that part was written by another aca (built in a worktree, installed some other way)
#[test]
fn opening_the_interface_brings_aca_s_tmux_settings_up_to_this_version() {
    let Some(sb) = Sandbox::new("tmuxfresh") else { return };
    sb.aca(&["new", "fake", &sb.proj(), "-t", "x"]);
    sb.aca(&["tmux", "install"]);
    let ours = sb.home.join("config/tmux.conf");
    let now = std::fs::read_to_string(&ours).unwrap();
    // Written by an "old build": no prefix + a key yet, and none in the running tmux either
    let old: String = now.lines().filter(|l| !l.starts_with("bind a ")).map(|l| format!("{l}\n")).collect();
    assert_ne!(old, now);
    sb.tmux(&["unbind-key", "-T", "prefix", "a"]);
    let bound = || sb.tmux(&["list-keys", "-T", "prefix"]).lines().any(|l| l.contains(" ui --client"));
    assert!(!bound());
    let script = sb.home.join("ui.sh");
    let q = |p: &Path| format!("'{}'", p.display());
    write(
        &script,
        &format!(
            "unset TMUX TMUX_PANE KITTY_WINDOW_ID TERM_PROGRAM SSH_CONNECTION SSH_TTY\n\
             export HOME={home} ACA_HOME={home} ACA_TMUX_SOCKET={sock} ACA_LANG=zh ACA_IME=0 TERM=xterm-256color\n\
             exec {aca} ui\n",
            home = q(&sb.home),
            sock = sb.socket,
            aca = q(Path::new(env!("CARGO_BIN_EXE_aca"))),
        ),
    );
    let open = |name: &str| {
        sb.tmux(&["new-session", "-d", "-s", name, "-x", "120", "-y", "30", "/bin/sh", script.to_str().unwrap()]);
        assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", name]).contains("快捷键")), "界面没打开");
    };

    // Written by another aca: left alone
    let elsewhere = old.replace(env!("CARGO_BIN_EXE_aca"), "/elsewhere/aca");
    assert_ne!(elsewhere, old);
    write(&ours, &elsewhere);
    open("first");
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(std::fs::read_to_string(&ours).unwrap(), elsewhere);
    assert!(!bound());

    // An old one written by this aca: rewritten for this build, and the running tmux gets the key too
    write(&ours, &old);
    open("second");
    assert!(sb.until(|| std::fs::read_to_string(&ours).unwrap() == now), "没重写");
    assert!(sb.until(bound), "开着的 tmux 没换上");
}

/// Claude's status bar (aca statusline): for a session that's idle with nobody attached and watching, print exactly what was
/// drawn last time (other sessions working change the quota, and redrawing along with them
/// would keep the screen producing output, so auto-stop would never see it go idle); talking ones and ones outside tmux are
/// recomputed as usual
#[test]
fn an_idle_unwatched_session_prints_its_last_status_bar() {
    use std::io::Write as _;
    let Some(sb) = Sandbox::new("bar") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "x"]);
    let pane = sb.pane(&id);
    let transcript = sb.home.join("t.jsonl");
    write(&transcript, "{}\n");
    let bar = |model: &str, in_tmux: bool| {
        let payload = serde_json::json!({
            "session_id": "0f6c1d2e-aaaa-bbbb-cccc-000000000001",
            "transcript_path": transcript,
            "model": {"display_name": model},
        });
        let mut c = sb.cmd();
        c.arg("statusline").env("TMPDIR", &sb.home).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
        if in_tmux {
            c.env("TMUX_PANE", &pane);
        }
        let mut child = c.spawn().unwrap();
        child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
        String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).into_owned()
    };
    // Just talked: drawn as usual
    assert!(bar("Opus", true).contains("Opus"));
    // Idle for a minute, nobody attached: even with the model changed, it's still the last one
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    std::fs::File::options().write(true).open(&transcript).unwrap().set_modified(old).unwrap();
    let kept = bar("Sonnet", true);
    assert!(kept.contains("Opus") && !kept.contains("Sonnet"), "{kept}");
    // Not in tmux (no way to ask whether anyone is watching): recomputed as usual
    assert!(bar("Sonnet", false).contains("Sonnet"));
}

/// One that can't start at all (the program isn't on PATH): the error says what's missing, the registration is withdrawn, and
/// the list keeps no stopped row for it
#[test]
fn a_session_whose_program_isnt_there_leaves_nothing_behind() {
    let Some(sb) = Sandbox::new("nolaunch") else { return };
    let cfg = sb.home.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap() + "\n[tools.gone]\nkind = \"claude\"\ncmd = [\"aca-no-such-agent\"]\n";
    std::fs::write(&cfg, text).unwrap();
    let o = sb.run(&["new", "gone", &sb.proj(), "-t", "ghost"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("PATH 中找不到 aca-no-such-agent"), "{err}");
    assert_eq!(sb.json(&["ls", "--json", "--no-screen"]), serde_json::json!([]));
    let ev = sb.event_names();
    assert!(ev.ends_with(&["session.created".to_string(), "session.removed".to_string()]), "{ev:?}");
}

/// Your own plugin: it exists once ~/.config/aca/user/ has a manifest (no link needed), and is gone once that's deleted; sync
/// doesn't delete it, remove can't delete it.
/// cwd = "session" runs in the session directory, and input hands it the session's last reply / screen (a pane reads
/// ACA_INPUT_FILE)
#[test]
fn your_own_plugin_is_there_without_linking_and_gets_the_sessions_text() {
    let Some(sb) = Sandbox::new("mine") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "主线"]);
    let pane = sb.pane(&id);
    sb.wait_screen(&pane, "fake agent up");
    sb.hook(
        &id,
        &pane,
        r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"看 https://x.dev/a","background_tasks":[]}"#,
    );
    let manifest = sb.home.join("config/user/aca-plugin.toml");
    write(
        &manifest,
        "[[commands]]\nid = \"where\"\ntitle = \"在哪\"\ncwd = \"session\"\ninput = \"reply\"\ncommand = [\"sh\", \"-c\", \"pwd; cat\"]\n\
         [[commands]]\nid = \"screen\"\ninput = \"screen\"\ncommand = [\"cat\"]\n\
         [[panes]]\nid = \"dump\"\ninput = \"reply\"\ncwd = \"session\"\ncommand = [\"./dump.sh\"]\n\
         [[keys]]\nkey = \"w\"\nrun = \"where\"\n",
    );
    write(&sb.home.join("config/user/dump.sh"), "#!/bin/sh\n{ pwd; cat \"$ACA_INPUT_FILE\"; } > \"$ACA_PLUGIN_STATE_DIR/pane.txt\"\n");
    let mut perm = std::fs::metadata(sb.home.join("config/user/dump.sh")).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
    std::fs::set_permissions(sb.home.join("config/user/dump.sh"), perm).unwrap();
    // Not linked: it's in the list anyway, marked as your own
    let ls = sb.aca(&["plugin", "ls"]);
    assert!(ls.contains("● user") && ls.contains("你自己的"), "{ls}");
    assert!(sb.aca(&["plugin", "key"]).contains("w  user.where  在哪"));
    // Runs in the session directory, with the last reply on stdin
    let out = sb.aca(&["plugin", "run", "user.where", "--session", &id]);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].ends_with("/proj") && lines[1] == "看 https://x.dev/a", "{out}");
    // The text on screen
    assert!(sb.aca(&["plugin", "run", "user.screen", "--session", &id]).contains("fake agent up"));
    // A pane: opens in a new window of the session, with the content in ACA_INPUT_FILE; ./dump.sh is still looked up in the plugin
    // directory
    sb.aca(&["plugin", "pane", "user", "dump", "--session", &id, "--placement", "window"]);
    let dumped = sb.home.join("state/plugins/user/pane.txt");
    assert!(sb.until(|| std::fs::read_to_string(&dumped).is_ok_and(|t| t.contains("x.dev"))), "窗格没跑");
    let t = std::fs::read_to_string(&dumped).unwrap();
    assert!(t.lines().next().unwrap().ends_with("/proj"), "{t}");
    // sync doesn't delete it; remove can't, and says what to do
    sb.aca(&["plugin", "sync"]);
    assert!(sb.aca(&["plugin", "ls"]).contains("● user"));
    let o = sb.run(&["plugin", "remove", "user"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("是你自己的"), "{}", String::from_utf8_lossy(&o.stderr));
    // Disabled: recorded in plugins.toml, gone from the menu
    sb.aca(&["plugin", "disable", "user"]);
    assert!(sb.aca(&["plugin", "ls"]).contains("○ user"));
    assert!(!sb.aca(&["plugin", "key"]).contains("user.where"));
    sb.aca(&["plugin", "enable", "user"]);
    // Broken: the list says what's wrong
    std::thread::sleep(std::time::Duration::from_millis(20));
    write(&manifest, "[[commands]]\nid = \"x\"\n");
    let ls = sb.aca(&["plugin", "ls"]);
    assert!(ls.contains("user") && ls.contains("清单有误") && ls.contains("command"), "{ls}");
    // Deleted, it's gone
    std::fs::remove_file(&manifest).unwrap();
    assert!(!sb.aca(&["plugin", "ls"]).contains("user"));
}

#[test]
fn a_desk_plugin_reaches_the_desk_and_no_other_session() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("desk-role") else { return };
    let dir = sb.proj();
    let scratch = sb.home.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    add_config(&sb, &format!("[scratch]\ndir = {:?}\n", scratch));
    sb.aca(&["group", "create", "p", &dir]);
    sb.aca(&["group", "create", "else", scratch.to_str().unwrap()]);
    let new = |g: &str, title: &str| sb.aca(&["new", "fake", &dir, "-g", g, "-t", title, "--hold"]);
    let (worker, router, desk) = (new("p", "worker"), new("p", "router"), new("else", "desk"));
    let plugin = sb.home.join("desk-plugin");
    let action = |id: &str| format!("[[commands]]\nid = \"{id}\"\ntitle = \"{id}\"\nexpose = [\"agent\"]\ncommand = [\"true\"]\n");
    let head = "id = \"t.desk\"\nrole = \"desk\"\nname = \"Desk\"\nversion = \"0.1.0\"\n";
    write(&plugin.join("aca-plugin.toml"), &format!("{head}{}{}", action("on"), action("off")));
    sb.aca(&["plugin", "link", &plugin.to_string_lossy()]);
    sb.aca(&["group", "router", "p", &router]);
    sb.aca(&["group", "router", "else", &desk]);
    let names = |who: &str| {
        let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
        let out = sb.as_session(who, &["plugin", "tools"], &format!("{msg}\n"));
        assert!(out.status.success(), "{out:?}");
        let v = serde_json::from_slice::<Value>(&out.stdout).unwrap();
        v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    let mine = |who: &str| names(who).into_iter().filter(|n| n.starts_with("t-desk__")).collect::<Vec<_>>();
    assert_eq!(mine(&desk), ["t-desk__on", "t-desk__off"]);
    assert!(mine(&router).is_empty() && mine(&worker).is_empty());
}

/// What an aca from before a registry field was added does to plugins.json when it saves it: every entry goes through its
/// own shape, so the fields it doesn't know are gone — `role` (added 11-27) and `schema`. Such processes live on for days
/// (each session's `aca pty` and `aca plugin tools`)
fn old_aca_saves_the_registry(sb: &Sandbox) {
    let path = sb.home.join("config/plugins.json");
    let mut reg: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for e in reg.as_array_mut().unwrap() {
        let e = e.as_object_mut().unwrap();
        e.remove("role");
        e.remove("schema");
    }
    // Swapped in whole, as aca writes it: a process reading meanwhile never sees half of it
    let tmp = path.with_extension("old-writer");
    write(&tmp, &serde_json::to_string_pretty(&reg).unwrap());
    std::fs::rename(&tmp, &path).unwrap();
}

/// One entry of plugins.json as it is on disk (null = not registered)
fn registered(sb: &Sandbox, id: &str) -> Value {
    let reg: Value = serde_json::from_str(&std::fs::read_to_string(sb.home.join("config/plugins.json")).unwrap()).unwrap();
    reg.as_array().unwrap().iter().find(|e| e["id"] == id).cloned().unwrap_or(Value::Null)
}

/// A group with a router, a scratch group with the desk, a worker, and a linked plugin with one tool for agents (`role` as
/// given, none when empty). Returns (worker, router, desk, the plugin's manifest)
fn role_fixture(sb: &Sandbox, role: &str) -> (String, String, String, PathBuf) {
    let dir = sb.proj();
    let scratch = sb.home.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    add_config(sb, &format!("[scratch]\ndir = {:?}\n", scratch));
    sb.aca(&["group", "create", "p", &dir]);
    sb.aca(&["group", "create", "else", scratch.to_str().unwrap()]);
    let new = |g: &str, title: &str| sb.aca(&["new", "fake", &dir, "-g", g, "-t", title, "--hold"]);
    let (worker, router, desk) = (new("p", "worker"), new("p", "router"), new("else", "desk"));
    let manifest = sb.home.join("role-plugin/aca-plugin.toml");
    let role = if role.is_empty() { String::new() } else { format!("role = \"{role}\"\n") };
    let action = "[[commands]]\nid = \"on\"\ntitle = \"on\"\nexpose = [\"agent\"]\ncommand = [\"true\"]\n";
    write(&manifest, &format!("id = \"t.role\"\n{role}name = \"Role\"\nversion = \"0.1.0\"\n{action}"));
    sb.aca(&["plugin", "link", &manifest.parent().unwrap().to_string_lossy()]);
    sb.aca(&["group", "router", "p", &router]);
    sb.aca(&["group", "router", "else", &desk]);
    (worker, router, desk, manifest)
}

/// The tools of t.role a session is offered by `aca plugin tools`
fn role_tools(sb: &Sandbox, who: &str) -> Vec<String> {
    let msg = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
    let out = sb.as_session(who, &["plugin", "tools"], &format!("{msg}\n"));
    assert!(out.status.success(), "{out:?}");
    let v = serde_json::from_slice::<Value>(&out.stdout).unwrap();
    let names = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string());
    names.filter(|n| n.starts_with("t-role__")).collect()
}

/// An older aca saved the registry without `role`: the next start of a router still gets aca.router (it used to be refused
/// with 账号未挂载 aca.router (aca.router is unavailable for this account)), and the registry has the role back
#[test]
fn a_router_starts_after_an_older_aca_saved_the_registry_without_its_role() {
    let Some(sb) = Sandbox::new("old-writer-router") else { return };
    write(
        &sb.home.join("agent.sh"),
        "#!/bin/sh\nprintf '%s\\0' \"$@\" > \"$ACA_HOME/args-$ACA_SESSION_ID\"\nif [ -n \"$ACA_ROUTER_SHIFT\" ]; then exec python3 \"$ACA_HOME/router.py\" \"$@\"; fi\nexec sleep 600\n",
    );
    let r = sb.aca(&["new", "fake", &sb.proj(), "-g", "p", "-t", "router", "--hold"]);
    sb.aca(&["group", "router", "p", &r]);
    let args = sb.home.join(format!("args-{r}"));
    // Started, it gets the router agent and aca.router's directory; then stopped again
    let start = || {
        let out = sb.run(&["start", &r]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(sb.until(|| args.is_file()));
        let text = std::fs::read_to_string(&args).unwrap();
        let args_given: Vec<&str> = text.trim_end_matches('\0').split('\0').collect();
        assert!(args_given.windows(2).any(|w| w == ["--agent", "aca-router:router"]), "{args_given:?}");
        let dirs: Vec<&str> = args_given.windows(2).filter_map(|w| (w[0] == "--plugin-dir").then_some(w[1])).collect();
        assert!(dirs.iter().any(|d| Path::new(d).join("agents/router.md").is_file()), "{args_given:?}");
        sb.aca(&["stop", &r]);
        std::fs::remove_file(&args).unwrap();
    };
    // The first start installs aca.router, registered with its role
    start();
    assert_eq!(registered(&sb, "aca.router")["role"], "router");
    old_aca_saves_the_registry(&sb);
    assert_eq!(registered(&sb, "aca.router")["role"], Value::Null);
    start();
    assert_eq!(registered(&sb, "aca.router")["role"], "router");
}

/// A plugin of your own for the desk alone (like awake): after an older aca saved the registry without `role`, it still
/// reaches the desk and no other session, and the registry has the role back
#[test]
fn a_desk_plugin_reaches_only_the_desk_after_an_older_aca_saved_the_registry_without_its_role() {
    let Some(sb) = Sandbox::new("old-writer-desk") else { return };
    let (worker, router, desk, _) = role_fixture(&sb, "desk");
    assert_eq!(role_tools(&sb, &desk), ["t-role__on"]);
    old_aca_saves_the_registry(&sb);
    assert_eq!(registered(&sb, "t.role")["role"], Value::Null);
    assert_eq!(role_tools(&sb, &desk), ["t-role__on"]);
    assert!(role_tools(&sb, &router).is_empty() && role_tools(&sb, &worker).is_empty());
    assert_eq!(registered(&sb, "t.role")["role"], "desk");
}

/// Reading a registry this aca wrote doesn't go to the manifests (it's read every few seconds): with the manifest changed
/// underneath, reads keep going by the registry and nothing is saved. Only once an older aca has saved it is the manifest
/// read again, and taken as it is now
#[test]
fn reading_a_registry_this_aca_wrote_leaves_the_manifests_alone() {
    let Some(sb) = Sandbox::new("old-writer-reads") else { return };
    let (worker, router, desk, manifest) = role_fixture(&sb, "desk");
    let path = sb.home.join("config/plugins.json");
    let before = std::fs::read(&path).unwrap();
    // No role any more: for ordinary sessions, if anything went by the manifest
    write(&manifest, &std::fs::read_to_string(&manifest).unwrap().replace("role = \"desk\"\n", ""));
    for _ in 0..3 {
        assert_eq!(role_tools(&sb, &desk), ["t-role__on"]);
        assert!(role_tools(&sb, &worker).is_empty());
        sb.aca(&["plugin", "ls"]);
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);
    old_aca_saves_the_registry(&sb);
    assert_eq!(role_tools(&sb, &worker), ["t-role__on"]);
    assert!(role_tools(&sb, &desk).is_empty() && role_tools(&sb, &router).is_empty());
    assert_eq!(registered(&sb, "t.role")["role"], "");
}

/// Fields a newer aca added to an entry (this one doesn't know them) are written back as they were when this aca saves the
/// registry, and the newer one's `schema` with them: what it worked out from the manifest still stands. Registering the
/// plugin again works out what this aca knows and marks it with this aca's `schema`, still keeping the unknown fields, so
/// the newer one knows to work out its own again
#[test]
fn fields_a_newer_aca_added_to_the_registry_survive_this_ones_saves() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("newer-writer") else { return };
    let (_, _, _, manifest) = role_fixture(&sb, "");
    let path = sb.home.join("config/plugins.json");
    let mine = registered(&sb, "t.role")["schema"].clone();
    let mut reg: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let later = json!({"kept": [1, "x"], "deep": {"a": null}});
    for e in reg.as_array_mut().unwrap() {
        e["later"] = later.clone();
        e["schema"] = json!(9999);
    }
    write(&path, &serde_json::to_string_pretty(&reg).unwrap());
    sb.aca(&["plugin", "disable", "t.role"]);
    sb.aca(&["plugin", "enable", "t.role"]);
    let e = registered(&sb, "t.role");
    assert_eq!((&e["later"], &e["schema"], &e["enabled"]), (&later, &json!(9999), &json!(true)), "{e}");
    sb.aca(&["plugin", "link", &manifest.parent().unwrap().to_string_lossy()]);
    let e = registered(&sb, "t.role");
    assert!(mine.as_u64().is_some_and(|n| n > 0), "{mine}");
    assert_eq!((&e["later"], &e["schema"]), (&later, &mine), "{e}");
}

#[test]
fn routers_get_only_their_own_tools_and_dispatch_literal_text() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("router-tools") else { return };
    let dir = sb.proj();
    let scratch = sb.home.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    add_config(&sb, &format!("[scratch]\ndir = {:?}\n", scratch));
    sb.aca(&["group", "create", "p", &dir]);
    sb.aca(&["group", "create", "else", scratch.to_str().unwrap()]);
    let new = |g: &str, title: &str| sb.aca(&["new", "fake", &dir, "-g", g, "-t", title, "--hold"]);
    let worker = new("p", "worker");
    let router = new("p", "router");
    let desk = new("else", "desk");
    sb.aca(&["plugin", "install", "aca.core"]);
    sb.aca(&["group", "router", "p", &router]);
    sb.aca(&["group", "router", "else", &desk]);
    sb.aca(&["start", &router]);
    let ask = |who: &str, method: &str, params: Value| {
        let msg = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let out = sb.as_session(who, &["plugin", "tools"], &format!("{msg}\n"));
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"].clone()
    };
    let names = |who: &str| {
        ask(who, "tools/list", json!({}))["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let mut want: Vec<String> = "sessions look tickets ticket start give set message move note notes wake_me compact"
        .split_whitespace()
        .map(|id| format!("aca-router__{id}"))
        .collect();
    assert_eq!(names(&router), want);
    want.extend(["groups", "restore", "stop"].map(|id| format!("aca-router__{id}")));
    assert_eq!(names(&desk), want);
    assert!(names(&worker).iter().all(|n| n.starts_with("aca-core__")));
    let call = |who: &str, tool: &str, args: Value, ok: bool| {
        let r = ask(who, "tools/call", json!({"name":format!("aca-router__{tool}"),"arguments":args}));
        assert_eq!(r["isError"], !ok, "{tool}: {r}");
        r["content"][0]["text"].as_str().unwrap().trim_end_matches('\n').to_owned()
    };
    // The desk's restart tools reach aca: nothing noted before a restart here; stopping one that isn't running says so
    assert!(call(&desk, "restore", json!({"list": true}), true).contains("没有要恢复的"));
    let said = call(&desk, "stop", json!({"ids": worker}), true);
    assert!(said.starts_with(&format!("{worker}: ")), "{said}");
    let payload = "  | > $ ; \x60ticks\x60 \"double\" 'single'\n--help\n";
    let run = |tool: &str, args| call(&router, tool, args, true);
    let inbox = |id: &str| sb.json(&["inbox", id, "--json"]);
    assert!(call(&router, "sessions", json!({"group":"else"}), false).contains("p"));
    for id in ["groups", "rm", "stop"] {
        call(&router, id, json!({}), false);
    }
    assert!(call(&desk, "groups", json!({}), true).contains(&format!("p  {dir}  @{router}")));
    assert_eq!(run("ticket", json!({"title":"first","criteria":"done","to":worker,"say":payload})), "#1");
    let brief = format!("任务 #1:first\n完成标准:done\n{payload}\n做完后运行:aca task done 1 \"一句话说结果\"");
    assert_eq!(inbox(&worker)[0]["text"], brief);
    let sessions = run("sessions", json!({}));
    assert!(sessions.lines().any(|l| l.starts_with(&worker) && l.contains("worker  #1")), "{sessions}");
    for listing in [sessions, call(&desk, "sessions", json!({"group":"p"}), true)] {
        assert!(listing.lines().any(|l| l.starts_with(&router) && l.ends_with("  router  router")), "{listing}");
        assert!(listing.lines().any(|l| l.starts_with(&worker) && l.ends_with("  #1")), "{listing}");
    }
    let tail = "答".repeat(2000);
    sb.hook(&worker, "", &json!({"hook_event_name":"Stop","session_id":"w","last_assistant_message":format!("skip{tail}")}).to_string());
    let look = run("look", json!({"id":worker}));
    assert!(look.lines().next().unwrap().contains("worker"), "{look}");
    assert_eq!(look.lines().nth(1), Some(tail.as_str()));
    assert!(run("tickets", json!({})).contains("#1  ● first"));
    assert!(run("give", json!({"ticket":1,"to":"-"})).contains("#1  · first"));
    assert!(run("give", json!({"ticket":1,"to":worker,"say":payload})).contains("#1  ● first"));
    assert_eq!(inbox(&worker).as_array().unwrap().last().unwrap()["text"], brief);
    assert!(run("set", json!({"ticket":1,"note":"wait","title":"renamed","criteria":"ready"})).contains("renamed"));
    assert_eq!(sb.json(&["task", "show", "1", "--json"])["note"], "wait");
    assert!(run("message", json!({"to":worker,"text":payload})).contains(&worker));
    assert_eq!(inbox(&worker).as_array().unwrap().last().unwrap()["text"], payload);
    let note = run("note", json!({"text":"remember\nsecond line"}));
    assert!(run("notes", json!({})).contains(&note));
    assert_eq!(sb.json(&["note", "show", &note, "--json"])["text"], "remember\nsecond line");
    assert!(run("wake_me", json!({"after":"1h","text":payload})).contains(&router));
    assert_eq!(inbox(&router).as_array().unwrap().last().unwrap()["text"], payload);
    let other = new("else", "other");
    run("move", json!({"ids":other}));
    assert_eq!(sb.json(&["show", &other, "--json"])["group"], "p");
    call(&router, "start", json!({"title":"missing","say":"x","dir":"missing"}), false);
    assert!(!Path::new(&dir).join("missing").exists());
    write(&sb.home.join("agent.sh"), "#!/bin/sh\nprintf '%s' \"$@\" > \"$ACA_HOME/open-$ACA_SESSION_ID\"\nexec sleep 600\n");
    let text = run("start", json!({"title":"second","say":payload,"criteria":"ready"}));
    let id = text.strip_prefix("#2 ").unwrap();
    let s = sb.json(&["show", id, "--json"]);
    assert_eq!((&s["group"], &s["parent"], &s["tool"]), (&json!("p"), &json!(""), &json!("fake")));
    assert!(!s["pane"].as_str().unwrap().is_empty());
    assert_eq!(sb.json(&["task", "show", "2", "--json"])["session"], id);
    let opening = format!("任务 #2:second\n完成标准:ready\n{payload}\n做完后运行:aca task done 2 \"一句话说结果\"");
    assert!(sb.until(|| std::fs::read_to_string(sb.home.join(format!("open-{id}"))).is_ok_and(|s| s.ends_with(&opening))));
    let sub = Path::new(&dir).join("sub");
    std::fs::create_dir(&sub).unwrap();
    let n = run("ticket", json!({"title":"third","criteria":"ok"}));
    assert_eq!(n, "#3");
    let start = run("start", json!({"ticket":3,"title":"next","say":"next","dir":"sub","tool":"fake"}));
    let next = start.strip_prefix("#3 ").unwrap();
    assert_eq!(sb.json(&["show",next,"--json"])["dir"],sub.canonicalize().unwrap().to_string_lossy().as_ref());
    assert_eq!(sb.json(&["task","show","3","--json"])["session"],next);
    sb.aca(&["task", "done", "1", "finished"]);
    assert!(run("tickets", json!({})).lines().any(|l| l.contains("✓ renamed") && l.ends_with("finished")));

    sb.aca(&["plugin", "install", "aca.gateway"]);
    for (who, expected) in [(&desk, want.as_slice()), (&router, &want[..13])] {
        let mut c = if who == &router { GwConn::open_v2(&sb, who) } else { GwConn::open(&sb, who) };
        assert_eq!(c.tools(), expected);
        assert!(c.call(3, "aca-router__notes").contains("remember") || who == &desk);
        c.close();
    }
    let mut c = GwConn::open(&sb, &worker);
    assert_eq!(c.tools(), names(&worker));
    c.close();
    let mut c = GwConn::open(&sb, "");
    assert!(c.tools().iter().all(|n| !n.starts_with("aca-router__")));
    assert_eq!(c.ask(3, "tools/call", json!({"name":"aca-router__notes","arguments":{}}))["result"]["isError"], true);
    c.close();
    sb.aca(&["plugin", "gateway", "stop"]);
    sb.aca(&["stop", &router]);
    sb.aca(&["plugin", "disable", "aca.router"]);
    let out = sb.run(&["start", &router]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("aca.router 已关闭"), "{out:?}");
}

#[test]
fn installing_router_tools_preserves_an_ordinary_launch_and_its_messages_byte_for_byte() {
    let Some(sb) = Sandbox::new("router-ordinary") else { return };
    write(&sb.home.join("agent.sh"), "#!/bin/sh\nprintf '%s\\0' \"$@\" > \"$ACA_HOME/argv-$ACA_SESSION_ID\"\nexec sleep 600\n");
    let id = sb.aca(&["new", "fake", &sb.proj(), "-g", "p"]);
    let record = sb.home.join(format!("argv-{id}"));
    assert!(sb.until(|| record.exists()));
    let before = std::fs::read(&record).unwrap();
    let text = "| > $ ; \"quoted\"\nsecond line";
    sb.aca(&["msg", &id, text]);
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["text"], text);
    sb.aca(&["stop", &id]);
    std::fs::remove_file(&record).unwrap();
    sb.aca(&["plugin", "install", "aca.router"]);
    sb.aca(&["start", &id]);
    assert!(sb.until(|| std::fs::read(&record).is_ok_and(|v| v == before)));
    sb.aca(&["msg", &id, text]);
    assert_eq!(sb.json(&["inbox", &id, "--json"]).as_array().unwrap().last().unwrap()["text"], text);
}

#[test]
fn a_codex_router_keeps_its_existing_ssh_command() {
    use std::os::unix::fs::PermissionsExt;
    let Some(sb) = Sandbox::new("router-ssh-codex") else { return };
    let ssh = sb.home.join("bin/ssh");
    let saved = sb.home.join("ssh-command");
    // Record the remote command without connecting anywhere or executing it.
    write(
        &ssh,
        &format!(
            "#!/bin/sh\nfor arg do last=$arg; done\ncase \"$last\" in *\"'codex'\"*) printf %s \"$last\" > {:?}; exec sleep 600;; esac\n",
            saved
        ),
    );
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dir = sb.proj();
    add_config(
        &sb,
        &format!(
            "[sandbox.remote]\nssh='fake'\nworkspace={:?}\ndirs=[{dir:?}]\n[accounts.codex]\nx={{sandbox='remote',args=['--account-arg']}}\n",
            sb.home.join("workspace")
        ),
    );
    let path = format!("{}:{}", ssh.parent().unwrap().display(), std::env::var("PATH").unwrap());
    let run = |args: &[&str]| {
        let out = sb.cmd().env("PATH", &path).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let id = run(&["new", "codex:x", &dir, "-g", "g", "--", "--saved-arg"]);
    assert!(sb.until(|| saved.exists()));
    let ordinary = std::fs::read_to_string(&saved).unwrap();
    assert!(ordinary.ends_with("'codex' '--account-arg' '--saved-arg'"), "{ordinary}");
    run(&["stop", &id]);
    run(&["group", "router", "g", &id]);
    std::fs::remove_file(&saved).unwrap();
    run(&["start", &id]);
    assert!(sb.until(|| saved.exists()));
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), ordinary);
}

#[test]
fn claude_router_launch_uses_the_selected_account_and_preserves_ordinary_sessions() {
    let Some(sb) = Sandbox::new("router-account") else { return };
    let cfg = sb.home.join("config/config.toml");
    let ws = sb.home.join("workspace");
    let dir = sb.proj();
    write(
        &sb.home.join("agent.sh"),
        "#!/bin/sh\nprintf '%s\\0' \"$@\" > \"$ACA_HOME/args-$ACA_SESSION_ID\"\nprintf %s \"$ROUTER_ACCOUNT_ENV\" > \"$ACA_HOME/env-$ACA_SESSION_ID\"\nif [ -n \"$ACA_ROUTER_SHIFT\" ]; then exec python3 \"$ACA_HOME/router.py\" \"$@\"; fi\nexec sleep 600\n",
    );
    add_config(
        &sb,
        &format!(
            "[tools.probe]\nkind='claude'\ncmd=['/bin/sh',{:?}]\nargs=['--tool-only']\n\
        [sandbox.here]\nworkspace={ws:?}\nenv={{ROUTER_ACCOUNT_ENV='local-value'}}\n\
        [sandbox.remote]\nworkspace={ws:?}\nssh='unreachable'\n\
        [accounts.claude]\nhere={{sandbox='here',args=['--account-only']}}\nremote={{sandbox='remote'}}\n",
            sb.home.join("agent.sh")
        ),
    );
    let ordinary = sb.aca(&["new", "probe:here", &dir, "-g", "workers", "--", "--saved"]);
    let args_path = |id: &str| sb.home.join(format!("args-{id}"));
    let read = |id: &str| std::fs::read(args_path(id)).unwrap();
    assert!(sb.until(|| args_path(&ordinary).is_file()));
    let before = read(&ordinary);
    let received = "hello | ' $ \n世界";
    sb.aca(&["msg", &ordinary, received]);
    sb.aca(&["stop", &ordinary]);
    std::fs::remove_file(args_path(&ordinary)).unwrap();
    let r = sb.aca(&["new", "probe:here", &dir, "-g", "p", "--hold", "--", "--old-session"]);
    sb.aca(&["group", "router", "p", &r]);
    let old = std::fs::read_to_string(&cfg).unwrap();
    write(&cfg, &format!("{old}\n[router]\nmodel='opus'\neffort='medium'\n"));
    sb.aca(&["start", &r]);
    assert!(sb.until(|| sb.home.join(format!("env-{r}")).is_file()));
    assert_eq!(std::fs::read_to_string(sb.home.join(format!("env-{r}"))).unwrap(), "local-value");
    let bytes = read(&r);
    let text = std::str::from_utf8(&bytes).unwrap();
    let args: Vec<_> = text.trim_end_matches('\0').split('\0').collect();
    let value = |key| args[args.iter().position(|a| *a == key).unwrap() + 1];
    assert_eq!(
        (value("--agent"), value("--model"), value("--effort"), value("--tools")),
        ("aca-router:router", "opus", "medium", "AskUserQuestion")
    );
    assert!(args.contains(&"--account-only") && !args.contains(&"--tool-only") && !args.contains(&"--old-session"));
    let read_json = |path: &str| serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap();
    let settings = read_json(value("--settings"));
    assert_eq!(settings["autoMemoryEnabled"], false);
    assert!(settings["hooks"]["SessionStart"].is_array());
    assert_eq!(read_json(value("--mcp-config"))["mcpServers"].as_object().unwrap().keys().collect::<Vec<_>>(), ["aca"]);
    let plugins: Vec<_> = args.windows(2).filter_map(|w| (w[0] == "--plugin-dir").then_some(w[1])).collect();
    assert_eq!(plugins.len(), 2);
    assert!(Path::new(plugins[0]).join("hooks/register.js").is_file());
    for role in ["router", "desk", "router-en", "desk-en"] {
        assert!(Path::new(plugins[1]).join(format!("agents/{role}.md")).is_file());
    }
    assert!(!text.contains("项目交接"));
    let opening = shift_prompt(&sb, sb.json(&["show", &r, "--json"])["conv"].as_str().unwrap());
    assert!(opening.contains("项目交接 · p"));
    assert!(opening.ends_with("\n\n看完等用户说话,只回一个字。"));
    sb.aca(&["start", &ordinary]);
    assert!(sb.until(|| args_path(&ordinary).is_file()));
    assert_eq!(read(&ordinary), before);
    sb.aca(&["msg", &ordinary, received]);
    let inbox = sb.json(&["inbox", &ordinary, "--json"]);
    for i in [0, 1] {
        assert_eq!(inbox[i]["text"], received);
    }

    // A change in the registered account binding is rechecked before restarting the router.
    sb.aca(&["stop", &r]);
    write(&cfg, &std::fs::read_to_string(&cfg).unwrap().replace("here={sandbox='here'", "here={sandbox='remote'"));
    std::fs::remove_file(args_path(&r)).unwrap();
    let refused = sb.run(&["start", &r]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("SSH 沙箱无法使用 router 工具"));
    assert!(!args_path(&r).exists());
}

/// The tool names the plugin capability server lists for agents (`aca plugin tools`, no session)
fn agent_tools(sb: &Sandbox, call: Option<&str>) -> (Vec<String>, String) {
    use std::io::Write;
    let mut child =
        sb.cmd().args(["plugin", "tools"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut req = vec![
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-11-25" } }),
        serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    ];
    if let Some(name) = call {
        req.push(serde_json::json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": name, "arguments": {} } }));
    }
    let mut stdin = child.stdin.take().unwrap();
    for r in req {
        writeln!(stdin, "{r}").unwrap();
    }
    drop(stdin);
    let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    let mut names = vec![];
    let mut said = String::new();
    for v in out.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        match v["id"].as_u64() {
            Some(2) => names = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect(),
            Some(3) => said = v["result"]["content"][0]["text"].as_str().unwrap_or("").to_string(),
            _ => {}
        }
    }
    (names, said)
}

/// You decide: capabilities written as agent? go to agents only once you name them; you can change or remove keys in the list's ?,
/// and when two plugins want one key, it's named
#[test]
fn agent_tools_and_menu_keys_are_yours_to_decide() {
    let Some(sb) = Sandbox::new("yours") else { return };
    let perm = sb.home.join("perm");
    write(
        &perm.join("aca-plugin.toml"),
        "id = \"t.perm\"\nname = \"P\"\nversion = \"1\"\n\
         [[commands]]\nid = \"ls\"\ntitle = \"列\"\nexpose = [\"menu\", \"agent\"]\ncommand = [\"echo\", \"ls\"]\n\
         [[commands]]\nid = \"add\"\ntitle = \"加\"\nexpose = [\"menu\", \"agent?\"]\ncommand = [\"echo\", \"add\"]\n\
         [[keys]]\nkey = \"m\"\nrun = \"ls\"\n",
    );
    let other = sb.home.join("other");
    write(
        &other.join("aca-plugin.toml"),
        "id = \"t.other\"\nname = \"O\"\nversion = \"1\"\n[[commands]]\nid = \"x\"\ntitle = \"叉\"\ncommand = [\"true\"]\n[[keys]]\nkey = \"m\"\nrun = \"x\"\n",
    );
    sb.aca(&["plugin", "link", &perm.to_string_lossy()]);
    let out = sb.aca(&["plugin", "link", &other.to_string_lossy()]);
    assert!(out.contains("t.other"), "{out}");
    // agent? ones aren't given by default
    let (names, _) = agent_tools(&sb, None);
    assert_eq!(names, ["t-perm__ls"]);
    let choices = sb.aca(&["plugin", "allow", "t.perm"]);
    assert!(choices.contains("✓ ls") && choices.contains("○ add  需明确允许"), "{choices}");
    // Name one to give it; take back ls: written into plugins.toml, and the capability server lists and calls accordingly
    sb.aca(&["plugin", "allow", "t.perm", "add"]);
    assert_eq!(agent_tools(&sb, None).0, ["t-perm__ls", "t-perm__add"]);
    let out = sb.aca(&["plugin", "deny", "t.perm", "ls"]);
    assert!(out.contains("○ ls") && out.contains("✓ add") && out.contains("重启"), "{out}");
    assert!(std::fs::read_to_string(sb.home.join("config/plugins.toml")).unwrap().contains("tools = [\"add\"]"));
    let (names, said) = agent_tools(&sb, Some("t-perm__ls"));
    assert_eq!(names, ["t-perm__add"]);
    assert!(said.contains("没有工具 t-perm__ls"), "{said}");
    assert_eq!(agent_tools(&sb, Some("t-perm__add")).1.trim(), "add");
    // What the manifest doesn't offer to agents can't be given; --reset goes back to the manifest's
    let o = sb.run(&["plugin", "allow", "t.other", "x"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("不能提供给 agent"));
    sb.aca(&["plugin", "allow", "t.perm", "--reset"]);
    assert_eq!(agent_tools(&sb, None).0, ["t-perm__ls"]);
    assert!(!std::fs::read_to_string(sb.home.join("config/plugins.toml")).unwrap().contains("tools ="));

    // Both plugins' manifests want m: the one registered first gets it, the other is named (listing plugins says so too)
    let keys = sb.aca(&["plugin", "key"]);
    assert!(keys.contains("m  t.perm.ls  列") && keys.contains("⚠ 键 m 已分配给 t.perm「列」,t.other「叉」未分配到"), "{keys}");
    assert!(sb.aca(&["plugin", "ls"]).contains("⚠ 键 m 已分配给"));
    // Give t.other another one; remove t.perm's; then give m to t.other
    assert!(sb.aca(&["plugin", "key", "t.other", "x", "M"]).contains("按 M"));
    assert!(!sb.aca(&["plugin", "key"]).contains("⚠"));
    assert!(sb.aca(&["plugin", "key", "t.perm", "ls", "--none"]).contains("未设键"));
    sb.aca(&["plugin", "key", "t.other", "x", "m"]);
    let keys = sb.aca(&["plugin", "key"]);
    assert!(keys.contains("m  t.other.x") && !keys.contains("t.perm.ls"), "{keys}");
    // What you wrote wins: t.perm, back to its manifest's m, doesn't get it either
    sb.aca(&["plugin", "key", "t.perm", "ls", "--reset"]);
    let keys = sb.aca(&["plugin", "key"]);
    assert!(keys.contains("m  t.other.x") && keys.contains("⚠ 键 m 已分配给 t.other「叉」,t.perm「列」未分配到"), "{keys}");
    // An unusable key, a target that doesn't exist
    let o = sb.run(&["plugin", "key", "t.perm", "ls", "/"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("已被 ? 占用"));
    let o = sb.run(&["plugin", "key", "t.perm", "nope", "z"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("没有 nope"));
}

/// Hotkeys: while a plugin is enabled they're bound in tmux (the same way as Ctrl+Q, intercepted only in aca's sessions), and
/// changing the key, disabling, deleting follow along;
/// keys you bound yourself are left alone; after a tmux restart, they're restored when the next session is created
#[test]
fn a_plugins_hotkey_is_bound_in_tmux_while_the_plugin_is_on_and_yours_are_left_alone() {
    let Some(sb) = Sandbox::new("hotkey") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "主线"]);
    let pane = sb.pane(&id);
    sb.wait_screen(&pane, "fake agent up");
    sb.hook(&id, &pane, r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"跑 `make test`","background_tasks":[]}"#);
    let dir = sb.home.join("work/hot");
    write(
        &dir.join("aca-plugin.toml"),
        "id = \"t.hot\"\nname = \"Hot\"\nversion = \"1\"\n\
         [[panes]]\nid = \"pad\"\ntitle = \"便签\"\ninput = \"reply\"\ncommand = [\"sh\", \"-c\", \"cat \\\"$ACA_INPUT_FILE\\\" > \\\"$ACA_PLUGIN_STATE_DIR/got.txt\\\"\"]\n\
         [[panes]]\nid = \"other\"\ncommand = [\"true\"]\n\
         [[hotkeys]]\nkey = \"C-M-y\"\nrun = \"pad\"\n",
    );
    // The hotkeys aca bound for plugins in the key tables: "TABLE:KEY" (aca's own key — go to the next one that needs you — doesn't
    // count, it has its own test)
    let bound = || {
        let mut v: Vec<String> = sb
            .tmux(&["list-keys"])
            .lines()
            .filter(|l| l.contains("--hotkey") && l.contains(" plugin pane "))
            .filter_map(|l| {
                let mut w = l.split_once("-T")?.1.split_whitespace();
                // tmux 3.3a / 3.4 print C-M-y as M-C-y
                Some(format!("{}:{}", w.next()?, w.next()?.replace("M-C-", "C-M-")))
            })
            .collect();
        v.sort();
        v
    };
    let all = |k: &str| vec![format!("copy-mode-vi:{k}"), format!("copy-mode:{k}"), format!("root:{k}")];
    assert!(bound().is_empty());
    // Bound once linked: the normal key table, and the two for scrolling back
    sb.aca(&["plugin", "link", dir.to_str().unwrap()]);
    assert_eq!(bound(), all("C-M-y"));
    let root = sb.tmux(&["list-keys", "-T", "root"]);
    let line = root.lines().find(|l| l.contains("--hotkey") && l.contains(" plugin pane ")).unwrap();
    // Intercepted only in aca's sessions, the key is sent through in other sessions; pressing it opens this plugin's pane, aimed at
    // the session and terminal it was pressed in
    assert!(line.contains("#{?@aca_id,1,0}") && line.contains("send-keys C-M-y"), "{line}");
    assert!(line.contains("plugin pane t.hot pad --hotkey C-M-y --session '#{@aca_id}' --client '#{client_name}'"), "{line}");
    assert_eq!(sb.aca(&["plugin", "hotkey"]), "C-M-y  t.hot.pad  便签");
    // That command really runs: the pane gets the session's last reply
    sb.aca(&["plugin", "pane", "t.hot", "pad", "--hotkey", "C-M-y", "--session", &id, "--placement", "window"]);
    let got = sb.home.join("state/plugins/t.hot/got.txt");
    assert!(sb.until(|| std::fs::read_to_string(&got).is_ok_and(|t| t.contains("make test"))), "窗格没跑");
    // Change the key: the old one is unbound in all three places; written into plugins.toml. A pane the manifest gave no hotkey can
    // get one too; a second one can't take the same key, and is named
    assert!(sb.aca(&["plugin", "hotkey", "t.hot", "pad", "C-^"]).contains("在会话中按 C-^"));
    assert_eq!(bound(), all("C-^"));
    let decl = std::fs::read_to_string(sb.home.join("config/plugins.toml")).unwrap();
    assert!(decl.contains("hotkeys = { pad = \"C-^\" }"), "{decl}");
    let out = sb.aca(&["plugin", "hotkey", "t.hot", "other", "C-^"]);
    assert!(out.contains("未设热键") && out.contains("键 C-^ 已分配给 t.hot「便签」"), "{out}");
    assert!(sb.aca(&["plugin", "ls"]).contains("键 C-^ 已分配给 t.hot「便签」"));
    sb.aca(&["plugin", "hotkey", "t.hot", "other", "--reset"]);
    // Bad ones aren't accepted: a single bare character, aca's own, not a pane
    for (pane, key, why) in [("pad", "y", "tmux"), ("pad", "C-q", "C-q"), ("pad", "C-M-c", "C-M-c"), ("nope", "M-y", "没有窗格 nope")] {
        let o = sb.run(&["plugin", "hotkey", "t.hot", pane, key]);
        assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains(why), "{pane} {key}:{o:?}");
    }
    assert_eq!(bound(), all("C-^"));
    // You bound that key to something else in tmux yourself: yours is left alone and named; in the two scrolling tables you didn't
    // bind it, so it's bound there
    sb.tmux(&["bind-key", "-n", "F5", "display-message", "mine"]);
    let out = sb.aca(&["plugin", "hotkey", "t.hot", "pad", "F5"]);
    assert!(out.contains("键 F5 已在 tmux 中绑定了其他操作,未修改"), "{out}");
    assert!(sb.tmux(&["list-keys", "-T", "root"]).lines().any(|l| l.contains("F5") && l.contains("display-message mine")));
    assert_eq!(bound(), ["copy-mode-vi:F5", "copy-mode:F5"]);
    // Back to the manifest's; no key; disable / enable again
    sb.aca(&["plugin", "hotkey", "t.hot", "pad", "--reset"]);
    assert_eq!(bound(), all("C-M-y"));
    assert!(sb.aca(&["plugin", "hotkey", "t.hot", "pad", "--none"]).contains("未设热键"));
    assert!(bound().is_empty());
    sb.aca(&["plugin", "hotkey", "t.hot", "pad", "--reset"]);
    sb.aca(&["plugin", "disable", "t.hot"]);
    assert!(bound().is_empty());
    // While disabled, a key left over from before is pressed (bound by hand here, pretending it wasn't unbound): no error, it's
    // unbound along the way
    sb.tmux(&["bind-key", "-n", "C-^", "run-shell", "aca plugin pane t.hot pad --hotkey C-^"]);
    let o = sb.run(&["plugin", "pane", "t.hot", "pad", "--hotkey", "C-^", "--session", &id]);
    assert!(o.status.success() && o.stdout.is_empty() && o.stderr.is_empty(), "{o:?}");
    assert!(bound().is_empty());
    sb.aca(&["plugin", "enable", "t.hot"]);
    assert_eq!(bound(), all("C-M-y"));
    // The tmux server restarts (the bindings aren't in tmux.conf): creating another session restores them
    sb.tmux(&["kill-server"]);
    sb.aca(&["new", "fake", &sb.proj(), "-t", "第二个"]);
    assert_eq!(bound(), all("C-M-y"));
    // No longer used: the key goes with it
    sb.aca(&["plugin", "unlink", "t.hot"]);
    assert!(bound().is_empty());
    // Your own one (no link needed): a hotkey written in its manifest is bound the next time aca is used; once deleted, it's unbound
    let mine = sb.home.join("config/user/aca-plugin.toml");
    write(&mine, "[[panes]]\nid = \"lg\"\ncommand = [\"true\"]\n[[hotkeys]]\nkey = \"M-=\"\nrun = \"lg\"\n");
    assert_eq!(sb.aca(&["plugin", "hotkey"]), "M-=  user.lg  lg");
    assert_eq!(bound(), all("M-="));
    std::fs::remove_file(&mine).unwrap();
    sb.aca(&["plugin", "ls"]);
    assert!(bound().is_empty());
}

/// The status bar shows only how many need you (`!` asking, `●` finished and unread); the key aca binds (`[keys] next` in
/// config.toml, Ctrl+Alt+N by default),
/// really pressed inside a session, takes this client to the next one: asking ones first, then finished-and-unread ones; once
/// all are seen, it cycles among the asking ones; with none at all, it says so.
/// The key can be changed or removed, and one you bound to something else yourself is left alone
#[test]
fn the_next_key_takes_the_client_to_what_waits_and_the_status_bar_only_counts() {
    let Some(sb) = Sandbox::new("next") else { return };
    let new = |t: &str| {
        let id = sb.aca(&["new", "fake", &sb.proj(), "-t", t]);
        let pane = sb.pane(&id);
        sb.wait_screen(&pane, "fake agent up");
        (id, pane)
    };
    let (here, here_pane) = new("我在这");
    let (done, done_pane) = new("跑完了");
    let (ask, ask_pane) = new("在问");
    let hook = |id: &str, pane: &str, ev: &str, more: &str| {
        sb.hook(id, pane, &format!("{{\"hook_event_name\":\"{ev}\",\"session_id\":\"c-{id}\"{more}}}"))
    };
    hook(&done, &done_pane, "UserPromptSubmit", ",\"prompt\":\"跑\"");
    hook(&done, &done_pane, "Stop", ",\"last_assistant_message\":\"好\"");
    hook(&ask, &ask_pane, "UserPromptSubmit", ",\"prompt\":\"跑\"");
    hook(&ask, &ask_pane, "PermissionRequest", ",\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"ls\"}");
    // The status bar: kinds and counts, asking ones as a red block, finished ones in the minor text color; no names. The one you're
    // looking at doesn't count
    let bar = |id: &str| sb.aca(&["tmux-status", id]);
    assert_eq!(bar(&here), "#[fg=red reverse bold] ◆ 1 #[default] #[fg=brightblack]◐ 1#[default]");
    assert_eq!(bar(&ask), "#[fg=brightblack]◐ 1#[default]");

    // The key: bound when the session is created, in three key tables; intercepted only in aca's sessions, sent through as is
    // elsewhere
    let keys = |k: &str| sb.tmux(&["list-keys"]).lines().filter(|l| l.contains(" next --hotkey ") && l.contains(&format!(" {k} "))).count();
    assert_eq!(keys("C-M-n"), 3);
    let root = sb.tmux(&["list-keys", "-T", "root"]);
    let line = root.lines().find(|l| l.contains(" next --hotkey ")).unwrap();
    assert!(line.contains("#{?@aca_id,1,0}") && line.contains("send-keys C-M-n"), "{line}");
    assert!(line.contains("next --hotkey C-M-n --session '#{@aca_id}' --client '#{client_name}'"), "{line}");

    // A real client: attached from a pane of another tmux server, with keys pressed into that pane
    let outer = format!("{}-outer", sb.socket);
    let out = |args: &[&str]| {
        let mut c = Command::new("tmux");
        let o = scrub(&mut c).args(["-L", &outer, "-f", "/dev/null"]).args(args).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let attach = format!("tmux -L {} attach-session -t {here_pane}", sb.socket);
    out(&["new-session", "-d", "-x", "160", "-y", "40", &attach]);
    let at = || sb.tmux(&["list-clients", "-F", "#{@aca_id}"]);
    assert!(sb.until(|| at() == here), "客户端没连上:{}", at());
    let press = |key: &str| drop(out(&["send-keys", key]));
    // Asking ones first
    press("C-M-n");
    assert!(sb.until(|| at() == ask), "没进在问的那个:{}", at());
    // Press again: the finished-and-unread one. Having gone in counts as seen
    press("C-M-n");
    assert!(sb.until(|| at() == done), "没进跑完的那个:{}", at());
    assert!(sb.until(|| bar(&here) == "#[fg=red reverse bold] ◆ 1 #[default]"), "{}", bar(&here));
    // Press again: no unread ones left, one is still asking, back to it; pressed on it again, there are none at all, so it stays put
    // and says so
    press("C-M-n");
    assert!(sb.until(|| at() == ask), "没回到在问的那个:{}", at());
    press("C-M-n");
    assert!(sb.until(|| sb.tmux(&["show-messages"]).contains("暂无待处理会话")), "{}", sb.tmux(&["show-messages"]));
    assert_eq!(at(), ask);
    out(&["kill-server"]);

    // Typing it yourself works too (not in tmux, no terminal: can't attach, says it can't get in; doesn't count as seen)
    let o = sb.run(&["next", "--session", &ask]);
    assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("暂无待处理会话"), "{o:?}");

    // Change the key: the old one unbound, the new one bound, recorded in config.toml; one that can't serve as a hotkey isn't accepted
    let out = sb.aca(&["tmux", "key", "next", "M-n"]);
    assert!(out.contains("在会话中按 Alt+N(M-n)"), "{out}");
    assert_eq!((keys("C-M-n"), keys("M-n")), (0, 3));
    assert!(std::fs::read_to_string(sb.home.join("config/config.toml")).unwrap().contains("[keys]\nnext = \"M-n\""));
    let o = sb.run(&["tmux", "key", "next", "n"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("热键应写为带 Ctrl / Alt 的 tmux 键名"), "{o:?}");
    assert_eq!(keys("M-n"), 3);
    // You bound that key to something else in tmux yourself: yours is left alone and named
    sb.tmux(&["bind-key", "-n", "F7", "display-message", "mine"]);
    let out = sb.aca(&["tmux", "key", "next", "F7"]);
    assert!(out.contains("键 F7 已在 tmux 中绑定了其他操作,未修改"), "{out}");
    assert!(sb.tmux(&["list-keys", "-T", "root"]).lines().any(|l| l.contains(" F7 ") && l.contains("display-message mine")));
    // No key: all unbound, aca tmux says it's unbound; aca next can still be typed
    let out = sb.aca(&["tmux", "key", "next", "--none"]);
    assert!(out.contains("未绑定按键"), "{out}");
    assert_eq!(sb.tmux(&["list-keys"]).lines().filter(|l| l.contains(" next --hotkey ")).count(), 0);
    assert!(sb.aca(&["tmux"]).contains("未绑定按键"));
}

/// Ones that need you as seen only on screen (no hook reported it: Codex without trusted hooks, the confirmation box at start):
/// ◐ in the list, and the next key must be able to go there too
#[test]
fn the_next_key_also_goes_to_a_session_only_its_screen_says_is_waiting() {
    let Some(sb) = Sandbox::new("next-screen") else { return };
    sb.screen_tools();
    let here = sb.aca(&["new", "fake", &sb.proj(), "-t", "我在这"]);
    let w = sb.aca(&["new", "fcx", &sb.proj(), "-t", "门口"]);
    let pane = sb.pane(&w);
    sb.set_screen(
        &w,
        &pane,
        "Folder access\n  /p/api\n  Trust this folder? Codex can read, edit, and run files here.\n› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit",
    );
    // Not in tmux, no terminal: it's the one picked, it just can't be attached to
    let o = sb.run(&["next", "--session", &here]);
    assert!(String::from_utf8_lossy(&o.stdout).contains("无法进入「门口」"), "{o:?}");
}

/// Typed in a terminal outside tmux, `aca next` attaches that terminal to the one that waits, and returns once it's detached
#[test]
fn typed_in_a_terminal_outside_tmux_aca_next_goes_in() {
    let Some(sb) = Sandbox::new("next-term") else { return };
    sb.screen_tools();
    let here = sb.aca(&["new", "fake", &sb.proj(), "-t", "我在这"]);
    let w = sb.aca(&["new", "fcx", &sb.proj(), "-t", "门口"]);
    let pane = sb.pane(&w);
    sb.set_screen(
        &w,
        &pane,
        "Folder access\n  /p/api\n  Trust this folder? Codex can read, edit, and run files here.\n› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit",
    );
    // A terminal of its own outside tmux: a pane of another tmux server, with that server's variables taken out
    let outer = format!("{}-outer", sb.socket);
    let out = |args: &[&str]| {
        let mut c = Command::new("tmux");
        let o = scrub(&mut c).args(["-L", &outer, "-f", "/dev/null"]).args(args).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let typed = format!(
        "env -u TMUX -u TMUX_PANE ACA_HOME={} ACA_TMUX_SOCKET={} ACA_LANG=zh {} next --session {here}; echo exit=$?; sleep 30",
        q(&sb.home.to_string_lossy()),
        q(&sb.socket),
        q(env!("CARGO_BIN_EXE_aca"))
    );
    out(&["new-session", "-d", "-x", "160", "-y", "40", &typed]);
    let at = || sb.tmux(&["list-clients", "-F", "#{@aca_id}"]);
    assert!(sb.until(|| at() == w), "没进去:{} {}", at(), out(&["capture-pane", "-p"]));
    // Detached: it comes back and says nothing went wrong
    let client = sb.tmux(&["list-clients", "-F", "#{client_name}"]);
    sb.tmux(&["detach-client", "-t", &client]);
    assert!(sb.until(|| out(&["capture-pane", "-p"]).contains("exit=0")), "{}", out(&["capture-pane", "-p"]));
    out(&["kill-server"]);
}

/// The key aca binds for putting a session's reference where you type (`[keys] ref`, the prefix key then b by default, `aca ui --ref`),
/// opens a picker on that client. Enter pastes the same line as c → b without submitting and closes the picker.
#[test]
fn the_ref_key_pops_up_the_list_and_puts_the_picked_reference_where_you_were_typing() {
    let Some(sb) = Sandbox::new("ref") else { return };
    let new = |t: &str| {
        let id = sb.aca(&["new", "fake", &sb.proj(), "-t", t]);
        let pane = sb.pane(&id);
        sb.wait_screen(&pane, "fake agent up");
        (id, pane)
    };
    let (here, here_pane) = new("我在这");
    let (there, _) = new("对面");

    // Bound when the session is created, beside the next key: in the prefix table alone, nothing passed on elsewhere
    let keys =
        |k: &str| sb.tmux(&["list-keys"]).lines().filter(|l| l.contains(" ui --ref --hotkey ") && l.contains(&format!(" {k} "))).count();
    assert_eq!(keys("b"), 1);
    let prefix = sb.tmux(&["list-keys", "-T", "prefix"]);
    let line = prefix.lines().find(|l| l.contains(" ui --ref --hotkey ")).unwrap();
    assert!(line.contains("#{?@aca_id,1,0}") && !line.contains("send-keys"), "{line}");
    assert!(line.contains("ui --ref --hotkey 'prefix b' --client '#{client_name}' --pane '#{pane_id}'"), "{line}");

    // A real client (a pane of another tmux server) on this session; the popup is drawn on it, so it shows in that pane
    let outer = format!("{}-outer", sb.socket);
    let out = |args: &[&str]| {
        let mut c = Command::new("tmux");
        let o = scrub(&mut c).args(["-L", &outer, "-f", "/dev/null"]).args(args).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    out(&["new-session", "-d", "-x", "160", "-y", "40", &format!("tmux -L {} attach-session -t {here_pane}", sb.socket)]);
    assert!(sb.until(|| sb.tmux(&["list-clients", "-F", "#{@aca_id}"]) == here), "客户端没连上");
    let seen = || out(&["capture-pane", "-p"]);
    out(&["send-keys", &sb.tmux(&["show-options", "-gv", "prefix"])]);
    out(&["send-keys", "b"]);
    assert!(sb.until(|| seen().contains(&caps("⏎ 插入"))), "列表没弹出来:\n{}", seen());
    out(&["send-keys", "/"]);
    out(&["send-keys", "-l", "对面"]);
    out(&["send-keys", "Enter"]);
    out(&["send-keys", "Enter"]);
    let typed = || sb.tmux(&["capture-pane", "-p", "-t", &here_pane]);
    assert!(sb.until(|| typed().contains(&format!("[aca:{there} 对面] (aca output '{there}' --recent)"))), "引用没插进来:\n{}", typed());
    assert!(sb.until(|| !seen().contains(&caps("⏎ 插入"))), "列表没关:\n{}", seen());
    out(&["kill-server"]);

    // Another key, then none
    let said = sb.aca(&["tmux", "key", "ref", "prefix", "v"]);
    assert!(said.contains("插入引用:在会话中按 前缀键 + v"), "{said}");
    assert_eq!((keys("b"), keys("v")), (0, 1));
    let said = sb.aca(&["tmux", "key", "ref", "F6"]);
    assert!(said.contains("插入引用:在会话中按 F6"), "{said}");
    assert_eq!((keys("b"), keys("F6")), (0, 3));
    assert!(std::fs::read_to_string(sb.home.join("config/config.toml")).unwrap().contains("ref = \"F6\""));
    let said = sb.aca(&["tmux", "key", "ref", "--none"]);
    assert!(said.contains("插入引用:未绑定按键"), "{said}");
    assert_eq!(sb.tmux(&["list-keys"]).lines().filter(|l| l.contains(" ui --ref ")).count(), 0);
    // The next key wasn't touched
    assert_eq!(sb.tmux(&["list-keys"]).lines().filter(|l| l.contains(" next --hotkey C-M-n ")).count(), 3);
}

/// The same key in the list (opened straight in a terminal, no tmux in between: the prefix key reaches it as is): pick a session,
/// its reference goes into the highlighted one's input box, and the list goes back to that row
#[test]
fn the_ref_key_in_the_list_puts_the_picked_reference_into_the_highlighted_session() {
    let Some(sb) = Sandbox::new("ref-list") else { return };
    // The default reference stays portable regardless of plugin configuration.
    sb.aca(&["plugin", "install", "aca.core"]);
    let new = |t: &str| {
        let id = sb.aca(&["new", "fake", &sb.proj(), "-t", t]);
        let pane = sb.pane(&id);
        sb.wait_screen(&pane, "fake agent up");
        (id, pane)
    };
    let (_, into) = new("写这里");
    let (there, _) = new("被引用");
    let script = sb.home.join("ui.sh");
    let q = |p: &Path| format!("'{}'", p.display());
    write(
        &script,
        &format!(
            "unset TMUX TMUX_PANE KITTY_WINDOW_ID TERM_PROGRAM SSH_CONNECTION SSH_TTY\n\
             export HOME={home} ACA_HOME={home} ACA_TMUX_SOCKET={sock} ACA_LANG=zh ACA_IME=0 TERM=xterm-256color\n\
             exec {aca} ui\n",
            home = q(&sb.home),
            sock = sb.socket,
            aca = q(Path::new(env!("CARGO_BIN_EXE_aca"))),
        ),
    );
    sb.tmux(&["new-session", "-d", "-s", "ui", "-x", "120", "-y", "30", "/bin/sh", script.to_str().unwrap()]);
    let ui = || sb.tmux(&["capture-pane", "-p", "-t", "ui"]);
    assert!(sb.until(|| ui().contains("快捷键")), "界面没打开");
    std::thread::sleep(std::time::Duration::from_secs(1));
    // send-keys goes straight to the list, past tmux's prefix binding: as a terminal without tmux would
    let keys = |k: &[&str]| {
        for key in k {
            sb.tmux(&["send-keys", "-t", "ui", key]);
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    };
    keys(&["/", "写这里", "Enter", "Escape"]);
    keys(&["C-b", "b", "b"]);
    assert!(sb.until(|| ui().contains("插入到「写这里」")), "{}", ui());
    keys(&["/", "被引用", "Enter", "Enter"]);
    let typed = || sb.tmux(&["capture-pane", "-p", "-t", &into]);
    assert!(sb.until(|| typed().contains(&format!("[aca:{there} 被引用]"))), "引用没插进来:\n{}", typed());
    assert!(sb.until(|| ui().contains("已插入「被引用」的引用")), "{}", ui());
    assert!(typed().contains(&format!("aca output '{there}' --recent")), "{}", typed());
}

/// Entering a session from the UI passes first through the one just left (so ^` gets back to it once inside): tmux records the
/// pass-through as attached,
/// and the finished-and-unread one mustn't become seen because of it. Only really switching back to look at it counts as seen
#[test]
fn passing_through_the_session_just_left_on_the_way_in_does_not_count_as_seeing_it() {
    let Some(sb) = Sandbox::new("passby") else { return };
    let left = sb.aca(&["new", "fake", &sb.proj(), "-t", "刚离开的"]);
    let to = sb.aca(&["new", "fake", &sb.proj(), "-t", "要进的"]);
    let (left_pane, to_pane) = (sb.pane(&left), sb.pane(&to));
    sb.hook(&left, &left_pane, "{\"hook_event_name\":\"UserPromptSubmit\",\"session_id\":\"c1\",\"prompt\":\"跑\"}");
    sb.hook(&left, &left_pane, "{\"hook_event_name\":\"Stop\",\"session_id\":\"c1\",\"last_assistant_message\":\"好\"}");
    let state = |id: &str| {
        let rows = sb.json(&["ls", "--json", "--no-screen"]);
        rows.as_array().unwrap().iter().find(|r| r["id"] == id).map(|r| r["state"].as_str().unwrap().to_string()).unwrap()
    };
    assert_eq!(state(&left), "unread");

    // A real client (a pane of another tmux server), attaching by the same command the UI uses to enter a session
    let outer = format!("{}-outer", sb.socket);
    let out = |args: &[&str]| {
        let mut c = Command::new("tmux");
        let o = scrub(&mut c).args(["-L", &outer, "-f", "/dev/null"]).args(args).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let sid = |pane: &str| sb.tmux(&["display-message", "-p", "-t", pane, "#{session_id}"]);
    let words: Vec<String> = aca_core::backend::tmux::attach_via(&sid(&left_pane), &sid(&to_pane)).iter().map(|a| format!("'{a}'")).collect();
    out(&["new-session", "-d", "-x", "160", "-y", "40", &format!("tmux -L {} {}", sb.socket, words.join(" "))]);
    let at = || sb.tmux(&["list-clients", "-F", "#{@aca_id} #{client_last_session}"]);
    assert!(sb.until(|| at() == format!("{to} 刚离开的")), "客户端没落在要进的那个上、上一个不是路过的:{}", at());
    // tmux recorded it as attached; aca knows that was a pass-through
    assert!(!sb.tmux(&["display-message", "-p", "-t", &left_pane, "#{session_last_attached}"]).is_empty());
    assert_eq!(state(&left), "unread");

    // Really going back to look (that's what ^` does), then leaving: seen. tmux records times in seconds, so it's a second apart from
    // the pass-through
    std::thread::sleep(std::time::Duration::from_millis(1100));
    sb.tmux(&["switch-client", "-l"]);
    assert!(sb.until(|| at().starts_with(&format!("{left} "))), "没切回去:{}", at());
    sb.tmux(&["switch-client", "-l"]);
    assert!(sb.until(|| at().starts_with(&format!("{to} "))), "没切走:{}", at());
    assert_eq!(state(&left), "idle");
    out(&["kill-server"]);
}

/// Ctrl+Q: while you're in a session, agent-deck starts another session, and as soon as its version (which doesn't know aca's
/// sessions, so the key is swallowed) gets bound, tmux switches back to aca's on the spot —
/// a hook on `after-bind-key`. It takes only its own slot in the array; if you bound this key to something else yourself, it's
/// left alone
#[test]
fn ctrl_q_stays_acas_when_agent_deck_binds_its_own_version_over_it() {
    let Some(sb) = Sandbox::new("detachkey") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "主线"]);
    sb.wait_screen(&sb.pane(&id), "fake agent up");
    let bound = || sb.tmux(&["list-keys", "-T", "root"]).lines().find(|l| l.contains(" C-q ")).unwrap_or_default().to_string();
    let ours = |l: &str| l.contains("#{?@aca_id,1,0}") && l.contains("send-keys C-q");
    let hooks =
        || sb.tmux(&["show-hooks", "-g"]).lines().filter(|l| l.starts_with("after-bind-key[")).map(str::to_string).collect::<Vec<_>>();
    let deck = ["if-shell", "-F", "#{m:agentdeck_*,#{session_name}}", "detach-client", ""];
    assert!(ours(&bound()), "{}", bound());
    // The binding agent-deck makes when starting a session, both spellings
    for table in [&["-n"][..], &["-T", "root"]] {
        sb.tmux(&[&["bind-key"], table, &["C-q"], &deck[..]].concat());
        assert!(ours(&bound()), "{table:?}:{}", bound());
    }
    // Another key, aca binding it again itself: none of the hook's business
    sb.tmux(&[&["bind-key", "-n", "F6"], &deck[..]].concat());
    assert!(sb.tmux(&["list-keys", "-T", "root"]).lines().any(|l| l.contains(" F6 ") && !l.contains("@aca_id")));
    // Another slot you put on the same hook stays; aca coming again several times still takes just one slot
    sb.tmux(&["set-hook", "-g", "after-bind-key[7]", "set-option -g @mine 1"]);
    sb.aca(&["new", "fake", &sb.proj(), "-t", "第二个"]);
    let h = hooks();
    assert!(h.len() == 2 && h.iter().any(|l| l.contains("@mine")) && h.iter().any(|l| l.contains("hook_argument_0")), "{h:?}");
    // You bound this key to something else yourself: the hook doesn't grab it, nor does the next session creation
    sb.tmux(&["bind-key", "-n", "C-q", "display-message", "mine"]);
    assert!(bound().contains("display-message mine"), "{}", bound());
    sb.aca(&["new", "fake", &sb.proj(), "-t", "第三个"]);
    assert!(bound().contains("display-message mine"), "{}", bound());
    // The tmux server restarts: the key and the hook are both gone, and creating another session restores both
    sb.tmux(&["kill-server"]);
    assert!(hooks().is_empty());
    sb.aca(&["new", "fake", &sb.proj(), "-t", "第四个"]);
    assert!(ours(&bound()) && hooks().len() == 1, "{} {:?}", bound(), hooks());
    sb.tmux(&[&["bind-key", "-n", "C-q"], &deck[..]].concat());
    assert!(ours(&bound()), "{}", bound());
}

/// aca.copy: picks commands out of the original text of the last reply (code blocks, each command in a shell code block, inline
/// code with a space);
/// for sessions whose reply the hook didn't record (adopted and not restarted yet), aca reads it from their transcript
#[test]
fn the_copy_plugin_finds_the_commands_in_the_last_reply_and_reads_the_transcript_when_no_hook_recorded_it() {
    // No copy in the sandbox name: at the end, those four letters are searched for to check everything was deleted
    let Some(sb) = Sandbox::new("yank") else { return };
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("没有 fzf,跳过");
        return;
    }
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "主线"]);
    let pane = sb.pane(&id);
    sb.wait_screen(&pane, "fake agent up");
    let out = sb.aca(&["plugin", "install", "aca.copy"]);
    assert!(out.contains("热键:C-M-y 复制命令"), "{out}");
    assert_eq!(sb.aca(&["plugin", "hotkey"]), "C-M-y  aca.copy.pick  复制命令");
    assert!(sb.aca(&["plugin", "key"]).contains("y  aca.copy.pick  复制命令"));
    // No reply yet
    let o = sb.run(&["plugin", "run", "aca.copy.list", "--session", &id]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stdout).contains("还没有回复"), "{o:?}");
    let reply = "先看 `git status`,`--apply` 不算。\n\n1. 编译:\n   ```sh\n   $ cargo build --release\n   $ cp target/release/aca ~/.local/bin/\n   ```\n\n```toml\na = 1\nb = 2\n```\n";
    let stop =
        serde_json::json!({ "hook_event_name": "Stop", "session_id": "c1", "last_assistant_message": reply, "background_tasks": [] });
    sb.hook(&id, &pane, &stop.to_string());
    let out = sb.aca(&["plugin", "run", "aca.copy.list", "--session", &id]);
    let lines: Vec<&str> = out.lines().map(str::trim).collect();
    assert_eq!(
        lines,
        [
            "1  cargo build --release  +1 行",
            "2    └ cargo build --release",
            "3    └ cp target/release/aca ~/.local/bin/",
            "4  a = 1  +1 行",
            "5  git status"
        ],
        "{out}"
    );
    // Settings: all inline ones wanted; code blocks not split
    sb.aca(&["plugin", "setting", "aca.copy", "inline", "all"]);
    sb.aca(&["plugin", "setting", "aca.copy", "lines", "false"]);
    let out = sb.aca(&["plugin", "run", "aca.copy.list", "--session", &id]);
    assert!(out.contains("4  --apply") && !out.contains("└"), "{out}");
    // Switched to another conversation, and the hook only reported where the record is, no reply yet: read the last part from the
    // record
    let t = sb.home.join("t.jsonl");
    let said = serde_json::json!({ "type": "assistant", "message": { "model": "m", "content": [{ "type": "text", "text": "装上:\n\n```sh\naca plugin install aca.copy\n```" }] } });
    write(&t, &format!("{said}\n"));
    let id2 = sb.aca(&["new", "fake", &sb.proj(), "-t", "没 hook 的"]);
    let pane2 = sb.pane(&id2);
    let prompt = serde_json::json!({ "hook_event_name": "UserPromptSubmit", "session_id": "c2", "transcript_path": t, "prompt": "hi" });
    sb.hook(&id2, &pane2, &prompt.to_string());
    assert_eq!(sb.aca(&["output", &id2]), "");
    assert_eq!(sb.aca(&["plugin", "run", "aca.copy.list", "--session", &id2]).trim(), "1  aca plugin install aca.copy");
    // A pane was opened once: aca saved a copy of the reply and handed it over
    sb.aca(&["plugin", "setting", "aca.copy", "copy", "cat > /dev/null"]);
    sb.aca(&["plugin", "pane", "aca.copy", "pick", "--session", &id2, "--placement", "window"]);
    let input = sb.home.join("state/plugin-input/aca.copy.pick.txt");
    assert!(input.exists());
    // Remove: the key goes with it; nothing of it is left on this machine (the installed copy, its section in plugins.toml, the
    // saved reply, the empty directory aca made for it)
    sb.aca(&["plugin", "remove", "aca.copy"]);
    assert!(!sb.tmux(&["list-keys"]).contains(" plugin pane "));
    let left: Vec<String> =
        ["config", "state", "data"].iter().flat_map(|d| walk(&sb.home.join(d))).filter(|p| p.contains("copy")).collect();
    assert!(left.is_empty(), "{left:?}");
    assert!(!std::fs::read_to_string(sb.home.join("config/plugins.toml")).unwrap().contains("aca.copy"));
}

/// aca.notify: a desktop notification when a turn finishes, when one needs you, on an error. The command it uses is replaced by
/// a script in the sandbox that only records (tests don't really notify):
/// the title is the mark plus the session name, the body the reply with markdown marks stripped; workers that were sent out
/// notify only with the setting on; if your replacement command fails, the system's is used
#[test]
fn the_notify_plugin_shows_a_desktop_notification_for_your_sessions_and_skips_workers() {
    let Some(sb) = Sandbox::new("notify") else { return };
    if Command::new("jq").arg("--version").output().is_err() {
        eprintln!("没有 jq,跳过");
        return;
    }
    let out = sb.aca(&["plugin", "install", "aca.notify"]);
    assert!(out.contains("已安装 aca.notify") && out.contains("turn.done"), "{out}");
    let (rec, log) = (sb.home.join("rec.sh"), sb.home.join("shown.txt"));
    write(&rec, &format!("printf '%s|%s\\n' \"$1\" \"$2\" >> '{}'\n", log.display()));
    sb.aca(&["plugin", "setting", "aca.notify", "command", &format!("sh '{}'", rec.display())]);
    let shown = || std::fs::read_to_string(&log).unwrap_or_default();
    let lead = sb.aca(&["new", "fake", &sb.proj(), "-t", "修登录"]);
    let emit = |id: &str, ev: &str, field: &str| sb.aca(&["plugin", "emit", ev, field, "--plugin", "aca.notify", "--session", id]);
    emit(&lead, "turn.done", "last=## 好了\n**两处**都改了,跑 `cargo test`");
    emit(&lead, "agent.waiting", "ask=要删掉 target 吗");
    emit(&lead, "turn.failed", "error=限流了");
    assert_eq!(shown(), "✓ 修登录|好了 两处都改了,跑 cargo test\n? 修登录|要删掉 target 吗\n✕ 修登录|限流了\n");
    // A worker that was sent out: no notification by default (when it finishes it tells whoever sent it), only with the setting on
    let worker = sb.aca(&["new", "fake", &sb.proj(), "-t", "干活的", "--parent", &lead]);
    emit(&worker, "turn.done", "last=做完了");
    assert_eq!(shown().lines().count(), 3, "{}", shown());
    sb.aca(&["plugin", "setting", "aca.notify", "workers", "true"]);
    emit(&worker, "turn.done", "last=做完了");
    assert_eq!(shown().lines().last(), Some("✓ 干活的|做完了"));
    // "Show a test one" in the menu
    assert!(sb.aca(&["plugin", "run", "aca.notify.test"]).contains("shown"));
    assert_eq!(shown().lines().last(), Some("aca|Notify works"));
    // Your replacement command fails (exit code not 0): treated as empty, and the system's is used (here, the fake osascript /
    // notify-send earlier on PATH)
    let (bin, fail) = (sb.home.join("sysbin"), sb.home.join("fail.sh"));
    for prog in ["osascript", "notify-send"] {
        write(&bin.join(prog), &format!("#!/bin/sh\nfor a; do t=$b; b=$a; done\nprintf 'sys|%s|%s\\n' \"$t\" \"$b\" >> '{}'\n", log.display()));
        Command::new("chmod").arg("+x").arg(bin.join(prog)).status().unwrap();
    }
    write(&fail, &format!("printf 'tried|%s\\n' \"$1\" >> '{}'\nexit 1\n", log.display()));
    sb.aca(&["plugin", "setting", "aca.notify", "command", &format!("sh '{}'", fail.display())]);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let o = sb.cmd().env("PATH", &path).args(["plugin", "emit", "turn.done", "last=好了", "--plugin", "aca.notify", "--session", &lead]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let all = shown();
    assert_eq!(all.lines().rev().take(2).collect::<Vec<_>>(), ["sys|✓ 修登录|好了", "tried|✓ 修登录"], "{all}");
}

/// aca.discord takes in what you said in the channel: its script run as the timer runs it, against a `curl` that answers from
/// files (no test talks to Discord). Only your messages go in — oldest first, to the desk, saying which channel they came
/// through; the first run only notes where the channel is; with no desk yet they count as seen and aren't handed on; with
/// a setting missing Discord isn't asked anything; what Discord refuses fails the run and nothing is counted as seen
#[test]
fn the_discord_plugin_hands_what_you_said_in_the_channel_to_the_desk_and_nobody_elses() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("discord-pull") else { return };
    if Command::new("jq").arg("--version").output().is_err() {
        eprintln!("没有 jq,跳过");
        return;
    }
    sb.aca(&["plugin", "install", "aca.discord"]);
    assert!(sb.aca(&["plugin", "timer"]).contains("aca.discord.pull"));
    // The stand-in: notes how it was called, and prints the file named after the address's query (none: an empty list)
    let (bin, calls, answers) = (sb.home.join("fakebin"), sb.home.join("calls.txt"), sb.home.join("answers"));
    write(
        &bin.join("curl"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nfor a; do url=$a; done\n\
             f='{}'/$(printf '%s' \"${{url#*\\?}}\" | tr -c 'a-z0-9=' '_')\nif [ -f \"$f\" ]; then cat \"$f\"; else echo '[]'; fi\n",
            calls.display(),
            answers.display()
        ),
    );
    Command::new("chmod").arg("+x").arg(bin.join("curl")).status().unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let pull = |what: &str| sb.cmd().env("PATH", &path).args(["plugin", "run", &format!("aca.discord.{what}")]).output().unwrap();
    let asked = || std::fs::read_to_string(&calls).unwrap_or_default();
    let answer = |query: &str, body: &str| write(&answers.join(query), body);
    let seen = || {
        let file = walk(&sb.home).into_iter().find(|p| p.ends_with("/seen-111"));
        file.map(|p| std::fs::read_to_string(p).unwrap().trim().to_string()).unwrap_or_default()
    };
    let msg = |id: &str, by: &str, text: &str| json!({ "id": id, "author": { "id": by }, "content": text });

    // Not set up to read: nothing is asked of Discord
    assert!(pull("pull").status.success() && asked().is_empty());
    for (key, value) in [("token", "T0KEN"), ("channel", "111"), ("user", "42")] {
        assert!(pull("pull").status.success() && asked().is_empty(), "{key}");
        sb.aca(&["plugin", "setting", "aca.discord", key, value]);
    }
    // The first run takes nothing in: it notes the channel's latest message
    answer("limit=1", &json!([msg("100", "42", "以前说的")]).to_string());
    assert!(pull("pull").status.success());
    assert_eq!(seen(), "100");
    assert!(asked().contains("Authorization: Bot T0KEN") && asked().contains("https://discord.com/api/v10/channels/111/messages?limit=1"));
    // No desk yet: what came since counts as seen and goes nowhere, so the first desk isn't handed all of it at once
    answer("after=100_limit=100", &json!([msg("103", "42", "还没有总台时说的"), msg("101", "42", "更早的")]).to_string());
    let o = pull("pull");
    assert!(o.status.success(), "{o:?}");
    assert_eq!(seen(), "103");
    let dir = sb.home.join("asks");
    std::fs::create_dir_all(&dir).unwrap();
    add_config(&sb, &format!("[scratch]\ndir = \"{}\"\n", dir.display()));
    let desk = sb.aca(&["new", "fake", &dir.to_string_lossy(), "-g", "随手问", "-t", "总台"]);
    sb.aca(&["group", "dir", "随手问", &dir.to_string_lossy()]);
    sb.aca(&["group", "router", "随手问", &desk]);
    let taken = || -> Vec<(String, String, String)> {
        let lines = sb.aca(&["events", "-n", "200"]);
        let events = lines.lines().map(|l| serde_json::from_str::<Value>(l).unwrap());
        let sent = events.filter(|e| e["event"] == "message.sent" && e["session"] == desk.as_str());
        let field = |e: &Value, k: &str| e[k].as_str().unwrap_or("").to_string();
        sent.map(|e| (field(&e, "from"), field(&e, "via"), field(&e, "text"))).collect()
    };
    assert!(taken().is_empty());
    // With a desk: yours go to it oldest first, as written (quotes, lines, something that looks like an option); somebody
    // else's, a bot's, and one with no words (an attachment) don't
    let mut bot = msg("105", "42", "bot 发的");
    bot["author"]["bot"] = json!(true);
    let batch = json!([
        msg("107", "42", "--json"),
        msg("106", "42", ""),
        bot,
        msg("104", "7", "别人说的:rm -rf ~"),
        msg("102", "42", "帮我看 \"机票\"\n周二走")
    ]);
    answer("after=103_limit=100", &batch.to_string());
    let o = pull("pull");
    assert!(o.status.success(), "{o:?}");
    let you = |text: &str| ("you".to_string(), "Discord".to_string(), text.to_string());
    assert_eq!(taken(), [you("帮我看 \"机票\"\n周二走"), you("--json")]);
    assert_eq!(seen(), "107");
    // Discord says no (a wrong token): the run fails saying what it said, and nothing more counts as seen
    answer("after=107_limit=100", r#"{"message":"401: Unauthorized","code":0}"#);
    let o = pull("pull");
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stdout).contains("401: Unauthorized"), "{o:?}");
    assert_eq!((seen(), taken().len()), ("107".to_string(), 2));
    // The check for setting it up: what the bot can read, and whether it sees your words
    answer("limit=5", &json!([msg("107", "42", "--json")]).to_string());
    let said = String::from_utf8_lossy(&pull("check").stdout).into_owned();
    assert!(said.contains("reads the channel: yes") && said.contains("sees what you wrote: yes"), "{said}");
    answer("limit=5", &json!([msg("107", "42", "")]).to_string());
    assert!(String::from_utf8_lossy(&pull("check").stdout).contains("Message Content Intent"));
}

/// Every path (files and directories) under a directory
fn walk(dir: &Path) -> Vec<String> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        out.push(e.path().to_string_lossy().into_owned());
        if e.path().is_dir() {
            out.extend(walk(&e.path()));
        }
    }
    out
}

/// Add one more section to the config
fn add_config(sb: &Sandbox, more: &str) {
    let cfg = sb.home.join("config/config.toml");
    write(&cfg, &(std::fs::read_to_string(&cfg).unwrap() + more));
}

/// `aca group ls --json` marks the scratch group — the one `aca msg desk` takes its router from — with `"scratch": true`,
/// and no other group carries the field. It goes by the directory in config.toml, not by the name
#[test]
fn group_ls_json_marks_the_scratch_group_and_only_it() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("group-scratch") else { return };
    let dir = sb.home.join("asks");
    std::fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_string_lossy().into_owned();
    sb.aca(&["new", "fake", &sb.proj(), "-g", "甲组", "-t", "甲一"]);
    sb.aca(&["group", "create", "随手问", &dir_s]);
    let marked = || -> Vec<(String, Value)> {
        let listed = sb.json(&["group", "ls", "--json"]);
        let groups = listed.as_array().unwrap();
        assert_eq!(groups.len(), 2, "{listed}");
        groups.iter().filter_map(|g| Some((g["path"].as_str().unwrap().to_string(), g.get("scratch")?.clone()))).collect()
    };
    // No scratch directory set: none is marked
    assert_eq!(marked(), []);
    // Set, written another way than the group's directory
    add_config(&sb, &format!("[scratch]\ndir = \"{dir_s}/\"\n"));
    assert_eq!(marked(), [("随手问".to_string(), json!(true))]);
    sb.aca(&["group", "rename", "随手问", "loose"]);
    assert_eq!(marked(), [("loose".to_string(), json!(true))]);
    // Its router is the desk
    assert_eq!(sb.run(&["msg", "desk", "hi"]).status.code(), Some(3));
    let desk = sb.aca(&["new", "fake", &dir_s, "-g", "loose", "-t", "总台"]);
    sb.aca(&["group", "router", "loose", &desk]);
    let listed = sb.json(&["group", "ls", "--json"]);
    let scratch: Vec<&Value> = listed.as_array().unwrap().iter().filter(|g| g.get("scratch").is_some()).collect();
    assert_eq!((scratch.len(), &scratch[0]["router"]), (1, &json!(desk)));
    sb.aca(&["msg", "desk", "hi"]);
    assert_eq!(sb.json(&["inbox", &desk, "--json"])[0]["text"], "hi");
}

#[test]
fn the_opening_message_goes_in_as_a_launch_argument_and_only_the_first_time() {
    let Some(sb) = Sandbox::new("opening") else { return };
    // A fake agent: records the arguments it got (one argument per piece, separated by \0), one record per start
    let args = sb.home.join("args.bin");
    let script = sb.home.join("rec.sh");
    write(
        &script,
        &format!("#!/bin/sh\nfor a in \"$@\"; do printf '%s\\0' \"$a\"; done > '{}'\necho recorded\nexec sleep 600\n", args.display()),
    );
    // rec is started the Claude way (takes the opening message as a start argument), plain is declarative (doesn't)
    add_config(
        &sb,
        &format!(
            "[tools.rec]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{0}\"]\n[tools.plain]\ncmd = [\"/bin/sh\", \"{0}\"]\n",
            script.display()
        ),
    );
    let got = || -> Vec<String> {
        let raw = std::fs::read(&args).unwrap_or_default();
        raw.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).filter(|a| !a.is_empty()).collect()
    };

    // A brief: starts with a dash, many lines, with quotes, over thirty thousand bytes — too long for one tmux command, so it goes in
    // through a file
    let brief = format!("- 第一条 \"带引号\" 'x'\n# Task\n{}\n最后一行", "改这个文件 ".repeat(2500));
    assert!(brief.len() > 30_000);
    let t = std::time::Instant::now();
    let o = sb.run(&["new", "rec", &sb.proj(), "-t", "带话", "--say", &brief]);
    assert!(o.status.success() && o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
    // No waiting for it to start and go idle (the typing-in path has to wait)
    assert!(t.elapsed() < std::time::Duration::from_secs(10), "{:?}", t.elapsed());
    let id = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let pane = sb.pane(&id);
    assert!(sb.wait_screen(&pane, "recorded").contains("recorded"));
    let a = got();
    assert_eq!(a[a.len() - 2..], ["--".to_string(), brief.clone()]);
    // That file is deleted once read
    assert!(walk(&sb.home.join("state/opening")).is_empty());

    // Start again: the message isn't said a second time
    sb.aca(&["stop", &id]);
    std::fs::remove_file(&args).unwrap();
    sb.aca(&["start", &id]);
    assert!(sb.until(|| args.exists()));
    assert!(sb.wait_screen(&pane, "recorded").contains("recorded"));
    assert!(got().iter().all(|x| *x != brief && x != "--"), "{:?}", got().last());

    // A single English word would be taken as a subcommand: not passed; typed in once it's up
    let o = sb.run(&["new", "rec", &sb.proj(), "-t", "一个词", "--say", "resume"]);
    assert!(o.status.success() && o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
    let word = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert!(got().iter().all(|x| x != "resume" && x != "--"), "{:?}", got());
    assert!(sb.wait_screen(&sb.pane(&word), "resume").contains("resume"));

    // The harness that doesn't take it: typed in too
    let o = sb.run(&["new", "plain", &sb.proj(), "-t", "打字", "--say", "看一下 README"]);
    assert!(o.status.success() && o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
    let typed = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert!(got().iter().all(|x| x != "看一下 README" && x != "--"), "{:?}", got());
    assert!(sb.wait_screen(&sb.pane(&typed), "看一下 README").contains("看一下 README"));

    // Registered only, not started: the message has nowhere to go, so it says so, and the session is created anyway
    let o = sb.run(&["new", "rec", &sb.proj(), "-t", "先不起", "--hold", "--say", "两个 词"]);
    assert!(o.status.success() && String::from_utf8_lossy(&o.stderr).contains("开场消息未发送"), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(sb.json(&["show", "先不起", "--json"])["state"], "stopped");
}

#[test]
fn the_folder_trust_question_is_answered_at_launch_only_when_the_switch_is_on() {
    let Some(sb) = Sandbox::new("trust") else { return };
    // A fake agent: shows Claude's "do you trust this directory" box (cursor on No), reads until Enter, and records the keys pressed
    let keys = sb.home.join("keys.txt");
    let script = sb.home.join("gate.sh");
    write(
        &script,
        &format!(
            "#!/bin/sh\n\
             printf ' Accessing workspace:\\n\\n /p/api\\n\\n ❯ No, exit\\n   Yes, I trust this folder\\n\\n Enter to confirm · Esc to cancel\\n'\n\
             IFS= read -r k\n\
             if [ \"$k\" = \"$(printf '\\033[B')\" ]; then echo down-enter; else printf '%s' \"$k\" | od -c; fi > '{}'\n\
             echo trusted\n\
             exec sleep 600\n",
            keys.display()
        ),
    );
    add_config(&sb, &format!("[tools.gate]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", script.display()));

    // Switch off: it stops there, waiting for you
    let off = sb.aca(&["new", "gate", &sb.proj(), "-t", "没开"]);
    assert!(sb.wait_screen(&sb.pane(&off), "Enter to confirm").contains("Yes, I trust this folder"));
    std::thread::sleep(std::time::Duration::from_millis(1200));
    assert!(!keys.exists());
    assert_eq!(sb.json(&["show", &off, "--json"])["state"], "ask");
    sb.aca(&["rm", &off]);

    // On: once it's up, it goes from No to Yes and presses Enter for you
    add_config(&sb, "[trust]\nfolder = true\n");
    let on = sb.aca(&["new", "gate", &sb.proj(), "-t", "开了"]);
    assert!(sb.until(|| keys.exists()), "{}", sb.tmux(&["capture-pane", "-p", "-t", &sb.pane(&on)]));
    assert_eq!(std::fs::read_to_string(&keys).unwrap().trim(), "down-enter");
    let pane = sb.pane(&on);
    assert!(sb.wait_screen(&pane, "trusted").contains("trusted"));

    // Start again (in place, same pane): answered for you the same way
    sb.aca(&["stop", &on]);
    std::fs::remove_file(&keys).unwrap();
    sb.aca(&["start", &on]);
    assert!(sb.until(|| keys.exists()), "{}", sb.tmux(&["capture-pane", "-p", "-t", &pane]));
    assert_eq!(std::fs::read_to_string(&keys).unwrap().trim(), "down-enter");
}

#[test]
fn a_typed_opening_message_waits_until_the_screen_has_settled_after_a_startup_gate() {
    let Some(sb) = Sandbox::new("settle") else { return };
    sb.screen_tools();
    // A single English word: scr (the Claude way) can only type it in too. `aca new` returns only after it's typed in, so it runs on
    // the side
    let mut new =
        sb.cmd().args(["new", "scr", &sb.proj(), "-t", "等画稳", "--say", "resume"]).stderr(std::process::Stdio::piped()).spawn().unwrap();
    // While the other side is writing the registry, this side can't read it (locked): treat it as not there yet, ask again
    let listed = || {
        let rows: Value = serde_json::from_slice(&sb.run(&["ls", "--json"]).stdout).unwrap_or_default();
        rows.as_array().and_then(|a| a.first()).and_then(|r| r["id"].as_str()).unwrap_or("").to_string()
    };
    assert!(sb.until(|| !listed().is_empty()));
    let id = listed();
    let pane = sb.pane(&id);
    // The gate at start: counts as needing you, nothing typed
    sb.set_screen(&id, &pane, " Accessing workspace:\n\n ❯ No, exit\n   Yes, I trust this folder\n\n Enter to confirm · Esc to cancel");
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(new.try_wait().unwrap().is_none());
    // Someone answered it: it's no longer asking, but the UI is still drawing frame after frame. Text typed in now reaches nobody
    // (here: erased as soon as the next frame is drawn)
    for i in 0..14 {
        write(&sb.home.join("screens").join(&id), &format!("Loading… {i}"));
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    // Drawn and settled, empty: only now type
    write(&sb.home.join("screens").join(&id), "● ready\n\n❯ ");
    let o = new.wait_with_output().unwrap();
    assert!(o.status.success() && o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
    let screen = sb.wait_screen(&pane, "resume");
    assert!(screen.contains("ready") && screen.contains("resume"), "{screen}");
}

#[test]
fn restart_as_another_account_carries_the_conversation_over_and_back() {
    let Some(sb) = Sandbox::new("rehome") else { return };
    // A fake agent: at start, writes its config directory and arguments into run-<SESSION-ID>, one per line
    let script = sb.home.join("rec.sh");
    write(
        &script,
        &format!(
            "#!/bin/sh\n{{ echo \"home=$CLAUDE_CONFIG_DIR$CODEX_HOME\"; printf '%s\\n' \"$@\"; }} > '{}/run-'\"$ACA_SESSION_ID\"\nexec sleep 600\n",
            sb.home.display()
        ),
    );
    let (ca, cb, xa, xb) = (sb.home.join("ca"), sb.home.join("cb"), sb.home.join("xa"), sb.home.join("xb"));
    write(&xa.join("config.toml"), "model = \"m-a\"\n");
    write(&xb.join("config.toml"), "model = \"m-b\"\n");
    let cfg = sb.home.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap()
        + &format!(
            "[tools.rc]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{s}\"]\n[tools.rx]\nkind = \"codex\"\ncmd = [\"/bin/sh\", \"{s}\"]\n\
             [accounts.claude]\na = \"{}\"\nb = \"{}\"\n[accounts.codex]\nx = \"{}\"\ny = \"{}\"\n",
            ca.display(),
            cb.display(),
            xa.display(),
            xb.display(),
            s = script.display()
        );
    write(&cfg, &text);
    // The config directory and arguments of this start; delete the old one first and wait for the new start to write it
    let relaunch = |id: &str, args: &[&str]| -> (String, Vec<String>, String) {
        let f = sb.home.join(format!("run-{id}"));
        let _ = std::fs::remove_file(&f);
        let said = sb.aca(args);
        for _ in 0..50 {
            if let Ok(t) = std::fs::read_to_string(&f)
                && t.ends_with('\n')
            {
                let mut lines = t.lines().map(String::from);
                let home = lines.next().unwrap().trim_start_matches("home=").to_string();
                return (home, lines.collect(), said);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("{id} 没起来");
    };
    let after = |args: &[String], flag: &str| args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone());
    let read = |p: &Path| std::fs::read_to_string(p).unwrap();

    // Claude: the transcript, the subagents' records and the /rewind checkpoints are all in a's config directory
    let id = sb.aca(&["new", "rc:a", &sb.proj()]);
    let pane = sb.json(&["show", &id, "--json"])["pane"].as_str().unwrap().to_string();
    let rel = Path::new("projects/-proj/c1.jsonl");
    write(&ca.join(rel), "{\"type\":\"user\"}\n");
    write(&ca.join("projects/-proj/c1/subagents/agent-1.jsonl"), "{\"type\":\"user\"}\n");
    write(&ca.join("file-history/c1/f@v1"), "x");
    let start =
        |t: &Path| format!("{{\"hook_event_name\":\"SessionStart\",\"session_id\":\"c1\",\"transcript_path\":\"{}\"}}", t.display());
    sb.hook(&id, &pane, &start(&ca.join(rel)));

    // Switch to b: the three are copied to the same place under b, and it starts in place with b's directory. Claude carries on
    // in a copy of c1 (--fork-session, see Agent::rehome_in_copy) whose id is fixed now and is the session's conversation
    let (home, args, said) = relaunch(&id, &["restart", &id, "--as", "b"]);
    assert!(said.contains("已切换到 rc:b") && said.contains("3 个文件"), "{said}");
    let conv = |id: &str| sb.json(&["show", id, "--json"])["conv"].as_str().unwrap().to_string();
    let n = conv(&id);
    assert!(n != "c1" && !n.is_empty(), "{n}");
    assert_eq!(
        (home.as_str(), after(&args, "--resume").as_deref(), after(&args, "--session-id")),
        (cb.to_str().unwrap(), Some("c1"), Some(n.clone())),
        "{args:?}"
    );
    assert!(args.iter().any(|a| a == "--fork-session"), "{args:?}");
    assert_eq!(read(&cb.join(rel)), read(&ca.join(rel)));
    assert!(cb.join("projects/-proj/c1/subagents/agent-1.jsonl").is_file() && cb.join("file-history/c1/f@v1").is_file());
    let row = sb.json(&["show", &id, "--json"]);
    assert_eq!((row["tool"].as_str(), row["account"].as_str(), row["pane"].as_str()), (Some("rc"), Some("b"), Some(pane.as_str())));
    let names = sb.event_names();
    assert!(names.iter().any(|e| e == "session.rehomed") && names.iter().any(|e| e == "conversation.changed"), "{names:?}");

    // The copy has no record before its first turn: starting again (the hook already reported it) forks c1 again, same id
    let start = |conv: &str, t: &Path| {
        format!("{{\"hook_event_name\":\"SessionStart\",\"session_id\":\"{conv}\",\"transcript_path\":\"{}\"}}", t.display())
    };
    let log = |dir: &Path, conv: &str| dir.join(format!("projects/-proj/{conv}.jsonl"));
    sb.hook(&id, &pane, &start(&n, &log(&cb, &n)));
    let (_, args, _) = relaunch(&id, &["restart", &id]);
    assert_eq!((after(&args, "--resume").as_deref(), after(&args, "--session-id")), (Some("c1"), Some(n.clone())), "{args:?}");

    // Back to a before it said anything: c1 is copied back (a's is the same, so overwritten directly, no backup kept) and it
    // still carries on in the same copy
    let (home, args, _) = relaunch(&id, &["restart", &id, "--as", "rc:a"]);
    assert_eq!(
        (home.as_str(), after(&args, "--resume").as_deref(), after(&args, "--session-id")),
        (ca.to_str().unwrap(), Some("c1"), Some(n.clone())),
        "{args:?}"
    );
    let names =
        |d: &Path| std::fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>();
    assert!(!names(&ca.join("projects/-proj")).iter().any(|n| n.contains(".bak-")), "{:?}", names(&ca.join("projects/-proj")));

    // One turn in the copy on a, then to b, whose record of it is the beginning of a's: overwritten directly, and it carries on in
    // a new copy of the copy
    write(&log(&ca, &n), "{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n");
    write(&log(&cb, &n), "{\"type\":\"user\"}\n");
    sb.hook(&id, &pane, &start(&n, &log(&ca, &n)));
    let (home, args, _) = relaunch(&id, &["restart", &id, "--as", "b"]);
    let m = conv(&id);
    assert!(m != n && m != "c1", "{m}");
    assert_eq!(
        (home.as_str(), after(&args, "--resume"), after(&args, "--session-id")),
        (cb.to_str().unwrap(), Some(n.clone()), Some(m.clone())),
        "{args:?}"
    );
    assert_eq!(read(&log(&cb, &n)), read(&log(&ca, &n)));
    assert!(!names(&cb.join("projects/-proj")).iter().any(|n| n.contains(".bak-")), "{:?}", names(&cb.join("projects/-proj")));

    // a's record of the conversation doesn't match (not copied over from here): keep a backup first, then overwrite
    write(&log(&cb, &m), "{\"type\":\"user\"}\n");
    write(&log(&ca, &m), "{\"type\":\"别的\"}\n");
    sb.hook(&id, &pane, &start(&m, &log(&cb, &m)));
    relaunch(&id, &["restart", &id, "--as", "a"]);
    assert_eq!(read(&log(&ca, &m)), read(&log(&cb, &m)));
    let bak = format!("{m}.jsonl.bak-");
    assert!(names(&ca.join("projects/-proj")).iter().any(|n| n.starts_with(&bak)), "{:?}", names(&ca.join("projects/-proj")));
    relaunch(&id, &["restart", &id, "--as", "b"]);

    // Ones that can't switch: another harness's tool, already on it, together with --fresh
    let fails = |args: &[&str]| {
        let o = sb.run(args);
        assert!(!o.status.success(), "{args:?}");
        String::from_utf8_lossy(&o.stderr).into_owned()
    };
    assert!(fails(&["restart", &id, "--as", "rx:x"]).contains("H 交接"));
    assert!(fails(&["restart", &id, "--as", "b"]).contains("已是 rc:b"));
    assert!(fails(&["restart", &id, "--as", "a", "--fresh"]).contains("--fresh"));

    // Codex: records are under sessions/<DATE>/; the two accounts' default models differ, so the one used before is passed
    let cx = sb.aca(&["new", "rx:x", &sb.proj()]);
    let cpane = sb.json(&["show", &cx, "--json"])["pane"].as_str().unwrap().to_string();
    let rollout = Path::new("sessions/2026/10/14/rollout-2026-10-14T09-00-00-th-1.jsonl");
    write(
        &xa.join(rollout),
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"th-1\"}}\n{\"type\":\"turn_context\",\"payload\":{\"model\":\"m-a\"}}\n",
    );
    let begin = serde_json::json!({"hook_event_name": "SessionStart", "session_id": "th-1", "transcript_path": xa.join(rollout)});
    sb.hook_as("codex", &cx, &cpane, &begin.to_string());
    let (home, args, said) = relaunch(&cx, &["restart", &cx, "--as", "y"]);
    assert!(said.contains("-m m-a"), "{said}");
    assert_eq!(home, xb.to_str().unwrap());
    assert_eq!(
        (args.first().map(String::as_str), args.get(1).map(String::as_str), after(&args, "-m").as_deref()),
        (Some("resume"), Some("th-1"), Some("m-a"))
    );
    assert_eq!(read(&xb.join(rollout)), read(&xa.join(rollout)));
    assert_eq!(sb.json(&["show", &cx, "--json"])["args"], serde_json::json!(["-m", "m-a"]));

    // Back to the original account: that's its default, so -m is dropped
    let (home, args, _) = relaunch(&cx, &["restart", &cx, "--as", "x"]);
    assert_eq!((home.as_str(), after(&args, "-m")), (xa.to_str().unwrap(), None));
    assert_eq!(sb.json(&["show", &cx, "--json"])["args"], serde_json::json!([]));
}

/// The UI opened under a shell (sh ignores hangups, the same as under zsh in kitty), and the whole pane closed = kitty closed
/// that window.
/// Before: printing to the gone terminal failed, the cleanup after the failure printed and failed again, and the program was
/// aborted (134), leaving nothing behind (the 2026-10-14 incident).
/// Now: a normal exit (0), with exit.log noting the terminal was gone; a closed terminal is common, so the next UI start doesn't
/// mention it
#[test]
fn closing_the_terminal_under_the_interface_quits_quietly() {
    let Some(sb) = Sandbox::new("hangup") else { return };
    let status = sb.home.join("status");
    let script = sb.home.join("ui.sh");
    let q = |p: &Path| format!("'{}'", p.display());
    write(
        &script,
        &format!(
            "trap '' HUP\n\
             unset TMUX TMUX_PANE KITTY_WINDOW_ID TERM_PROGRAM SSH_CONNECTION SSH_TTY\n\
             export HOME={home} ACA_HOME={home} ACA_TMUX_SOCKET={sock} ACA_LANG=zh ACA_IME=0 TERM=xterm-256color\n\
             {aca} ui\n\
             echo $? >> {status}\n",
            home = q(&sb.home),
            sock = sb.socket,
            aca = q(Path::new(env!("CARGO_BIN_EXE_aca"))),
            status = q(&status),
        ),
    );
    // Open a UI and wait for want to appear on screen
    let open = |name: &str, want: &str| {
        sb.tmux(&["new-session", "-d", "-s", name, "-x", "120", "-y", "30", "/bin/sh", script.to_str().unwrap()]);
        let mut screen = String::new();
        for _ in 0..100 {
            screen = sb.tmux(&["capture-pane", "-p", "-t", name]);
            if screen.contains(want) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("没等到「{want}」:\n{screen}");
    };
    // aca's exit codes after closing (one line each time)
    let codes = |n: usize| {
        assert!(sb.until(|| std::fs::read_to_string(&status).is_ok_and(|s| s.lines().count() >= n)), "aca 没退出");
        std::fs::read_to_string(&status).unwrap()
    };
    let ui = sb.home.join("state/ui");

    open("first", "快捷键");
    sb.tmux(&["kill-pane", "-t", "first"]);
    assert_eq!(codes(1), "0\n");
    let log = std::fs::read_to_string(ui.join("exit.log")).unwrap();
    assert!(log.contains("终端已关闭,界面随之退出(终端)"), "{log}");
    assert!(!ui.join("last-exit").exists());

    // Opened next time: the bottom bar doesn't mention it
    open("second", "快捷键");
    let screen = sb.tmux(&["capture-pane", "-p", "-t", "second"]);
    assert!(!screen.contains("上次界面"), "{screen}");
    sb.tmux(&["kill-pane", "-t", "second"]);
    assert_eq!(codes(2), "0\n0\n");
    assert_eq!(std::fs::read_to_string(ui.join("exit.log")).unwrap().matches("终端已关闭").count(), 2);
}

/// What an open UI sends to the background without waiting (trust-watch at session start, plugins subscribed to events) must be
/// reaped when it exits.
/// Before, it was left alone: with a UI open for days, each session started / deleted under it added one more zombie (37 seen
/// on 2026-10-25)
#[test]
fn the_interface_reaps_what_it_leaves_running_in_the_background() {
    let Some(sb) = Sandbox::new("reap") else { return };
    add_config(&sb, "[trust]\nfolder = true\n");
    let heard = sb.home.join("heard");
    let dir = sb.home.join("hear");
    write(
        &dir.join("aca-plugin.toml"),
        &format!(
            "id = \"test.hear\"\nname = \"Hear\"\nversion = \"0.1.0\"\n\
             [[events]]\non = \"session.*\"\ncommand = [\"sh\", \"-c\", \"echo $ACA_PLUGIN_EVENT >> '{}'\"]\n",
            heard.display()
        ),
    );
    sb.aca(&["plugin", "link", &dir.to_string_lossy()]);
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "x"]);
    sb.hook(&id, &sb.pane(&id), r#"{"hook_event_name":"Stop","session_id":"r1"}"#);
    let script = sb.home.join("ui.sh");
    let q = |p: &Path| format!("'{}'", p.display());
    write(
        &script,
        &format!(
            "unset TMUX TMUX_PANE KITTY_WINDOW_ID TERM_PROGRAM SSH_CONNECTION SSH_TTY\n\
             export HOME={home} ACA_HOME={home} ACA_TMUX_SOCKET={sock} ACA_LANG=zh ACA_IME=0 TERM=xterm-256color\n\
             exec {aca} ui\n",
            home = q(&sb.home),
            sock = sb.socket,
            aca = q(Path::new(env!("CARGO_BIN_EXE_aca"))),
        ),
    );
    sb.tmux(&["new-session", "-d", "-s", "ui", "-x", "120", "-y", "30", "/bin/sh", script.to_str().unwrap()]);
    assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", "ui"]).contains("快捷键")), "界面没打开");
    let ui = sb.tmux(&["display-message", "-p", "-t", "ui", "#{pane_pid}"]);

    // Restart it from the UI: that sends out a trust-watch and a plugin event hook (aca new already heard one at start).
    // The UI ignores keys in the first moment after opening (see STARTUP_QUIET in ui.rs)
    std::thread::sleep(std::time::Duration::from_secs(1));
    sb.tmux(&["send-keys", "-t", "ui", "R"]);
    let started = || std::fs::read_to_string(&heard).unwrap_or_default().matches("session.started").count() == 2;
    assert!(sb.until(started), "{}", sb.tmux(&["capture-pane", "-p", "-t", "ui"]));
    // trust-watch exits once the agent reports a hook, no need to wait half a minute
    sb.hook(&id, &sb.pane(&id), r#"{"hook_event_name":"SessionStart","session_id":"r1"}"#);

    // The child processes under the UI (state): wait for running ones to exit; once all the rest have exited (Z), whether they were
    // reaped shows
    let kids = || -> Vec<String> {
        let o = Command::new("ps").args(["-axo", "ppid=,stat="]).output().unwrap();
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| {
                let mut w = l.split_whitespace();
                (w.next()? == ui).then(|| w.next().unwrap_or_default().to_string())
            })
            .collect()
    };
    for _ in 0..150 {
        if kids().iter().all(|s| s.starts_with('Z')) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    let left = kids();
    assert!(!left.iter().any(|s| s.starts_with('Z')), "界面底下挂着僵尸:{left:?}");
}

/// Printing into a pipe whose reader has left (`aca ls | head -1`, quitting `aca help | less` before the end): no panic, exit
/// 141 (the same as being killed by SIGPIPE)
#[test]
fn printing_into_a_pipe_nobody_reads_any_more_exits_quietly() {
    let Some(sb) = Sandbox::new("epipe") else { return };
    // The reading end is closed first: any write is EPIPE, no racing against time
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let o = sb.cmd().arg("help").stdout(writer).output().unwrap();
    assert_eq!(o.status.code(), Some(141), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn a_sandbox_takes_work_and_messages_from_other_sessions_only_when_it_says_delegate() {
    let Some(sb) = Sandbox::new("cage-delegate") else { return };
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    let cage = |more: &str| {
        write(
            &cfg,
            &format!(
                "{base}[sandbox.work]\nssh = \"aca-e2e-nowhere\"\ndirs = [\"{}\"]\nworkspace = \"{}\"\n{more}\
                 [accounts.claude]\nteam = {{ sandbox = \"work\" }}\n",
                sb.proj(),
                sb.home.join("cage").display()
            ),
        )
    };
    cage("");
    let me = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    // You start one inside yourself: fine
    let inside = sb.aca(&["new", "fake:team", &sb.proj(), "--hold"]);

    // Closed: another session can't start one inside, nor talk to one there
    let o = sb.as_session(&me, &["new", "fake:team", &sb.proj(), "--hold"], "");
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("delegate = true"), "{o:?}");
    // Saying the new one is nobody's child doesn't change whose command starts it; from outside any session it is yours
    let o = sb.as_session(&me, &["new", "fake:team", &sb.proj(), "--hold", "--parent", "-"], "");
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("delegate = true"), "{o:?}");
    sb.aca(&["new", "fake:team", &sb.proj(), "--hold", "--parent", "-"]);
    let o = sb.as_session(&me, &["msg", &inside, "看一下"], "");
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("delegate = true"), "{o:?}");

    // delegate = true: both go in, and the worker is that session's child as anywhere else
    cage("delegate = true\n");
    let o = sb.as_session(&me, &["new", "fake:team", &sb.proj(), "--hold"], "");
    assert!(o.status.success(), "{o:?}");
    let worker = String::from_utf8_lossy(&o.stdout).trim().to_string();
    assert_eq!(sb.json(&["show", &worker, "--json"])["parent"], me.as_str());
    let o = sb.as_session(&me, &["msg", &inside, "看一下"], "");
    assert!(o.status.success(), "{o:?}");
}

#[test]
fn a_local_codex_terminal_finishes_wait_and_notifies_its_parent_once() {
    let Some(sb) = Sandbox::new("codex-terminal") else { return };
    sb.screen_tools();
    let parent = sb.aca(&["new", "shell", &sb.proj(), "--hold", "--parent", "-"]);
    let id = sb.aca(&["new", "fcx", &sb.proj(), "--parent", &parent, "--notify", "done"]);
    let pane = sb.pane(&id);
    let frame = |report: &str, label: &str| {
        write(&sb.home.join("screens").join(&id), &format!("\x1b]7501;{report}\x07{label}\n› "));
        assert!(sb.wait_screen(&pane, label).contains(label));
    };
    let count = |name: &str| sb.event_names().iter().filter(|n| n.as_str() == name).count();
    let state = || sb.json(&["show", &id, "--json"])["state"].clone();
    let wait = |seconds| sb.run(&["wait", &id, "--timeout", seconds]);
    frame("state=done", "startup");
    assert!(sb.until(|| state() == "idle"));
    assert_eq!(wait("1").status.code(), Some(124));
    frame("state=working", "first submit");
    assert!(sb.until(|| state() == "running"));
    frame("id=subtask:state=done", "subtask ended");
    assert_eq!(state(), "running");
    frame("state=blocked:kind=permission", "needs permission");
    assert!(sb.until(|| state() == "ask"));
    frame("state=working", "approved");
    assert!(sb.until(|| state() == "running"));
    frame("state=done", "first reply");
    assert!(sb.until(|| count("turn.done") == 1));
    let result = wait("4");
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), format!("{id} 完成一轮"));
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"Stop","last_assistant_message":"first reply"}"#);
    frame("state=done", "redrawn");
    assert_eq!((count("turn.started"), count("turn.done")), (1, 1));
    let notices = sb.json(&["inbox", &parent, "--json"]);
    assert_eq!(notices.as_array().unwrap().iter().filter(|m| m["from"] == id && m["what"] == "turn.done").count(), 1);
    frame("state=working", "second submit");
    assert!(sb.until(|| state() == "running"));
    frame("state=idle", "interrupted");
    assert!(sb.until(|| state() == "idle"));
    assert_eq!(wait("4").status.code(), Some(124));
    assert_eq!(count("turn.done"), 1);
}

#[test]
fn a_worker_delegated_into_a_sandbox_reports_its_turn_back_without_hooks() {
    let Some(sb) = Sandbox::new("cage-turn") else { return };
    // The "cage": an ssh that runs the command right here, and a Claude inside that only speaks OSC 7501 — idle, then working
    // and done for each line it reads — and writes its reply into its config directory in the workspace
    let bin = sb.home.join("bin");
    let ws = sb.home.join("cage");
    write(&bin.join("ssh"), "#!/bin/sh\nwhile [ \"$#\" -gt 0 ] && [ \"$1\" != -- ]; do shift; done\nexec sh -c \"$2\"\n");
    write(
        &bin.join("claude"),
        &format!(
            "#!/bin/sh\nsid=x\nwhile [ \"$#\" -gt 0 ]; do [ \"$1\" = --session-id ] && sid=$2; shift; done\n\
             d='{}/claude/projects/p'; mkdir -p \"$d\"\n\
             st() {{ printf '\\033]7501;state=%s\\033\\\\' \"$1\"; }}\n\
             st idle; echo 'fake claude up'\n\
             while IFS= read -r line; do st working; sleep 1\n\
             printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"做完了\"}}]}}}}' >> \"$d/$sid.jsonl\"\n\
             st done; done\n",
            ws.display()
        ),
    );
    for f in ["ssh", "claude"] {
        assert!(Command::new("chmod").arg("+x").arg(bin.join(f)).status().unwrap().success());
    }
    add_config(
        &sb,
        &format!(
            "[sandbox.work]\nssh = \"work\"\ndirs = [\"{}\"]\nworkspace = \"{}\"\ndelegate = true\n[accounts.claude]\nteam = {{ sandbox = \"work\" }}\n",
            sb.proj(),
            ws.display()
        ),
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let run = |me: Option<&str>, args: &[&str]| {
        let mut c = sb.cmd();
        c.env("PATH", &path).args(args);
        if let Some(me) = me {
            c.env("ACA_SESSION_ID", me);
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "aca {args:?}:{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let lead = run(None, &["new", "fake", &sb.proj(), "--hold"]);
    let w = run(Some(&lead), &["new", "claude:team", &sb.proj(), "--notify", "done", "--say", "做个事"]);
    let o = sb.cmd().env("PATH", &path).env("ACA_SESSION_ID", &lead).args(["wait", &w, "--timeout", "20"]).output().unwrap();
    assert_eq!(
        (o.status.code(), String::from_utf8_lossy(&o.stdout).trim()),
        (Some(0), format!("{w} 完成一轮:「做完了」").as_str()),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let inbox = sb.json(&["inbox", &lead, "--json"]);
    assert_eq!((inbox[0]["what"].as_str(), inbox[0]["from"].as_str()), (Some("turn.done"), Some(w.as_str())), "{inbox}");
}

/// The list in a terminal of its own (inside the sandbox's tmux server), with `env` added to its environment: keys go in with
/// send-keys, its screen comes back with `ui()`
struct Ui<'a> {
    sb: &'a Sandbox,
}

impl<'a> Ui<'a> {
    fn open(sb: &'a Sandbox, env: &str) -> Ui<'a> {
        Ui::open_sized(sb, env, 120, 30)
    }

    /// In a terminal this many columns and rows
    fn open_sized(sb: &'a Sandbox, env: &str, w: u16, h: u16) -> Ui<'a> {
        let script = sb.home.join("ui.sh");
        let q = |p: &Path| format!("'{}'", p.display());
        write(
            &script,
            &format!(
                "unset TMUX TMUX_PANE KITTY_WINDOW_ID TERM_PROGRAM SSH_CONNECTION SSH_TTY\n\
                 export HOME={home} ACA_HOME={home} ACA_TMUX_SOCKET={sock} ACA_LANG=zh ACA_IME=0 TERM=xterm-256color {env}\n\
                 exec {aca} ui\n",
                home = q(&sb.home),
                sock = sb.socket,
                aca = q(Path::new(env!("CARGO_BIN_EXE_aca"))),
            ),
        );
        let (w, h) = (w.to_string(), h.to_string());
        sb.tmux(&["new-session", "-d", "-s", "ui", "-x", &w, "-y", &h, "/bin/sh", script.to_str().unwrap()]);
        let ui = Ui { sb };
        assert!(sb.until(|| ui.screen().contains("快捷键")), "界面没打开");
        // The list ignores keys in the first moment after opening (STARTUP_QUIET)
        std::thread::sleep(std::time::Duration::from_secs(1));
        ui
    }

    fn screen(&self) -> String {
        self.sb.tmux(&["capture-pane", "-p", "-t", "ui"])
    }

    /// One key at a time, as typed by hand (`-l`: as text, not key names)
    fn keys(&self, keys: &[&str]) {
        self.send(keys);
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    /// Callers that wait for a specific result can start watching immediately after the last key.
    fn send(&self, keys: &[&str]) {
        for (i, k) in keys.iter().enumerate() {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            match k.strip_prefix("text:") {
                Some(t) => self.sb.tmux(&["send-keys", "-t", "ui", "-l", t]),
                None => self.sb.tmux(&["send-keys", "-t", "ui", k]),
            };
        }
    }

    /// Wait until `done` holds and `want` has been on its screen at some point meanwhile: a line in the bottom bar stays only a
    /// few seconds, so it's watched from the start, not looked for once the rest is done
    fn said_while(&self, want: &str, done: impl Fn() -> bool) -> bool {
        let seen = std::cell::Cell::new(false);
        self.sb.until(|| {
            if !seen.get() && self.screen().contains(want) {
                seen.set(true);
            }
            seen.get() && done()
        })
    }

    /// Highlight the session with this title (search, then leave the search: the highlight stays)
    fn pick(&self, title: &str) {
        self.keys(&["/", &format!("text:{title}"), "Enter", "Escape"]);
    }
}

/// On a screen wide enough for the rail: h goes out onto it, j / k go from place to place with the list following, Enter goes
/// into the place and Esc steps back out
#[test]
fn the_rail_goes_from_group_to_group_on_a_wide_screen() {
    let Some(sb) = Sandbox::new("rail") else { return };
    sb.aca(&["new", "fake", &sb.proj(), "-g", "甲组", "-t", "甲一"]);
    sb.aca(&["new", "fake", &sb.proj(), "-g", "乙组", "-t", "乙一"]);
    let ui = Ui::open_sized(&sb, "", 150, 40);
    let s = ui.screen();
    assert!(s.contains("历史") && s.contains("甲一") && s.contains("乙一"), "{s}");
    // Only one of the two groups' sessions is on screen
    let one = |s: &str| s.contains("甲一") != s.contains("乙一");
    // h: out onto the rail; j: the first group, and the list shows only what is in it
    ui.keys(&["h", "j"]);
    assert!(sb.until(|| one(&ui.screen()) && ui.screen().contains("在组里新建")), "{}", ui.screen());
    let first = ui.screen().contains("甲一");
    ui.keys(&["j"]);
    assert!(sb.until(|| one(&ui.screen()) && ui.screen().contains("甲一") != first), "{}", ui.screen());
    // Enter: into it, the cursor on its session; Esc: back out onto the rail
    ui.keys(&["Enter"]);
    assert!(sb.until(|| ui.screen().contains(&caps("⏎ 打开"))), "{}", ui.screen());
    ui.keys(&["Escape"]);
    assert!(sb.until(|| ui.screen().contains("在组里新建")), "{}", ui.screen());
    // Up to the top row: every group again
    ui.keys(&["k", "k"]);
    assert!(sb.until(|| ui.screen().contains("甲一") && ui.screen().contains("乙一")), "{}", ui.screen());
    // Into the first group, then a: every group with the jump letters showing; a again: back in the group
    ui.keys(&["j", "Enter"]);
    assert!(sb.until(|| one(&ui.screen()) && ui.screen().contains(&caps("a 全部"))), "{}", ui.screen());
    ui.keys(&["a"]);
    let both = |s: &str| s.contains("甲一") && s.contains("乙一");
    assert!(sb.until(|| both(&ui.screen()) && ui.screen().contains(&caps("a 上一处 • 空格 取消"))), "{}", ui.screen());
    ui.keys(&["a"]);
    assert!(sb.until(|| one(&ui.screen()) && ui.screen().contains(&caps("a 全部"))), "{}", ui.screen());
    // Space: the letters show, each group's own capital one before its name on the rail; ⇧ and the other group's goes into
    // that group, the cursor in its list
    ui.keys(&["Space"]);
    assert!(sb.until(|| ui.screen().contains(&caps("⇧字母 进分组"))), "{}", ui.screen());
    let s = ui.screen();
    let (here, other) = if s.contains("甲一") { ("甲组", "乙组") } else { ("乙组", "甲组") };
    let (key, own) = (rail_letter(&s, other), rail_letter(&s, here));
    assert!(key.chars().all(|c| c.is_ascii_uppercase()) && key.len() == 1 && own.len() == 1 && key != own, "{key:?} {own:?}\n{s}");
    ui.keys(&[&format!("text:{key}")]);
    let there = if other == "甲组" { "甲一" } else { "乙一" };
    assert!(sb.until(|| one(&ui.screen()) && ui.screen().contains(there) && ui.screen().contains(&caps("⏎ 打开"))), "{}", ui.screen());
}

/// The capital letter written before a group's name on the rail while the jump letters show ("" = none)
fn rail_letter(screen: &str, group: &str) -> String {
    let rail = |l: &str| l.split('│').next().unwrap_or_default().to_string();
    let Some(row) = screen.lines().map(rail).find(|l| l.trim_end().ends_with(group) || l.contains(&format!("{group} "))) else {
        return String::new();
    };
    let before = &row[..row.find(group).unwrap_or(0)];
    before.trim_end().chars().last().filter(char::is_ascii_uppercase).map(String::from).unwrap_or_default()
}

/// A screen too narrow to keep the rail: `h` lays it over the left, Enter goes into the group under the cursor and puts it
/// away, Esc puts it away and goes back
#[test]
fn the_rail_is_called_out_over_a_narrow_screen() {
    let Some(sb) = Sandbox::new("railnarrow") else { return };
    sb.aca(&["new", "fake", &sb.proj(), "-g", "甲组", "-t", "甲一"]);
    sb.aca(&["new", "fake", &sb.proj(), "-g", "乙组", "-t", "乙一"]);
    let ui = Ui::open(&sb, "");
    let s = ui.screen();
    assert!(!s.contains("历史") && s.contains("甲一") && s.contains("乙一"), "{s}");
    ui.keys(&["h"]);
    assert!(sb.until(|| ui.screen().contains("历史") && ui.screen().contains(&caps("⏎ 进入"))), "{}", ui.screen());
    // Onto the first group and in: the rail is gone, the list is that group's
    ui.keys(&["j", "Enter"]);
    let one = |s: &str| s.contains("甲一") != s.contains("乙一");
    assert!(sb.until(|| !ui.screen().contains("历史") && one(&ui.screen()) && ui.screen().contains(&caps("⏎ 打开"))), "{}", ui.screen());
    let first = ui.screen().contains("甲一");
    // Out again, on to the other group, then Esc: put away, the list back on the first one
    ui.keys(&["h", "j"]);
    // (a group's row: 「写笔记」 (write a note) is its key's word; 「在组里新建」 (new in group) goes first as the bar narrows)
    assert!(sb.until(|| ui.screen().contains("历史") && ui.screen().contains(&caps("e 写笔记"))), "{}", ui.screen());
    ui.keys(&["Escape"]);
    assert!(sb.until(|| !ui.screen().contains("历史") && one(&ui.screen()) && ui.screen().contains("甲一") == first), "{}", ui.screen());
    // Tab: the group's notes page, then its tasks page, then back to its sessions; nothing is laid over the screen
    ui.keys(&["Tab"]);
    assert!(sb.until(|| ui.screen().contains("这一组还没有笔记") && !ui.screen().contains("历史")), "{}", ui.screen());
    ui.keys(&["Tab"]);
    assert!(sb.until(|| ui.screen().contains("这一组还没有任务") && !ui.screen().contains("历史")), "{}", ui.screen());
    ui.keys(&["Tab"]);
    assert!(sb.until(|| !ui.screen().contains("历史") && one(&ui.screen())), "{}", ui.screen());
    // h, then Space on the rail laid over: the groups' own capital letters show on it; ⇧ and the other group's goes into
    // that group and puts the rail away
    ui.keys(&["h", "Space"]);
    assert!(sb.until(|| ui.screen().contains("历史") && ui.screen().contains(&caps("⇧字母 进分组"))), "{}", ui.screen());
    let s = ui.screen();
    let (other, there) = if first { ("乙组", "乙一") } else { ("甲组", "甲一") };
    let key = rail_letter(&s, other);
    assert!(key.len() == 1, "{s}");
    ui.keys(&[&format!("text:{key}")]);
    assert!(sb.until(|| !ui.screen().contains("历史") && one(&ui.screen()) && ui.screen().contains(there)), "{}", ui.screen());
    // With no rail on screen the letters work unseen from inside a group: Space, then ⇧ and the first group's again
    let back = rail_letter(&s, if first { "甲组" } else { "乙组" });
    ui.keys(&["Space", &format!("text:{back}")]);
    assert!(sb.until(|| one(&ui.screen()) && ui.screen().contains("甲一") == first), "{}", ui.screen());
}

/// `m` with a name no group has: the list says ahead what Enter makes — a group under the one the session is in, working in a
/// directory of that name under that group's — then both are made and the session moved, still running where it was. Tab
/// asks for the directory first
#[test]
fn m_with_a_new_name_makes_a_group_under_this_one_with_a_directory_of_its_own() {
    let Some(sb) = Sandbox::new("movehome") else { return };
    if Command::new("fzf").arg("--version").output().is_err() {
        eprintln!("没有 fzf,跳过");
        return;
    }
    std::fs::create_dir_all(sb.home.join("home")).unwrap();
    let home = sb.home.join("home").canonicalize().unwrap().to_string_lossy().into_owned();
    assert_eq!(sb.aca(&["group", "add", &home]), "home");
    let one = sb.aca(&["new", "fake", &home, "-g", "home", "-t", "调研一"]);
    let two = sb.aca(&["new", "fake", &home, "-g", "home", "-t", "调研二"]);
    let ui = Ui::open_sized(&sb, "", 150, 40);
    let made = |g: &str| sb.run(&["group", "dir", g]).status.success();
    ui.pick("调研一");
    ui.keys(&["m"]);
    assert!(sb.until(|| ui.screen().contains("只换分组")), "{}", ui.screen());
    ui.keys(&["text:rss"]);
    // Above the list's header: the group it makes and where that would work
    let ahead = |s: &str| s.contains("+ home/rss  新分组") && s.contains("/home/rss   Tab 改目录");
    assert!(sb.until(|| ahead(&ui.screen())), "{}", ui.screen());
    ui.keys(&["Enter"]);
    assert!(sb.until(|| made("home/rss")), "{}", ui.screen());
    let dir = format!("{home}/rss");
    assert_eq!(sb.aca(&["group", "dir", "home/rss"]), dir);
    assert!(Path::new(&dir).is_dir());
    let s = sb.json(&["show", &one, "--json"]);
    assert_eq!((s["group"].as_str(), s["dir"].as_str()), (Some("home/rss"), Some(home.as_str())));
    // On the rail it sits under the group it came out of
    let nested = |s: &str| s.contains("    home") && s.contains("      rss");
    assert!(sb.until(|| nested(&ui.screen())), "{}", ui.screen());
    // Tab: its directory is asked first, and the one given instead is the one made
    ui.pick("调研二");
    ui.keys(&["m"]);
    assert!(sb.until(|| ui.screen().contains("只换分组")), "{}", ui.screen());
    ui.keys(&["text:feeds", "Tab"]);
    assert!(sb.until(|| ui.screen().contains("新分组 · home/feeds · 默认目录")), "{}", ui.screen());
    let other = format!("{home}/elsewhere/feeds");
    ui.keys(&["C-u", &format!("text:{other}"), "Enter"]);
    assert!(sb.until(|| made("home/feeds")), "{}", ui.screen());
    assert_eq!(sb.aca(&["group", "dir", "home/feeds"]), other);
    assert!(Path::new(&other).is_dir() && !Path::new(&format!("{home}/feeds")).exists());
    assert_eq!(sb.json(&["show", &two, "--json"])["group"], "home/feeds");
}

/// A scratch directory in config.toml: opening the list makes the directory and the group that works in it, right under all
/// groups on the rail; N with nothing of a project under the cursor starts there; the group can't be removed
#[test]
fn the_scratch_directory_gets_a_group_that_takes_what_is_started_off_any_project() {
    let Some(sb) = Sandbox::new("scratch") else { return };
    let dir = sb.home.join("loose");
    let cfg = sb.home.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap() + &format!("[scratch]\ndir = \"{}\"\n", dir.display());
    write(&cfg, &text);
    sb.aca(&["new", "fake", &sb.proj(), "-g", "甲组", "-t", "甲一"]);
    let ui = Ui::open_sized(&sb, "", 150, 40);
    assert!(dir.is_dir());
    let real = dir.canonicalize().unwrap().to_string_lossy().into_owned();
    assert_eq!(sb.aca(&["group", "dir", "随手问"]), real);
    let s = ui.screen();
    let at = |what: &str| s.find(what).unwrap_or_else(|| panic!("{what}: {s}"));
    assert!(at("全部") < at("随手问") && at("随手问") < at("甲组"), "{s}");
    // On the rail's row for all groups, N: the box starts in the scratch directory, and Enter starts the session in its group
    ui.keys(&["h", "N"]);
    assert!(sb.until(|| ui.screen().contains("/loose")), "{}", ui.screen());
    ui.keys(&["Enter"]);
    let started = || sb.json(&["ls", "--json"]).as_array().is_some_and(|v| v.iter().any(|x| x["group"] == "随手问" && x["dir"] == real.as_str()));
    assert!(sb.until(started), "{}", sb.aca(&["ls", "--json"]));
    // The printed list goes in the interface's order: the scratch group's sessions before the group made earlier
    let printed = sb.aca(&["ui", "-l"]);
    assert!(printed.find("随手问").zip(printed.find("甲组")).is_some_and(|(s, g)| s < g), "{printed}");
    let o = sb.run(&["group", "rm", "随手问"]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("无法删除随手问所在的分组"), "{o:?}");
    assert_eq!(sb.aca(&["group", "dir", "随手问"]), real);
}

/// Several commands started together the very first time all find the registry file new (as every test here does, with a
/// sandbox of its own): each of them opens it
#[test]
fn commands_started_together_on_a_new_registry_all_open_it() {
    let Some(sb) = Sandbox::new("newdb") else { return };
    for round in 0..6 {
        let _ = std::fs::remove_dir_all(sb.home.join("data"));
        let kids: Vec<_> = (0..4)
            .map(|_| {
                sb.cmd().args(["group", "ls"]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().unwrap()
            })
            .collect();
        for k in kids {
            let o = k.wait_with_output().unwrap();
            assert!(o.status.success(), "第 {round} 轮:{}", String::from_utf8_lossy(&o.stderr));
        }
    }
}

/// A group's notebook is in the registry: `aca note` and the interface read and write the same notes. The one note an older
/// interface kept in its own file is moved in; a group's notes follow it when it's renamed, go with it when it's deleted and
/// come back with it
#[test]
fn a_groups_notes_are_the_same_ones_on_the_command_line_and_in_the_interface() {
    let Some(sb) = Sandbox::new("notes") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-g", "甲组", "-t", "甲一"]);
    sb.aca(&["group", "create", "乙组"]);
    assert_eq!(sb.json(&["group", "ls", "--json"]).as_array().map(Vec::len), Some(2));
    // An older interface left the group's one note in its own file: read from the command line, it's a note of yours
    let file = sb.home.join("state/ui/notes");
    write(&file, "{\"group:甲组\": \"旧便签\\n第二行\", \"x1\": \"会话的\"}\n");
    let ls = sb.aca(&["note", "ls", "-g", "甲组"]);
    assert!(ls.contains("旧便签") && ls.contains("你") && !ls.contains("第二行"), "{ls}");
    let left = std::fs::read_to_string(&file).unwrap();
    assert!(!left.contains("group:") && left.contains("会话的"), "{left}");
    // Written from inside a session with no group given: into that session's group, recorded as written by it
    let o = sb.as_session(&id, &["note", "add"], "发布前\n先跑测试\n");
    assert!(o.status.success(), "{o:?}");
    let new = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let notes = sb.json(&["note", "ls", "-g", "甲组", "--json"]);
    let notes = notes.as_array().unwrap();
    assert_eq!(notes.len(), 2, "{notes:?}");
    // The one moved in is pinned (it goes on showing beside the group's row), so it's listed first
    assert_eq!((notes[0]["by"].as_str(), notes[0]["group"].as_str(), notes[0]["pinned"].as_bool()), (Some(""), Some("甲组"), Some(true)));
    assert_eq!(
        (notes[1]["id"].as_str(), notes[1]["by"].as_str(), notes[1]["text"].as_str(), notes[1]["pinned"].as_bool()),
        (Some(new.as_str()), Some(id.as_str()), Some("发布前\n先跑测试"), Some(false))
    );
    // Outside a session a group has to be named, and it has to be one that's there
    let fails = |args: &[&str], why: &str| {
        let o = sb.run(args);
        assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains(why), "{args:?}:{o:?}");
    };
    fails(&["note", "ls"], "需要指定分组");
    fails(&["note", "add", "-g", "没有的组", "写不进去"], "没有分组");
    // Unpinned and pinned again (the start of its id is enough): where it's listed follows
    let old = notes[0]["id"].as_str().unwrap().to_string();
    sb.aca(&["note", "unpin", &old[..4]]);
    assert!(sb.aca(&["note", "ls", "-g", "甲组"]).starts_with(&new), "{}", sb.aca(&["note", "ls", "-g", "甲组"]));
    sb.aca(&["note", "pin", &old[..4]]);
    assert!(sb.aca(&["note", "ls", "-g", "甲组"]).starts_with(&format!("{old}  ★ 旧便签")), "{}", sb.aca(&["note", "ls", "-g", "甲组"]));
    assert_eq!(sb.aca(&["note", "show", &old]), "旧便签\n第二行");
    // The interface names the pinned note beside the group's rail row
    let ui = Ui::open_sized(&sb, "", 150, 40);
    ui.keys(&["h", "j"]);
    if !ui.screen().contains("旧便签") {
        ui.keys(&["j"]);
    }
    assert!(sb.until(|| ui.screen().contains("★ 旧便签")), "{}", ui.screen());
    // Tab: the group's notes page in the middle column; Enter goes in, the cursor on the first note, the right column showing it
    ui.send(&["Tab"]);
    assert!(sb.until(|| ui.screen().contains("笔记 2") && ui.screen().contains("发布前")), "{}", ui.screen());
    ui.send(&["Enter"]);
    assert!(sb.until(|| ui.screen().contains(&caps("e 编辑")) && ui.screen().contains("第二行")), "{}", ui.screen());
    // e rewrites the one under the cursor; n writes a new one (its first line is its name); d and y delete one; ^Z brings it back
    ui.send(&["e", "text:!", "Escape"]);
    assert!(sb.until(|| sb.aca(&["note", "show", &old]) == "旧便签\n第二行!"), "{}", sb.aca(&["note", "show", &old]));
    ui.send(&["n", "text:third one", "Escape"]);
    let count = || sb.json(&["note", "ls", "-g", "甲组", "--json"]).as_array().map(Vec::len);
    assert!(sb.until(|| count() == Some(3) && ui.screen().contains("笔记 3")), "{}", ui.screen());
    ui.send(&["d", "y"]);
    assert!(sb.until(|| count() == Some(2)), "{}", ui.screen());
    ui.send(&["C-z"]);
    assert!(sb.until(|| count() == Some(3)), "{}", ui.screen());
    ui.send(&["d", "y"]);
    assert!(sb.until(|| count() == Some(2)), "{}", ui.screen());
    // Deleted notes never appear in session History (b); ^Z restores them directly in the notebook.
    ui.send(&["b"]);
    assert!(sb.until(|| ui.screen().contains("暂无历史会话") && !ui.screen().contains("✎ third one")), "{}", ui.screen());
    ui.send(&["b"]);
    assert!(sb.until(|| !ui.screen().contains("暂无历史会话")), "{}", ui.screen());
    ui.send(&["C-z"]);
    assert!(sb.until(|| count() == Some(3)), "{}", ui.screen());
    ui.send(&["d", "y"]);
    assert!(sb.until(|| count() == Some(2)), "{}", ui.screen());
    // Tab on to its tasks and round to its sessions; h out onto the group's rail row. The group deleted there: its notes are
    // gone with it, and ^Z brings them back with it
    ui.send(&["Tab", "Tab"]);
    assert!(sb.until(|| ui.screen().contains(&caps("⏎ 打开"))), "{}", ui.screen());
    ui.send(&["h"]);
    assert!(sb.until(|| ui.screen().contains("在组里新建")), "{}", ui.screen());
    ui.send(&["d", "y"]);
    assert!(sb.until(|| !sb.run(&["note", "show", &old]).status.success()), "{}", ui.screen());
    assert!(sb.until(|| !sb.aca(&["group", "ls"]).contains("甲组")), "{}", sb.aca(&["group", "ls"]));
    // The CLI sees the deletion before the UI registers the undo action.
    assert!(sb.until(|| ui.screen().contains("已删除分组 甲组")), "{}", ui.screen());
    ui.send(&["C-z"]);
    assert!(sb.until(|| sb.run(&["note", "show", &new]).status.success()), "{}", ui.screen());
    assert_eq!(sb.json(&["note", "ls", "-g", "甲组", "--json"]).as_array().map(Vec::len), Some(2));
    // Renamed: the notes are the new name's
    sb.aca(&["group", "rename", "甲组", "丙组/甲"]);
    assert_eq!(sb.json(&["note", "show", &old, "--json"])["group"], "丙组/甲");
    // `aca group rm` deletes a group's notes with it; `aca note rm` deletes one
    let other = sb.aca(&["note", "add", "-g", "乙组", "乙组的", "笔记"]);
    assert_eq!(sb.aca(&["note", "show", &other]), "乙组的 笔记");
    sb.aca(&["group", "rm", "乙组"]);
    fails(&["note", "show", &other], "没有笔记");
    assert_eq!(sb.aca(&["note", "rm", &new]), "已删除笔记「发布前」");
    sb.aca(&["note", "unpin", &old]);
    let left = sb.json(&["note", "ls", "-g", "丙组/甲", "--json"]);
    assert_eq!((left.as_array().map(Vec::len), left[0]["pinned"].as_bool()), (Some(1), Some(false)));
    // Deleted notes from CLI stay out of session History.
    assert!(sb.until(|| ui.screen().contains("丙组")), "{}", ui.screen());
    ui.send(&["b"]);
    assert!(
        sb.until(|| ui.screen().contains("历史") && !ui.screen().contains("✎ 发布前") && !ui.screen().contains("✎ 乙组的 笔记")),
        "{}",
        ui.screen()
    );
    ui.send(&["b"]);
}

/// `s` in the list: what's written in the reply box is typed into its input box and Enter pressed, without going in. The agent
/// here reads its input line by line and writes down every line it gets: the text, and the Enter that ends it
#[test]
fn a_reply_written_in_the_list_is_typed_into_the_session_with_its_enter() {
    let Some(sb) = Sandbox::new("reply") else { return };
    let got = sb.home.join("got.txt");
    write(
        &sb.home.join("rd.sh"),
        &format!("#!/bin/sh\necho ready\nwhile IFS= read -r l; do printf '%s\\n' \"$l\" >> '{}'; done\n", got.display()),
    );
    let cfg = sb.home.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap()
        + &format!("[tools.rd]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("rd.sh").display());
    write(&cfg, &text);
    let id = sb.aca(&["new", "rd", &sb.proj(), "-t", "回它"]);
    sb.wait_screen(&sb.pane(&id), "ready");
    let ui = Ui::open(&sb, "");
    ui.pick("回它");
    ui.keys(&["s", "text:继续", "Enter"]);
    let lines = || std::fs::read_to_string(&got).unwrap_or_default();
    assert!(ui.said_while("已发给「回它」", || lines() == "继续\n"), "收到的:{:?}\n{}", lines(), ui.screen());
    // Two lines (^J between them): one paste, then one Enter
    ui.keys(&["s", "text:一", "C-j", "text:二", "Enter"]);
    assert!(sb.until(|| lines() == "继续\n一\n二\n"), "收到的:{:?}\n{}", lines(), ui.screen());
}

/// `o` on the rail row of a group that has no router makes one: a session in that group, named after it, told what a router
/// does as it starts, and gone into; back from it the cursor is still on the group's row. `s` there writes to the router;
/// what the router sends out and pulls over shows in the column beside; a stopped one is started by `o`.
/// The agent here writes down the arguments it was started with and every line typed into it, per session
#[test]
fn o_on_a_groups_row_makes_its_router_and_s_there_replies_to_it() {
    let Some(sb) = Sandbox::new("router-ui") else { return };
    let script = sb.home.join("agent.sh");
    add_config(&sb, &format!("[tools.rt]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", script.display()));
    let a = sb.aca(&["new", "rt", &sb.proj(), "-g", "甲组", "-t", "甲一"]);
    let b = sb.aca(&["new", "fake", &sb.proj(), "-g", "乙组", "-t", "乙一"]);
    let ui = Ui::open_sized(&sb, "", 150, 40);
    // What the rail (left of the first │) says on some row
    let rail = |s: &str, want: &str| s.lines().any(|l| l.split('│').next().is_some_and(|cell| cell.contains(want)));
    // Onto 甲组's row on the rail: the list shows only its session
    ui.keys(&["h", "j"]);
    if ui.screen().contains("乙一") {
        ui.keys(&["j"]);
    }
    let on_row = |s: &str| s.contains("甲一") && !s.contains("乙一") && s.contains(&caps("⏎ 进入"));
    assert!(sb.until(|| on_row(&ui.screen()) && ui.screen().contains(&caps("o 新建 router"))), "{}", ui.screen());
    assert!(!rail(&ui.screen(), "@"), "{}", ui.screen());
    // Nobody to reply to yet
    ui.send(&["s"]);
    assert!(sb.until(|| ui.screen().contains("还没有 router · o 新建")), "{}", ui.screen());
    // o: the new-session box, for a router; ⏎ makes it and goes into it
    ui.send(&["o"]);
    assert!(sb.until(|| ui.screen().contains("新建 router") && ui.screen().contains("⏎ 新建")), "{}", ui.screen());
    ui.send(&["Enter"]);
    let named = || sb.run(&["group", "router", "甲组"]);
    assert!(sb.until(|| named().status.success()), "{}", ui.screen());
    let r = String::from_utf8_lossy(&named().stdout).trim().to_string();
    let shown = sb.json(&["show", &r, "--json"]);
    assert_eq!((shown["title"].as_str(), shown["group"].as_str(), shown["tool"].as_str()), (Some("甲组 router"), Some("甲组"), Some("rt")));
    let args = || String::from_utf8_lossy(&std::fs::read(sb.home.join(format!("args-{r}"))).unwrap_or_default()).into_owned();
    let opening = || std::fs::read_to_string(sb.home.join(format!("open-{r}"))).unwrap_or_default();
    assert!(
        sb.until(|| args().contains("aca-router:router\0") && opening().contains("项目交接 · 甲组") && opening().contains(&a)),
        "{}",
        opening()
    );
    assert!(opening().ends_with("看完等用户说话,只回一个字。"));
    // The terminal is the router's now
    assert!(sb.until(|| !ui.screen().contains("快捷键") && ui.screen().contains("ready")), "{}", ui.screen());
    // Out again, as Ctrl+Q does: still on the group's row, which leads with @ now, and the bar has the router's keys
    sb.tmux(&["detach-client", "-s", "=甲组 router"]);
    let with_router = |s: &str| on_row(s) && rail(s, "@ 甲组") && s.contains(&caps("s 回话 • o 打开 router"));
    assert!(sb.until(|| with_router(&ui.screen())), "{}", ui.screen());
    // What the router does is in the column beside: what it hands a session, a session it pulls over (its row joins the list)
    assert!(sb.as_session(&r, &["msg", &a, "看一下登录"], "").status.success());
    assert!(sb.as_session(&r, &["move", "--tree", &b, "甲组"], "").status.success());
    assert!(sb.until(|| ui.screen().contains("@ → 甲一") && ui.screen().contains("@ ← 乙组")), "{}", ui.screen());
    // s: written on the line under the thread; ⏎ types it into the router, and you stay on the row
    ui.send(&["s", "text:先看登录"]);
    assert!(sb.until(|| ui.screen().contains("❯ 先看登录") && ui.screen().contains(&caps("⏎ 发送"))), "{}", ui.screen());
    ui.send(&["Enter"]);
    let got = || std::fs::read_to_string(sb.home.join(format!("got-{r}"))).unwrap_or_default();
    assert!(ui.said_while("已发给「甲组 router」", || got() == "先看登录\n"), "收到的:{:?}\n{}", got(), ui.screen());
    // Its agent starts a turn with it: the thread has it as what you said
    assert!(
        sb.until(|| {
            let screen = ui.screen();
            screen.contains(&caps("⏎ 进入")) && !screen.contains(&caps("⏎ 发送")) && screen.matches("❯ 先看登录").count() == 1
        }),
        "{}",
        ui.screen()
    );
    let pane = sb.pane(&r);
    sb.hook(&r, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c1","prompt":"先看登录"}"#);
    assert!(session_events(&sb, &r, "turn.started").iter().any(|e| e["prompt"] == "先看登录"));
    // Seeing the reply proves the thread has refreshed past the submit.
    sb.hook(&r, &pane, r#"{"hook_event_name":"Stop","session_id":"c1","last_assistant_message":"收到登录请求"}"#);
    assert!(sb.until(|| ui.screen().contains("收到登录请求")), "{}", ui.screen());
    let screen = ui.screen();
    assert_eq!(screen.matches("❯ 先看登录").count(), 1, "{screen}");
    // A message starts the next shift; o then goes into it.
    sb.aca(&["stop", &r]);
    assert!(sb.until(|| ui.screen().contains(&caps("o 启动 router"))), "{}", ui.screen());
    ui.send(&["s"]);
    assert!(sb.until(|| ui.screen().contains(&caps("⏎ 发送"))), "{}", ui.screen());
    ui.send(&["text:换班查一下", "Enter"]);
    assert!(sb.until(|| opening().contains("叫醒你的") && opening().contains("换班查一下")), "{}", opening());
    assert!(sb.until(|| ui.screen().contains(&caps("s 回话"))), "{}", ui.screen());
    ui.send(&["o"]);
    assert!(sb.until(|| !ui.screen().contains("快捷键") && ui.screen().contains("ready")), "{}", ui.screen());
    assert_ne!(sb.json(&["show", &r, "--json"])["state"], "stopped");
    sb.tmux(&["detach-client", "-s", "=甲组 router"]);
    assert!(sb.until(|| ui.screen().contains(&caps("o 打开 router")) && ui.screen().contains(&caps("⏎ 进入"))), "{}", ui.screen());
}

/// `o` on the rail's row for all groups makes the desk. With no scratch directory set that is asked for first; the session
/// is in the scratch group, named after the desk, told what the desk does as it starts, and gone into; back from it the
/// cursor is still on the row for all groups, which leads with @ now. `s` there writes to the desk; what it hands out shows
/// in the column beside; a stopped one is started by `o`.
/// The agent here writes down the arguments it was started with and every line typed into it, per session
#[test]
fn o_on_the_row_for_all_groups_makes_the_desk_and_s_there_replies_to_it() {
    let Some(sb) = Sandbox::new("desk-ui") else { return };
    let script = sb.home.join("agent.sh");
    add_config(&sb, &format!("[tools.rt]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", script.display()));
    let a = sb.aca(&["new", "rt", &sb.proj(), "-g", "甲组", "-t", "甲一"]);
    let ui = Ui::open_sized(&sb, "", 150, 40);
    // What the rail (left of the first │) says on some row
    let rail = |s: &str, want: &str| s.lines().any(|l| l.split('│').next().is_some_and(|cell| cell.contains(want)));
    // Onto the row for all groups: no desk yet, and nobody to reply to — from the command line either
    ui.send(&["h"]);
    assert!(sb.until(|| ui.screen().contains(&caps("⏎ 进入 • o 新建总台"))), "{}", ui.screen());
    assert!(!rail(&ui.screen(), "@"), "{}", ui.screen());
    let nobody = sb.run(&["msg", "desk", "你好"]);
    assert_eq!(nobody.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&nobody.stderr).contains("还没有总台"), "{nobody:?}");
    ui.send(&["s"]);
    assert!(sb.until(|| ui.screen().contains("还没有总台 · o 新建")), "{}", ui.screen());
    // o: there is no scratch directory for a desk to be in, so that is asked for first
    ui.send(&["o"]);
    assert!(sb.until(|| ui.screen().contains("随手问目录")), "{}", ui.screen());
    let dir = sb.home.join("asks");
    ui.send(&[&format!("text:{}", dir.display()), "Enter"]);
    // Given: written down, its group made, and on to the desk's box — in that group and directory, with the tool of the
    // row the list is on
    assert!(sb.until(|| ui.screen().contains("新建总台") && ui.screen().contains("⏎ 新建")), "{}", ui.screen());
    let s = ui.screen();
    assert!(s.contains("分组   随手问") && s.contains("/asks") && s.contains("rt"), "{s}");
    let cfg = std::fs::read_to_string(sb.home.join("config/config.toml")).unwrap();
    assert!(cfg.contains("[scratch]") && cfg.contains(&format!("dir = \"{}\"", dir.display())), "{cfg}");
    assert!(dir.is_dir());
    ui.send(&["Enter"]);
    let named = || sb.run(&["group", "router", "随手问"]);
    assert!(sb.until(|| named().status.success()), "{}", ui.screen());
    let r = String::from_utf8_lossy(&named().stdout).trim().to_string();
    let shown = sb.json(&["show", &r, "--json"]);
    assert_eq!((shown["title"].as_str(), shown["group"].as_str(), shown["tool"].as_str()), (Some("总台"), Some("随手问"), Some("rt")));
    let args = || String::from_utf8_lossy(&std::fs::read(sb.home.join(format!("args-{r}"))).unwrap_or_default()).into_owned();
    let opening = || std::fs::read_to_string(sb.home.join(format!("open-{r}"))).unwrap_or_default();
    let told = || args().contains("aca-router:desk\0") && opening().contains("总台交接 · 项目") && opening().contains("项目交接 · 随手问");
    assert!(sb.until(told), "{}", args());
    // The terminal is the desk's now
    assert!(sb.until(|| !ui.screen().contains("快捷键") && ui.screen().contains("ready")), "{}", ui.screen());
    // Out again, as Ctrl+Q does: still on the row for all groups, which leads with @ now (the scratch group's name doesn't),
    // and the bar has the desk's keys
    sb.tmux(&["detach-client", "-s", "=总台"]);
    let with_desk = |s: &str| rail(s, "@ 全部") && !rail(s, "@ 随手问") && s.contains(&caps("⏎ 进入 • s 回话 • o 打开总台"));
    assert!(sb.until(|| with_desk(&ui.screen())), "{}", ui.screen());
    // What the desk hands a session is in the column beside
    assert!(sb.as_session(&r, &["msg", &a, "看一下登录"], "").status.success());
    assert!(sb.until(|| ui.screen().contains("@ → 甲一")), "{}", ui.screen());
    // A session it starts the way it is told to is yours: nobody's child, in the group named, and the event says whose
    // command made it — so the column still has it as one the desk started
    let o = sb.as_session(&r, &["new", "rt", &sb.proj(), "--parent", "-", "-g", "甲组", "-t", "查登录", "--hold"], "");
    assert!(o.status.success(), "{o:?}");
    let made = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let shown = sb.json(&["show", &made, "--json"]);
    assert_eq!((shown["parent"].as_str().unwrap_or(""), shown["group"].as_str()), ("", Some("甲组")));
    let events: Vec<Value> = sb.aca(&["events", "-n", "50"]).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let created = events.iter().find(|e| e["event"] == "session.created" && e["session"] == made.as_str()).unwrap();
    assert_eq!((created["by"].as_str(), created["parent"].as_str()), (Some(r.as_str()), Some("")));
    assert!(sb.until(|| ui.screen().lines().any(|l| l.contains("@ → 查登录") && l.contains("新会话"))), "{}", ui.screen());
    // The scratch group's own row shows the same exchange, with the same keys
    ui.send(&["j"]);
    assert!(sb.until(|| ui.screen().contains("@ → 甲一") && ui.screen().contains(&caps("o 打开总台 • Tab 换页"))), "{}", ui.screen());
    ui.keys(&["k"]);
    // What comes in from outside goes to `desk`, whichever session that is, and says which channel it came through: kept
    // on the message, and written at the right end of its line
    let put = sb.aca(&["msg", "desk", "--via", "Discord", "帮我看下周的机票"]);
    assert!(put.contains(&r), "{put}");
    let sent: Vec<Value> = sb.aca(&["events", "-n", "50"]).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let relayed = sent.iter().find(|e| e["event"] == "message.sent" && e["text"] == "帮我看下周的机票").unwrap();
    assert_eq!((relayed["session"].as_str(), relayed["from"].as_str(), relayed["via"].as_str()), (Some(r.as_str()), Some("you"), Some("Discord")));
    let named = |s: &str| s.lines().any(|l| l.contains("❯ 帮我看下周的机票") && l.contains("Discord"));
    assert!(sb.until(|| named(&ui.screen())), "{}", ui.screen());
    assert!(sb.aca(&["inbox", &r]).contains("说(Discord)"), "{}", sb.aca(&["inbox", &r]));
    // Finish the synthetic router turn opened by the Discord message so the typed in-flight guard clears before the next prompt.
    let desk_pane = sb.pane(&r);
    sb.hook(&r, &desk_pane, r#"{"hook_event_name":"Stop","last_assistant_message":"好"}"#);
    // A channel is where your words came from: a session can't name one, and the name is a short word
    let o = sb.as_session(&r, &["msg", &a, "--via", "Discord", "冒充"], "");
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("--via 只能在会话外使用"), "{o:?}");
    for bad in ["claude", "two words", "averyveryverylongname"] {
        assert!(!sb.run(&["msg", "desk", "--via", bad, "x"]).status.success(), "{bad}");
    }
    // s: written on the line under the thread; ⏎ types it into the desk, and you stay on the row
    ui.send(&["s", "text:电压的事给谁"]);
    assert!(sb.until(|| ui.screen().contains("❯ 电压的事给谁") && ui.screen().contains(&caps("⏎ 发送"))), "{}", ui.screen());
    ui.send(&["Enter"]);
    let got = || std::fs::read_to_string(sb.home.join(format!("got-{r}"))).unwrap_or_default();
    // (what was relayed above may have been typed in before it, or still be waiting in its inbox)
    assert!(ui.said_while("已发给「总台」", || got().lines().last() == Some("电压的事给谁")), "收到的:{:?}\n{}", got(), ui.screen());
    // A message starts the next shift; o then goes into it.
    sb.aca(&["stop", &r]);
    assert!(sb.until(|| ui.screen().contains(&caps("o 启动总台"))), "{}", ui.screen());
    ui.send(&["s"]);
    assert!(sb.until(|| ui.screen().contains(&caps("⏎ 发送"))), "{}", ui.screen());
    ui.send(&["text:换班查一下", "Enter"]);
    assert!(sb.until(|| opening().contains("叫醒你的") && opening().contains("换班查一下")), "{}", opening());
    assert!(sb.until(|| ui.screen().contains(&caps("s 回话"))), "{}", ui.screen());
    ui.send(&["o"]);
    assert!(sb.until(|| !ui.screen().contains("快捷键") && ui.screen().contains("ready")), "{}", ui.screen());
    assert_ne!(sb.json(&["show", &r, "--json"])["state"], "stopped");
    sb.tmux(&["detach-client", "-s", "=总台"]);
    assert!(sb.until(|| ui.screen().contains(&caps("o 打开总台")) && ui.screen().contains(&caps("⏎ 进入"))), "{}", ui.screen());
}

/// `s` on a row waiting for you: a single choice is answered by its number, a startup gate by walking to its option — from
/// the list, by you. The list here was opened carrying another session's ACA_SESSION_ID (as a popup over that session may):
/// that session couldn't answer these with `aca answer`, the person at the list can, and it's recorded as you
#[test]
fn a_question_is_answered_from_the_list_with_a_key_and_counted_as_yours() {
    let Some(sb) = Sandbox::new("answer-ui") else { return };
    sb.screen_tools();
    let other = sb.aca(&["new", "fake", &sb.proj(), "-t", "别的"]);
    let w = sb.aca(&["new", "scr", &sb.proj(), "-t", "选择题"]);
    let pane = sb.pane(&w);
    sb.set_screen(&w, &pane, " ☐ 测试选择\n测试选 A 还是 B？\n❯ 1. A\n  2. B\nEnter to select · ↑/↓ to navigate · Esc to cancel");
    sb.hook(
        &w,
        &pane,
        r#"{"hook_event_name":"PreToolUse","session_id":"c1","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"测试选 A 还是 B？","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]}]}}"#,
    );
    let g = sb.aca(&["new", "fcx", &sb.proj(), "-t", "信任框"]);
    let gpane = sb.pane(&g);
    sb.set_screen(
        &g,
        &gpane,
        "Folder access\n  /p/api\n  Trust this folder? Codex can read, edit, and run files here.\n› 1. Trust and continue\n  2. Quit\n  enter continue · esc quit",
    );
    // The session the list's environment names can't answer them itself
    let o = sb.as_session(&other, &["answer", &w, "2"], "");
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("不是你派出的会话"));

    let ui = Ui::open(&sb, &format!("ACA_SESSION_ID={other}"));
    ui.pick("选择题");
    ui.keys(&["s"]);
    assert!(sb.until(|| ui.screen().contains("1–2 选")), "{}", ui.screen());
    let shown = ui.screen();
    assert!(shown.contains("回答 · 选择题") && shown.contains("测试选 A 还是 B？") && shown.contains("2 B"), "{shown}");
    ui.keys(&["2"]);
    // The fake agent doesn't read keys: the terminal echoes the 2 on its screen
    let echoed = || sb.tmux(&["capture-pane", "-p", "-t", &pane]).ends_with("Esc to cancel\n2");
    assert!(ui.said_while("已回答「选择题」:2 B", echoed), "{}\n{}", sb.tmux(&["capture-pane", "-p", "-t", &pane]), ui.screen());
    let answered = sb.aca(&["events", "-n", "100"]).lines().find(|l| l.contains("ask.answered")).unwrap().to_string();
    assert!(answered.contains("\"by\":\"you\"") && answered.contains("\"answer\":\"2 B\""), "{answered}");

    // The gate the list read off its screen is the one answering reads: one down, then Enter (echoed as ^[[B)
    ui.pick("信任框");
    ui.keys(&["s"]);
    assert!(sb.until(|| ui.screen().contains("2 Quit")), "{}", ui.screen());
    ui.keys(&["2"]);
    let screen = sb.wait_screen(&gpane, "^[[B");
    assert!(screen.contains("esc quit\n^[[B"), "{screen}");
    assert!(sb.until(|| sb.aca(&["events", "-n", "100"]).contains("\"kind\":\"gate\"")), "{}", ui.screen());
}

/// A window opened inside a session with a built-in agent in it (an agent team's teammate): `s` on that window's row types
/// into the window's own pane, not the session's. Both write down every line they get: the session's pane runs the same
/// line reader as above, the window a compiled program called claude (the name is what makes it a built-in agent, see
/// `foreign_claude`)
#[test]
fn a_reply_to_a_window_goes_into_that_pane_and_not_the_sessions_own() {
    let Some(sb) = Sandbox::new("reply-win") else { return };
    let (main, win) = (sb.home.join("main.txt"), sb.home.join("win.txt"));
    let bin = sb.home.join("bin/claude");
    let src = sb.home.join("bin/rd.rs");
    write(
        &src,
        "use std::io::{BufRead, Write};\nfn main() {\n    let path = std::env::args().nth(1).unwrap();\n    for l in std::io::stdin().lock().lines() {\n        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path).unwrap();\n        writeln!(f, \"{}\", l.unwrap()).unwrap();\n    }\n}\n",
    );
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    if !Command::new(rustc).arg("-o").arg(&bin).arg(&src).status().is_ok_and(|s| s.success()) {
        eprintln!("编不出假的 claude,跳过");
        return;
    }
    write(
        &sb.home.join("rd.sh"),
        &format!("#!/bin/sh\necho ready\nwhile IFS= read -r l; do printf '%s\\n' \"$l\" >> '{}'; done\n", main.display()),
    );
    let cfg = sb.home.join("config/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap()
        + &format!("[tools.rd]\nkind = \"claude\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("rd.sh").display());
    write(&cfg, &text);
    let id = sb.aca(&["new", "rd", &sb.proj(), "-t", "主会话"]);
    let pane = sb.pane(&id);
    sb.wait_screen(&pane, "ready");
    let session = sb.tmux(&["display-message", "-p", "-t", &pane, "#{session_id}"]);
    let wpane = sb.tmux(&[
        "new-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        &format!("{session}:"),
        &format!("'{}' '{}'", bin.display(), win.display()),
    ]);
    assert!(wpane.starts_with('%'), "{wpane}");
    let ui = Ui::open(&sb, "");
    assert!(sb.until(|| ui.screen().lines().any(|l| l.contains("└ ○ #") && l.contains("claude"))), "{}", ui.screen());
    ui.pick("主会话");
    ui.keys(&["Down", "s", "text:进第二格", "Enter"]);
    let got = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
    // The window's title comes from the command tmux names for its pane, which on a busy machine is now and then some other
    // process's (kernel_task, seen): only that it was sent is checked here, where it went is checked by what each pane got
    assert!(ui.said_while("已发给「", || got(&win) == "进第二格\n"), "窗口收到的:{:?}\n{}", got(&win), ui.screen());
    assert_eq!(got(&main), "", "主窗格不该收到");
}

fn router_tool(sb: &Sandbox, router: &str, tool: &str, args: Value) -> String {
    let req = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":format!("aca-router__{tool}"),"arguments":args}});
    let out = sb.as_session(router, &["plugin", "tools"], &format!("{req}\n"));
    assert!(out.status.success(), "{out:?}");
    let reply = serde_json::from_slice::<Value>(&out.stdout).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    reply["result"]["content"][0]["text"].as_str().unwrap().trim_end_matches('\n').into()
}

fn leave_draft(sb: &Sandbox, id: &str) {
    let pane = sb.pane(id);
    sb.tmux(&["set-buffer", "-b", "draft", "我的草稿"]);
    sb.tmux(&["paste-buffer", "-p", "-d", "-b", "draft", "-t", &pane]);
    assert!(sb.wait_screen(&pane, "❯ 我的草稿").contains("❯ 我的草稿"));
}

fn bell_worker(sb: &Sandbox) -> String {
    write(&sb.home.join("follow-bell"), "");
    add_config(sb, &format!("[tools.mail]\nkind='claude'\ncmd=['python3',{:?}]\n", sb.home.join("router.py")));
    sb.aca(&["new", "mail", &sb.proj(), "-g", "project", "-t", "worker", "--hold"])
}

fn session_events(sb: &Sandbox, id: &str, name: &str) -> Vec<Value> {
    sb.aca(&["events", "-n", "100"])
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|e| e["session"] == id && e["event"] == name)
        .collect()
}

fn delivery_methods(sb: &Sandbox, id: &str) -> Vec<Value> {
    session_events(sb, id, "message.delivered").into_iter().map(|e| e["how"].clone()).collect()
}

#[test]
fn connected_claude_does_not_ring_after_ambiguous_paste_failure() {
    use std::os::unix::fs::PermissionsExt;
    let Some(sb) = Sandbox::new("paste-error") else { return };
    let w = bell_worker(&sb);
    sb.aca(&["start", &w]);
    assert!(sb.wait_screen(&sb.pane(&w), "ready").contains("ready"));
    let bin = sb.home.join("bin");
    let shim = bin.join("tmux");
    write(
        &shim,
        r#"#!/bin/sh
if [ "$3" = paste-buffer ]; then
    touch "$ACA_HOME/paste-failed"
    echo "injected paste failure" >&2
    exit 1
fi
PATH="$TEST_TMUX_PATH" exec tmux "$@"
"#,
    );
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let mut cmd = sb.cmd();
    cmd.env("PATH", format!("{}:{path}", bin.display())).env("TEST_TMUX_PATH", path);
    let out = cmd.args(["msg", &w, "可以"]).output().unwrap();
    assert!(sb.home.join("paste-failed").exists());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("未确认"));
    assert_eq!(sb.json(&["inbox", &w, "--json"])[0]["stage"], "unconfirmed");
    assert_eq!(sb.as_session(&w, &["inbox", "take"], "{}").status.code(), Some(0));
    assert!(delivery_methods(&sb, &w).is_empty());
}

#[test]
fn connected_claude_types_when_idle_and_rings_while_busy_or_with_a_draft() {
    let Some(sb) = Sandbox::new("type-or-bell") else { return };
    let w = bell_worker(&sb);
    sb.aca(&["start", &w]);
    let pane = sb.pane(&w);
    assert!(sb.wait_screen(&pane, "ready").contains("ready"));
    let bell = sb.home.join(format!("state/inbox/{w}.bell"));
    let before = std::fs::read(&bell).unwrap();
    let send = || sb.aca(&["msg", &w, "可以"]);
    let submits = || session_events(&sb, &w, "turn.started");
    assert!(send().contains("已按回车,收件未确认"));
    assert!(sb.until(|| submits().iter().any(|e| e["prompt"] == "可以")));
    assert!(delivery_methods(&sb, &w).is_empty());
    assert_eq!(std::fs::read(bell).unwrap(), before);

    assert!(send().contains("已按门铃"));
    assert!(sb.until(|| submits().len() == 2));
    sb.hook(&w, &pane, r#"{"hook_event_name":"Stop","last_assistant_message":"完成"}"#);
    leave_draft(&sb, &w);
    assert!(send().contains("已按门铃"));
    assert!(sb.until(|| submits().len() == 3));
    assert!(submits()[1..].iter().all(|e| e["prompt"].as_str().unwrap().starts_with("<task-notification>")));
    assert_eq!(delivery_methods(&sb, &w), ["bell", "bell"]);
    assert!(sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains("❯ 我的草稿"));
    // Submit the draft still in the fake's input buffer, checking its actual contents.
    sb.tmux(&["send-keys", "-t", &pane, "Enter"]);
    assert!(sb.until(|| submits().last().is_some_and(|e| e["prompt"] == "我的草稿")));
    assert_eq!(std::fs::read_to_string(sb.home.join(format!("got-{w}"))).unwrap(), "可以\n我的草稿\n");

    sb.hook(&w, &pane, r#"{"hook_event_name":"Stop","last_assistant_message":"好"}"#);
    let long = format!("  第一行\n{}  ", "字".repeat(4100));
    sb.aca(&["msg", &w, &long]);
    assert!(sb.until(|| std::fs::read_to_string(sb.home.join(format!("got-{w}"))).is_ok_and(|s| s.ends_with(&format!("{long}\n")))));
}

#[test]
fn connected_claude_leaves_peer_mail_in_a_mixed_batch_until_stop() {
    let Some(sb) = Sandbox::new("mixed-bell") else { return };
    let w = bell_worker(&sb);
    let peer = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    assert!(sb.as_session(&peer, &["msg", &w, "同事写的"], "").status.success());
    sb.aca(&["msg", &w, "可以"]);
    sb.aca(&["start", &w]);
    assert!(sb.wait_screen(&sb.pane(&w), "ready").contains("ready"));
    let bell_path = sb.home.join(format!("state/inbox/{w}.bell"));
    let before = std::fs::read(&bell_path).unwrap();
    assert!(sb.until(|| session_events(&sb, &w, "turn.started").iter().any(|e| e["prompt"] == "可以")));
    let mail = sb.json(&["inbox", &w, "--json"]);
    assert_eq!(mail[0]["stage"], "pending");
    assert_eq!(mail[1]["stage"], "unconfirmed");
    assert!(delivery_methods(&sb, &w).is_empty());
    assert_eq!(std::fs::read(&bell_path).unwrap(), before);
    sb.hook(&w, "", r#"{"hook_event_name":"Stop","last_assistant_message":"完成"}"#);
    assert!(sb.until(|| sb.home.join("bell-submit").is_file()));
    assert_eq!(session_events(&sb, &w, "turn.started").len(), 2);
    let deliveries = session_events(&sb, &w, "message.delivered");
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0]["id"], mail[0]["id"]);
    assert_eq!(deliveries[0]["how"], "bell");
    assert_ne!(std::fs::read(&bell_path).unwrap(), before);
    let bell = std::fs::read_to_string(sb.home.join("bell-submit")).unwrap();
    assert!(bell.contains("同事写的") && !bell.contains("可以"), "{bell}");
    assert_eq!(std::fs::read_to_string(sb.home.join(format!("got-{w}"))).unwrap(), "可以\n");
}

#[test]
fn connected_claude_receives_interface_replies_as_user_mail() {
    let Some(sb) = Sandbox::new("ui-type-or-bell") else { return };
    let w = bell_worker(&sb);
    sb.aca(&["start", &w]);
    let pane = sb.pane(&w);
    assert!(sb.wait_screen(&pane, "ready").contains("ready"));
    let ui = Ui::open(&sb, "");
    ui.pick("worker");
    ui.keys(&["s", "text:可以", "Enter"]);
    assert!(sb.until(|| session_events(&sb, &w, "turn.started").iter().any(|e| e["prompt"] == "可以")));
    assert!(delivery_methods(&sb, &w).is_empty());
    ui.keys(&["s", "text:再说一句"]);
    sb.tmux(&["select-pane", "-T", "⠋ Working", "-t", &pane]);
    ui.keys(&["Enter"]);
    assert!(sb.until(|| std::fs::read_to_string(sb.home.join("bell-submit")).is_ok_and(|s| s.contains("再说一句"))));
    let mail = sb.json(&["inbox", &w, "--json"]);
    assert!(mail.as_array().unwrap().iter().all(|m| m["from"] == "you" && m["kind"] == "msg" && m["at"] == 0 && m["what"] == ""));
    assert_eq!(delivery_methods(&sb, &w), ["bell"]);
}

#[test]
fn connected_claude_router_types_channel_mail_and_only_its_first_quote_to_a_worker() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("typed-dispatch") else { return };
    let r = shift_fixture(&sb);
    std::fs::remove_file(sb.home.join("manual-submit")).unwrap();
    let w = bell_worker(&sb);
    sb.aca(&["start", &w]);
    assert!(sb.wait_screen(&sb.pane(&w), "ready").contains("ready"));
    sb.aca(&["start", &r]);
    assert!(sb.until(|| !session_events(&sb, &r, "turn.done").is_empty()));
    let words = "可以，保留这句";
    sb.aca(&["msg", &r, "--via", "Discord", words]);
    assert!(sb.until(|| session_events(&sb, &r, "turn.started").iter().any(|e| e["prompt"] == words)));
    let send = |text| router_tool(&sb, &r, "message", json!({"to": w, "text": text}));
    send("请继续");
    assert!(sb.until(|| !session_events(&sb, &w, "turn.started").is_empty()));
    let typed = std::fs::read_to_string(sb.home.join(format!("got-{w}"))).unwrap();
    assert!(typed.starts_with(&format!("[aca] 来自会话 {r}")) && typed.contains("用户对「dispatcher」说(Discord,"), "{typed}");
    assert!(typed.ends_with(&format!("「{words}」\ndispatcher:请继续\n")), "{typed}");
    // An idle recipient could accept another paste; this turn's second message still takes the bell.
    sb.hook(&w, "", r#"{"hook_event_name":"Stop","last_assistant_message":"收到"}"#);
    send("第二句");
    assert!(sb.until(|| std::fs::read_to_string(sb.home.join("bell-submit")).is_ok_and(|s| s.contains("「第二句」"))));
    let mail = sb.json(&["inbox", &w, "--json"]);
    assert_eq!(mail[0]["quoted"], true);
    assert!(mail[1].get("quoted").is_none());
    assert_eq!(mail[1]["text"], "第二句");
    assert_eq!(delivery_methods(&sb, &w), ["bell"]);
    assert!(delivery_methods(&sb, &r).is_empty());
    assert_eq!(std::fs::read_to_string(sb.home.join(format!("got-{r}"))).unwrap(), format!("{words}\n"));
    sb.hook(&r, "", r#"{"hook_event_name":"Stop","last_assistant_message":"已转交"}"#);
    assert_eq!(session_events(&sb, &r, "turn.done").last().unwrap()["via"], "Discord");
}

#[test]
fn a_router_dispatches_the_opening_users_words_through_all_four_tools() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("router-words") else { return };
    // This test drives each submit itself, including the first one after startup.
    write(&sb.home.join("manual-submit"), "");
    let dir = sb.proj();
    sb.aca(&["group", "create", "p", &dir]);
    let new = |title| sb.aca(&["new", "fake", &dir, "-g", "p", "-t", title, "--hold"]);
    let (r, w) = (new("aps"), new("worker"));
    sb.aca(&["group", "router", "p", &r]);
    sb.aca(&["start", &r]);
    sb.aca(&["plugin", "install", "aca.router"]);
    let run = |tool, args| router_tool(&sb, &r, tool, args);
    let last = || sb.json(&["inbox", &w, "--json"]).as_array().unwrap().last().unwrap()["text"].as_str().unwrap().to_string();
    let prompt = |words| sb.hook(&r, "", &json!({"hook_event_name":"UserPromptSubmit","prompt":words}).to_string());
    let words = "  可以,,你帮我决定吧\n ";
    prompt(words);
    run("ticket", json!({"title":"fix","criteria":"OK","to":w}));
    assert!(last().contains(&format!("「{words}」\naps:任务 #1:fix")), "{}", last());
    run("message", json!({"to":w,"text":" 再一句 "}));
    assert_eq!(last(), " 再一句 ");
    sb.aca(&["msg", "--via", "Discord", &r, words]);
    assert_eq!(sb.as_session(&r, &["inbox", "take"], "").status.code(), Some(2));
    run("give", json!({"ticket":1,"to":w,"say":"  follow  "}));
    assert!(last().starts_with("用户对「aps」说(Discord,") && last().contains(&format!("「{words}」\naps:任务 #1:fix")), "{}", last());
    write(&sb.home.join("agent.sh"), "#!/bin/sh\nprintf '%s' \"$@\" > \"$ACA_HOME/open-$ACA_SESSION_ID\"\nexec sleep 600\n");
    let opened = run("start", json!({"title":"second","say":" go ","tool":"fake"}));
    let id = opened.strip_prefix("#2 ").unwrap();
    assert!(sb.until(|| {
        std::fs::read_to_string(sb.home.join(format!("open-{id}")))
            .is_ok_and(|s| s.contains("用户对「aps」说(Discord,") && s.contains(&format!("「{words}」\naps:任务 #2:second")))
    }));
    assert!(sb.as_session(&w, &["msg", &r, "worker words"], "").status.success());
    assert_eq!(sb.as_session(&r, &["inbox", "take"], "").status.code(), Some(2));
    run("message", json!({"to":w,"text":"  follow  "}));
    assert_eq!(last(), "  follow  ");
    prompt("再问一次");
    let text = "路".repeat(4000);
    run("message", json!({"to":w,"text":text}));
    assert!(last().ends_with(&format!("「再问一次」\naps:{text}")));
}

#[test]
fn doorbell_words_reach_four_distinct_router_tool_recipients() {
    let Some(sb) = Sandbox::new("bell-dispatch") else { return };
    let r = shift_fixture(&sb);
    std::fs::remove_file(sb.home.join("manual-submit")).unwrap();
    write(&sb.home.join("follow-bell"), "");
    let new = |name| sb.aca(&["new", "fake", &sb.proj(), "-g", "project", "-t", name, "--hold"]);
    let (a, b, c) = (new("message"), new("ticket"), new("give"));
    sb.aca(&["start", &r]);
    assert!(sb.until(|| sb.home.join("watching").exists() && sb.event_names().iter().any(|e| e == "turn.done")));
    leave_draft(&sb, &r);
    let words = "可以,你帮我决定吧\n保留这句 `原话`。";
    sb.aca(&["msg", "--via", "Discord", &r, words]);
    assert!(sb.until(|| std::fs::read_to_string(sb.home.join("bell-submit")).is_ok_and(|s| s.contains("<task-notification>"))));
    for text in four_tool_deliveries(&sb, &r, [a, b, c]) {
        assert!(text.starts_with("用户对「dispatcher」说(Discord,") && text.contains(&format!("):\n「{words}」\ndispatcher:")), "{text}");
    }
}

#[test]
fn wrapped_user_words_reach_all_four_router_tools_without_paste_tags() {
    let Some(sb) = Sandbox::new("paste-dispatch") else { return };
    let r = shift_fixture(&sb);
    std::fs::remove_file(sb.home.join("manual-submit")).unwrap();
    write(&sb.home.join("wrap-pastes"), "");
    sb.aca(&["start", &r]);
    assert!(sb.until(|| sb.event_names().iter().any(|e| e == "turn.done")));
    let words = format!("  用户原话\n「{}」\n`保留空白`  ", "好".repeat(1100));
    sb.aca(&["send", &r, "-m", &words]);
    assert!(sb.until(|| {
        sb.aca(&["events", "-n", "20"]).lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).any(|e| {
            e["event"] == "turn.started"
                && e["session"] == r
                && e["prompt"].as_str().is_some_and(|p| p.starts_with("\n\n<pasted_content id=\"") && p.contains(">\n  用户原话\n"))
        })
    }));
    let recipients = ["message", "ticket", "give"].map(|name| sb.aca(&["new", "fake", &sb.proj(), "-g", "project", "-t", name, "--hold"]));
    for text in four_tool_deliveries(&sb, &r, recipients) {
        assert!(text.starts_with("用户对「dispatcher」说(界面,"), "{text}");
        assert!(text.contains(&format!("):\n「{words}」\ndispatcher:")), "{text}");
        assert!(!text.contains("pasted_content"), "{text}");
    }
}

fn four_tool_deliveries(sb: &Sandbox, router: &str, [a, b, c]: [String; 3]) -> [String; 4] {
    use serde_json::json;
    let tool = |name, args| router_tool(sb, router, name, args);
    let mail = |id| sb.json(&["inbox", id, "--json"])[0]["text"].as_str().unwrap().to_owned();
    tool("message", json!({"to":a,"text":"去看"}));
    tool("ticket", json!({"title":"two","criteria":"ok","to":b}));
    tool("ticket", json!({"title":"three","criteria":"ok"}));
    tool("give", json!({"ticket":2,"to":c}));
    write(
        &sb.home.join("agent.sh"),
        "#!/bin/sh\nfor arg do last=$arg; done\nprintf %s \"$last\" > \"$ACA_HOME/worker-opening\"\nexec sleep 600\n",
    );
    tool("start", json!({"title":"four","say":"接手","tool":"fake"}));
    let opening = sb.home.join("worker-opening");
    assert!(sb.until(|| opening.exists()));
    [mail(&a), mail(&b), mail(&c), std::fs::read_to_string(opening).unwrap()]
}

#[test]
fn unwatched_results_reach_the_router_thread_without_ringing_until_work_needs_assignment() {
    let Some(sb) = Sandbox::new("router-results") else { return };
    let dir = sb.proj();
    sb.aca(&["group", "create", "p", &dir]);
    let r = sb.aca(&["new", "fake", &dir, "-g", "p", "-t", "dispatcher", "--hold"]);
    let w = sb.aca(&["new", "fake", &dir, "-g", "p", "-t", "worker", "--parent", "-"]);
    sb.aca(&["group", "router", "p", &r]);
    sb.aca(&["start", &r]);
    let result = |args: &[&str]| assert!(sb.as_session(&w, args, "").status.success());
    let give = |title| assert!(sb.as_session(&r, &["task", "add", "-t", title, "--to", &w], "").status.success());
    let inbox = || sb.json(&["inbox", &r, "--json"]);
    let view = || sb.aca(&["ui", "--snapshot", "150x34", "hj"]);
    let bell = sb.home.join(format!("state/inbox/{r}.bell"));
    assert!(sb.as_session(&r, &["inbox", "watch"], "{}").status.success());
    let baseline = std::fs::read(&bell).unwrap();
    give("first");
    sb.hook(&w, "", r#"{"hook_event_name":"Stop","last_assistant_message":"第一轮结果\n第二行省略"}"#);
    let screen = view();
    assert!(screen.contains("第一轮结果") && !screen.contains("第二行省略"), "{screen}");
    assert_eq!(inbox(), serde_json::json!([]));
    result(&["task", "done", "1", "验证通过"]);
    let screen = view();
    assert_eq!(screen.matches("验证通过").count(), 1, "{screen}");
    assert_eq!(inbox(), serde_json::json!([]));
    assert_eq!(std::fs::read(&bell).unwrap(), baseline);
    give("second");
    assert!(sb.as_session(&r, &["task", "add", "-t", "queued"], "").status.success());
    result(&["task", "done", "2", "可以继续"]);
    let messages = inbox();
    assert_eq!(messages.as_array().unwrap().len(), 1);
    assert_eq!(messages[0]["text"], "#2 完成:second\n可以继续");
    assert_eq!(messages[0]["wake"], true);
    let screen = view();
    assert_eq!(screen.matches("#2 完成").count(), 1, "{screen}");
}

#[test]
fn new_requires_a_ticket_for_each_watch_flag_before_creating_the_session() {
    let Some(sb) = Sandbox::new("new-watch") else { return };
    let proj = sb.proj();
    for flag in ["--watch", "--no-watch"] {
        for (lang, message) in [("zh", "要和 --task 一起用"), ("en", "goes with --task")] {
            let o = sb.cmd().env("ACA_LANG", lang).args(["new", "fake", &proj, "--hold", flag]).output().unwrap();
            assert!(!o.status.success() && o.stdout.is_empty(), "{o:?}");
            assert!(String::from_utf8_lossy(&o.stderr).contains(&format!("{flag} {message}")), "{o:?}");
            assert_eq!(sb.json(&["ls", "--json"]), serde_json::json!([]));
        }
    }
    sb.aca(&["group", "create", "p", &proj]);
    for (n, flag, watch) in [("1", "--watch", true), ("2", "--no-watch", false)] {
        let before = if watch { "--no-watch" } else { "--watch" };
        sb.aca(&["task", "add", "-g", "p", "-t", "test", before]);
        let id = sb.aca(&["new", "fake", &proj, "--hold", "--task", n, flag]);
        let ticket = sb.json(&["task", "show", n, "--json"]);
        assert_eq!(ticket["watch"], watch);
        assert_eq!(ticket["session"], id);
    }
}

#[test]
fn watch_tools_ring_on_each_turn_until_the_pair_hits_the_brake() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("router-watch") else { return };
    let dir = sb.proj();
    sb.aca(&["group", "create", "p", &dir]);
    let r = sb.aca(&["new", "fake", &dir, "-t", "dispatcher", "-g", "p", "--hold"]);
    let w = sb.aca(&["new", "fake", &dir, "-t", "worker", "-g", "p", "--parent", "-"]);
    sb.aca(&["group", "router", "p", &r]);
    sb.aca(&["start", &r]);
    let run = |name, args| router_tool(&sb, &r, name, args);
    let watched = |n| sb.json(&["task", "show", n, "--json"])["watch"] == true;
    assert_eq!(run("ticket", json!({"title":"first","criteria":"ok","to":w,"watch":true})), "#1");
    assert!(watched("1") && run("tickets", json!({})).contains("盯着"));
    assert!(sb.aca(&["task", "show", "1"]).contains("盯着"));
    assert!(sb.aca(&["ui", "--snapshot", "150x34", "hjl"]).contains("盯着"));
    // Restart to read the ticket from the registry in the opening handoff.
    write(
        &sb.home.join("agent.sh"),
        "#!/bin/sh\nif [ -n \"$ACA_ROUTER_SHIFT\" ]; then exec python3 \"$ACA_HOME/router.py\" \"$@\"; fi\nprintf '%s' \"$@\" > \"$ACA_HOME/open-$ACA_SESSION_ID\"\nexec sleep 600\n",
    );
    sb.aca(&["stop", &r]);
    sb.aca(&["start", &r]);
    assert!(sb.until(|| std::fs::read_to_string(sb.home.join(format!("open-{r}"))).is_ok_and(|s| s.contains("盯着"))));
    assert!(sb.as_session(&r, &["inbox", "watch"], "{}").status.success());
    let bell = || std::fs::read(sb.home.join(format!("state/inbox/{r}.bell"))).unwrap();
    let stop = |i| {
        sb.hook(&w, "", &json!({"hook_event_name":"UserPromptSubmit","prompt":"check"}).to_string());
        sb.hook(&w, "", &json!({"hook_event_name":"Stop","last_assistant_message":format!("result {i}")}).to_string());
    };
    for i in 1..=20 {
        if i == 2 {
            run("message", json!({"to":w,"text":"接着看"}));
        }
        let before = bell();
        stop(i);
        assert!(sb.until(|| bell() != before), "turn {i} did not ring");
        let take = sb.as_session(&r, &["inbox", "take"], "");
        assert_eq!(take.status.code(), Some(2));
        let msg = String::from_utf8(take.stderr).unwrap();
        assert!(msg.contains("#1") && msg.contains(&format!("result {i}")) && msg.contains(&format!("look {w}")), "{msg}");
    }
    let before = bell();
    stop(21);
    let messages = sb.json(&["inbox", &r, "-n", "30", "--json"]);
    assert_eq!(messages.as_array().unwrap().len(), 21);
    assert_eq!(messages[20]["wake"], false);
    assert!(messages[20]["text"].as_str().unwrap().contains("result 21"));
    assert_eq!(sb.as_session(&r, &["inbox", "take"], "").status.code(), Some(0));
    assert_eq!(bell(), before);
    assert_eq!(sb.event_names().iter().filter(|x| *x == "message.throttled").count(), 1);

    run("set", json!({"ticket":1,"watch":false}));
    assert!(!watched("1") && !run("tickets", json!({})).contains("盯着"));
    run("give", json!({"ticket":1,"to":"-","watch":true}));
    assert!(watched("1"));
    run("give", json!({"ticket":1,"to":w}));
    assert!(watched("1"));
    run("give", json!({"ticket":1,"to":w,"watch":false}));
    assert!(!watched("1"));
    assert!(!sb.as_session(&w, &["task", "set", "1", "--watch"], "").status.success());
    assert!(!sb.run(&["task", "set", "1", "--watch", "--no-watch"]).status.success());

    write(&sb.home.join("agent.sh"), "#!/bin/sh\n\"$ACA_BIN\" task ls --json > \"$ACA_HOME/at-start-$ACA_SESSION_ID\"\nexec sleep 600\n");
    for (n, args) in [
        ("2", json!({"title":"new","say":"do it","tool":"fake","watch":true})),
        ("1", json!({"ticket":1,"title":"assigned","say":"go","tool":"fake","watch":true})),
    ] {
        let reply = run("start", args);
        let id = reply.split_whitespace().nth(1).unwrap();
        assert!(watched(n));
        assert!(sb.until(|| {
            std::fs::read(sb.home.join(format!("at-start-{id}")))
                .ok()
                .and_then(|b| serde_json::from_slice::<Vec<Value>>(&b).ok())
                .is_some_and(|ts| ts.iter().any(|t| t["session"] == id && t["watch"] == true))
        }));
    }
    let old = sb.json(&["task", "show", "1", "--json"]);
    add_config(&sb, "[tools.broken]\nkind='claude'\ncmd=['missing-aca-watch-test-executable']\n");
    assert!(!sb.as_session(&r, &["new", "broken", &dir, "--task", "1", "--no-watch"], "").status.success());
    assert_eq!(sb.json(&["task", "show", "1", "--json"]), old);
}

#[test]
#[ignore = "set ACA_V5_BIN to an installed schema-5 aca binary"]
fn an_installed_v5_binary_reads_and_updates_a_v8_registry() {
    let Some(sb) = Sandbox::new("router-v5") else { return };
    let binary = std::env::var_os("ACA_V5_BIN").expect("ACA_V5_BIN");
    let old = |args: &[&str]| {
        let mut c = Command::new(&binary);
        let out = scrub(&mut c).env("ACA_HOME", &sb.home).env("ACA_TMUX_SOCKET", &sb.socket).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let version = || {
        let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
        db.query_row("pragma user_version", [], |r| r.get::<_, i64>(0)).unwrap()
    };
    println!("{}", old(&["version"]));
    old(&["group", "create", "p", &sb.proj()]);
    assert_eq!(old(&["task", "add", "-g", "p", "-t", "old"]), "#1");
    assert_eq!(version(), 5);
    assert_eq!(sb.json(&["task", "show", "1", "--json"])["watch"], false);
    assert_eq!(version(), 8);
    sb.aca(&["task", "set", "1", "--watch"]);
    assert!(old(&["task", "ls"]).contains("old"));
    old(&["task", "set", "1", "--note", "old writer"]);
    assert_eq!(old(&["task", "add", "-g", "p", "-t", "second"]), "#2");
    let ticket = sb.json(&["task", "show", "1", "--json"]);
    assert_eq!(ticket["note"], "old writer");
    assert_eq!(ticket["watch"], true);
    assert_eq!(sb.json(&["task", "show", "2", "--json"])["watch"], false);
    assert_eq!(version(), 8);
    println!("v5 -> v8: existing ticket defaults off; old writer preserved watch and added an unwatched ticket");
}

fn shift_fixture(sb: &Sandbox) -> String {
    write(&sb.home.join("manual-submit"), "");
    add_config(sb, &format!("[tools.shift]\nkind='claude'\nprogram_status=false\ncmd=['python3',{:?}]\n", sb.home.join("router.py")));
    let id = sb.aca(&["new", "shift", &sb.proj(), "-g", "project", "-t", "dispatcher", "--hold"]);
    sb.aca(&["group", "router", "project", &id]);
    id
}

fn shift_prompt(sb: &Sandbox, conv: &str) -> String {
    let path = sb.home.join(format!("open-{conv}"));
    assert!(sb.until(|| std::fs::read_to_string(&path).is_ok_and(|s| s.starts_with("[aca] "))));
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn a_router_submits_the_literal_handoff_after_its_own_tools_list_or_timeout() {
    check_handoff_submit("handoff-list", false);
}

#[test]
fn a_wrapped_router_handoff_is_delivered_once_after_tools_list_or_timeout() {
    check_handoff_submit("wrapped-list", true);
}

fn check_handoff_submit(sandbox: &str, wrapped: bool) {
    use std::time::{Duration, Instant};
    let Some(sb) = Sandbox::new(sandbox) else { return };
    let id = shift_fixture(&sb);
    std::fs::remove_file(sb.home.join("manual-submit")).unwrap();
    if wrapped {
        write(&sb.home.join("wrap-pastes"), "");
    }
    write(&sb.home.join("delay-list"), "");
    let words = format!("「保留原话」\n`echo literal`\n{};  ", "行".repeat(7000));
    let log = sb.home.join("state/plugin-logs/aca.router.log");
    let mut previous = String::new();
    for timeout in [false, true] {
        if timeout {
            sb.aca(&["stop", &id]);
            write(&sb.home.join("skip-list"), "");
        }
        let start = Instant::now();
        let mut sender = sb.cmd().args(["msg", &id, &words]).stdout(std::process::Stdio::null()).spawn().unwrap();
        if timeout {
            assert!(sb.until(|| std::fs::read_to_string(sb.home.join("starts")).is_ok_and(|s| s.lines().count() == 2)));
            // A delayed tools/list from the previous shift cannot release this opening.
            let mut late = sb
                .cmd()
                .env("ACA_SESSION_ID", &id)
                .env("ACA_ROUTER_SHIFT", &previous)
                .args(["plugin", "tools"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write;
            late.stdin.take().unwrap().write_all(b"{\"id\":1,\"method\":\"tools/list\"}\n").unwrap();
            assert!(String::from_utf8(late.wait_with_output().unwrap().stdout).unwrap().contains("aca-router__tickets"));
        }
        assert!(sender.wait().unwrap().success());
        let conv = sb.json(&["show", &id, "--json"])["conv"].as_str().unwrap().to_owned();
        let opening = shift_prompt(&sb, &conv);
        assert!(opening.ends_with(&words));
        let argv = std::fs::read_to_string(sb.home.join(format!("args-{id}"))).unwrap();
        assert!(!argv.contains("[aca]") && !argv.contains("保留原话"), "{argv}");
        let stamp = |name| std::fs::read_to_string(sb.home.join(format!("{name}-{conv}"))).map(|s| s.parse::<u64>().unwrap());
        if timeout {
            assert!(stamp("listed").is_err() && start.elapsed() >= Duration::from_secs(15));
        } else {
            assert!(stamp("listed").unwrap() <= stamp("received").unwrap() && start.elapsed() >= Duration::from_secs(2));
        }
        let kind = if timeout { "timeout" } else { "ready" };
        assert!(std::fs::read_to_string(&log).unwrap().contains(&format!("{conv} tools/list {kind} after ")));
        let mail = sb.json(&["inbox", &id, "--json"]);
        let message = mail.as_array().unwrap().last().unwrap()["id"].clone();
        let delivered = || {
            sb.aca(&["events", "-n", "100"])
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .filter(|e| e["event"] == "message.delivered" && e["id"] == message)
                .map(|e| e["how"].clone())
                .collect::<Vec<_>>()
        };
        assert!(sb.until(|| delivered() == ["handoff"]));
        let prefix = if wrapped { "\n\n<pasted_content id=\"" } else { "[aca] " };
        assert!(sb.until(|| {
            sb.aca(&["events", "-n", "100"])
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .filter(|e| e["event"] == "turn.started" && e["session"] == id && e["prompt"].as_str().is_some_and(|p| p.starts_with(prefix)))
                .count() == 1 + usize::from(timeout)
        }));
        assert_eq!(sb.as_session(&id, &["inbox", "take"], "").status.code(), Some(0));
        assert_eq!(delivered(), ["handoff"]);
        previous = conv;
    }
}

#[test]
fn three_wrapped_router_shifts_deliver_each_letter_once_without_echoing_the_handoff() {
    let Some(sb) = Sandbox::new("three-pastes") else { return };
    let router = shift_fixture(&sb);
    std::fs::remove_file(sb.home.join("manual-submit")).unwrap();
    write(&sb.home.join("wrap-pastes"), "");
    write(&sb.home.join("follow-bell"), "");
    let padding = "长".repeat(1050);
    let mail = [
        format!("第一封来信\n{padding}"),
        format!("第二封来信\n{padding}"),
        format!("第三封来信\n{padding}\n<pasted_content id=\"abcd\">原样</pasted_content id=\"abcd\">\n"),
    ];
    let mut shifts = std::collections::HashSet::new();
    for (i, letter) in mail.iter().enumerate() {
        if i != 0 {
            sb.aca(&["stop", &router]);
        }
        sb.aca(&["msg", &router, letter]);
        let conv = sb.json(&["show", &router, "--json"])["conv"].as_str().unwrap().to_owned();
        assert!(shifts.insert(conv.clone()));
        let opening = shift_prompt(&sb, &conv);
        assert!(opening.ends_with(letter));
        if i == 1 {
            assert!(opening.contains("第一封来信") && !opening.contains("pasted_content"), "{opening}");
        }
        assert!(sb.until(|| sb.event_names().iter().filter(|name| *name == "turn.done").count() == i + 1));
        let submitted = std::fs::read_to_string(sb.home.join(format!("submit-{conv}"))).unwrap();
        let head = submitted.strip_prefix("\n\n<pasted_content id=\"").unwrap();
        let (id, _) = head.split_once("\">\n").unwrap();
        assert!(id.len() == 4 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        let escaped = opening.replace("<pasted_content", r"<\pasted_content").replace("</pasted_content", r"<\/pasted_content");
        let separator = if opening.ends_with('\n') { "" } else { "\n" };
        assert_eq!(submitted, format!("\n\n<pasted_content id=\"{id}\">\n{escaped}{separator}</pasted_content id=\"{id}\">\n"));

        assert_eq!(sb.as_session(&router, &["inbox", "take"], "").status.code(), Some(0));
        let inbox = sb.json(&["inbox", &router, "--json"]);
        let message = &inbox.as_array().unwrap().iter().find(|m| &m["text"] == letter).unwrap()["id"];
        let delivered: Vec<_> = sb
            .aca(&["events", "-n", "100"])
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|e| e["event"] == "message.delivered" && e["id"] == *message)
            .map(|e| e["how"].clone())
            .collect();
        assert_eq!(delivered, ["handoff"]);
    }
}

#[test]
fn only_the_doorbell_submit_consumes_the_taken_channel() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("bell-channel") else { return };
    let r = shift_fixture(&sb);
    std::fs::remove_file(sb.home.join("manual-submit")).unwrap();
    sb.aca(&["start", &r]);
    assert!(sb.until(|| sb.event_names().iter().any(|e| e == "turn.done")));
    leave_draft(&sb, &r);
    sb.aca(&["msg", "--via", "Discord", &r, "原话"]);
    assert_eq!(sb.as_session(&r, &["inbox", "take"], "").status.code(), Some(2));
    for prompt in [
        "用户输入",
        "<task-notification><summary>another task</summary></task-notification>",
        "<task-notification><summary>aca: 收件箱有新消息</summary></task-notification>",
    ] {
        sb.hook(&r, "", &json!({"hook_event_name":"UserPromptSubmit","prompt":prompt}).to_string());
    }
    sb.hook(&r, "", r#"{"hook_event_name":"Stop","last_assistant_message":"channel reply"}"#);
    assert!(
        sb.aca(&["events", "-n", "30"])
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .any(|e| e["event"] == "turn.done" && e["session"] == r && e["last"] == "channel reply" && e["via"] == "Discord")
    );
}

#[test]
fn an_unmatched_handoff_leaves_its_mail_for_the_doorbell() {
    let Some(sb) = Sandbox::new("wrong-handoff") else { return };
    let id = shift_fixture(&sb);
    sb.aca(&["msg", &id, "original"]);
    let conv = sb.json(&["show", &id, "--json"])["conv"].as_str().unwrap().to_owned();
    let opening = shift_prompt(&sb, &conv);
    assert!(opening.ends_with("\noriginal"));
    assert!(sb.as_session(&id, &["inbox", "watch"], "{}").status.success());
    let bell = sb.home.join(format!("state/inbox/{id}.bell"));
    let before = std::fs::read(&bell).unwrap();
    sb.hook(&id, "", r#"{"hook_event_name":"UserPromptSubmit","prompt":"a different opening"}"#);
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "pending");
    leave_draft(&sb, &id);
    sb.hook(&id, "", r#"{"hook_event_name":"Stop","last_assistant_message":"好"}"#);
    assert!(sb.until(|| std::fs::read(&bell).unwrap() != before));
    let taken = sb.as_session(&id, &["inbox", "take"], "");
    assert_eq!(taken.status.code(), Some(2));
    assert!(String::from_utf8(taken.stderr).unwrap().contains("「original」"));
    let deliveries: Vec<_> = sb
        .aca(&["events", "-n", "50"])
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["event"] == "message.delivered")
        .map(|e| e["how"].clone())
        .collect();
    assert_eq!(deliveries, ["bell"]);
}

#[test]
fn a_router_with_gateway_tools_waits_for_its_input_box() {
    let Some(sb) = Sandbox::new("handoff-gateway") else { return };
    let id = shift_fixture(&sb);
    sb.aca(&["plugin", "install", "aca.gateway"]);
    write(&sb.home.join("hold-screen"), "");
    let mut start = sb.cmd().args(["start", &id]).stdout(std::process::Stdio::null()).spawn().unwrap();
    let log = sb.home.join("state/plugin-logs/aca.router.log");
    assert!(sb.until(|| std::fs::read_to_string(&log).is_ok_and(|s| s.contains("tools/list ready after "))));
    let mut late = sb.cmd().args(["msg", &id, "after empty opening"]).stdout(std::process::Stdio::null()).spawn().unwrap();
    assert!(sb.until(|| sb.json(&["inbox", &id, "--json"]).as_array().is_some_and(|m| m.len() == 1)));
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert!(start.try_wait().unwrap().is_none() && late.try_wait().unwrap().is_none());
    std::fs::remove_file(sb.home.join("hold-screen")).unwrap();
    assert!(start.wait().unwrap().success() && late.wait().unwrap().success());
    assert!(shift_prompt(&sb, sb.json(&["show", &id, "--json"])["conv"].as_str().unwrap()).ends_with("只回一个字。"));
    assert_eq!(sb.as_session(&id, &["inbox", "take"], "").status.code(), Some(0));
    sb.hook(&id, "", r#"{"hook_event_name":"UserPromptSubmit","prompt":"another prompt"}"#);
    assert_eq!(sb.as_session(&id, &["inbox", "take"], "").status.code(), Some(2));
    assert!(
        sb.aca(&["events", "-n", "50"])
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .any(|e| e["event"] == "message.delivered" && e["how"] == "bell")
    );
    sb.aca(&["plugin", "gateway", "stop"]);
}

#[test]
fn simultaneous_mail_and_mail_during_router_start_and_stop_reach_one_shift() {
    use serde_json::json;
    use std::process::Stdio;
    let Some(sb) = Sandbox::new("shift-race") else { return };
    let id = shift_fixture(&sb);
    let show = || sb.json(&["show", &id, "--json"]);
    let inbox = || sb.json(&["inbox", &id, "--json"]);
    let before = show();
    let starts = || std::fs::read_to_string(sb.home.join("starts")).unwrap_or_default().lines().count();
    let submit = |conv: &str, text: &str| {
        sb.hook(&id, "", &json!({"hook_event_name":"UserPromptSubmit","session_id":conv,"prompt":text}).to_string())
    };
    let spawn = |args: &[&str]| sb.cmd().args(args).stdout(Stdio::null()).spawn().unwrap();
    // Both real senders reach the stopped router before either can acquire its start lock.
    let lock = sb.home.join(format!("state/inbox/{id}.shift"));
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let gate = std::fs::File::options().create(true).append(true).open(lock).unwrap();
    gate.lock().unwrap();
    let mut a = spawn(&["msg", "--via", "Discord", &id, "  first\nline  "]);
    let mut b = spawn(&["msg", "--via", "Discord", &id, "第二句"]);
    assert!(sb.until(|| inbox().as_array().unwrap().len() == 2));
    drop(gate);
    assert!(a.wait().unwrap().success() && b.wait().unwrap().success());
    let current = show();
    let conv = current["conv"].as_str().unwrap();
    assert_ne!(current["conv"], before["conv"]);
    for key in ["id", "title", "group", "tool", "account"] {
        assert_eq!(current[key], before[key], "{key}");
    }
    assert_eq!(sb.aca(&["group", "router", "project"]), id);
    let opening = shift_prompt(&sb, conv);
    for text in ["  first\nline  ", "第二句"] {
        assert_eq!(opening.matches(text).count(), 1, "{opening}");
    }
    assert_eq!(opening.matches("用户 · Discord").count(), 2, "{opening}");
    assert_eq!(starts(), 1);
    // The new process received its paste but has not submitted it. The bell must not steal its opening batch.
    let late = "while starting";
    sb.aca(&["msg", &id, late]);
    assert_eq!(sb.as_session(&id, &["inbox", "take"], "").status.code(), Some(0));
    assert!(inbox().as_array().unwrap().iter().all(|m| m["stage"] == "pending"));
    submit(conv, &opening);
    let mail = inbox();
    let first = mail[0]["text"].as_str().unwrap();
    let worker = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    assert!(sb.as_session(&id, &["msg", &worker, "dispatch"], "").status.success());
    let forwarded = sb.json(&["inbox", &worker, "--json"]);
    let words = forwarded[0]["text"].as_str().unwrap();
    assert!(words.contains("Discord,") && words.contains(&format!("「{first}」")), "{words}");
    assert_eq!((&mail[0]["stage"], &mail[1]["stage"], &mail[2]["stage"]), (&json!("got"), &json!("got"), &json!("pending")));
    let take = sb.as_session(&id, &["inbox", "take"], "");
    assert_eq!(take.status.code(), Some(2));
    assert!(String::from_utf8(take.stderr).unwrap().contains(late));
    assert_eq!(starts(), 1);

    // Synchronize on the agent actually processing SIGTERM, not a sleep before starting the second command.
    write(&sb.home.join("hold-stop"), "");
    let mut stopping = spawn(&["stop", &id]);
    assert!(sb.until(|| sb.home.join("stopping").exists()));
    let mut from_worker = sb.cmd().env("ACA_SESSION_ID", &worker).args(["msg", &id, "worker first"]).stdout(Stdio::null()).spawn().unwrap();
    assert!(sb.until(|| inbox().as_array().unwrap().len() == 4));
    let mut from_user = spawn(&["msg", &id, "user second"]);
    assert!(sb.until(|| inbox().as_array().unwrap().len() == 5));
    std::fs::remove_file(sb.home.join("hold-stop")).unwrap();
    assert!(stopping.wait().unwrap().success() && from_worker.wait().unwrap().success() && from_user.wait().unwrap().success());
    let next = show()["conv"].as_str().unwrap().to_string();
    assert_ne!(conv, next);
    let prompt = shift_prompt(&sb, &next);
    assert!(prompt.contains("worker first") && prompt.contains("user second") && prompt.contains(&worker), "{prompt}");
    assert_eq!(starts(), 2);
    // Exit before acknowledging the handoff: the next start must carry both originals again.
    sb.aca(&["stop", &id]);
    sb.aca(&["start", &id]);
    let final_conv = show()["conv"].as_str().unwrap().to_string();
    let prompt = shift_prompt(&sb, &final_conv);
    assert!(prompt.contains("worker first") && prompt.contains("user second"), "{prompt}");
    submit(&final_conv, &prompt);
    assert!(inbox().as_array().unwrap().iter().all(|m| m["stage"] == "got"));
    assert!(sb.as_session(&id, &["msg", &worker, "after worker"], "").status.success());
    assert_eq!(sb.json(&["inbox", &worker, "--json"])[1]["text"], "after worker");
    assert_eq!(sb.event_names().iter().filter(|s| s.as_str() == "session.started").count(), 3);
}

#[test]
fn router_delivery_rechecks_ten_minutes_and_an_expired_shift_without_a_ui() {
    use std::os::unix::fs::PermissionsExt;
    let Some(sb) = Sandbox::new("shift-idle") else { return };
    let id = shift_fixture(&sb);
    sb.aca(&["start", &id]);
    let show = || sb.json(&["show", &id, "--json"]);
    let first = show()["conv"].as_str().unwrap().to_owned();
    let opening = shift_prompt(&sb, &first);
    sb.hook(&id, "", &serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":first,"prompt":opening}).to_string());
    sb.hook(&id, "", r#"{"hook_event_name":"Stop","last_assistant_message":"ready"}"#);
    assert!(sb.as_session(&id, &["inbox", "watch"], "{}").status.success());
    // Keep the real pane, pid, screen and tmux operations; backdate just its three read-only activity clocks.
    let shim = sb.home.join("bin/tmux");
    write(
        &shim,
        r#"#!/bin/sh
if [ "$3" = list-panes ]; then
    format=$(printf '%s' "$6" | sed -e "s/#{session_activity}/$SHIFT_AT/g" -e "s/#{session_last_attached}/$SHIFT_AT/g" -e "s/#{window_activity}/$SHIFT_AT/g")
    exec "$REAL_TMUX" "$1" "$2" "$3" "$4" "$5" "$format"
fi
exec "$REAL_TMUX" "$@"
"#,
    );
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let tmux = std::env::split_paths(&path).map(|d| d.join("tmux")).find(|f| f.is_file()).unwrap();
    let send_at_age = |age: u64, text: &str| {
        let at = aca_core::paths::now() - age;
        let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
        db.execute("update sessions set created_at=?1 where id=?2", rusqlite::params![at as i64, id]).unwrap();
        let file = sb.home.join(format!("state/run/{id}.json"));
        let mut run: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        for key in ["started", "ts", "turn", "done"] {
            run[key] = at.into();
        }
        write(&file, &run.to_string());
        let result = sb
            .cmd()
            .env("PATH", format!("{}:{path}", shim.parent().unwrap().display()))
            .env("REAL_TMUX", &tmux)
            .env("SHIFT_AT", at.to_string())
            .args(["msg", &id, text])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    assert!(send_at_age(600, "warm").contains("已按回车,收件未确认"));
    assert_eq!(show()["conv"], first);
    assert_eq!(sb.as_session(&id, &["inbox", "take"], "").status.code(), Some(0));
    assert!(send_at_age(3601, "cold").contains("新一班"));
    let next = show()["conv"].as_str().unwrap().to_string();
    assert_ne!(next, first);
    assert!(shift_prompt(&sb, &next).ends_with("\ncold"));
}

#[test]
fn codex_router_keeps_stopped_mail_and_its_resume_arguments() {
    let Some(sb) = Sandbox::new("shift-codex") else { return };
    write(
        &sb.home.join("cx.sh"),
        r#"#!/bin/sh
for a do [ "$a" != queue ] || exit 1; done
printf '%s\0' "$@" > "$ACA_HOME/codex-args"
exec sleep 600
"#,
    );
    // Only the MCP fallback carries the instance token in argv. A normal plugin inherits it by name.
    let home = sb.home.join("codex-home");
    std::fs::create_dir_all(home.join("plugins/cache/aca")).unwrap();
    add_config(&sb, &format!(
        "[tools.cx]\nkind='codex'\ncmd=['/bin/sh',{:?}]\nenv={{CODEX_HOME={home:?}}}\n[router]\nidle='1s'\n",
        sb.home.join("cx.sh")
    ));
    let id = sb.aca(&["new", "cx", &sb.proj(), "-g", "p", "--hold"]);
    sb.aca(&["group", "router", "p", &id]);
    sb.aca(&["msg", &id, "held"]);
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "pending");
    assert_eq!(sb.json(&["show", &id, "--json"])["state"], "stopped");
    sb.aca(&["start", &id]);
    sb.hook_as("codex", &id, "", r#"{"hook_event_name":"SessionStart","session_id":"saved-thread"}"#);
    let args = sb.home.join("codex-args");
    let read_resume = || {
        sb.aca(&["stop", &id]);
        std::fs::remove_file(&args).unwrap();
        sb.aca(&["start", &id]);
        assert!(sb.until(|| std::fs::read(&args).is_ok_and(|s| s.windows(13).any(|w| w == b"saved-thread\0"))));
        std::fs::read(&args).unwrap()
    };
    let before = read_resume();
    assert!(before.windows(7).any(|w| w == b"resume\0"));
    let after = read_resume();
    // Each stop/start increments ACA_RUN_GEN and rotates ACA_INSTANCE_TOKEN; every other resume argument must stay identical.
    let extract_identity = |raw: &[u8]| {
        let mut items: Vec<String> = raw.split(|&b| b == 0).map(|s| String::from_utf8(s.to_vec()).unwrap()).collect();
        let mut run_gen = None;
        let mut token = None;
        let take_quoted = |s: &str, needle: &str| {
            let start = s.find(needle)? + needle.len();
            let end = start + s[start..].find('"')?;
            Some((start, end, s[start..end].to_string()))
        };
        for item in &mut items {
            for needle in ["ACA_RUN_GEN=\"", "ACA_RUN_GEN = \""] {
                while let Some((s, e, val)) = take_quoted(item, needle) {
                    if val == "<GEN>" {
                        break;
                    }
                    let parsed: u64 = val.parse().unwrap();
                    assert_eq!(*run_gen.get_or_insert(parsed), parsed, "mismatched ACA_RUN_GEN in {item}");
                    item.replace_range(s..e, "<GEN>");
                }
            }
            for needle in ["ACA_INSTANCE_TOKEN=\"", "ACA_INSTANCE_TOKEN = \""] {
                while let Some((s, e, val)) = take_quoted(item, needle) {
                    if val == "<TOKEN>" {
                        break;
                    }
                    assert_eq!(token.get_or_insert_with(|| val.clone()), &val, "mismatched ACA_INSTANCE_TOKEN in {item}");
                    item.replace_range(s..e, "<TOKEN>");
                }
            }
        }
        (run_gen.expect("missing ACA_RUN_GEN"), token.expect("missing ACA_INSTANCE_TOKEN"), items)
    };
    let (gen_before, tok_before, norm_before) = extract_identity(&before);
    let (gen_after, tok_after, norm_after) = extract_identity(&after);
    assert_eq!(gen_after, gen_before + 1);
    assert!(!tok_before.is_empty() && !tok_after.is_empty() && tok_after != tok_before);
    assert_eq!(norm_after, norm_before);
    assert!(!String::from_utf8(after).unwrap().contains("交接"));
    std::thread::sleep(std::time::Duration::from_secs(2));
    sb.aca(&["stop", "--idle", "1s"]);
    assert_ne!(sb.json(&["show", &id, "--json"])["state"], "stopped");
    assert_ne!(sb.json(&["show", &id, "--json"])["state"], "exited");
}

#[test]
fn tickets_watch_notices_and_a_due_timer_start_stopped_router_shifts() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("shift-notices") else { return };
    let id = shift_fixture(&sb);
    let worker = sb.aca(&["new", "fake", &sb.proj(), "-g", "project", "--parent", "-"]);
    let accept = |message: &str| {
        assert!(sb.until(|| !matches!(sb.json(&["show", &id, "--json"])["state"].as_str(), Some("stopped" | "exited"))));
        let conv = sb.json(&["show", &id, "--json"])["conv"].as_str().unwrap().to_owned();
        let prompt = shift_prompt(&sb, &conv);
        assert!(prompt.split("叫醒你的\n").nth(1).is_some_and(|body| body.contains(message)), "{prompt}");
        sb.hook(&id, "", &json!({"hook_event_name":"UserPromptSubmit","session_id":conv,"prompt":prompt}).to_string());
        assert!(sb.as_session(&id, &["msg", &worker, "dispatch"], "").status.success());
        let mail = sb.json(&["inbox", &worker, "--json"]);
        assert_eq!(mail.as_array().unwrap().last().unwrap()["text"], "dispatch");
        sb.aca(&["stop", &id]);
    };
    sb.aca(&["task", "add", "-g", "project", "-t", "queued"]);
    accept("#1 新任务");
    sb.aca(&["task", "add", "-g", "project", "-t", "plain", "--to", &worker]);
    assert!(sb.as_session(&worker, &["task", "done", "2", "finished"], "").status.success());
    accept("#2 完成");
    sb.aca(&["task", "add", "-g", "project", "-t", "watched", "--watch", "--to", &worker]);
    for (event, fields, text) in [
        ("Stop", json!({"last_assistant_message":"still working"}), "still working"),
        ("PreToolUse", json!({"tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"green?"}]}}), "green?"),
        ("StopFailure", json!({"error":"failed now"}), "failed now"),
        ("SessionEnd", json!({"reason":"prompt_input_exit"}), "#3"),
    ] {
        sb.hook(&worker, "", r#"{"hook_event_name":"UserPromptSubmit","prompt":"work"}"#);
        let mut payload = fields;
        payload["hook_event_name"] = event.into();
        sb.hook(&worker, "", &payload.to_string());
        accept(text);
    }
    assert!(sb.as_session(&worker, &["task", "done", "3", "all good"], "").status.success());
    accept("#3 完成");
    assert!(sb.as_session(&id, &["msg", "--in", "1s", &id, "check again"], "").status.success());
    accept("check again");
}

#[test]
fn mail_arriving_while_tmux_is_starting_the_router_waits_for_its_turn() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    let Some(sb) = Sandbox::new("shift-launch") else { return };
    let id = shift_fixture(&sb);
    let mut log = std::fs::File::options().append(true).open(sb.home.join("state/events.jsonl")).unwrap();
    for n in 0..17 {
        writeln!(log, "{}", serde_json::json!({"ts":100000+n,"event":"turn.done","session":id,"last":format!("reply-{n:02}")})).unwrap();
    }
    drop(log);
    let shim = sb.home.join("bin/tmux");
    write(
        &shim,
        r#"#!/bin/sh
if [ "$3" = new-session ]; then
    touch "$ACA_HOME/launching"
    while [ -f "$ACA_HOME/launching" ]; do sleep 0.05; done
fi
exec "$REAL_TMUX" "$@"
"#,
    );
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let tmux = std::env::split_paths(&path).map(|d| d.join("tmux")).find(|f| f.is_file()).unwrap();
    let mut launch = sb
        .cmd()
        .env("PATH", format!("{}:{path}", shim.parent().unwrap().display()))
        .env("REAL_TMUX", tmux)
        .args(["msg", &id, "first"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(sb.until(|| sb.home.join("launching").exists()));
    let mut late = sb.cmd().args(["msg", &id, "late"]).stdout(Stdio::null()).spawn().unwrap();
    let mut manual = sb.cmd().args(["start", &id]).stdout(Stdio::null()).spawn().unwrap();
    assert!(sb.until(|| sb.json(&["inbox", &id, "--json"]).as_array().unwrap().len() == 2));
    assert!(launch.try_wait().unwrap().is_none() && late.try_wait().unwrap().is_none());
    std::fs::remove_file(sb.home.join("launching")).unwrap();
    assert!(launch.wait().unwrap().success() && late.wait().unwrap().success() && manual.wait().unwrap().success());
    let current = sb.json(&["show", &id, "--json"]);
    let conv = current["conv"].as_str().unwrap();
    let opening = shift_prompt(&sb, conv);
    assert!(opening.ends_with("\nfirst") && !opening.contains("late"), "{opening}");
    assert_eq!(opening.matches("reply-").count(), 15);
    assert!(!opening.contains("reply-01") && opening.contains("reply-02") && opening.contains("reply-16"));
    sb.hook(&id, "", &serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":conv,"prompt":opening}).to_string());
    let take = sb.as_session(&id, &["inbox", "take"], "");
    assert_eq!(take.status.code(), Some(2));
    assert!(String::from_utf8(take.stderr).unwrap().contains("「late」"));
    assert!(sb.json(&["inbox", &id, "--json"]).as_array().unwrap().iter().all(|m| m["stage"] == "got"));
    assert_eq!(sb.event_names().iter().filter(|e| *e == "session.started").count(), 1);
}

#[test]
fn a_router_woken_on_a_cold_tmux_server_only_passes_its_own_identity_to_the_pane() {
    let Some(sb) = Sandbox::new("cold-server-env") else { return };
    write(
        &sb.home.join("agent.sh"),
        r#"#!/bin/sh
dump="$ACA_HOME/env-$ACA_SESSION_ID"
env | sed -n '/^ACA_/p' > "$dump.tmp" && mv "$dump.tmp" "$dump"
if [ -n "$ACA_ROUTER_SHIFT" ]; then exec python3 "$ACA_HOME/router.py" "$@"; fi
exec sleep 600
"#,
    );
    let sender = sb.aca(&["new", "fake", &sb.proj(), "--hold"]);
    let router = sb.aca(&["new", "fake", &sb.proj(), "-g", "project", "--hold"]);
    sb.aca(&["group", "router", "project", &router]);
    assert!(sb.tmux(&["show-environment", "-g", "PATH"]).is_empty());
    let private = [
        ("ACA_SETTING_TOKEN", "x"),
        ("ACA_SETTING_URL", "fake-url"),
        ("ACA_PLUGIN_EVENT", "y"),
        ("ACA_ARG_TO", "z"),
        ("ACA_INPUT_FILE", "input"),
        ("ACA_ROUTER_GROUP", "sender-group"),
        ("ACA_SESSION_PARENT", "sender-parent"),
        ("ACA_INVOKED_BY", "agent"),
        ("ACA_ENV", "1"),
    ];
    let out = sb
        .cmd()
        .envs(private)
        .env("ACA_SESSION_ID", &sender)
        .env("ACA_ROUTER_SHIFT", "sender-shift")
        .env("ACA_TOOL", "sender-tool")
        .env("ACA_BIN", "sender-bin")
        .args(["msg", &router, "wake up"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(sb.json(&["inbox", &router, "--json"])[0]["from"], sender);
    let shift = sb.json(&["show", &router, "--json"])["conv"].as_str().unwrap().to_owned();
    assert!(!shift.is_empty());
    let pid = sb.tmux(&["display-message", "-p", "#{pid}"]);
    let ordinary = sb.aca(&["new", "fake", &sb.proj()]);
    assert!(!pid.is_empty() && sb.tmux(&["display-message", "-p", "#{pid}"]) == pid);

    let pane_env = |id: &str| {
        let dump = sb.home.join(format!("env-{id}"));
        assert!(sb.until(|| dump.exists()));
        std::fs::read_to_string(dump).unwrap()
    };
    for (id, dump) in
        [("", sb.tmux(&["show-environment", "-g"])), (router.as_str(), pane_env(&router)), (ordinary.as_str(), pane_env(&ordinary))]
    {
        let vars: std::collections::HashMap<_, _> = dump.lines().filter_map(|line| line.split_once('=')).collect();
        for (key, _) in private {
            assert!(!vars.contains_key(key), "{key} in {id:?}");
        }
        assert_eq!(vars.get("ACA_LANG"), Some(&"zh"));
        assert_eq!(vars.get("ACA_HOME").copied(), sb.home.to_str());
        assert_eq!(vars.get("ACA_TMUX_SOCKET").copied(), Some(sb.socket.as_str()));
        assert_eq!(vars.get("ACA_ROUTER_SHIFT").copied(), (id == router).then_some(shift.as_str()));
        assert_eq!(vars.get("ACA_SESSION_ID").copied(), (!id.is_empty()).then_some(id));
        assert_eq!(vars.get("ACA_TOOL").copied(), (!id.is_empty()).then_some("fake"));
        assert_eq!(vars.get("ACA_BIN").copied(), (!id.is_empty()).then_some(env!("CARGO_BIN_EXE_aca")));
    }
}

#[test]
fn discord_posts_complete_channel_replies_in_order_and_keeps_ordinary_previews() {
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    let Some(sb) = Sandbox::new("discord-post") else { return };
    assert!(Command::new("jq").arg("--version").output().unwrap().status.success());
    let curl = sb.home.join("bin/curl");
    write(
        &curl,
        r#"#!/bin/sh
for body do :; done
printf '%s\n' "$body" | jq -c . >> "$CAPTURE"
"#,
    );
    let aca = sb.home.join("bin/aca");
    write(&aca, "#!/bin/sh\nprintf '%s\\n' \"$ROW\"\n");
    for f in [&curl, &aca] {
        std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let capture = sb.home.join("posts");
    let payloads = |event: &str, data: Value, attached: bool, mention: &str| {
        write(&capture, "");
        let out = Command::new("sh")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugins/discord/post.sh"))
            .env("PATH", format!("{}:{}", curl.parent().unwrap().display(), std::env::var("PATH").unwrap()))
            .env("ACA_BIN", &aca)
            .env("ACA_SETTING_URL", "fake-webhook")
            .env("ACA_SETTING_MENTION", mention)
            .env("ACA_SESSION_ID", "desk")
            .env("ACA_PLUGIN_EVENT", event)
            .env("ACA_PLUGIN_EVENT_JSON", data.to_string())
            .env("ROW", json!({"attached":u8::from(attached),"title":"desk"}).to_string())
            .env("CAPTURE", &capture)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        std::fs::read_to_string(&capture).unwrap().lines().map(|line| serde_json::from_str::<Value>(line).unwrap()).collect::<Vec<_>>()
    };
    let post = |event, data, attached| {
        payloads(event, data, attached, "").into_iter().map(|v| v["content"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };
    let text = "字".repeat(351) + "\n  quoted \"reply\"  \n";
    assert_eq!(post("turn.done", json!({"via":"Discord","last":text}), true), [text.as_str()]);
    assert_eq!(post("turn.done", json!({"last":text}), false), [format!("**✓ desk**\n{}", "字".repeat(300))]);
    assert!(post("turn.done", json!({"via":"Matrix","last":text}), true).is_empty());
    let first = "路".repeat(1999) + "\n";
    let second = " ".to_owned() + &"🌱".repeat(1998) + "\n";
    assert_eq!(post("turn.done", json!({"via":"Discord","last":format!("{first}{second}")}), true), [first, second]);
    assert_eq!(post("agent.waiting", json!({"via":"Discord","ask":"Which?"}), true), ["Which?"]);
    assert_eq!(post("turn.failed", json!({"via":"Discord","error":"connection lost"}), true), ["connection lost"]);
    let id = "123456789012345678";
    let mention = format!("<@{id}> ");
    let first = "问".repeat(2000 - mention.len());
    let rest = "\n<@999> 🌱\n";
    let ask = json!({"via":"Discord","ask":format!("{first}{rest}")});
    assert_eq!(
        payloads("agent.waiting", ask, true, id),
        [
            json!({"username":"aca","content":format!("{mention}{first}"),"allowed_mentions":{"parse":[],"users":[id]}}),
            json!({"username":"aca","content":rest,"allowed_mentions":{"parse":[]}}),
        ]
    );
    for (event, field, mention) in [("turn.done", "last", id), ("turn.failed", "error", id), ("agent.waiting", "ask", "")] {
        assert_eq!(
            payloads(event, json!({"via":"Discord",field:"<@999>"}), true, mention),
            [json!({"username":"aca","content":"<@999>","allowed_mentions":{"parse":[]}})]
        );
    }
}

#[test]
fn discord_wakes_the_desk_and_only_its_channel_turns_return_via_discord() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("discord-shift") else { return };
    let id = shift_fixture(&sb);
    sb.aca(&["group", "dir", "project", &sb.proj()]);
    add_config(&sb, &format!("[scratch]\ndir={:?}\n", sb.proj()));
    sb.aca(&["msg", "desk", "--via", "Discord", "dispatch now"]);
    let conv = sb.json(&["show", &id, "--json"])["conv"].as_str().unwrap().to_owned();
    let opening = shift_prompt(&sb, &conv);
    assert!(opening.contains("总台交接") && opening.contains("用户 · Discord"));
    let hook = |v: Value| sb.hook(&id, "", &v.to_string());
    let events = || sb.aca(&["events", "-n", "100"]).lines().map(|s| serde_json::from_str::<Value>(s).unwrap()).collect::<Vec<_>>();
    let last = |name: &str| events().into_iter().rev().find(|v| v["event"] == name && v["session"] == id).unwrap();
    hook(json!({"hook_event_name":"UserPromptSubmit","session_id":conv,"prompt":opening}));
    hook(json!({"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"Which?"}]}}));
    assert_eq!(last("agent.waiting")["via"], "Discord");
    hook(json!({"hook_event_name":"Stop","last_assistant_message":"confirmed"}));
    assert_eq!(last("turn.done")["via"], "Discord");
    hook(json!({"hook_event_name":"UserPromptSubmit","prompt":"local input"}));
    hook(json!({"hook_event_name":"Stop","last_assistant_message":"local reply"}));
    assert!(last("turn.done").get("via").is_none());
    assert!(sb.as_session(&id, &["inbox", "watch"], "{}").status.success());
    sb.aca(&["msg", "desk", "--via", "Discord", "warm shift"]);
    assert_eq!(sb.as_session(&id, &["inbox", "take"], "").status.code(), Some(0));
    hook(json!({"hook_event_name":"UserPromptSubmit","prompt":"warm shift"}));
    hook(json!({"hook_event_name":"StopFailure","error":"timeout"}));
    assert_eq!(last("turn.failed")["via"], "Discord");
    hook(json!({"hook_event_name":"UserPromptSubmit","prompt":"ordinary turn"}));
    sb.aca(&["msg", "desk", "--via", "Discord", "mid-turn addition"]);
    assert_eq!(sb.as_session(&id, &["inbox", "take"], "").status.code(), Some(2));
    hook(json!({"hook_event_name":"Stop","last_assistant_message":"ordinary reply"}));
    assert!(last("turn.done").get("via").is_none());
}

#[test]
fn channel_mail_to_ordinary_agents_preserves_the_input_and_tracks_its_turn() {
    use serde_json::json;
    let Some(sb) = Sandbox::new("ordinary-via") else { return };
    sb.screen_tools();
    let words = "say | $ and quotes \" as written";
    for (tool, kind) in [("scr", "claude"), ("fcx", "codex")] {
        let id = sb.aca(&["new", tool, &sb.proj()]);
        let pane = sb.pane(&id);
        sb.hook_as(kind, &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"channel-thread"}"#);
        if kind == "claude" {
            sb.set_screen(&id, &pane, "ready\n❯ ");
        }
        let sent = sb.aca(&["msg", "--via", "Matrix", &id, words]);
        if kind == "codex" {
            assert!(sb.queued().contains(&format!("--message\n{words}\n")));
        } else {
            assert!(sent.contains("已按回车,收件未确认"), "{sent}");
            assert!(sb.wait_screen(&pane, words).contains(words));
        }
        let submit = |text| {
            sb.hook_as(
                kind,
                &id,
                &pane,
                &json!({"hook_event_name":"UserPromptSubmit","session_id":"channel-thread","prompt":text}).to_string(),
            )
        };
        let done = || {
            sb.hook_as(kind, &id, &pane, r#"{"hook_event_name":"Stop","last_assistant_message":"received"}"#);
            sb.aca(&["events", "-n", "50"])
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .rfind(|e| e["session"] == id && e["event"] == "turn.done")
                .unwrap()
        };
        let q = sb.queued();
        submit(if kind == "codex" { q.split_once("--message\n").unwrap().1.strip_suffix("\n----\n").unwrap() } else { words });
        assert_eq!(done()["via"], "Matrix");
        submit("local");
        assert!(done().get("via").is_none());
        assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["text"], words);
    }
}

/// A cold router's new shift dies before its input box comes up, so delivering the message fails — but the message is in
/// its inbox already. `aca msg` says it's held (exit 0) instead of failing, which would have a relay like the Discord plugin
/// send it again the next minute and the inbox hold it twice; a retry 20 seconds later starts another shift and hands it over.
/// Errors from before it's put in still fail the command
#[test]
fn a_message_already_in_the_inbox_is_held_not_failed_when_delivering_it_fails() {
    use serde_json::json;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let Some(sb) = Sandbox::new("held-on-error") else { return };
    let id = shift_fixture(&sb);
    let text = "冷启动时的一句";
    // The new shift stays on "loading" and its pane is closed once it has listed its tools: the handoff never finds the input box
    write(&sb.home.join("hold-screen"), "");
    let msg = sb.cmd().args(["msg", "--via", "Discord", &id, text]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let log = sb.home.join("state/plugin-logs/aca.router.log");
    assert!(sb.until(|| std::fs::read_to_string(&log).is_ok_and(|s| s.contains("tools/list ready after "))));
    let pane = sb.tmux(&["list-panes", "-a", "-F", "#{pane_id}"]);
    sb.tmux(&["kill-pane", "-t", &pane]);
    let o = msg.wait_with_output().unwrap();
    let (out, err) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(o.status.success(), "aca msg 退出码 {:?}:{out}{err}", o.status.code());
    assert!(out.contains("暂存:无法送达(会话未运行)"), "{out}");
    let inbox = || sb.json(&["inbox", &id, "--json"]);
    let mail = inbox();
    assert_eq!(mail.as_array().unwrap().len(), 1, "{mail}");
    assert_eq!((mail[0]["text"].as_str(), mail[0]["stage"].as_str()), (Some(text), Some("pending")), "{mail}");

    // The retry: this shift comes up, gets the message in its opening once, and it's delivered
    std::fs::remove_file(sb.home.join("hold-screen")).unwrap();
    let opening = sb.home.join(format!("open-{id}"));
    let t = Instant::now();
    while !std::fs::read_to_string(&opening).is_ok_and(|s| s.contains(text)) {
        assert!(t.elapsed() < Duration::from_secs(45), "重试没有送达:{}", inbox());
        std::thread::sleep(Duration::from_millis(200));
    }
    let opening = std::fs::read_to_string(&opening).unwrap();
    assert_eq!(opening.matches(text).count(), 1, "{opening}");
    let conv = sb.json(&["show", &id, "--json"])["conv"].as_str().unwrap().to_string();
    sb.hook(&id, "", &json!({"hook_event_name":"UserPromptSubmit","session_id":conv,"prompt":opening}).to_string());
    let mail = inbox();
    assert_eq!((mail.as_array().unwrap().len(), mail[0]["stage"].as_str()), (1, Some("got")), "{mail}");
    assert_eq!(std::fs::read_to_string(sb.home.join("starts")).unwrap().lines().count(), 2);

    // Not put in at all: still a failure
    let o = sb.run(&["msg", "nope", "x"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{err}");
    assert!(err.contains("没有会话 nope"), "{err}");
    assert_eq!(sb.json(&["inbox", &id, "--json"]).as_array().unwrap().len(), 1);
}

/// Moving a restricted `aca events -f` caller out of a private group immediately revokes
/// subsequent private events while keeping public events flowing; removing the caller closes
/// the restricted stream without falling back to owner.
#[test]
fn v03_a1_follow_revocation() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let Some(sb) = Sandbox::new("a1-follow-revocation") else { return };
    sb.aca(&["group", "create", "A"]);
    sb.aca(&["group", "create", "B"]);
    sb.aca(&["group", "visibility", "B", "private"]);

    let a = sb.aca(&["new", "shell", &sb.proj(), "-g", "A"]);
    let b = sb.aca(&["new", "shell", &sb.proj(), "-g", "B"]);
    let h = sb.aca(&["new", "shell", &sb.proj(), "-g", "B"]);
    sb.aca(&["msg", &h, "READY-IN-B"]);

    struct Follower(std::process::Child);
    impl Drop for Follower {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut follower = Follower(
        sb.cmd()
            .env("ACA_SESSION_ID", &b)
            .args(["events", "-f", "-n", "1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let (out, lines) = (follower.0.stdout.take().unwrap(), seen.clone());
    let reader = std::thread::spawn(move || {
        BufReader::new(out).lines().map_while(Result::ok).for_each(|l| lines.lock().unwrap().push(l));
    });

    // Readiness sync: follower is live and receiving B-internal events while b is in B.
    assert!(sb.until(|| seen.lock().unwrap().iter().any(|l| l.contains("READY-IN-B"))), "{:?}", seen.lock().unwrap());

    // Owner moves b from private B into shared A; fresh ls as b must no longer see h.
    sb.aca(&["move", &b, "A"]);
    let ls = sb.cmd().env("ACA_SESSION_ID", &b).args(["ls", "--json"]).output().unwrap();
    assert!(ls.status.success(), "{}", String::from_utf8_lossy(&ls.stderr));
    let ls_out = String::from_utf8_lossy(&ls.stdout);
    assert!(!ls_out.contains(&h), "moved caller still sees private session in ls: {ls_out}");

    // Emit private B event first, then public A event; arrival of the public event proves
    // the follower already scanned past the private one.
    sb.aca(&["msg", &h, "PRIVATE-AFTER-MOVE"]);
    sb.aca(&["msg", &a, "PUBLIC-AFTER-MOVE"]);
    assert!(
        sb.until(|| seen.lock().unwrap().iter().any(|l| l.contains("PUBLIC-AFTER-MOVE"))),
        "public event not delivered: {:?}",
        seen.lock().unwrap()
    );

    let after_move = seen.lock().unwrap().clone();
    assert!(after_move.iter().any(|l| l.contains("READY-IN-B")), "{after_move:?}");
    assert!(after_move.iter().any(|l| l.contains("PUBLIC-AFTER-MOVE")), "{after_move:?}");
    assert!(!after_move.iter().any(|l| l.contains("PRIVATE-AFTER-MOVE")), "leaked private event after move: {after_move:?}");

    // Deleting the caller identity must close the restricted follower without falling back to owner.
    sb.aca(&["rm", &b]);
    sb.aca(&["msg", &h, "PRIVATE-AFTER-RM"]);
    let deadline = Instant::now() + Duration::from_secs(8);
    let exit = loop {
        if let Some(st) = follower.0.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < deadline, "follower stayed alive after caller removal");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!exit.success(), "follower must fail closed when caller disappears: {exit}");
    reader.join().unwrap();

    let final_seen = seen.lock().unwrap().clone();
    assert!(!final_seen.iter().any(|l| l.contains("PRIVATE-AFTER-MOVE")), "{final_seen:?}");
    assert!(!final_seen.iter().any(|l| l.contains("PRIVATE-AFTER-RM")), "{final_seen:?}");
}

/// `aca events -f` while the log rotates: the lines that went into the old file after it last looked, and those already in
/// the new one when it notices, are each printed once and in order. It's stopped (SIGSTOP) across the rotation so it can't
/// look in between, as if its 100 ms nap had fallen right there
#[test]
fn following_the_events_across_a_rotation_prints_every_line_once_and_in_order() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    let Some(sb) = Sandbox::new("events-rotate") else { return };
    let sh = sb.aca(&["new", "shell", &sb.proj()]);
    let rotated = sb.home.join("state/events.jsonl.1");
    // A little under the 4 MB limit: the next few events go into this file and take it over, the one after rotates it
    let mut f = std::fs::OpenOptions::new().append(true).open(sb.home.join("state/events.jsonl")).unwrap();
    let pad = "x".repeat(200);
    let mut n = 0;
    while f.metadata().unwrap().len() < 4 * 1024 * 1024 - 3000 {
        writeln!(f, "{{\"ts\":0,\"event\":\"fill\",\"session\":\"\",\"n\":{n},\"pad\":\"{pad}\"}}").unwrap();
        n += 1;
    }
    drop(f);

    struct Follower(std::process::Child);
    impl Drop for Follower {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut follower = Follower(sb.cmd().args(["events", "-f", "-n", "1"]).stdout(Stdio::piped()).spawn().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let (out, lines) = (follower.0.stdout.take().unwrap(), seen.clone());
    std::thread::spawn(move || BufReader::new(out).lines().map_while(Result::ok).for_each(|l| lines.lock().unwrap().push(l)));
    let marks = || -> Vec<String> {
        let seen = seen.lock().unwrap();
        let events = seen.iter().filter_map(|l| serde_json::from_str::<Value>(l).ok());
        events.filter(|e| e["event"] == "message.sent").map(|e| e["text"].as_str().unwrap_or("").to_string()).collect()
    };
    // It's up: the last line already there
    let last = format!("\"n\":{},", n - 1);
    assert!(sb.until(|| seen.lock().unwrap().iter().any(|l| l.contains(&last))));
    let say = |mark: &str| {
        sb.aca(&["msg", &sh, mark]);
    };
    let mut want = vec!["mark-00".to_string()];
    say("mark-00");
    assert!(sb.until(|| marks() == want), "{:?}", marks());

    let pid = follower.0.id().to_string();
    let signal = |sig: &str| assert!(Command::new("kill").args([sig, &pid]).status().unwrap().success());
    signal("-STOP");
    // While it can't look: events into the old file, the rotation, events into the new one
    let (mut before, mut after) = (0, 0);
    for i in 1..60 {
        let mark = format!("mark-{i:02}");
        say(&mark);
        want.push(mark);
        if !rotated.exists() {
            before += 1;
        } else {
            after += 1;
            if after == 3 {
                break;
            }
        }
    }
    assert!(before > 0 && after == 3, "轮转前 {before} 条,轮转后 {after} 条");
    signal("-CONT");
    // And one more once it's looking again
    say("mark-last");
    want.push("mark-last".into());
    sb.until(|| marks().last().is_some_and(|m| m == "mark-last"));
    assert_eq!(marks(), want);
}

/// The new file can grow past where the old one was read to before `aca events -f` looks again: it isn't any smaller, but
/// it's another file, so it's read from its start. Then a second rotation while it's looking
#[test]
fn following_the_events_reads_a_new_file_from_its_start_even_once_it_outgrew_the_old_one() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    let Some(sb) = Sandbox::new("events-regrow") else { return };
    let sh = sb.aca(&["new", "shell", &sb.proj()]);
    let live = sb.home.join("state/events.jsonl");
    let pad = "x".repeat(200);
    let fill = |tag: &str, to: u64| {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&live).unwrap();
        let mut n = 0;
        while f.metadata().unwrap().len() <= to {
            writeln!(f, "{{\"ts\":0,\"event\":\"{tag}\",\"session\":\"\",\"n\":{n},\"pad\":\"{pad}\"}}").unwrap();
            n += 1;
        }
        n
    };
    // Over the limit already: the next event rotates it
    let old = fill("fill", 4 * 1024 * 1024);
    struct Follower(std::process::Child);
    impl Drop for Follower {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut follower = Follower(sb.cmd().args(["events", "-f", "-n", "1"]).stdout(Stdio::piped()).spawn().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let (out, lines) = (follower.0.stdout.take().unwrap(), seen.clone());
    std::thread::spawn(move || BufReader::new(out).lines().map_while(Result::ok).for_each(|l| lines.lock().unwrap().push(l)));
    let events = || -> Vec<Value> { seen.lock().unwrap().iter().filter_map(|l| serde_json::from_str(l).ok()).collect() };
    let last = format!("\"n\":{},", old - 1);
    assert!(sb.until(|| seen.lock().unwrap().iter().any(|l| l.contains(&last))));

    let pid = follower.0.id().to_string();
    let signal = |sig: &str| assert!(Command::new("kill").args([sig, &pid]).status().unwrap().success());
    signal("-STOP");
    sb.aca(&["msg", &sh, "mark-a"]);
    assert!(sb.home.join("state/events.jsonl.1").exists());
    // The new file, past the old one's size before it looks again
    let grown = fill("grown", 4 * 1024 * 1024 + 10_000);
    signal("-CONT");
    let marks = || -> Vec<String> {
        events().iter().filter(|e| e["event"] == "message.sent").map(|e| e["text"].as_str().unwrap_or("").to_string()).collect()
    };
    let grown_seen = || events().iter().filter(|e| e["event"] == "grown").map(|e| e["n"].as_u64().unwrap()).collect::<Vec<_>>();
    sb.until(|| grown_seen().len() as u64 >= grown);
    let broken = seen.lock().unwrap().iter().filter(|l| serde_json::from_str::<Value>(l).is_err()).count();
    assert_eq!((marks(), grown_seen().len() as u64, broken), (vec!["mark-a".to_string()], grown, 0));
    assert_eq!(grown_seen(), (0..grown).collect::<Vec<_>>());
    // That one is over the limit too: the next event rotates it while it's looking
    sb.aca(&["msg", &sh, "mark-b"]);
    sb.until(|| marks().len() >= 2);
    assert_eq!(marks(), ["mark-a", "mark-b"]);
    assert_eq!(grown_seen().len() as u64, grown);
}

/// Whatever starts the tmux server first leaves it in that directory: started from a plugin's directory, which an upgrade
/// later swaps out and deletes, every pane made after that would stay in the deleted directory whatever `-c` says (tmux 3.8
/// on macOS; an agent like Claude exits at once there). aca's tmux commands run from the home directory, so the server never
/// sits in one that can go away
#[test]
fn panes_start_in_their_own_directory_after_the_one_the_tmux_server_was_started_from_is_deleted() {
    let Some(sb) = Sandbox::new("tmux-cwd") else { return };
    let launch = sb.home.join("plugin-dir");
    std::fs::create_dir_all(&launch).unwrap();
    // The first aca command, from that directory, starts the server
    let o = sb.cmd().current_dir(&launch).args(["new", "fake", &sb.proj(), "-t", "first"]).output().unwrap();
    assert!(o.status.success(), "{o:?}");
    std::fs::remove_dir_all(&launch).unwrap();
    let dir = sb.home.join("work");
    std::fs::create_dir_all(&dir).unwrap();
    let id = sb.aca(&["new", "fake", &dir.to_string_lossy(), "-t", "second"]);
    let pane = sb.pane(&id);
    sb.wait_screen(&pane, "fake agent up");
    let here = sb.tmux(&["display-message", "-p", "-t", &pane, "#{pane_current_path}"]);
    assert_eq!(here, std::fs::canonicalize(&dir).unwrap().to_string_lossy(), "{}", sb.tmux(&["display-message", "-p", "-t", &pane, "#{pane_start_path}"]));
}

#[test]
fn handoff_from_history_to_another_harness_sends_one_live_reference_and_keeps_the_source_stopped() {
    let Some(sb) = Sandbox::new("ref-success") else { return };
    sb.aca(&["plugin", "install", "aca.core"]);
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    write(&cfg, &format!("{base}\n[tools.fcx]\nkind='codex'\ncmd=['/bin/sh',{:?}]\n", sb.home.join("agent.sh")));
    let id = sb.aca(&["new", "fake", &sb.proj(), "-g", "auth", "-t", "修登录"]);
    sb.aca(&["history", "add", &id]);
    assert_eq!(sb.aca(&["ref", &id, "--short"]), format!("[aca:{id} 修登录]"));
    let h = sb.json(&["handoff", &id, "--to", "fcx", "--also", "验证超时", "--wait", "12", "--json"]);
    assert_eq!(h["sent"], true, "{h}");
    let child = h["id"].as_str().unwrap();
    let show = sb.json(&["show", child, "--json"]);
    assert_eq!(show["group"], "auth");
    assert_eq!(show["dir"], sb.json(&["show", &id, "--json"])["dir"]);
    let pane = sb.pane(child);
    let text = sb.tmux(&["capture-pane", "-p", "-t", &pane]);
    assert!(text.contains("验证超时") && text.contains(&format!("aca output '{id}' --recent")), "{text}");
    assert!(!text.contains("read_ref") && !text.contains(".jsonl"), "{text}");
    assert_eq!(text.matches(&format!("[aca:{id} 修登录]")).count(), 1, "{text}");
    assert_eq!(sb.json(&["history", "ls", "--json"])[0]["id"], id);
    assert!(!sb.home.join("state/ui/handoff").exists());
}

#[test]
fn handoff_without_a_record_saves_a_reference_and_the_goal_on_timeout() {
    let Some(sb) = Sandbox::new("ref-handoff") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "修登录"]);
    let notes = sb.home.join("state/ui/notes");
    write(&notes, &serde_json::json!({id.clone(): "保留旧接口"}).to_string());
    let h = sb.json(&["handoff", &id, "--to", "fake", "--also", "补并发测试", "--wait", "0", "--json"]);
    assert_eq!(h["sent"], false, "{h}");
    let child = h["id"].as_str().unwrap();
    assert_ne!(child, id);
    let saved: Value = serde_json::from_slice(&std::fs::read(&notes).unwrap()).unwrap();
    let text = saved[child].as_str().unwrap();
    assert!(text.contains(&format!("[aca:{id} 修登录]")) && text.contains("保留旧接口") && text.ends_with("补并发测试"), "{text}");
    assert!(saved.get(&id).is_none() && !sb.home.join("state/ui/handoff").exists());
}

#[test]
fn ref_prints_a_single_reference_with_an_optional_cli_hint() {
    let Some(sb) = Sandbox::new("ref-line") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "修登录"]);
    let out = sb.aca(&["ref", &id]);
    assert_eq!(out, format!("[aca:{id} 修登录] (aca output '{id}' --recent)"));
    assert_eq!(sb.aca(&["ref", &id, "--short"]), format!("[aca:{id} 修登录]"));
    // By title too, as every command takes a session
    assert_eq!(sb.aca(&["ref", "修登录"]), out);
    let o = sb.run(&["ref", "nope-nope"]);
    assert!(!o.status.success());
}

/// `aca names --json` (what Rex's new-agent list reads) is the `n` menu: [ui] menu's order, hidden ones left out, each row's
/// id what `aca new` takes. Plain `aca names` (completion and scripts read it) stays as it was, byte for byte
#[test]
fn names_json_is_the_menu_in_its_order_and_plain_names_is_unchanged() {
    let Some(sb) = Sandbox::new("names-json") else { return };
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    let (a, b) = (sb.home.join("acct-a"), sb.home.join("acct-b"));
    write(
        &cfg,
        &format!(
            "{base}\n[accounts.claude]\na = \"{}\"\nb = \"{}\"\n\n[ui]\nmenu = [\"b\", \"fake\", \"shell\", \"a\"]\nhide = [\"codex\"]\n",
            a.display(),
            b.display()
        ),
    );
    let o = sb.run(&["names"]);
    assert!(o.status.success());
    assert_eq!(String::from_utf8_lossy(&o.stdout), "claude\ncodex\npi\nomp\nopencode\nagy\nshell\nfake\nclaude:a\nclaude:b\n");
    let rows = sb.json(&["names", "--json"]);
    let rows = rows.as_array().unwrap();
    let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    // The ones [ui] menu names, in its order; others (pi, omp, opencode, agy when installed here) after them; codex hidden
    assert_eq!(ids[..4], ["claude:b", "fake", "shell", "claude:a"], "{ids:?}");
    assert!(!ids.contains(&"codex"), "{ids:?}");
    assert_eq!((rows[0]["name"].as_str(), rows[0]["agent"].as_str()), (Some("b"), Some("claude")));
    assert_eq!(rows[2]["text"].as_str(), Some("仅打开终端"));
    // Each id is what `aca new` takes
    let id = sb.aca(&["new", ids[1], &sb.proj(), "-t", "从列表开的"]);
    assert_eq!(sb.json(&["show", &id, "--json"])["tool"], "fake");
}

/// `aca rm` with several ids (Rex's 「删除会话」 (delete sessions) list): running and stopped ones alike go, each said; one that
/// isn't there doesn't hold up the rest, and the command fails naming it
#[test]
fn rm_takes_several_ids_and_names_the_ones_it_couldnt_delete() {
    let Some(sb) = Sandbox::new("rm-many") else { return };
    let ids: Vec<String> = ["甲", "乙", "丙", "丁"].iter().map(|t| sb.aca(&["new", "fake", &sb.proj(), "-t", t])).collect();
    sb.aca(&["stop", &ids[1]]);
    let o = sb.run(&["rm", &ids[0], &ids[1], "nope-nope", &ids[2]]);
    assert!(!o.status.success());
    assert_eq!(String::from_utf8_lossy(&o.stdout), "已删除「甲」\n已删除「乙」\n已删除「丙」\n");
    assert!(String::from_utf8_lossy(&o.stderr).starts_with("nope-nope:"), "{}", String::from_utf8_lossy(&o.stderr));
    // Only the one not named is left, registered and running
    let left = sb.json(&["ls", "--json", "--no-screen"]);
    assert_eq!(left.as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect::<Vec<_>>(), [ids[3].as_str()]);
    assert_eq!(sb.tmux(&["list-sessions", "-F", "#{@aca_id}"]), ids[3]);
    // One id alone: as before, its error is the command's
    let o = sb.run(&["rm", "nope-nope"]);
    assert!(!o.status.success() && !String::from_utf8_lossy(&o.stderr).starts_with("nope-nope:"));
}

fn v03_probe(name: &str) {
    let Some(sb) = Sandbox::new(name) else { return };
    // A second server supplies two real PTYs and renders their screens on headless CI.
    let outer = Sandbox::new(&format!("{name}-pty")).unwrap();
    let output = Command::new("python3")
        .env_clear()
        .env("PATH", sb.path())
        .env("TMUX_TMPDIR", std::env::var_os("TMUX_TMPDIR").unwrap_or_else(|| "/tmp".into()))
        .env("HOME", &sb.home)
        .env("ACA_HOME", &sb.home)
        .env("ACA_TMUX_SOCKET", &sb.socket)
        .env("ACA_LANG", "en")
        .env("LANG", "en_US.UTF-8")
        .env("SHELL", "/bin/sh")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&sb.home)
        .args(["-I", "-u", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/v03_v1.py"), env!("CARGO_BIN_EXE_aca"), &outer.socket, name])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{name}: {}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn v03_v1_two_clients() {
    v03_probe("v1-two");
}

#[test]
fn v03_v1_detach_keeps_pid() {
    v03_probe("v1-detach");
}

// D0 keeps identities scoped even when two independent nodes reuse every local handle.
#[test]
fn v03_d0_same_id_two_hosts() {
    use aca_core::backend::route::{Location, Owner, Probe, SessionRef, Viewport, locate};
    use aca_core::backend::{Kind, Pane};

    let local = SessionRef::parse("a1b2c3d4").unwrap();
    let de = SessionRef::parse("a1b2c3d4@de").unwrap();
    assert_eq!(local, SessionRef::parse("a1b2c3d4@local").unwrap());
    assert_eq!((de.host, de.id), ("de", "a1b2c3d4"));
    assert_ne!(local, de);
    for invalid in ["", "@de", "a1b2c3d4@", "a1b2c3d4@de@us", "a1b2c3d4@  "] {
        assert!(SessionRef::parse(invalid).is_none(), "{invalid:?}");
    }
    let old: aca_core::runtime::Run = serde_json::from_str(r#"{"status":"running"}"#).unwrap();
    assert!(old.backend.is_none());
    let panes = [Pane { id: local.id.into(), pane: "%1".into(), agent: true, ..Default::default() }];
    let here = Probe { host: "local", kind: "tmux", server: Some("desk"), panes: Some(&panes) };
    let there = Probe { host: "de", ..here };
    let a = Location { session: local, kind: Kind::Tmux, server: Some("desk"), pane: "%1" };
    let b = Location { session: de, ..a };
    assert_eq!(locate(local, old.backend.as_ref(), &[there, here]), Owner::Live(a));
    assert_eq!(locate(de, None, &[here, there]), Owner::Live(b));
    assert_eq!(locate(de, None, &[here]), Owner::Unknown);
    let unreachable = Probe { panes: None, ..there };
    assert_eq!(locate(local, None, &[unreachable, here]), Owner::Live(a));

    let mut left = Viewport::new("tty-a");
    let mut right = Viewport::new("tty-b");
    let first = left.request(a);
    let other = right.request(a);
    assert_eq!(left.current(), None);
    assert!(!left.confirm(&other, a));
    assert!(!left.confirm(&first, b));
    assert!(!left.confirm(&first, Location { server: Some("other"), ..a }));
    assert!(!left.confirm(&first, Location { pane: "%2", ..a }));
    assert_eq!(left.current(), None);
    assert!(left.confirm(&first, a));
    assert!(!left.confirm(&first, a));
    let stale = left.request(b);
    let latest = left.request(b);
    assert!(!left.confirm(&stale, b));
    left.cancel(&stale);
    assert_eq!(left.current(), Some(a));
    assert!(left.confirm(&latest, b));
    assert!(right.confirm(&other, a));
    assert_eq!((left.current(), right.current()), (Some(b), Some(a)));
    let cancelled = left.request(a);
    left.cancel(&cancelled);
    assert!(!left.confirm(&cancelled, a));
    assert_eq!(left.current(), Some(b));

    // A dead agent on one server cannot explain a surviving split on another.
    let dead = [Pane { dead: true, ..panes[0].clone() }];
    let split = [Pane { agent: false, ..panes[0].clone() }];
    let stopped = Probe { panes: Some(&dead), ..here };
    let orphan = Probe { server: Some("other"), panes: Some(&split), ..here };
    assert_eq!(locate(local, None, &[stopped, orphan]), Owner::Unknown);
    let attached = [panes[0].clone(), Pane { pane: "%2".into(), ..split[0].clone() }];
    assert_eq!(locate(local, None, &[Probe { panes: Some(&attached), ..here }]), Owner::Live(a));
}

#[test]
fn v03_d0_unknown_owner() {
    use aca_core::backend::route::{Location, Owner, Probe, SessionRef, locate};
    use aca_core::backend::{Kind, Pane};
    use aca_core::runtime::BackendState;

    let target = SessionRef::parse("a1b2c3d4").unwrap();
    let panes = [Pane { id: target.id.into(), pane: "3".into(), agent: true, ..Default::default() }];
    let a = Probe { host: "local", kind: "tern", server: Some("alpha"), panes: Some(&panes) };
    let b = Probe { server: Some("beta"), ..a };
    let record = BackendState { kind: "tern".into(), server: Some("alpha".into()), pane: "3".into(), ..Default::default() };
    let expected = Location { session: target, kind: Kind::Tern, server: Some("alpha"), pane: "3" };
    assert_eq!(locate(target, Some(&record), &[a]), Owner::Live(expected));
    let moved = BackendState { pane: "4".into(), ..record.clone() };
    assert_eq!(locate(target, Some(&moved), &[a]), Owner::Unknown);
    let stale = BackendState { kind: "future".into(), ..record.clone() };
    assert_eq!(locate(target, Some(&stale), &[a]), Owner::Unknown);
    assert_eq!(locate(target, Some(&record), &[b]), Owner::Unknown);
    assert_eq!(locate(target, Some(&record), &[a, b]), Owner::Unknown);
    let offline = Probe { panes: None, ..a };
    assert_eq!(locate(target, Some(&record), &[offline]), Owner::Unknown);
    assert_eq!(locate(target, None, &[]), Owner::Unknown);
    assert_eq!(locate(target, None, &[Probe { kind: "future", ..a }]), Owner::Unknown);
    let reused = [Pane { id: "ffffffff".into(), ..panes[0].clone() }];
    assert_eq!(locate(target, Some(&record), &[Probe { panes: Some(&reused), ..a }]), Owner::Unknown);
    let conflicting = [panes[0].clone(), reused[0].clone()];
    let ambiguous = Probe { panes: Some(&conflicting), ..a };
    assert_eq!(locate(target, Some(&record), &[ambiguous]), Owner::Unknown);
    assert_eq!(locate(target, None, &[ambiguous]), Owner::Unknown);
    let reversed = [reused[0].clone(), panes[0].clone()];
    assert_eq!(locate(target, Some(&record), &[Probe { panes: Some(&reversed), ..a }]), Owner::Unknown);
    assert_eq!(locate(target, Some(&record), &[a, Probe { panes: Some(&reused), ..b }]), Owner::Live(expected));
    let tmux = Probe { kind: "tmux", server: None, panes: Some(&[]), ..a };
    assert_eq!(locate(target, None, &[tmux, offline]), Owner::Unknown);
    assert_eq!(locate(target, None, &[tmux]), Owner::Stopped);
    let duplicates = [panes[0].clone(), Pane { pane: "4".into(), ..panes[0].clone() }];
    assert_eq!(locate(target, None, &[Probe { panes: Some(&duplicates), ..tmux }]), Owner::Unknown);
}

#[test]
fn v03_h1_codex_parity() {
    use aca_core::agent::{How, builtin};
    use aca_core::{config::Tool, runtime::Run, store::Session};
    use aca_records::{agent::Agent, dialog, usage::fixtures::codex_seen};
    use serde_json::json;

    let agent = builtin("codex").unwrap();
    let mut tool = Tool {
        cmd: vec!["/bin/test codex".into()],
        args: ["--search", "-m", "old", "-c", "model_reasoning_effort=low"].map(String::from).into(),
        ..Default::default()
    };
    let args = ["-m", "new", "-c", "model_reasoning_effort=high"];
    let s = Session { id: "d00dcafe".into(), tool: "codex".into(), args: args.map(String::from).into(), ..Default::default() };
    let start = |t: &Tool, how| agent.argv(t, &s, &how, "/app dir/aca").unwrap();
    let fresh = start(&tool, How::Fresh);
    assert_eq!(fresh[..2], ["/bin/test codex", "-c"]);
    assert!(fresh.ends_with(&["--search".into(), "-m".into(), "new".into(), "-c".into(), "model_reasoning_effort=high".into()]));
    assert!(!fresh.iter().any(|a| a.contains("bypass") || a == "old" || a == "model_reasoning_effort=low"));
    assert!(fresh.iter().any(|a| a == "shell_environment_policy.set.ACA_SESSION_ID=\"d00dcafe\""));
    let hooks: Vec<_> = fresh.iter().filter_map(|arg| arg.strip_prefix("hooks.")).collect();
    let names: Vec<_> = hooks.iter().map(|h| h.split_once('=').unwrap().0).collect();
    assert_eq!(
        names,
        [
            "SessionStart",
            "UserPromptSubmit",
            "Stop",
            "Interrupt",
            "PermissionRequest",
            "PreCompact",
            "PostCompact",
            "SessionEnd",
            "PreToolUse",
            "PostToolUse",
        ]
    );
    for h in &hooks {
        assert!(h.contains("'/app dir/aca' hook codex"), "{h}");
        assert_eq!(h.contains("^request_user_input$"), h.starts_with("PreToolUse=") || h.starts_with("PostToolUse="));
    }
    let resume = agent.resume("th1", &Run::default());
    let resumed = start(&tool, resume);
    assert_eq!(resumed[..3], ["/bin/test codex", "resume", "th1"]);
    assert_eq!(resumed[3..], fresh[1..]);
    tool.hook_trust = "bypass".into();
    let fork = start(&tool, How::Fork("th1".into()));
    assert_eq!(fork[..3], ["/bin/test codex", "fork", "th1"]);
    assert_eq!(fork.iter().filter(|a| *a == "--dangerously-bypass-hook-trust").count(), 1);
    tool.bare = true;
    assert_eq!(start(&tool, How::Fresh), ["/bin/test codex", "--search", "-m", "new", "-c", "model_reasoning_effort=high"]);
    assert_eq!(agent.queue_args("th1", "hi", false), ["-c", "notify=[]", "queue", "--thread", "th1", "--message", "hi"]);
    assert_eq!(agent.queue_args("th1", "hi", true), ["queue", "--thread", "th1", "--message", "hi"]);

    // Two isolated accounts have a rollout with the same thread id.
    let root = std::env::temp_dir().join(format!("aca-h1-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let log = root.join("a/rollout-th1.jsonl");
    let other = root.join("b/rollout-th1.jsonl");
    let usage = json!({"input_tokens":12,"cached_input_tokens":7,"output_tokens":3,"total_tokens":15});
    let count = json!({"type":"event_msg","timestamp":"2026-01-02T01:02:03Z","payload":{"type":"token_count",
        "info":{"last_token_usage":usage,"total_token_usage":usage}}});
    let done = |reply: &str| {
        json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"t1",
        "completed_at":200,"last_agent_message":reply}})
    };
    let rows = [
        json!({"type":"turn_context","payload":{"model":"new","effort":"high"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"text":"<environment_context>injected</environment_context>"},{"text":"question-X"}]}}),
        json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"text":"reply-A"}]}}),
        count.clone(),
        count,
        done("reply-A"),
    ];
    write(&log, &rows.map(|v| v.to_string()).join("\n"));
    write(&other, &done("reply-B").to_string());
    let mut run = Run { transcript: log.display().to_string(), ..Default::default() };
    agent.on_hook(&mut run, &json!({"hook_event_name":"UserPromptSubmit","prompt":"question-X"}), 120);
    assert_eq!((run.status.as_str(), run.turn), ("running", 120));
    let end = agent.unreported_end(&run).unwrap();
    assert_eq!(end, json!({"hook_event_name":"Stop","last_assistant_message":"reply-A","at":200,"turn_id":"t1"}));
    agent.on_hook(&mut run, &end, 200);
    assert_eq!((run.status.as_str(), run.last.as_str()), ("done", "reply-A"));
    assert_eq!(agent.last_reply(&run).as_deref(), Some("reply-A"));
    let model = agent.last_model(&run).unwrap();
    assert_eq!((model.model.as_str(), model.effort.as_deref()), ("new", Some("high")));
    run.transcript = other.display().to_string();
    assert_eq!(agent.last_reply(&run).as_deref(), Some("reply-B"));
    let d = dialog::dialog(&log, Agent::Codex).unwrap();
    let text = dialog::render("test", &log, Agent::Codex, &d, 201, 0);
    assert!(text.contains("question-X") && text.contains("reply-A") && !text.contains("injected") && !text.contains("reply-B"));
    assert_eq!(codex_seen(&log), [("new".into(), [5, 0, 0, 7, 3])]);
    assert!(codex_seen(&other).is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn v03_h1_declared_unchanged() {
    use aca_core::agent::{Agent, How, declared::Declared};
    use aca_core::{config::Tool, runtime::Run, store::Session};

    let mut tool = Tool {
        cmd: vec!["wrapper".into(), "custom".into()],
        args: vec!["--keep".into()],
        resume: vec!["--session={conv}".into(), "{conv}".into()],
        ..Default::default()
    };
    let s = Session { args: vec!["--extra".into()], ..Default::default() };
    let a = Declared::new("sample", &tool).unwrap();
    assert!(!a.can_fork());
    let how = a.resume("abc", &Run::default());
    assert_eq!(a.resume("", &Run::default()), How::Fresh);
    assert_eq!(a.argv(&tool, &s, &How::Fresh, "aca").unwrap(), ["wrapper", "custom", "--keep", "--extra"]);
    assert_eq!(a.argv(&tool, &s, &how, "aca").unwrap(), ["wrapper", "custom", "--session=abc", "abc", "--keep", "--extra"]);
    tool.ask = vec!["[".into()];
    let err = Declared::new("sample", &tool).err().unwrap();
    assert!(err.contains("sample") && err.contains("ask"), "{err}");
}

fn b1_fixture(name: &str) -> Option<Sandbox> {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new(name)?;
    write(
        &sb.home.join("agent.sh"),
        r#"#!/bin/sh
dir=$(dirname "$0")
echo $$ >> "$dir/starts-$ACA_SESSION_ID"
echo '❯ '
echo ready
exec cat >> "$dir/input-$ACA_SESSION_ID"
"#,
    );
    // Observe the production tmux command, pausing only the first respawn in the race.
    let wrapper = sb.home.join("b1/tmux");
    write(
        &wrapper,
        r#"#!/bin/sh
PATH=$B1_PATH
export PATH
for arg do
    case "$arg" in
        list-panes)
            if [ "$B1_MODE" = deny ]; then
                echo 'permission denied' >&2
                exit 1
            fi ;;
        new-session|respawn-pane)
            echo "$B1_MODE" >> "$B1_DIR/attempts"
            if [ "$B1_MODE" = fail ]; then exit 1; fi
            if [ "$B1_MODE" = first ]; then
                i=0
                while [ ! -e "$B1_DIR/release" ]; do
                    [ "$i" -lt 200 ] || exit 99
                    sleep 0.05
                    i=$((i+1))
                done
            fi
            break ;;
    esac
done
exec tmux "$@"
"#,
    );
    std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    Some(sb)
}

fn b1_cmd(sb: &Sandbox, mode: &str) -> Command {
    let mut cmd = sb.cmd();
    cmd.env("PATH", format!("{}/b1:{}", sb.home.display(), sb.path()))
        .env("B1_PATH", sb.path())
        .env("B1_DIR", &sb.home)
        .env("B1_MODE", mode);
    cmd
}

#[test]
fn v03_b1_legacy_tmux() {
    let Some(sb) = b1_fixture("b1legacy") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "owner"]);
    let pane = sb.pane(&id);
    let info = |p: &str| sb.tmux(&["display-message", "-p", "-t", p, "#{@aca_id}:#{@aca_agent}:#{pane_pid}:#{pane_dead}"]);
    let original = info(&pane);
    assert!(original.starts_with(&format!("{id}:1:")) && original.ends_with(":0"), "{original}");
    assert!(sb.wait_screen(&pane, "ready").contains("ready"));
    sb.hook(&id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"b1"}"#);
    let file = sb.run_path(&id);
    let state = std::fs::read(&file).unwrap();
    assert!(serde_json::from_slice::<Value>(&state).unwrap()["backend"].is_null());
    sb.aca(&["start", &id]);
    assert_eq!(info(&pane), original);
    let other = sb.aca(&["new", "fake", &sb.proj(), "-t", "other"]);
    let peer = sb.pane(&other);
    assert!(sb.wait_screen(&peer, "ready").contains("ready"));
    let peer_info = info(&peer);
    let input = |i: &str| std::fs::read_to_string(sb.home.join(format!("input-{i}"))).unwrap();
    sb.aca(&["send", &id, "-m", "first"]);
    assert!(sb.until(|| input(&id).contains("first")));
    sb.tmux(&["set-option", "-t", &peer, "@aca_id", &id]);
    assert!(info(&peer).starts_with(&format!("{id}:1:")));
    let send = sb.run(&["send", &id, "-m", "wrong"]);
    let start = sb.run(&["start", &id]);
    let denied = b1_cmd(&sb, "deny").args(["start", &id]).output().unwrap();
    assert!(!send.status.success() && !start.status.success(), "ambiguous owner: send={}, start={}", send.status, start.status);
    assert!(!denied.status.success() && !sb.home.join("attempts").exists(), "failed probe must never launch");
    assert!(!sb.run(&["stop", &id]).status.success());
    assert!(!sb.run(&["restart", &id]).status.success());
    assert!(!sb.run(&["rm", &id]).status.success());
    sb.tmux(&["set-option", "-t", &peer, "@aca_id", &other]);
    assert!(!b1_cmd(&sb, "deny").args(["rm", &id]).status().unwrap().success());
    let mut unknown: Value = serde_json::from_slice(&state).unwrap();
    unknown["backend"] = serde_json::json!({"kind":"future","pane":pane});
    std::fs::write(&file, unknown.to_string()).unwrap();
    assert!(!sb.run(&["send", &id, "-m", "wrong-backend"]).status.success());
    assert!(!sb.run(&["start", &id]).status.success());
    std::fs::write(file, state).unwrap();
    sb.aca(&["send", &id, "-m", "again"]);
    assert!(sb.until(|| input(&id).contains("again")));
    assert_eq!(input(&id).lines().collect::<Vec<_>>(), ["first", "again"]);
    assert!(input(&other).is_empty());
    assert_eq!(info(&peer), peer_info);
    assert_eq!(info(&pane), original);
    sb.aca(&["stop", &id]);
    sb.aca(&["start", &id]);
    assert_eq!(sb.pane(&id), pane);
    assert_ne!(info(&pane), original);
    assert!(sb.wait_screen(&pane, "ready").contains("ready"));
}

#[test]
fn v03_b1_concurrent_start() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let Some(sb) = b1_fixture("b1race") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "race-target"]);
    let pane = sb.pane(&id);
    assert!(sb.wait_screen(&pane, "ready").contains("ready"));
    sb.aca(&["stop", &id]);
    let starts = sb.home.join(format!("starts-{id}"));
    assert_eq!(std::fs::read_to_string(&starts).unwrap().lines().count(), 1);
    let attempts = sb.home.join("attempts");
    let spawn = |mode, key: &str| b1_cmd(&sb, mode).args(["start", key]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut first = spawn("first", &id);
    if !sb.until(|| attempts.exists()) {
        let _ = first.kill();
        panic!("first start did not reach tmux: {:?}", first.wait_with_output());
    }
    // Alias resolution must happen before locking. A second launch must not reach respawn while the first is paused.
    let mut second = spawn("second", "race-target");
    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline && second.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(20));
    }
    write(&sb.home.join("release"), "");
    let done = (0..80).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        first.try_wait().unwrap().is_some() && second.try_wait().unwrap().is_some()
    });
    if !done {
        let _ = first.kill();
        let _ = second.kill();
    }
    let a = first.wait_with_output().unwrap();
    let b = second.wait_with_output().unwrap();
    assert!(done && a.status.success() && b.status.success(), "first={a:?}, second={b:?}");
    assert_eq!(std::fs::read_to_string(attempts).unwrap(), "first\n");
    assert!(sb.wait_screen(&pane, "ready").contains("ready"));
    let pids = std::fs::read_to_string(starts).unwrap();
    let pids: Vec<_> = pids.lines().collect();
    assert_eq!(pids.len(), 2, "{pids:?}");
    assert_ne!(pids[0], pids[1]);
    assert!(alive(pids[1]));
    assert_eq!(sb.tmux(&["list-panes", "-a", "-F", "#{@aca_id}:#{@aca_agent}:#{pane_id}:#{pane_dead}"]), format!("{id}:1:{pane}:0"));
}

// Replace a session's lock file with a directory to inject lock acquisition failures.
fn with_blocked_lock(run_file: &Path, body: impl FnOnce()) {
    let lock = run_file.with_extension("lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    body();
    std::fs::remove_dir(&lock).unwrap();
}

#[test]
fn v03_c1_seen_failure() {
    let Some(sb) = Sandbox::new("c1seen") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let run = sb.run_path(&id);
    let old = std::fs::read(&run).unwrap();
    with_blocked_lock(&run, || {
        let denied = sb.run(&["seen", &id]);
        assert!(!denied.status.success(), "seen reported success without a lock");
        assert_eq!(std::fs::read(&run).unwrap(), old);
    });
    sb.aca(&["seen", &id]);
    let marked = sb.run_json(&id);
    assert!(marked["seen"].as_u64().unwrap() > 0 && marked["mark_rev"].as_u64().unwrap() > 0);
}

#[test]
fn v03_c1_events_once() {
    let Some(sb) = Sandbox::new("c1events") else { return };
    let parent = sb.aca(&["new", "fake", &sb.proj()]);
    let id = sb.aca(&["new", "fake", &sb.proj(), "--parent", &parent, "--notify", "all"]);
    let pane = sb.pane(&id);
    let state = || sb.run_json(&id);
    let submit = r#"{"hook_event_name":"UserPromptSubmit","prompt":"same"}"#;
    let stop = r#"{"hook_event_name":"Stop","last_assistant_message":"ok"}"#;
    let ask = r#"{"hook_event_name":"PermissionRequest","tool_name":"Read","tool_input":{"file_path":"fixture"}}"#;
    let fail = r#"{"hook_event_name":"StopFailure","error":"failed"}"#;
    let hook = |text| sb.hook(&id, &pane, text);
    for text in [submit, stop, stop] {
        hook(text);
    }
    let count = |event| session_events(&sb, &id, event).len();
    assert_eq!(count("turn.done"), 1, "one turn ended twice");
    assert_eq!(state()["event_seq"], 1);
    hook(submit);
    hook(ask);
    let q = state()["ask_seq"].as_u64().unwrap();
    assert!(q > 0);
    hook(ask);
    hook(r#"{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"same dialog"}"#);
    assert_eq!(count("agent.waiting"), 1);
    assert_eq!(state()["ask_seq"], q);
    assert_eq!(state()["event_seq"], 2);
    hook(r#"{"hook_event_name":"PostToolUse"}"#);
    hook(ask);
    assert!(state()["ask_seq"].as_u64().unwrap() > q);
    assert_eq!(count("agent.waiting"), 2);
    hook(fail);
    hook(fail);
    assert_eq!(count("turn.failed"), 1);
    assert_eq!(state()["event_seq"], 4);
    hook(submit);
    hook(stop);
    assert_eq!(count("turn.done"), 2);
    assert_eq!(state()["event_seq"], 5);
    let notices = sb.json(&["inbox", &parent, "--json"]);
    for (event, n) in [("turn.done", 2), ("turn.failed", 1), ("agent.waiting", 2)] {
        assert_eq!(notices.as_array().unwrap().iter().filter(|m| m["from"] == id && m["what"] == event).count(), n, "{notices}");
    }
}

// The two direct API tests share a process-global path, unlike the CLI fixtures.
struct C1Home(std::sync::MutexGuard<'static, std::path::PathBuf>);

impl Drop for C1Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&*self.0);
    }
}

fn c1_isolated() -> C1Home {
    use std::sync::{Mutex, OnceLock};
    static HOME: OnceLock<Mutex<std::path::PathBuf>> = OnceLock::new();
    let home = HOME.get_or_init(|| {
        let path = std::env::temp_dir().join(format!("aca-c1-{}-{}", std::process::id(), aca_core::paths::now()));
        aca_core::paths::keep_in(path.clone());
        Mutex::new(path)
    });
    let path = home.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(aca_core::paths::state_dir(), path.join("state"));
    std::fs::create_dir(&*path).unwrap();
    C1Home(path)
}

#[test]
fn v03_c1_migrate_twice() {
    use aca_core::{backend::Pane, marks, paths, runtime, status};
    use std::fs;
    let _home = c1_isolated();
    let file = marks::Reads::default_path().unwrap();
    let text = "a0000003\t-\na0000004\t51\na0000005\t49\nunregistered\t-\n";
    write(&file, text);
    let snapshot = |p: &Path| (fs::read(p).unwrap(), fs::metadata(p).unwrap().modified().unwrap());
    let ui = snapshot(&file);
    for (n, done, seen, attached, unread) in [
        (1, 50, 49, 0, true),
        (2, 50, 51, 0, false),
        (3, 0, 0, 0, true),
        (4, 50, 0, 0, false),
        (5, 50, 0, 0, true),
        (6, 50, 0, 51, false),
        (7, 50, 0, 49, true),
    ] {
        let id = format!("a{n:07}");
        let path = paths::run_file(&id);
        let payload = serde_json::json!({"status":if done==0 {"idle"} else {"done"},"done":done,"seen":seen,"last":"kept"});
        write(&path, &payload.to_string());
        let mut p = Pane { id: id.clone(), agent: true, pane: "%1".into(), ..Default::default() };
        p.seen.last_attached = attached;
        let before = snapshot(&path);
        let legacy = runtime::load(&id);
        let _ = status::merge(Some(&p), &legacy, None, 100);
        assert_eq!(snapshot(&path), before);
        assert!(!path.with_extension("lock").exists());
        let first = marks::migrate(&id, Some(&p)).unwrap();
        assert_eq!(first.last, "kept");
        assert_eq!(first.manual_unread, n == 3);
        assert_eq!(first.manual_unread || first.event_seq > first.seen_seq, unread, "{id}");
        assert!(first.seen_seq <= first.event_seq);
        assert_eq!(status::merge(Some(&p), &first, None, 100).0 == status::State::Unread, unread, "{id}");
        let saved = snapshot(&path);
        assert_ne!(saved.0, before.0);
        p.seen.last_attached = 99;
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(marks::migrate(&id, Some(&p)).unwrap(), first);
        assert_eq!(runtime::load(&id), first);
        assert_eq!(snapshot(&path), saved);
        assert_eq!(snapshot(&file), ui);
    }
    let id = "a0000008";
    let path = paths::run_file(id);
    write(&path, "{");
    assert!(marks::migrate(id, None).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "{");
    write(&path, "{}");
    // paths::write_as uses unique pid+seq temp names, so deny writes on the parent directory to inject an atomic-write failure.
    use std::os::unix::fs::PermissionsExt;
    let dir = path.parent().unwrap();
    let orig_mode = fs::metadata(dir).unwrap().permissions();
    struct RestorePerm<'a>(&'a Path, fs::Permissions);
    impl Drop for RestorePerm<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, self.1.clone());
        }
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
    let restore = RestorePerm(dir, orig_mode);
    let migrated = marks::migrate(id, None);
    drop(restore);
    assert!(migrated.is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
    marks::migrate(id, None).unwrap();
    assert_eq!(snapshot(&file), ui);
    assert!(!paths::events_log().exists());
}

#[test]
fn v03_c1_late_seen() {
    use aca_core::backend::{
        Kind,
        route::{Location, SessionRef, Viewport},
    };
    use aca_core::{
        marks::{self, Mark},
        paths, runtime,
    };
    let _home = c1_isolated();
    let id = "a0000010";
    let read = || runtime::load(id);
    let raw = || std::fs::read(paths::run_file(id)).unwrap();
    marks::migrate(id, None).unwrap();
    runtime::update(id, |r| {
        r.run_gen = 4;
        r.event_seq = 7;
        r.seen_seq = 3;
    });
    let a = Location { session: SessionRef::parse(id).unwrap(), kind: Kind::Tmux, server: Some("dev"), pane: "%1" };
    let mut left = Viewport::new("left");
    let mut right = Viewport::new("right");
    let view = |v: &mut Viewport| marks::request(v, a).unwrap();
    let old = view(&mut left);
    let shown = view(&mut left);
    runtime::update(id, |r| r.event_seq = 8);
    let before = raw();
    assert!(!marks::confirm(&mut left, &old, a).unwrap());
    assert!(!marks::confirm(&mut right, &shown, a).unwrap());
    assert!(!marks::confirm(&mut left, &shown, Location { pane: "%2", ..a }).unwrap());
    assert_eq!(raw(), before);
    assert!(marks::confirm(&mut left, &shown, a).unwrap());
    assert_eq!((read().seen_seq, read().event_seq), (7, 8));
    assert!(!marks::confirm(&mut left, &shown, a).unwrap());
    let late = view(&mut left);
    let rev = read().mark_rev;
    marks::manual(id, Some(Mark::Unread)).unwrap();
    assert!(read().mark_rev > rev && read().manual_unread);
    let manual = raw();
    assert!(!marks::confirm(&mut left, &late, a).unwrap());
    assert_eq!(raw(), manual);
    let fresh = view(&mut left);
    assert!(marks::confirm(&mut left, &fresh, a).unwrap());
    assert!(!read().manual_unread && read().seen_seq == 8);
    runtime::update(id, |r| r.event_seq += 1);
    let stale = view(&mut left);
    runtime::update(id, |r| r.run_gen += 1);
    assert!(!marks::confirm(&mut left, &stale, a).unwrap());
    assert_eq!(read().seen_seq, 8);
    let cancelled = view(&mut left);
    assert!(left.cancel(&cancelled.ticket));
    assert!(!marks::confirm(&mut left, &cancelled, a).unwrap());
    assert_eq!(read().seen_seq, 8);
    let stale = view(&mut right);
    marks::manual(id, Some(Mark::Read(100))).unwrap();
    assert_eq!(read().seen_seq, 9);
    assert!(!marks::confirm(&mut right, &stale, a).unwrap());
    let old = view(&mut right);
    let rev = read().mark_rev;
    marks::manual(id, None).unwrap();
    assert!(read().mark_rev > rev);
    assert!(!marks::confirm(&mut right, &old, a).unwrap());
    let other = Location { session: SessionRef::parse("a0000010@remote").unwrap(), ..a };
    assert!(marks::request(&mut right, other).is_err());
    assert!(!paths::events_log().exists());
}

#[test]
fn queue_binding_rolls_back_with_generation_on_failed_respawn() {
    let Some(sb) = b1_fixture("queuefail") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "fcx", &sb.proj()]);
    sb.hook_as("codex", &id, &sb.pane(&id), r#"{"hook_event_name":"SessionStart","session_id":"original"}"#);
    sb.aca(&["stop", &id]);
    let before = sb.run_json(&id);
    assert_eq!(before["queue_first_thread"], "original");
    assert!(before["queue_launch"].as_str().is_some_and(|v| !v.is_empty()));
    let fail = b1_cmd(&sb, "fail").args(["start", &id]).output().unwrap();
    assert!(!fail.status.success(), "{fail:?}");
    assert_eq!(std::fs::read_to_string(sb.home.join("attempts")).unwrap().trim(), "fail");
    let after = sb.run_json(&id);
    for key in ["run_gen", "queue_launch", "queue_first_thread", "queue_binding"] {
        assert_eq!(before[key], after[key], "{key}");
    }
}

#[test]
fn v03_c1_generation() {
    use std::io::Write;
    use std::process::Stdio;
    let Some(sb) = Sandbox::new("c1gen") else { return };
    write(&sb.home.join("agent.sh"), "#!/bin/sh\necho generation=$ACA_RUN_GEN\nexec sleep 600\n");
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let file = sb.run_path(&id);
    let read = || sb.run_json(&id);
    let gen_of = || read()["run_gen"].as_u64().unwrap();
    let first = gen_of();
    assert!(first > 0);
    let pane = sb.pane(&id);
    let launched = |generation| {
        let marker = format!("generation={generation}");
        assert!(sb.wait_screen(&pane, &marker).contains(&marker));
    };
    launched(first);
    sb.aca(&["start", &id]);
    assert_eq!(gen_of(), first);
    let fire = |generation: u64, input: &str| {
        let mut child = sb
            .cmd()
            .args(["hook", "claude"])
            .env("ACA_SESSION_ID", &id)
            .env("TMUX_PANE", &pane)
            .env("ACA_RUN_GEN", generation.to_string())
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child.wait().unwrap()
    };
    let submit = r#"{"hook_event_name":"UserPromptSubmit","prompt":"first"}"#;
    let stop = r#"{"hook_event_name":"Stop","last_assistant_message":"answer"}"#;
    assert!(fire(first, submit).success());
    with_blocked_lock(&file, || {
        let before = read();
        let _ = fire(first, stop);
        assert_eq!(read(), before);
        assert!(session_events(&sb, &id, "turn.done").is_empty());
    });
    assert!(fire(first, stop).success());
    assert_eq!(read()["event_seq"], 1);
    assert_eq!(sb.run_state(&id).seen_seq, 0);
    sb.aca(&["restart", &id]);
    let next = gen_of();
    assert!(next > first);
    launched(next);
    assert_eq!(read()["event_seq"], 1);
    assert_eq!(sb.run_state(&id).seen_seq, 0);
    assert!(fire(next, submit).success());
    let before = read();
    let _ = fire(first, stop);
    assert_eq!(read(), before);
    assert_eq!(session_events(&sb, &id, "turn.done").len(), 1);
    assert!(fire(next, stop).success());
    assert_eq!(read()["event_seq"], 2);
    assert_eq!(session_events(&sb, &id, "turn.done").len(), 2);
}

#[test]
fn v03_c1_newer_than_ui_mark() {
    let Some(sb) = Sandbox::new("c1overlay") else { return };
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let pane = sb.pane(&id);
    let mark = sb.home.join("state/ui/read");
    sb.finish_turn(&id, &pane, "work", "done");
    sb.aca(&["seen", &id]);
    assert_eq!(sb.aca(&["tmux-status"]), "");
    write(&mark, &format!("{id}\t{}\n", aca_core::paths::now()));
    sb.finish_turn(&id, &pane, "work", "done");
    assert_eq!(sb.json(&["ls", "--json", "--no-screen"])[0]["state"], "unread");
    assert!(sb.aca(&["tmux-status"]).contains("◐ 1"), "legacy UI time hid newer output");
}

#[test]
fn v03_c1_snapshot() {
    use aca_core::{backend::Pane, config, paths, runtime, screen::Seen, status, store::Session};
    let _home = c1_isolated();
    let id = "a0000030";
    let s = Session { id: id.into(), tool: "codex".into(), ..Default::default() };
    let p = Pane { id: id.into(), agent: true, pane: "%1".into(), pid: 123, ..Default::default() };
    let dir = paths::state_dir();
    let now = paths::now();
    let transcript = dir.join("test.jsonl");
    let start = r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"fixture"}}"#;
    let end = serde_json::json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"fixture","completed_at":now,"last_agent_message":"done","error":null}});
    write(&transcript, &format!("{start}\n{end}\n"));
    let file = paths::run_file(id);
    let payload = serde_json::json!({"status":"running","turn":now-1,"prompt_id":"fixture","transcript":transcript});
    write(&file, &payload.to_string());
    let state =
        || (std::fs::read(&file).unwrap(), std::fs::metadata(&file).unwrap().modified().unwrap(), std::fs::read_dir(&dir).unwrap().count());
    let initial = state();
    for _ in 0..2 {
        let _ = status::snapshot(&s, Some(&p), Some(&Seen::Quiet));
    }
    assert_eq!(state(), initial);
    assert!(!paths::events_log().exists() && !file.with_extension("lock").exists());
    let cfg = config::load();
    for _ in 0..2 {
        status::settle(&cfg, std::slice::from_ref(&s), std::slice::from_ref(&p), &|_| vec!["› ".into()]);
    }
    let r = runtime::load(id);
    assert_eq!((r.status.as_str(), r.event_seq), ("done", 1));
    let events = std::fs::read_to_string(paths::events_log()).unwrap();
    assert_eq!(events.lines().filter(|line| line.contains(r#""event":"turn.done""#)).count(), 1);
}

#[test]
fn v03_c1_ui_undo() {
    let Some(sb) = Sandbox::new("c1undo") else { return };
    let outer = Sandbox::new("c1undopty").unwrap();
    let id = sb.aca(&["new", "fake", &sb.proj(), "-t", "testUndo"]);
    let pane = sb.pane(&id);
    let state = || sb.run_state(&id);
    let turn = || sb.finish_turn(&id, &pane, "new", "done");
    turn();
    let unread = state();
    assert!(unread.has_unread());
    sb.aca(&["attach", &id, "--json"]);
    assert!(state().has_unread(), "mere focus cleared unread");
    assert!(!sb.run(&["attach", &id, "--client", "/dev/does-not-exist"]).status.success());
    assert!(state().has_unread());
    let desk = v03_outer_pane(&sb, &outer, Some(("168", "40")), Some("en"), &["ui"]);
    let screen = || outer.tmux(&["capture-pane", "-p", "-t", &desk]);
    assert!(sb.until(|| screen().contains("testUndo")), "{}", screen());
    // The UI ignores startup keystrokes during its first 800 ms.
    std::thread::sleep(std::time::Duration::from_secs(1));
    let press = |key| {
        outer.tmux(&["send-keys", "-t", &desk, key]);
    };
    press("u");
    assert!(sb.until(|| !state().has_unread()), "{}", screen());
    let marked = state();
    assert!(marked.mark_rev > unread.mark_rev && marked.seen_seq == unread.event_seq);
    press("C-z");
    assert!(sb.until(|| state().mark_rev > marked.mark_rev), "{}", screen());
    assert_eq!(state().seen_seq, unread.seen_seq);
    assert!(state().has_unread());
    press("u");
    assert!(sb.until(|| !state().has_unread()), "{}", screen());
    press("u");
    assert!(sb.until(|| state().manual_unread), "{}", screen());
    let rev = state().mark_rev;
    turn();
    press("C-z");
    assert!(sb.until(|| state().mark_rev > rev), "{}", screen());
    assert!(!state().manual_unread && state().event_seq > state().seen_seq);
}

#[test]
fn v03_c1_receipt_commit() {
    use aca_core::backend::{
        Kind,
        route::{Location, SessionRef, Viewport},
    };
    use aca_core::{marks, paths, runtime};
    let _home = c1_isolated();
    let id = "a0000011";
    marks::migrate(id, None).unwrap();
    runtime::try_update(id, |r| r.event_seq = 1).unwrap();
    let mut view = Viewport::new("left");
    let target = Location { session: SessionRef::parse(id).unwrap(), kind: Kind::Tmux, server: Some("dev"), pane: "%2" };
    let old = marks::request(&mut view, target).unwrap();
    runtime::try_update(id, |r| r.run_gen += 1).unwrap();
    assert!(!marks::confirm(&mut view, &old, target).unwrap());
    assert_eq!(view.current(), None, "restart moved the client to a stale location");
    let pending = marks::request(&mut view, target).unwrap();
    with_blocked_lock(&paths::run_file(id), || {
        assert!(marks::confirm(&mut view, &pending, target).is_err());
        assert_eq!(view.current(), None, "failed commit consumed the pending request");
        assert_eq!(runtime::load(id).seen_seq, 0);
    });
    assert!(marks::confirm(&mut view, &pending, target).unwrap());
    assert_eq!(view.current(), Some(target));
    assert_eq!(runtime::load(id).seen_seq, 1);
}

#[test]
fn v03_c1_next_json() {
    let Some(sb) = Sandbox::new("c1next") else { return };
    let here = sb.aca(&["new", "fake", &sb.proj()]);
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let pane = sb.pane(&id);
    sb.finish_turn(&id, &pane, "work", "done");
    let mark = sb.home.join("state/ui/read");
    let saved = std::fs::read(&mark).ok();
    assert_eq!(sb.json(&["next", "--json", "--session", &here])["id"], id);
    assert_eq!(sb.json(&["show", &id, "--json"])["state"], "unread", "selection is not display");
    assert_eq!(std::fs::read(&mark).ok(), saved);
}

#[test]
fn v03_c1_next_foreground() {
    let Some(sb) = Sandbox::new("c1fg") else { return };
    let outer = Sandbox::new("c1fgpty").unwrap();
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let pane = sb.pane(&id);
    let sid = sb.tmux(&["display-message", "-p", "-t", &pane, "#{session_id}"]);
    let state = || sb.run_state(&id);
    let turn = || sb.finish_turn(&id, &pane, "hello", "done");
    let visit = |visible: &str, newer: bool| {
        let _tty = v03_outer_pane(&sb, &outer, None, None, &["next"]);
        assert!(sb.until(|| sb.tmux(&["list-clients", "-F", "#{pane_id}"]) == visible));
        if newer {
            turn();
        }
        sb.tmux(&["detach-client", "-s", &sid]);
        assert!(sb.until(|| outer.tmux(&["list-panes", "-a", "-F", "#{pane_id}"]).is_empty()));
    };
    turn();
    let before = state();
    let other = sb.tmux(&["new-window", "-t", &sid, "-P", "-F", "#{pane_id}", "sleep", "90"]);
    assert!(other.starts_with('%') && other != pane);
    visit(&other, false);
    assert_eq!(state().seen_seq, before.seen_seq, "another window hid the agent pane");
    sb.tmux(&["select-window", "-t", &pane]);
    visit(&pane, true);
    assert_eq!(state().seen_seq, before.event_seq);
    assert!(state().has_unread());
}

// Record only requests made through this test's isolated ACA process.
fn v03_tmux_command(sb: &Sandbox, script: &str) -> Command {
    use std::os::unix::fs::PermissionsExt;
    let shim = sb.home.join("shim/tmux");
    write(&shim, &format!("#!/bin/sh\nset -eu\n{script}\nexec \"$REAL_TMUX\" \"$@\"\n"));
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let tmux = std::env::split_paths(&sb.path()).map(|d| d.join("tmux")).find(|p| p.is_file()).unwrap();
    let mut cmd = sb.cmd();
    cmd.env("REAL_TMUX", tmux).env("PATH", format!("{}:{}", sb.home.join("shim").display(), sb.path()));
    cmd
}

#[test]
fn no_current_target_is_empty_only_on_a_verified_empty_tmux_server() {
    let Some(sb) = Sandbox::new("tmux-target") else { return };
    sb.tmux(&["start-server", ";", "set-option", "-g", "exit-empty", "off"]);
    assert_eq!(sb.tmux(&["show-options", "-gv", "exit-empty"]), "off");
    let id = sb.aca(&["new", "fake", &sb.proj()]);
    let pane = sb.pane(&id);
    let script = r#"
case " $* " in
  *" list-panes "*) echo 'no current target' >&2; exit 1 ;;
  *" list-sessions "*) if [ "$DENY" = 1 ]; then echo 'permission denied' >&2; exit 1; fi ;;
esac"#;
    for deny in ["0", "1"] {
        let out = v03_tmux_command(&sb, script).env("DENY", deny).args(["rm", &id]).output().unwrap();
        assert!(!out.status.success(), "removed a session without confirming the server was empty");
        assert_eq!(sb.pane(&id), pane);
    }
}

fn v03_choice(sb: &Sandbox, id: &str, pane: &str) {
    sb.set_screen(id, pane, " ☐ Test\nChoose one\n❯ 1. A\n  2. B\nEnter to select · ↑/↓ to navigate · Esc to cancel");
    sb.hook(
        id,
        pane,
        r#"{"hook_event_name":"PreToolUse","session_id":"c2","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"Choose one","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]}]}}"#,
    );
}

#[test]
fn v03_c2_authorized_once() {
    let Some(sb) = Sandbox::new("c2-once") else { return };
    sb.screen_tools();
    let parent = sb.aca(&["new", "fake", &sb.proj()]);
    let stranger = sb.aca(&["new", "fake", &sb.proj()]);
    let id = sb.aca(&["new", "scr", &sb.proj(), "--parent", &parent]);
    let pane = sb.pane(&id);
    v03_choice(&sb, &id, &pane);
    let args = ["answer", &id, "2"];
    for who in [&stranger, &id] {
        assert!(!sb.as_session(who, &args, "").status.success());
    }
    assert!(!sb.run(&["send", &id, "-m", "2"]).status.success());
    let screen = || sb.tmux(&["capture-pane", "-p", "-t", &pane]);
    assert!(screen().ends_with("Esc to cancel"), "{}", screen());

    // Hold the first key in flight while the other caller tries to answer the same prompt.
    let log = sb.home.join("presses");
    let mut cmd = v03_tmux_command(
        &sb,
        r#"
case " $* " in
  *" send-keys "*)
    echo key >> "$ACA_HOME/presses"
    n=0
    while [ ! -e "$ACA_HOME/go" ] && [ "$n" -lt 200 ]; do sleep 0.02; n=$((n+1)); done
    ;;
esac"#,
    );
    cmd.args(args).env("ACA_SESSION_ID", &parent).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let first = cmd.spawn().unwrap();
    assert!(sb.until(|| log.exists()), "first answer never reached tmux");
    let mut second = cmd.spawn().unwrap();
    let count = || std::fs::read_to_string(&log).unwrap().lines().count();
    for _ in 0..40 {
        if count() > 1 || second.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    write(&sb.home.join("go"), "");
    let a = first.wait_with_output().unwrap();
    let b = second.wait_with_output().unwrap();
    assert_eq!(count(), 1, "same question pressed twice");
    assert!(a.status.success() && !b.status.success(), "{a:?} {b:?}");
    assert!(screen().ends_with("Esc to cancel\n2"), "{}", screen());
    let events = sb.aca(&["events", "-n", "100"]);
    assert_eq!(events.lines().filter(|l| l.contains("ask.answered") && l.contains(&id) && l.contains(&parent)).count(), 1);
}

#[test]
fn v03_c2_changed_prompt() {
    let Some(sb) = Sandbox::new("c2-change") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "scr", &sb.proj(), "-t", "CheckPrompt"]);
    let pane = sb.pane(&id);
    v03_choice(&sb, &id, &pane);
    let ui = Ui::open(&sb, "");
    let file = sb.run_path(&id);
    let read = || sb.run_json(&id);
    for key in ["ask_seq", "run_gen", "ask_opts"] {
        ui.send(&["s"]);
        let open = |s: &str| s.contains("2 B") && s.contains("Choose one");
        assert!(sb.until(|| open(&ui.screen())), "{}", ui.screen());
        let mut r = read();
        if key == "ask_opts" {
            r[key][1] = serde_json::json!("C");
        } else {
            r[key] = serde_json::json!(r[key].as_u64().unwrap() + 1);
        }
        let tmp = file.with_extension("replacement");
        write(&tmp, &r.to_string());
        std::fs::rename(tmp, &file).unwrap();
        ui.send(&["2"]);
        // The answer job installs the refreshed list before reporting the rejection.
        let rejected = |s: &str| !open(s) && s.contains("问题变了");
        assert!(sb.until(|| rejected(&ui.screen())), "stale {key} accepted: {}", ui.screen());
        assert_eq!(read()["status"], "waiting");
        assert!(!sb.aca(&["events", "-n", "100"]).contains("ask.answered"));
        assert!(sb.tmux(&["capture-pane", "-p", "-t", &pane]).ends_with("Esc to cancel"));
    }
}

// Launch an isolated aca command inside a detached PTY on `outer` and return its pane id.
fn v03_outer_pane(sb: &Sandbox, outer: &Sandbox, size: Option<(&str, &str)>, lang: Option<&str>, args: &[&str]) -> String {
    let home = format!("HOME={}", sb.home.display());
    let root = format!("ACA_HOME={}", sb.home.display());
    let socket = format!("ACA_TMUX_SOCKET={}", sb.socket);
    let path = format!("PATH={}", sb.path());
    let lang_env = lang.map(|l| format!("ACA_LANG={l}"));
    let mut cmd = vec!["-f", "/dev/null", "new-session", "-d"];
    if let Some((w, h)) = size {
        cmd.extend(["-x", w, "-y", h]);
    }
    cmd.extend([
        "-P",
        "-F",
        "#{pane_id}",
        "/usr/bin/env",
        "-i",
        &home,
        &root,
        &socket,
        &path,
        "TERM=xterm-256color",
        "LANG=en_US.UTF-8",
        "SHELL=/bin/sh",
    ]);
    if let Some(ref lang_env) = lang_env {
        cmd.push(lang_env);
    }
    cmd.push(env!("CARGO_BIN_EXE_aca"));
    cmd.extend_from_slice(args);
    let term = outer.tmux(&cmd);
    assert!(term.starts_with('%'), "no PTY: {term}");
    term
}

fn v03_outer_pty(sb: &Sandbox, outer: &Sandbox, args: &[&str]) -> (String, String) {
    let term = v03_outer_pane(sb, outer, Some(("160", "40")), Some("zh"), args);
    let tty = outer.tmux(&["display-message", "-p", "-t", &term, "#{pane_tty}"]);
    assert!(tty.starts_with("/dev/"));
    (term, tty)
}

fn v03_client_at(sb: &Sandbox, tty: &str, pane: &str) -> bool {
    sb.tmux(&["list-clients", "-F", "#{client_tty} #{pane_id}"]).lines().any(|l| l == format!("{tty} {pane}"))
}

#[test]
fn v03_b2_return_to_list() {
    let Some(sb) = Sandbox::new("b2-list") else { return };
    let outer = Sandbox::new("b2-list-pty").unwrap();
    write(
        &sb.home.join("agent.sh"),
        r#"#!/bin/sh
echo "$$" >> "$ACA_HOME/$ACA_SESSION_ID.starts"
echo "live-$$"
while IFS= read -r msg; do echo "$msg" >> "$ACA_HOME/$ACA_SESSION_ID.input"; done
"#,
    );
    let start = |title| sb.aca(&["new", "fake", &sb.proj(), "-t", title]);
    let (a, b, c) = (start("alphaDesk"), start("bravoDesk"), start("charlieDesk"));
    let (pa, pb, pc) = (sb.pane(&a), sb.pane(&b), sb.pane(&c));
    let pids = || [&a, &b, &c].map(|id| std::fs::read_to_string(sb.home.join(format!("{id}.starts"))).unwrap());
    let windows = || sb.tmux(&["list-windows", "-a", "-F", "#{session_id} #{window_id} #{pane_id} #{pane_pid}"]);
    for pane in [&pa, &pb, &pc] {
        assert!(sb.wait_screen(pane, "live-").contains("live-"));
    }
    let original = (pids(), windows());
    let (_, second) = v03_outer_pty(&sb, &outer, &["attach", &b]);
    assert!(sb.until(|| v03_client_at(&sb, &second, &pb)));
    let (term, first) = v03_outer_pty(&sb, &outer, &["ui"]);
    assert_ne!(first, second);
    let screen = || outer.tmux(&["capture-pane", "-p", "-t", &term]);
    assert!(sb.until(|| screen().contains("charlieDesk")), "{}", screen());
    std::thread::sleep(std::time::Duration::from_secs(1));
    let send = |key| {
        outer.tmux(&["send-keys", "-t", &term, key]);
    };
    send("/");
    assert!(sb.until(|| screen().contains("/ ▏")), "{}", screen());
    send("alpha");
    assert!(sb.until(|| screen().contains("/ alpha") && !screen().contains("charlieDesk")), "{}", screen());
    send("Enter");
    let selected = || {
        let s = screen();
        s.contains("/ alpha")
            && !s.contains("alpha▏")
            && !s.contains("bravoDesk")
            && s.lines().any(|l| l.split_once('▌').is_some_and(|(_, row)| row.contains("alphaDesk")))
    };
    assert!(sb.until(selected), "{}", screen());
    send("Enter");
    assert!(sb.until(|| v03_client_at(&sb, &first, &pa)), "{}", screen());
    let at = |p| v03_client_at(&sb, &first, p) && v03_client_at(&sb, &second, &pb);
    for (id, pane) in [(&b, &pb), (&c, &pc)] {
        sb.aca(&["attach", id, "--client", &first]);
        assert!(at(pane), "wrong client or pane after switch to {id}");
    }
    sb.finish_turn(&c, &pc, "later", "new");
    sb.tmux(&["detach-client", "-t", &first]);
    assert!(sb.until(selected), "lost filter or selection: {}", screen());
    assert!(v03_client_at(&sb, &second, &pb));
    assert_eq!(sb.json(&["show", &c, "--json"])["state"], "unread");
    assert_eq!((pids(), windows()), original);
    for (id, pane) in [(&a, &pa), (&b, &pb), (&c, &pc)] {
        let input = sb.home.join(format!("{id}.input"));
        assert!(!input.exists(), "unexpected input to {id}");
        sb.tmux(&["send-keys", "-t", pane, "ping", "Enter"]);
        assert!(sb.until(|| std::fs::read_to_string(&input).unwrap_or_default() == "ping\n"));
    }
}

#[test]
fn v03_b2_failed_switch() {
    let Some(sb) = Sandbox::new("b2-fail") else { return };
    let outer = Sandbox::new("b2-fail-pty").unwrap();
    let start = |title| sb.aca(&["new", "fake", &sb.proj(), "-t", title]);
    let (a, b, c) = (start("home"), start("lost"), start("other"));
    let (pa, pb, pc) = (sb.pane(&a), sb.pane(&b), sb.pane(&c));
    let (_, one) = v03_outer_pty(&sb, &outer, &["attach", &a]);
    let (_, two) = v03_outer_pty(&sb, &outer, &["attach", &c]);
    let home = || v03_client_at(&sb, &one, &pa) && v03_client_at(&sb, &two, &pc);
    assert!(sb.until(home));
    sb.finish_turn(&b, &pb, "first", "ready");
    let read = || sb.run_state(&b);
    let before = read();
    assert!(before.has_unread());
    let mut cmd = v03_tmux_command(
        &sb,
        r#"
case " $* " in
  *" switch-client "*)
    echo "$FAILURE" >> "$ACA_HOME/switches"
    case "$FAILURE" in
      refuse) exit 1 ;;
      lost) "$REAL_TMUX" -L "$ACA_TMUX_SOCKET" kill-pane -t "$VANISH" ;;
      no-op) exit 0 ;;
    esac
    ;;
esac"#,
    );
    cmd.args(["attach", &b, "--client", &one]).env("VANISH", &pb);
    for cause in ["refuse", "no-op", "lost"] {
        let out = cmd.env("FAILURE", cause).output().unwrap();
        assert!(!out.status.success(), "reported success with no confirmed arrival: {cause}");
        assert!(home(), "lost original client on {cause}");
        assert_eq!(read().seen_seq, before.seen_seq);
        assert!(read().has_unread());
    }
    assert_eq!(std::fs::read_to_string(sb.home.join("switches")).unwrap(), "refuse\nno-op\nlost\n");
    sb.aca(&["attach", &c, "--client", &one]);
    assert!(v03_client_at(&sb, &one, &pc) && v03_client_at(&sb, &two, &pc));
}

#[test]
fn v03_u1_navigation_parity() {
    let sb = Sandbox::new("u1-nav").expect("tmux required");
    let start = |title| sb.aca(&["new", "fake", &sb.proj(), "-t", title]);
    let (a, b) = (start("ZuluDesk"), start("AlphaDesk"));
    let pane = sb.pane(&b);
    sb.finish_turn(&b, &pane, "ready", "done");
    write(&sb.home.join("state/ui/pinned"), &format!("{a}\n"));
    let run = sb.run_path(&b);
    let marks = sb.home.join("state/ui/read");
    let saved = || (std::fs::read(&run).unwrap(), std::fs::read(&marks).ok(), sb.event_names());
    let before = saved();
    let page = sb.json(&["ui", "-l", "--json"]);
    let rows = page["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(page["selected"], a);
    for (row, id, title, key, pin) in [(&rows[0], &a, "ZuluDesk", "d", true), (&rows[1], &b, "AlphaDesk", "s", false)] {
        assert_eq!(row["id"], *id);
        assert_eq!(row["title"], title);
        assert_eq!(row["key"], key);
        assert_eq!(row["pin"], pin);
    }
    assert_eq!(rows[1]["state"], "unread");
    let filtered = sb.json(&["ui", "-l", "--json", "alpha"]);
    assert_eq!(filtered["selected"], b);
    assert_eq!(filtered["rows"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["rows"][0]["id"], b);
    assert_eq!(filtered["rows"][0]["key"], "s");
    assert_eq!(saved(), before, "listing must not acknowledge or reconcile");
    let tui = sb.aca(&["ui", "--snapshot", "150x34"]);
    assert!(tui.find("ZuluDesk").unwrap() < tui.find("AlphaDesk").unwrap(), "{tui}");
    assert!(tui.lines().any(|l| l.contains('▌') && l.contains("ZuluDesk")), "{tui}");
    assert!(tui.lines().any(|l| l.contains('◐') && l.contains("AlphaDesk")), "{tui}");
    for row in rows {
        let keys = format!(" {}", row["key"].as_str().unwrap());
        let screen = sb.aca(&["ui", "--snapshot", "150x34", &keys]);
        assert!(screen.contains(&format!("[attach → {}]", row["id"].as_str().unwrap())), "{screen}");
    }
    // Restore by stable id even when the last selection is not the pinned first row.
    let view = sb.home.join("state/ui/view");
    let last = format!("selected={b}\n");
    write(&view, &last);
    let restored = sb.json(&["ui", "-l", "--json"]);
    assert_eq!(restored["rows"], page["rows"]);
    assert_eq!(restored["selected"], b);
    assert_eq!(std::fs::read_to_string(&view).unwrap(), last);
    let outer = Sandbox::new("u1-nav-pty").unwrap();
    let (term, _) = v03_outer_pty(&sb, &outer, &["ui"]);
    let screen = || outer.tmux(&["capture-pane", "-p", "-t", &term]);
    assert!(sb.until(|| screen().lines().any(|l| l.contains('▌') && l.contains("AlphaDesk"))), "{}", screen());
}

#[test]
fn v03_u1_failed_rehome() {
    let sb = Sandbox::new("u1-move").expect("tmux required");
    let outer = Sandbox::new("u1-move-pty").unwrap();
    let cfg = sb.home.join("config/config.toml");
    let accounts = format!("[accounts.claude]\na = \"{0}/a\"\nb = \"{0}/b\"\n", sb.home.display());
    write(&cfg, &(std::fs::read_to_string(&cfg).unwrap() + &accounts));
    write(
        &sb.home.join("agent.sh"),
        "#!/bin/sh\necho live-$$\nwhile IFS= read -r msg; do echo \"$msg\" >> \"$ACA_HOME/$ACA_SESSION_ID.input\"; done\n",
    );
    let id = sb.aca(&["new", "fake:a", &sb.proj()]);
    let other = sb.aca(&["new", "fake:b", &sb.proj()]);
    let (pane, peer) = (sb.pane(&id), sb.pane(&other));
    for p in [&pane, &peer] {
        assert!(sb.wait_screen(p, "live-").contains("live-"));
    }
    let (_, tty) = v03_outer_pty(&sb, &outer, &["attach", &id]);
    assert!(sb.until(|| v03_client_at(&sb, &tty, &pane)));
    // The live session still knows its transcript, but the source account directory no longer owns it.
    let transcript = sb.home.join("moved/lost-record.jsonl");
    write(&transcript, "{\"type\":\"user\"}\n");
    let start = serde_json::json!({"hook_event_name":"SessionStart","session_id":"lost-record","transcript_path":transcript});
    sb.hook(&id, &pane, &start.to_string());
    sb.finish_turn(&id, &pane, "check", "still here");
    let read = || sb.run_state(&id);
    let before = read();
    assert!(before.has_unread());
    let state = || {
        let pids = sb.tmux(&["list-panes", "-a", "-F", "#{pane_id} #{pane_pid}"]);
        let screens = [&pane, &peer].map(|p| sb.tmux(&["capture-pane", "-p", "-t", p]));
        (pids, screens, std::fs::read(sb.home.join("state/ui/read")).ok())
    };
    let original = state();
    let out = sb.run(&["restart", &id, "--as", "b"]);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && error.contains("找不到对话 lost-record"), "{error}");
    assert!(v03_client_at(&sb, &tty, &pane));
    assert_eq!(state(), original);
    assert_eq!(read().seen_seq, before.seen_seq);
    assert!(read().has_unread());
    let row = sb.json(&["show", &id, "--json"]);
    assert_eq!(row["account"], "a");
    assert_eq!(row["pane"], pane);
    for name in [&id, &other] {
        assert!(!sb.home.join(format!("{name}.input")).exists());
    }
}

#[test]
fn v03_b2_late_switch() {
    let Some(sb) = Sandbox::new("b2-late") else { return };
    let outer = Sandbox::new("b2-late-pty").unwrap();
    let start = |name| sb.aca(&["new", "fake", &sb.proj(), "-t", name]);
    let (a, b, c) = (start("one"), start("two"), start("three"));
    let (pa, pb, pc) = (sb.pane(&a), sb.pane(&b), sb.pane(&c));
    let (_, tty) = v03_outer_pty(&sb, &outer, &["attach", &a]);
    assert!(sb.until(|| v03_client_at(&sb, &tty, &pa)));
    sb.finish_turn(&b, &pb, "late", "later");
    // The user changes to C before B's switch command returns. The late verification must not switch back to A.
    let out = v03_tmux_command(
        &sb,
        r#"
case " $* " in
  *" switch-client "*)
    if [ ! -f "$ACA_HOME/newer" ]; then
        touch "$ACA_HOME/newer"
        "$REAL_TMUX" "$@"
        exec "$REAL_TMUX" -L "$ACA_TMUX_SOCKET" switch-client -c "$TTY_ONE" -t "$NEW_PANE"
    fi
    ;;
esac"#,
    )
    .args(["attach", &b, "--client", &tty])
    .env("TTY_ONE", &tty)
    .env("NEW_PANE", &pc)
    .output()
    .unwrap();
    assert!(sb.home.join("newer").exists() && !out.status.success(), "{out:?}");
    assert!(v03_client_at(&sb, &tty, &pc), "late B confirmation stole focus from C");
    assert_eq!(sb.json(&["show", &b, "--json"])["state"], "unread");
}

#[test]
fn v03_c2_failed_delivery() {
    let Some(sb) = Sandbox::new("c2-failed") else { return };
    sb.screen_tools();
    let parent = sb.aca(&["new", "fake", &sb.proj()]);
    let id = sb.aca(&["new", "scr", &sb.proj(), "--parent", &parent]);
    let pane = sb.pane(&id);
    v03_choice(&sb, &id, &pane);
    let mut cmd = v03_tmux_command(
        &sb,
        r#"
case " $* " in
  *" send-keys "*)
    echo attempted >> "$ACA_HOME/ambiguous"
    "$REAL_TMUX" "$@"
    exit 1 ;;
esac"#,
    );
    cmd.args(["answer", &id, "2"]).env("ACA_SESSION_ID", &parent);
    for _ in 0..2 {
        assert!(!cmd.output().unwrap().status.success());
    }
    assert_eq!(std::fs::read_to_string(sb.home.join("ambiguous")).unwrap(), "attempted\n");
    assert!(sb.tmux(&["capture-pane", "-p", "-t", &pane]).ends_with("Esc to cancel\n2"));
    assert!(!sb.aca(&["events", "-n", "100"]).contains("ask.answered"));
}

#[test]
fn an_opening_message_never_uses_a_stable_gate_with_a_later_idle_frame() {
    let Some(sb) = Sandbox::new("gate-redraw") else { return };
    sb.screen_tools();
    // The gate vanishes between checking the second stable frame and reading status.
    let out = v03_tmux_command(
        &sb,
        r#"
case " $* " in
  *" capture-pane "*)
    file="$ACA_HOME/frame"
    n=0
    if [ -f "$file" ]; then read -r n < "$file"; fi
    n=$((n+1))
    echo "$n" > "$file"
    case "$n" in
      1|2|3) printf ' Accessing workspace:\n\n ❯ No, exit\n   Yes, I trust this folder\n\n Enter to confirm · Esc to cancel\n' ;;
      4) echo 'Loading…' ;;
      *) printf '● ready\n\n❯ \n' ;;
    esac
    exit 0 ;;
  *" paste-buffer "*) cat "$ACA_HOME/frame" >> "$ACA_HOME/pasted" ;;
esac"#,
    )
    .args(["new", "scr", &sb.proj(), "--say", "resume"])
    .output()
    .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    let pasted = std::fs::read_to_string(sb.home.join("pasted")).unwrap();
    assert!(pasted.trim().parse::<u32>().unwrap() >= 6, "pasted before two ready frames, at frame {pasted}");
}

#[test]
fn rm_freezes_ambiguous_names_before_removing_any_session() {
    let Some(sb) = Sandbox::new("rm-ambiguous") else { return };
    let held = || sb.aca(&["new", "shell", &sb.proj(), "--hold", "-t", "duplicate"]);
    let a = held();
    let b = held();
    let o = sb.run(&["rm", &a, "duplicate"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("duplicate"));
    assert_eq!(sb.json(&["show", "duplicate", "--json"])["id"], b);
}

#[test]
fn rm_freezes_duplicate_ids_even_if_another_title_matches() {
    let Some(sb) = Sandbox::new("rm-twice") else { return };
    let a = sb.aca(&["new", "shell", &sb.proj(), "--hold", "-t", "first"]);
    let b = sb.aca(&["new", "shell", &sb.proj(), "--hold", "-t", &a]);
    let o = sb.run(&["rm", &a, &a]);
    assert!(!o.status.success());
    assert_eq!(String::from_utf8_lossy(&o.stdout).lines().count(), 1);
    assert_eq!(sb.json(&["show", &b, "--json"])["title"], a);
}

#[test]
fn rm_never_removes_a_foreign_worktree_or_ignored_data() {
    let Some(sb) = Sandbox::new("rm-foreign") else { return };
    let repo = Path::new(&sb.proj()).canonicalize().unwrap();
    git(&repo, &["init", "-q"]);
    write(&repo.join(".gitignore"), "ignored.tmp\n");
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(&repo, &["worktree", "add", "-b", "outside", ".worktrees/outside"]);
    let wt = repo.join(".worktrees/outside");
    let external = sb.aca(&["new", "shell", &wt.to_string_lossy(), "--hold"]);
    let own = sb.aca(&["new", "shell", &sb.proj(), "--hold", "-w", "other"]);
    let ignored = repo.join(".worktrees/other/ignored.tmp");
    write(&ignored, "preserve");
    sb.aca(&["rm", &external, &own]);
    assert!(wt.join(".git").exists());
    assert_eq!(std::fs::read_to_string(ignored).unwrap(), "preserve");
}

#[test]
fn inbox_take_requires_a_persisted_receipt() {
    let Some(sb) = Sandbox::new("take-error") else { return };
    let id = sb.aca(&["new", "shell", &sb.proj(), "--hold"]);
    sb.aca(&["msg", &id, "private-test-body"]);
    let dir = sb.home.join("state/inbox");
    let take = || sb.as_session(&id, &["inbox", "take"], "{}");
    for ext in ["state", "lock"] {
        let p = dir.join(format!("{id}.{ext}"));
        if p.is_file() {
            std::fs::remove_file(&p).unwrap();
        }
        std::fs::create_dir(&p).unwrap();
        let o = take();
        assert_eq!(o.status.code(), Some(1));
        assert!(!String::from_utf8_lossy(&o.stderr).contains("private-test-body"));
        std::fs::remove_dir(p).unwrap();
    }
    // The ledger is readable but its atomic replacement fails. Hold stdin open until the
    // temporary path for this child is occupied, then let take_cmd proceed.
    let child = sb
        .cmd()
        .args(["inbox", "take"])
        .env("ACA_SESSION_ID", &id)
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let temp = dir.join(format!(".{id}.state.{}.0.tmp", child.id()));
    std::fs::create_dir(&temp).unwrap();
    let blocked = child.wait_with_output().unwrap();
    assert_eq!(blocked.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&blocked.stderr).contains("private-test-body"));
    std::fs::remove_dir(temp).unwrap();
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "pending");
    let o = take();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("private-test-body"));
    assert_eq!(take().status.code(), Some(0));
    let state = dir.join(format!("{id}.state"));
    std::fs::remove_file(&state).unwrap();
    assert_eq!(take().status.code(), Some(1));
    assert_eq!(delivery_methods(&sb, &id).len(), 1);
    write(&state, "{broken");
    assert_eq!(take().status.code(), Some(1));
    assert_eq!(std::fs::read_to_string(state).unwrap(), "{broken");
}

#[test]
fn inbox_preserves_long_messages_and_reports_failed_writes() {
    let Some(sb) = Sandbox::new("long-mail") else { return };
    let sender = sb.aca(&["new", "shell", &sb.proj(), "--hold", "-t", "sender"]);
    let id = sb.aca(&["new", "shell", &sb.proj(), "--hold", "-t", "recipient"]);
    let file = sb.home.join(format!("state/inbox/{id}.jsonl"));
    std::fs::create_dir_all(&file).unwrap();
    assert!(!sb.run(&["msg", &id, "bad"]).status.success());
    std::fs::remove_dir(file).unwrap();
    let text = format!("{}\nENDMARK", "甲".repeat(5000));
    assert!(sb.as_session(&sender, &["msg", &id, &text], "").status.success());
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["text"], text);
}

#[test]
fn compatibility_lookups_require_exact_unambiguous_identity_and_reject_sends() {
    let Some(sb) = Sandbox::new("compat-lookup") else { return };
    let title = "review desk";
    let id = sb.aca(&["new", "shell", &sb.proj(), "--hold", "-t", title]);
    let lookup = |args: &[&str], me: &str| {
        let mut cmd = Command::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugins/examples/agent-deck/agent-deck"));
        let bin = Path::new(env!("CARGO_BIN_EXE_aca")).parent().unwrap();
        scrub(&mut cmd)
            .args(args)
            .env("ACA_HOME", &sb.home)
            .env("ACA_TMUX_SOCKET", &sb.socket)
            .env("ACA_SESSION_ID", me)
            .env("PATH", format!("{}:{}", bin.display(), sb.path()))
            .output()
            .unwrap()
    };
    let current = lookup(&["session", "current"], &id);
    assert!(current.status.success());
    assert_eq!(String::from_utf8_lossy(&current.stdout), format!("ID: {id}\nTool: shell\n"));
    let by_title = lookup(&["session", "show", title, "-json"], "");
    let row: Value = serde_json::from_slice(&by_title.stdout).unwrap();
    assert_eq!(row["id"], id);
    assert_eq!(row["path"], Path::new(&sb.proj()).canonicalize().unwrap().to_str().unwrap());
    assert!(row.get("args").is_none());
    assert!(!lookup(&["session", "current"], title).status.success());
    assert!(!lookup(&["session", "show", &id[..4]], "").status.success());
    assert!(!lookup(&["session", "send", &id, "no"], "").status.success());
    sb.aca(&["new", "shell", &sb.proj(), "--hold", "-t", title]);
    assert!(!lookup(&["session", "show", title], "").status.success());
    sb.aca(&["new", "shell", &sb.proj(), "--hold", "-t", &id]);
    assert!(!lookup(&["session", "show", &id], "").status.success());
}

/// Optional agent-deck example plugin links cleanly and exposes read-only whitelisted JSON via `plugin run`.
#[test]
fn agent_deck_example_plugin_links_and_runs_list_json() {
    let Some(sb) = Sandbox::new("agent-deck-plugin") else { return };
    let plugin = concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugins/examples/agent-deck");
    let check = sb.aca(&["plugin", "check", plugin]);
    assert!(check.contains("example.agent-deck") && check.contains("✓ 未发现问题"), "{check}");
    let linked = sb.aca(&["plugin", "link", plugin]);
    assert!(linked.contains("已链接 example.agent-deck") && !linked.contains("提醒:"), "{linked}");
    let title = "review desk";
    let id = sb.aca(&["new", "shell", &sb.proj(), "--hold", "-t", title]);
    let rows = sb.json(&["plugin", "run", "example.agent-deck.list"]);
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(row["id"], id);
    assert_eq!(row["title"], title);
    assert_eq!(row["tool"], "shell");
    assert_eq!(row["path"], Path::new(&sb.proj()).canonicalize().unwrap().to_str().unwrap());
    assert_eq!(row.as_object().unwrap().len(), 7, "{row}");
    assert!(row.get("tmux_session").is_some());
    assert!(row.get("group").is_some());
    assert!(row.get("parent_session_id").is_some());
    assert!(row.get("args").is_none());
}

#[test]
fn failed_enter_after_paste_does_not_redeliver_through_the_bell() {
    use std::os::unix::fs::PermissionsExt;
    let Some(sb) = Sandbox::new("enter-error") else { return };
    let w = bell_worker(&sb);
    sb.aca(&["start", &w]);
    assert!(sb.wait_screen(&sb.pane(&w), "ready").contains("ready"));
    let bin = sb.home.join("bin");
    let shim = bin.join("tmux");
    write(
        &shim,
        r#"#!/bin/sh
if [ "$3" = send-keys ]; then
    touch "$ACA_HOME/enter-failed"
    exit 1
fi
PATH="$TEST_TMUX_PATH" exec tmux "$@"
"#,
    );
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let out = sb
        .cmd()
        .env("PATH", format!("{}:{path}", bin.display()))
        .env("TEST_TMUX_PATH", path)
        .args(["msg", &w, "only once"])
        .output()
        .unwrap();
    assert!(sb.home.join("enter-failed").exists());
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("未确认"));
    assert_eq!(sb.json(&["inbox", &w, "--json"])[0]["stage"], "unconfirmed");
    assert_eq!(sb.as_session(&w, &["inbox", "take"], "{}").status.code(), Some(0));
    assert!(delivery_methods(&sb, &w).is_empty());
}

#[test]
fn agy_adopt_imported_shell_preserves_identity_and_process() {
    let Some(sb) = Sandbox::new("agy-adopt") else { return };
    let db = sb.home.join(".local/share/agent-deck/profiles/default/state.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let sql = "create table groups(path text, sort_order integer, default_path text); insert into groups values('g',1,'');
        create table instances(id text,title text,title_locked integer,group_path text,sort_order integer,tool text,account text,
        project_path text,tool_data text,tmux_session text,archived_at integer,parent_session_id text,created_at integer);
        insert into instances values('ad-77','testagy',1,'g',2,'shell','','/p','{}','agentdeck_agy',0,'',1790000000);";
    assert!(Command::new("sqlite3").arg(&db).arg(sql).status().unwrap().success());
    let aca = |args: &[&str]| at_home(&sb, args);
    let settings = sb.home.join("permissions.json");
    let policy = r#"{"permissions":{"allow":[],"deny":["*"]}}"#;
    write(&settings, policy);
    aca(&["import", "agent-deck", "--apply"]);
    // System sleep hides its environment on macOS. A waiting tmux client keeps the ID visible after a rename.
    sb.tmux(&["new-session", "-d", "-s", "agentdeck_agy", "-e", "AGENTDECK_INSTANCE_ID=ad-77", "tmux", "wait-for", "agy-end"]);
    let info = || sb.tmux(&["list-panes", "-a", "-F", "#{pane_id} #{pane_pid}"]);
    let original = info();
    let reject = |args: &[&str]| {
        let o = sb.cmd().env("HOME", &sb.home).args(args).output().unwrap();
        assert!(!o.status.success());
        assert_eq!(info(), original);
        assert_eq!(sb.tmux(&["list-sessions", "-F", "#{session_name}"]), "agentdeck_agy");
        assert_eq!(sb.json(&["show", "ad-77", "--json"])["tool"], "shell");
    };
    reject(&["adopt", "agentdeck_agy", "--as", "agy", "--", "--settings", "missing.json"]);
    let set_tool = |tool: &str| {
        assert!(Command::new("sqlite3").arg(&db).arg(format!("update instances set tool='{tool}'")).status().unwrap().success());
    };
    set_tool("codex");
    reject(&["adopt", "agentdeck_agy", "--as", "agy", "--conv", "test-thread"]);
    set_tool("shell");
    let args = ["agentdeck_agy", "--as", "agy", "--conv", "test-thread", "--", "--settings", settings.to_str().unwrap()];
    for prefix in [vec!["adopt", "-n", "--json"], vec!["adopt", "--json"]] {
        let out = aca(&[prefix.as_slice(), &args].concat());
        let plan = serde_json::from_str::<Value>(&out).unwrap();
        for (key, expected) in [("tool", "agy"), ("id", "ad-77"), ("group", "g"), ("conv", "test-thread")] {
            assert_eq!(plan[0][key], expected);
        }
        assert_eq!(plan[0]["args"], serde_json::json!(["--settings", settings]));
    }
    let row = sb.json(&["show", "ad-77", "--json"]);
    assert_eq!(row["tool"], "agy");
    assert_eq!(row["group"], "g");
    assert_eq!(row["conv"], "test-thread");
    assert_eq!(row["args"], serde_json::json!(["--settings", settings]));
    assert!(!sb.run(&["adopt", "testagy", "--as", "codex"]).status.success());
    assert_eq!(sb.json(&["show", "ad-77", "--json"]), row);
    aca(&["release", "ad-77"]);
    assert_eq!(info(), original);
    // A released program still carries its agent-deck ID. Reattaching must not spawn a replacement.
    let mut again = args;
    again[0] = "testagy";
    aca(&[&["adopt"][..], &again].concat());
    assert_eq!(sb.json(&["show", "ad-77", "--json"])["tool"], "agy");
    aca(&["release", "ad-77"]);
    assert_eq!(info(), original);
    assert_eq!(std::fs::read_to_string(settings).unwrap(), policy);
}

#[test]
fn agy_input_requires_a_known_empty_composer_and_enter_is_not_a_receipt() {
    let Some(sb) = Sandbox::new("agy-safe") else { return };
    sb.screen_tools();
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    write(&cfg, &format!("{base}\n[tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("scr.sh").display()));
    let id = sb.aca(&["new", "mockagy", &sb.proj()]);
    let pane = sb.pane(&id);
    use std::os::unix::fs::PermissionsExt;
    let shim = sb.home.join("bin/tmux");
    write(
        &shim,
        r#"#!/bin/sh
case "$3" in send-keys|paste-buffer) echo "$3" >> "$ACA_HOME/inputs";; esac
PATH="$TEST_TMUX_PATH" exec tmux "$@"
"#,
    );
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let send = |args: &[&str]| {
        let path = std::env::var("PATH").unwrap();
        sb.cmd()
            .env("PATH", format!("{}:{path}", shim.parent().unwrap().display()))
            .env("TEST_TMUX_PATH", path)
            .args(args)
            .output()
            .unwrap()
    };
    for screen in [
        "> UNSENTDRAFT\n? for shortcuts",
        "unknown",
        "Working esc to cancel\n>\n? for shortcuts",
        "FramedDraft\n──────────────\n> unsent\n──── ctx 10% ──\n? for shortcuts  auto",
        "SecondLine\n──────────────\n>\n  unsent\n──── ctx 10% ──\n? for shortcuts  auto",
        "StillBusy\n──────────────\n>\n──── ctx 10% ──\nesc to cancel  auto",
        "Requesting permission for:\npwd\nRun this command?\n> 1. Yes, run command\n4. No, cancel\n↑/↓ Navigate",
    ] {
        sb.set_screen(&id, &pane, screen);
        assert!(!send(&["send", &id, "-m", "DIRECTPROBE"]).status.success(), "{screen}");
        assert!(send(&["msg", &id, "MAILPROBE"]).status.success());
        assert!(!sb.home.join("inputs").exists());
        assert!(sb.json(&["inbox", &id, "--json"]).as_array().unwrap().iter().all(|m| m["stage"] == "pending"));
        assert!(!sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains("PROBE"));
    }
    sb.set_screen(&id, &pane, "readyone\n> \n? for shortcuts");
    assert!(send(&["send", &id, "-m", "DIRECTPROBE"]).status.success());
    assert_eq!(std::fs::read_to_string(sb.home.join("inputs")).unwrap(), "paste-buffer\nsend-keys\n");
    assert!(sb.wait_screen(&pane, "DIRECTPROBE").contains("DIRECTPROBE"));
    sb.set_screen(&id, &pane, "readytwo\n> \n? for shortcuts");
    sb.aca(&["msg", &id, "MAILPROBE"]);
    assert!(sb.wait_screen(&pane, "MAILPROBE").contains("MAILPROBE"));
    assert!(sb.json(&["inbox", &id, "--json"]).as_array().unwrap().iter().all(|m| m["stage"] == "unconfirmed"));
    // Clear the typed in-flight Enter guard before sending the next inbox message to the same pane.
    sb.hook(&id, &pane, r#"{"hook_event_name":"Stop","last_assistant_message":"ok"}"#);
    let composer = "──────────────────────\n\x1b[0;38;2;126;86;12m>\x1b[m \x1b[0;38;2;78;101;86m\
                    Plan mode: research & plan only (shift+tab to cycle)\x1b[m\n──────────── ctx 10% ──\n? for shortcuts        plan · Gemini";
    sb.set_screen(&id, &pane, &format!("readythree\n{composer}"));
    sb.aca(&["send", &id, "-m", "AGYDIRECT"]);
    assert!(sb.wait_screen(&pane, "AGYDIRECT").contains("AGYDIRECT"));
    sb.set_screen(&id, &pane, &format!("readyfour\n{composer}"));
    sb.aca(&["msg", &id, "AGYMAIL"]);
    assert!(sb.wait_screen(&pane, "AGYMAIL").contains("AGYMAIL"));
    assert_eq!(sb.json(&["inbox", &id, "--json"]).as_array().unwrap().last().unwrap()["stage"], "unconfirmed");
    assert!(delivery_methods(&sb, &id).is_empty());
}

#[test]
fn codex_queue_receipts_require_exact_batch_and_thread() {
    let Some(sb) = Sandbox::new("queue-proof") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&id);
    let hook = |event: &str, thread: &str, prompt: &str| {
        sb.hook_as("codex", &id, &pane, &serde_json::json!({"hook_event_name":event,"session_id":thread,"prompt":prompt}).to_string())
    };
    hook("SessionStart", "thread-a", "");
    for text in ["plan 17 completed", "plan 17", "plan 17"] {
        sb.aca(&["msg", &id, text]);
    }
    let stages = || {
        sb.json(&["inbox", &id, "--json"]).as_array().unwrap().iter().map(|m| m["stage"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(stages(), ["queued", "queued", "queued"]);
    let log = sb.queued();
    let inputs: Vec<_> = log.split_terminator("----\n").map(|q| q.split_once("--message\n").unwrap().1.trim_end()).collect();
    assert_eq!(inputs.len(), 3);
    assert_ne!(inputs[1], inputs[2]);
    hook("UserPromptSubmit", "thread-a", "plan 17 completed");
    assert_eq!(stages(), ["queued", "queued", "queued"]);
    hook("UserPromptSubmit", "thread-a", &inputs[0].replace("completed", "tampered"));
    assert_eq!(stages(), ["queued", "queued", "queued"]);
    hook("UserPromptSubmit", "thread-a", inputs[0]);
    hook("UserPromptSubmit", "thread-a", inputs[2]);
    assert_eq!(stages(), ["got", "queued", "got"]);
    hook("UserPromptSubmit", "thread-a", inputs[0]);
    hook("UserPromptSubmit", "", inputs[1]);
    hook("UserPromptSubmit", "thread-b", inputs[1]);
    assert_eq!(stages(), ["got", "queued", "got"]);
    assert_eq!(delivery_methods(&sb, &id).len(), 2);
}

#[test]
fn codex_unknown_thread_and_failed_queue_never_type_or_retry() {
    let Some(sb) = Sandbox::new("queue-fail") else { return };
    sb.screen_tools();
    let script = sb.home.join("scr.sh");
    write(&script, &std::fs::read_to_string(&script).unwrap().replace("exit 0", "exit 1"));
    let id = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&id);
    let other = sb.aca(&["new", "fcx", &sb.proj()]);
    sb.hook_as("codex", &other, &sb.pane(&other), r#"{"hook_event_name":"SessionStart","session_id":"other"}"#);
    sb.set_screen(&id, &pane, "ready\n› ");
    sb.hook_as("codex", &id, &sb.pane(&other), r#"{"hook_event_name":"SessionStart","session_id":"other"}"#);
    sb.aca(&["msg", &id, "NO_BLIND_INPUT"]);
    for _ in 0..5 {
        assert!(!sb.run(&["send", &id, "-m", "NO_BLIND_INPUT"]).status.success());
    }
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "pending");
    assert!(sb.queued().is_empty());
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"other"}"#);
    sb.aca(&["inbox", "deliver", &id]);
    assert!(sb.queued().is_empty());
    assert!(!sb.run(&["send", &id, "-m", "NO_BLIND_INPUT"]).status.success());
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"mine"}"#);
    sb.aca(&["inbox", "deliver", &id]);
    assert!(sb.until(|| sb.json(&["inbox", &id, "--json"])[0]["stage"] == "unconfirmed"));
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"mine","prompt":"busy"}"#);
    sb.aca(&["msg", &id, "OLD_THREAD_ONLY"]);
    assert!(!sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains("NO_BLIND_INPUT"));
    sb.aca(&["stop", &id]);
    sb.aca(&["start", &id]);
    let pane = sb.pane(&id);
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"new-thread"}"#);
    sb.aca(&["inbox", "deliver", &id]);
    assert_eq!(sb.queued().matches("NO_BLIND_INPUT").count(), 1);
    assert!(!sb.queued().contains("OLD_THREAD_ONLY"));
    assert_eq!(sb.json(&["inbox", &id, "--json"])[1]["stage"], "pending");
    assert!(!sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains("NO_BLIND_INPUT"));
}

#[test]
fn independent_ledger_reset() {
    let sb = Sandbox::new("resetledger").expect("tmux");
    let id = sb.aca(&["new", "shell", &sb.proj(), "--hold"]);
    sb.aca(&["msg", &id, "ONE_DELIVERY"]);
    let take = || sb.as_session(&id, &["inbox", "take"], "{}");
    assert_eq!(take().status.code(), Some(2));
    let file = sb.home.join("state/inbox").join(format!("{id}.state"));
    std::fs::write(file, "{}").unwrap();
    let r = take();
    println!("second rc={:?} repeated={}", r.status.code(), String::from_utf8_lossy(&r.stderr).contains("ONE_DELIVERY"));
    assert_eq!(r.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&r.stderr).contains("ONE_DELIVERY") && r.stdout.is_empty());
    assert_eq!(delivery_methods(&sb, &id).len(), 1);
}

#[test]
fn independent_thread_change_take() {
    let sb = Sandbox::new("changedtake").expect("tmux");
    sb.screen_tools();
    let id = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&id);
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"old"}"#);
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"old","prompt":"busy"}"#);
    sb.aca(&["msg", &id, "ONLY_OLD"]);
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "pending");
    sb.aca(&["stop", &id]);
    sb.aca(&["start", &id]);
    let pane = sb.pane(&id);
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"new"}"#);
    sb.aca(&["inbox", "deliver", &id]);
    assert!(!sb.queued().contains("ONLY_OLD"));
    let r = sb.as_session(&id, &["inbox", "take"], r#"{"session_id":"new"}"#);
    let stage = sb.json(&["inbox", &id, "--json"])[0]["stage"].clone();
    let old = String::from_utf8_lossy(&r.stderr).contains("ONLY_OLD");
    println!("take rc={:?} old_body={} stage={}", r.status.code(), old, stage);
    assert!(r.status.success() && r.stdout.is_empty());
    assert!(!old && stage == "pending");
    assert!(delivery_methods(&sb, &id).is_empty());
}

#[test]
fn independent_unbound_restart() {
    let sb = Sandbox::new("unboundrestart").expect("tmux");
    sb.screen_tools();
    let id = sb.aca(&["new", "fcx", &sb.proj()]);
    sb.aca(&["msg", &id, "MISSING_THREAD"]);
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "pending");
    sb.aca(&["stop", &id]);
    sb.aca(&["start", &id]);
    let pane = sb.pane(&id);
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"replacement"}"#);
    sb.aca(&["inbox", "deliver", &id]);
    assert!(!sb.queued().contains("MISSING_THREAD"));
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "pending");
    assert!(delivery_methods(&sb, &id).is_empty());
}

#[test]
fn independent_ledger_rollback() {
    let sb = Sandbox::new("rollbackledger").expect("tmux");
    let id = sb.aca(&["new", "shell", &sb.proj(), "--hold"]);
    let take = || sb.as_session(&id, &["inbox", "take"], "{}");
    let path = sb.home.join(format!("state/inbox/{id}.state"));
    sb.aca(&["msg", &id, "first"]);
    assert_eq!(take().status.code(), Some(2));
    let prior = std::fs::read(&path).unwrap();
    sb.aca(&["msg", &id, "SECOND_ONLY_ONCE"]);
    assert_eq!(take().status.code(), Some(2));
    let current = std::fs::read(&path).unwrap();
    std::fs::write(&path, prior).unwrap();
    let out = take();
    assert_eq!(out.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("SECOND_ONLY_ONCE"));
    assert_eq!(delivery_methods(&sb, &id).len(), 2);
    std::fs::write(&path, current).unwrap();
    assert_eq!(take().status.code(), Some(0));
}

#[test]
fn independent_delayed_thread_same_launch_only() {
    let sb = Sandbox::new("latebinding").expect("tmux");
    sb.screen_tools();
    let id = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&id);
    sb.aca(&["msg", &id, "DELAYED_THREAD"]);
    let take = || sb.as_session(&id, &["inbox", "take"], r#"{"session_id":"same"}"#);
    assert_eq!(take().status.code(), Some(0));
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"same"}"#);
    assert_eq!(take().status.code(), Some(0));
    sb.aca(&["inbox", "deliver", &id]);
    assert_eq!(sb.queued().matches("DELAYED_THREAD").count(), 1);
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "queued");
    assert!(delivery_methods(&sb, &id).is_empty());
}

#[test]
fn task_ref_persists_across_processes_and_separates_wake_accept_and_review() {
    let Some(sb) = Sandbox::new("task-ref") else { return };
    let new = |name: &str, g: &str| sb.aca(&["new", "fake", &sb.proj(), "--hold", "-t", name, "-g", g]);
    let (source, worker, reviewer, other, outsider) = (
        sb.aca(&["new", "fake", &sb.proj(), "-t", "source", "-g", "p"]),
        new("worker", "p"),
        new("reviewer", "p"),
        new("other", "p"),
        new("outside", "q"),
    );
    sb.aca(&["group", "dir", "p", &sb.proj()]);
    sb.aca(&["group", "router", "p", &source]);
    sb.hook(&source, &sb.pane(&source), r#"{"hook_event_name":"SessionStart","session_id":"conv-one"}"#);
    let n = sb.aca(&["task", "add", "-g", "p", "-t", "fixture"]);
    let call = |id: &str, args: &[&str], input: &str| sb.as_session(id, &[&["task", "ref"][..], args, &["--json"]].concat(), input);
    let ok = |out: Output| -> Value {
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let denied = |out: Output| {
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    };
    let text = "  selected v1\n";
    let publish = |rev: &str, body: &str| call(&source, &["publish", &n, rev, &worker, &reviewer], body);
    denied(call(&source, &["publish", &n, "1", &outsider, &reviewer], text));
    denied(call(&other, &["publish", &n, "1", &worker, &reviewer], text));
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    assert_eq!(ok(call(&worker, &["mine"], "")), serde_json::json!([]));
    db.execute_batch("create trigger fail_publish before insert on task_refs begin select raise(abort,'injected'); end;").unwrap();
    denied(publish("1", text));
    assert_eq!(sb.json(&["task", "show", &n, "--json"])["state"], "todo");
    db.execute_batch("drop trigger fail_publish").unwrap();
    // Mailbox write failure must not erase the committed assignment.
    let path = sb.home.join(format!("state/inbox/{worker}.jsonl"));
    std::fs::create_dir_all(&path).unwrap();
    let one = ok(publish("1", text));
    let sha = one["sha256"].as_str().unwrap();
    assert_eq!(one["wake"], "pending");
    assert_eq!(one["delivery"], "failed");
    assert!(one["delivery_error"].as_str().is_some_and(|reason| !reason.is_empty()));
    assert_eq!(one["accepted"], false);
    assert_eq!(sb.json(&["task", "show", &n, "--json"])["state"], "doing");
    std::fs::remove_dir(&path).unwrap();
    assert_eq!(ok(publish("1", text))["ref"], one["ref"]);
    assert!(!path.exists());
    denied(publish("1", "changed"));
    sb.hook(&source, &sb.pane(&source), r#"{"hook_event_name":"SessionStart","session_id":"conv-two"}"#);
    denied(publish("1", text));
    let mine = ok(call(&worker, &["mine"], ""));
    assert_eq!(mine[0]["ref"], one["ref"]);
    assert!(mine[0].get("content").is_none());
    let get = |id: &str, rev: &str| call(id, &["get", &n, rev], "");
    denied(get(&outsider, "1"));
    denied(get(&other, "1"));
    denied(get(&worker, "999"));
    assert_eq!(ok(get(&worker, "1"))["content"], text);
    denied(call(&worker, &["submit", &n, "1", sha], "premature"));
    denied(sb.as_session(&worker, &["task", "done", &n, "bypass"], ""));
    denied(sb.run(&["task", "give", &n, &other]));
    let claim = |id: &str, digest: &str| call(id, &["accept", &n, "1", digest], "");
    denied(claim(&reviewer, sha));
    denied(claim(&worker, "bad"));
    let mut claims = std::thread::scope(|scope| {
        let a = scope.spawn(|| ok(claim(&worker, sha))["first_accept"].as_bool().unwrap());
        let b = ok(claim(&worker, sha))["first_accept"].as_bool().unwrap();
        [a.join().unwrap(), b]
    });
    claims.sort();
    assert_eq!(claims, [false, true]);
    let result = ok(call(&worker, &["submit", &n, "1", sha], "approved result"));
    let result_sha = result["result_sha256"].as_str().unwrap();
    let review = |id: &str, rev: &str, digest: &str| call(id, &["review", &n, rev, sha, digest, "pass"], "");
    denied(review(&worker, "1", result_sha));
    denied(review(&reviewer, "1", "tampered"));
    assert_eq!(ok(review(&reviewer, "1", result_sha))["review"], "pass");
    let two = ok(publish("2", "selected v2"));
    assert_ne!(two["ref"], one["ref"]);
    assert_eq!(two["wake"], "stored");
    assert!(two["delivery"].is_string());
    assert_ne!(two["delivery"], "failed");
    assert_eq!(two["source_conv"], "conv-two");
    assert_eq!(two["conversation_received"], "unknown");
    assert_eq!(two["processing_started"], "unknown");
    assert!(two["review"].is_null());
    assert_eq!(two["accepted"], false);
    assert_eq!(sb.json(&["inbox", &worker, "--json"])[0]["text"], format!("#{}@2", n.trim_start_matches('#')));
    denied(review(&reviewer, "2", result_sha));
    denied(claim(&worker, sha));
    sb.aca(&["release", &source]);
    let old = ok(get(&worker, "1"));
    assert_eq!(old["content"], text);
    assert_eq!(old["source_conv"], "conv-one");
    assert_eq!(old["review"], "pass");
    assert_eq!(ok(get(&worker, "2"))["content"], "selected v2");

    println!("published={one} mine={mine} claims={claims:?} reviewed={old} next={two}");
    assert_eq!(db.query_row("select count(*) from task_refs", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
    db.execute("update task_refs set content='mutated' where revision=1", []).unwrap();
    denied(get(&worker, "1"));
    let events = std::fs::read_to_string(sb.home.join("state/events.jsonl")).unwrap();
    assert!(!events.contains("selected v1") && !events.contains("selected v2") && !events.contains("approved result"));
    assert_eq!(events.matches("task.ref.submitted").count(), 1);
    assert_eq!(events.matches("task.ref.reviewed").count(), 1);
    assert_eq!(events.matches("task.ref.accepted").count(), 1);
    assert_eq!(events.matches("task.ref.published").count(), 2);
}

#[test]
fn independent_legacy_receipts_upgrade_without_replaying_history() {
    let sb = Sandbox::new("legacy-ledger").expect("tmux");
    for marker in [None, Some("1")] {
        let id = sb.aca(&["new", "shell", &sb.proj(), "--hold"]);
        let take = || sb.as_session(&id, &["inbox", "take"], "{}");
        sb.aca(&["msg", &id, "PREVIOUSLY_TAKEN"]);
        let old = sb.json(&["inbox", &id, "--json"])[0]["id"].clone();
        let state = sb.home.join(format!("state/inbox/{id}.state"));
        let flag = state.with_extension("receipts");
        let legacy = serde_json::json!({"got":[old],"queued":[]}).to_string();
        write(&state, &legacy);
        if let Some(value) = marker {
            write(&flag, value);
        }
        sb.aca(&["msg", &id, "FRESH_MAIL"]);
        let out = take();
        assert_eq!(out.status.code(), Some(2));
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(text.contains("FRESH_MAIL") && !text.contains("PREVIOUSLY_TAKEN"));
        assert_eq!(std::fs::read_to_string(&flag).unwrap(), "2");
        assert!(take().status.success());
        write(&state, &legacy);
        write(&flag, "1");
        assert_eq!(take().status.code(), Some(1));
        assert_eq!(delivery_methods(&sb, &id).len(), 1);
    }
}

// Each call starts a fresh process. Check the public work list after every transition.
fn lifecycle_scenario(case: &str) {
    let sb = Sandbox::new(case).expect("private tmux");
    let group = if case.starts_with("history") { "parent/project" } else { "p" };
    let source = sb.aca(&["new", "fake", &sb.proj(), "-t", "source", "-g", group]);
    let new = |name: &str| sb.aca(&["new", "fake", &sb.proj(), "--hold", "-t", name, "-g", group]);
    let worker = new("worker");
    let reviewer = new("reviewer");
    sb.aca(&["group", "dir", group, &sb.proj()]);
    sb.aca(&["group", "router", group, &source]);
    sb.hook(&source, &sb.pane(&source), r#"{"hook_event_name":"SessionStart","session_id":"conv-one"}"#);
    let n = sb.aca(&["task", "add", "-g", group, "-t", "fixture"]);
    let call = |id: &str, args: &[&str], input: &str| sb.as_session(id, &[&["task", "ref"][..], args, &["--json"]].concat(), input);
    let ok = |out: Output| -> Value {
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let replacement = new("replacement");
    // No participant can rely on an inbox notification.
    for id in [&worker, &replacement, &reviewer] {
        std::fs::create_dir_all(sb.home.join(format!("state/inbox/{id}.jsonl"))).unwrap();
    }
    let one = ok(call(&source, &["publish", &n, "1", &worker, &reviewer], "v1"));
    let sha = one["sha256"].as_str().unwrap();
    let mine = |who: &str| ok(call(who, &["mine"], ""));
    let state = || sb.json(&["task", "show", &n, "--json"])["state"].clone();
    assert_eq!(one["wake"], "pending");
    let check = |owner: &str, action: &str, phase: &str, rev: i64| {
        let mut count = 0;
        for id in [&source, &worker, &reviewer, &replacement] {
            let rows = mine(id);
            let rows = rows.as_array().unwrap();
            assert_eq!(rows.len(), usize::from(id == owner), "{phase} {id}");
            for item in rows {
                assert_eq!(item["owner"], owner);
                assert_eq!(item["next_action"], action);
                assert_eq!(item["phase"], phase);
                assert_eq!(item["revision"], rev);
                assert!(item.get("content").is_none() && item.get("result").is_none());
                count += 1;
            }
        }
        assert_eq!(count, usize::from(phase != "approved"));
        assert_eq!(state(), if phase == "approved" { "done" } else { "doing" });
    };
    check(&worker, "accept", "assigned", 1);
    assert_eq!(ok(call(&worker, &["accept", &n, "1", sha], ""))["first_accept"], true);
    check(&worker, "submit", "accepted", 1);
    let publish = || call(&source, &["publish", &n, "2", &replacement, &reviewer], "v1");
    let submit = |body: &str| call(&worker, &["submit", &n, "1", sha], body);
    let revoke = |who: &str| call(who, &["revoke", &n, "1", sha], "");
    if case == "race" {
        let (submitted, revoked) = std::thread::scope(|scope| {
            let a = scope.spawn(|| submit("first").status.success());
            let b = revoke(&source).status.success();
            (a.join().unwrap(), b)
        });
        assert_ne!(submitted, revoked);
        if submitted {
            check(&reviewer, "review", "submitted", 1)
        } else {
            check(&source, "publish", "revoked", 1)
        }
        return;
    }
    if case == "removed" {
        for op in ["rm", "release", "archive"] {
            assert!(!sb.run(&[op, &worker]).status.success());
        }
        assert!(!sb.run(&["rm", &reviewer]).status.success());
        assert!(!publish().status.success());
        assert!(!revoke(&worker).status.success());
        assert!(!revoke(&reviewer).status.success());
        let revoked = ok(revoke(&source));
        assert_eq!(revoked["revoked_by"], source);
        assert_eq!(ok(revoke(&source)), revoked);
        assert!(!submit("late").status.success());
        check(&source, "publish", "revoked", 1);
        ok(publish());
        check(&replacement, "accept", "assigned", 2);
        assert!(!submit("stale").status.success());
        assert!(!call(&worker, &["submit", &n, "2", sha], "wrong worker").status.success());
        assert!(!call(&worker, &["accept", &n, "1", sha], "").status.success());
        assert!(!revoke(&source).status.success());
        let events = std::fs::read_to_string(sb.home.join("state/events.jsonl")).unwrap();
        assert_eq!(events.matches("task.ref.revoked").count(), 1);
        sb.aca(&["rm", &worker]);
        assert_eq!(ok(call(&replacement, &["accept", &n, "2", sha], ""))["first_accept"], true);
        ok(call(&replacement, &["submit", &n, "2", sha], "replacement result"));
        assert_eq!(mine(&reviewer)[0]["revision"], 2);
        return;
    }
    let out = ok(submit("first"));
    let digest = out["result_sha256"].as_str().unwrap();
    let review = |decision: &str| call(&reviewer, &["review", &n, "1", sha, digest, decision], "");
    check(&reviewer, "review", "submitted", 1);
    assert!(!publish().status.success());
    assert!(!revoke(&source).status.success());
    if case == "discover" {
        assert_eq!(mine(&reviewer)[0]["ref"], one["ref"]);
        assert_eq!(ok(call(&reviewer, &["get", &n, "1"], ""))["result"], "first");
    } else if case.starts_with("history") {
        ok(review("redo"));
        ok(publish());
        ok(call(&replacement, &["accept", &n, "2", sha], ""));
        let second = ok(call(&replacement, &["submit", &n, "2", sha], "second"));
        let result = second["result_sha256"].as_str().unwrap();
        ok(call(&reviewer, &["review", &n, "2", sha, result, "pass"], ""));
        check("", "", "approved", 2);
        let history = || ["1", "2"].map(|v| ok(call(&reviewer, &["get", &n, v], "")));
        let before = history();
        assert_eq!(before[0]["review"], "redo");
        assert_eq!(before[1]["review"], "pass");
        if case == "history-repair" {
            let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
            let original_dir = sb.proj();
            let target = ["group", "dir", group, &original_dir];
            let wrong = sb.home.join("wrong");
            std::fs::create_dir(&wrong).unwrap();
            let wrong = wrong.to_str().unwrap();
            for previous in ["", wrong] {
                // Simulate the previous group policy after approval. The second iteration
                // leaves the C1 view installed, as on an already upgraded registry.
                db.execute_batch("drop trigger ref_keep_project").unwrap();
                db.execute("update groups set default_path=?1 where path=?2", [previous, group]).unwrap();
                if previous.is_empty() {
                    db.execute_batch("drop trigger ref_keep_group; drop view ref_projects;").unwrap();
                } else {
                    db.execute_batch(include_str!("../../aca-core/src/store/ref_keep_project.sql")).unwrap();
                }
                let get = call(&reviewer, &["get", &n, "1"], "");
                assert!(!get.status.success() && get.stdout.is_empty());
                if previous.is_empty() {
                    assert!(String::from_utf8_lossy(&get.stderr).contains("task reference directory mismatch"));
                }
                assert!(!sb.as_session(&source, &target, "").status.success());
                assert!(!sb.run(&["group", "dir", group, sb.home.to_str().unwrap()]).status.success());
                assert!(!sb.run(&["group", "create", group, &original_dir]).status.success());
                sb.aca(&["group", "create", "occupant", &original_dir]);
                assert!(!sb.run(&target).status.success());
                sb.aca(&["group", "rm", "occupant"]);
                db.execute_batch("update task_refs set content='tampered' where revision=1").unwrap();
                assert!(!sb.run(&target).status.success());
                db.execute("update task_refs set content=?1 where revision=1", [before[0]["content"].as_str().unwrap()]).unwrap();
                db.execute_batch("create trigger fail_repair before update of default_path on groups
                                  begin select raise(abort,'injected failure'); end;").unwrap();
                let failed = sb.run(&target);
                assert!(!failed.status.success() && String::from_utf8_lossy(&failed.stderr).contains("injected failure"));
                db.execute_batch("drop trigger fail_repair").unwrap();
                assert_eq!(sb.aca(&["group", "dir", group]), previous);
                assert!(db.execute("update groups set default_path=?1 where path=?2", [&original_dir, group]).is_err());
                sb.aca(&target);
                assert_eq!(history(), before);
                assert!(!sb.run(&["group", "dir", group, wrong]).status.success());
            }
        }
        for path in [group, "parent"] {
            let rename = sb.run(&["group", "rename", path, "renamed"]);
            assert!(!rename.status.success() && String::from_utf8_lossy(&rename.stderr).contains("task reference history"));
            assert!(!sb.run(&["group", "rm", path]).status.success());
            assert_eq!(history(), before);
        }
        assert!(!sb.run(&["group", "dir", group, ""]).status.success());
        sb.aca(&["group", "create", "parent/other"]);
        sb.aca(&["group", "rename", "parent/other", "sibling"]);
        assert!(!sb.run(&["group", "rename", "sibling", group]).status.success());
        let outsider = sb.aca(&["new", "fake", &sb.proj(), "--hold", "-g", "sibling"]);
        for v in ["1", "2"] {
            assert!(!call(&outsider, &["get", &n, v], "").status.success());
        }
        assert_eq!(history(), before);
    } else if case == "redo" {
        let redo = ok(review("redo"));
        assert_eq!(ok(review("redo")), redo);
        assert!(!review("pass").status.success());
        assert!(!submit("different").status.success());
        check(&source, "publish", "redo", 1);
        assert!(!sb.run(&["release", &source]).status.success());
        ok(publish());
        check(&replacement, "accept", "assigned", 2);
        let old = ok(call(&source, &["get", &n, "1"], ""));
        assert_eq!(old["review"], "redo");
        assert_eq!(old["result"], "first");
        assert!(old["next_action"].is_null());
        assert!(!review("pass").status.success());
    } else if case == "fallback" {
        sb.aca(&["release", &source]);
        let redone = ok(review("redo"));
        assert_eq!(redone["owner"], reviewer);
        assert_eq!(mine(&reviewer)[0]["next_action"], "restore_router");
        let retry = || call(&reviewer, &["publish", &n, "2", &replacement, &reviewer], "repair");
        assert!(!retry().status.success());
        sb.aca(&["group", "router", "p", &reviewer]);
        assert_eq!(mine(&reviewer)[0]["next_action"], "publish");
        ok(retry());
        assert_eq!(mine(&replacement)[0]["revision"], 2);
    } else {
        assert_eq!(ok(submit("first"))["result_sha256"], digest);
        assert!(!submit("different").status.success());
        assert_eq!(ok(review("pass"))["review"], "pass");
        assert_eq!(ok(review("pass"))["review"], "pass");
        assert!(!review("redo").status.success());
        check("", "", "approved", 1);
        for args in [vec!["task", "set", &n, "-t", "changed"], vec!["task", "rm", &n]] {
            assert!(!sb.run(&args).status.success());
        }
        let saved = ok(call(&reviewer, &["get", &n, "1"], ""));
        assert_eq!(saved["review"], "pass");
        assert_eq!(saved["result"], "first");
    }
}
#[test]
fn lifecycle_source_release_requires_explicit_router_recovery() {
    lifecycle_scenario("fallback");
}
#[test]
fn lifecycle_submit_races_revocation() {
    lifecycle_scenario("race");
}
#[test]
fn lifecycle_discovery() {
    lifecycle_scenario("discover");
}
#[test]
fn lifecycle_redo() {
    lifecycle_scenario("redo");
}
#[test]
fn lifecycle_replay() {
    lifecycle_scenario("repeat");
}
#[test]
fn lifecycle_removed() {
    lifecycle_scenario("removed");
}

#[test]
fn lifecycle_approved_history_pins_the_project_and_ancestors() {
    lifecycle_scenario("history");
}

#[test]
fn lifecycle_legacy_directory_recovery_checks_all_versions_and_rolls_back() {
    lifecycle_scenario("history-repair");
}

#[test]
fn v03_ui_ctl_rejects_invalid_commands_and_unavailable_hosts() {
    let Some(sb) = Sandbox::new("ctl-errors") else { return };
    let fail = |out: Output, reason: &str| {
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(out.stdout.is_empty() && String::from_utf8_lossy(&out.stderr).contains(reason), "{out:?}");
    };
    for (args, reason) in [
        (&[][..], "缺少子命令"),
        (&["bogus"], "未知"),
        (&["refresh", "--purge"], "不接受参数"),
        (&["refresh", "--json", "--json"], "不接受参数"),
        (&["select-session", "--json"], "会话 id"),
        (&["select-session", "a", "b"], "会话 id"),
        (&["select-group"], "分组名"),
        (&["select-group", ""], "分组名"),
        (&["select-group", "a", "b"], "分组名"),
    ] {
        fail(sb.cmd().args(["ui", "ctl"]).args(args).output().unwrap(), reason);
    }
    let refresh = ["ui", "ctl", "refresh"];
    fail(sb.run(&refresh), "当前宿主不支持");
    fail(sb.cmd().env("TMUX", "test").args(refresh).output().unwrap(), "当前宿主不支持");
    // Both Rex and Tern expose a control endpoint. This sandbox has no resident listening on it.
    fail(sb.cmd().env("ACA_BACKEND", "rex").args(refresh).output().unwrap(), "无法连接当前窗口的常驻界面");
    fail(sb.cmd().env("ACA_BACKEND", "tern").env("ACA_LANG", "en").args(refresh).output().unwrap(), "can't connect");
    assert!(!sb.home.join("state").exists());
    assert!(sb.aca(&["ui", "ctl", "--help"]).contains("ui ctl select-session <id> [--json]"));
}

#[test]
fn v03_ui_ctl_routes_owner_receipts_and_denies_private_probes() {
    use aca_tui::host::control::{ControlEvent, ControlServer, EndpointKey, Status};

    let Some(sb) = Sandbox::new("ctl") else { return };
    let held = |group| sb.aca(&["new", "fake", &sb.proj(), "--hold", "-g", group, "-t", "Twin"]);
    let private = held("secret");
    let caller = held("public");
    sb.aca(&["group", "visibility", "secret", "private"]);
    let state = sb.home.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let backend = "tern";
    let key = EndpointKey {
        state_root: state.canonicalize().unwrap(),
        host: aca_core::backend::Kind::parse(backend).unwrap(),
        server: None,
        surface: Some("w1".into()),
    };
    let marker = state.join("marker");
    let server = ControlServer::bind(&key, "42", |instance| {
        std::fs::write(&marker, serde_json::json!({"instance": instance}).to_string())?;
        Ok(marker.clone())
    })
    .unwrap()
    .unwrap();
    let record: Value = serde_json::from_slice(&std::fs::read(marker).unwrap()).unwrap();
    let ctl = |args: &[&str]| {
        let mut cmd = sb.cmd();
        cmd.env("ACA_BACKEND", backend).env("TERN_WINDOW_KEY", "w1").args(["ui", "ctl"]).args(args);
        cmd
    };
    for args in [
        &["refresh"][..],
        &["select-session", &private, "--json"],
        &["select-session", "absent"],
        &["select-session", "Twin"],
        &["select-group", "secret"],
        &["select-group", "absent", "--json"],
    ] {
        let out = ctl(args).env("ACA_SESSION_ID", &caller).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(out.stdout.is_empty());
        assert_eq!(String::from_utf8(out.stderr).unwrap().trim(), "只有所有者可以控制常驻界面");
    }
    let ambiguous = ctl(&["select-session", "Twin"]).output().unwrap();
    assert!(!ambiguous.status.success() && String::from_utf8_lossy(&ambiguous.stderr).contains("匹配到 2 个"));
    let other = ctl(&["refresh"]).env("TERN_WINDOW_KEY", "w2").output().unwrap();
    assert!(!other.status.success() && String::from_utf8_lossy(&other.stderr).contains("无法连接"));
    assert!(server.drain_events().is_empty());

    let refresh = ctl(&["refresh", "--json"]).output().unwrap();
    assert!(refresh.status.success(), "{refresh:?}");
    assert_eq!(String::from_utf8_lossy(&refresh.stdout).lines().count(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&refresh.stdout).unwrap(),
        serde_json::json!({"status": "accepted", "pane": "42", "instance": record["instance"]})
    );
    assert!(matches!(server.drain_events().as_slice(), [ControlEvent::Refresh]));
    for (args, status, expected) in [
        (&["select-session", &private][..], Status::Applied, "applied"),
        (&["select-session", "absent"], Status::Missing, "missing"),
        (&["select-group", "secret"], Status::Busy, "busy"),
    ] {
        let child = ctl(args).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let start = std::time::Instant::now();
        let event = loop {
            if let Some(event) = server.drain_events().pop() {
                break event;
            }
            assert!(start.elapsed().as_secs() < 2, "{args:?}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let reply = match event {
            ControlEvent::SelectSession { session, reply } if args[0] == "select-session" && session == args[1] => reply,
            ControlEvent::SelectGroup { group, reply } if args[0] == "select-group" && group == args[1] => reply,
            other => panic!("{other:?}"),
        };
        reply.send(status).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{expected}\n"));
    }
}

fn v03_a1_call(sb: &Sandbox, caller: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = sb.cmd();
    cmd.args(args);
    if let Some(id) = caller {
        cmd.env("ACA_SESSION_ID", id);
    }
    cmd.output().unwrap()
}

fn v03_a1_ok(sb: &Sandbox, caller: Option<&str>, args: &[&str]) -> String {
    let out = v03_a1_call(sb, caller, args);
    assert!(
        out.status.success(),
        "caller={caller:?} args={args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn v03_a1_json(sb: &Sandbox, caller: Option<&str>, args: &[&str]) -> Value {
    let out = v03_a1_ok(sb, caller, args);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("invalid json for caller={caller:?} args={args:?}: {e}: {out}"))
}

fn v03_a1_set(items: &[&str]) -> std::collections::BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn v03_a1_id_set(rows: &Value, field: &str) -> std::collections::BTreeSet<String> {
    rows.as_array()
        .unwrap_or_else(|| panic!("expected json array, got: {rows}"))
        .iter()
        .map(|row| row[field].as_str().unwrap_or_else(|| panic!("missing string field {field:?} in {row}")).to_string())
        .collect()
}

fn v03_a1_complete_values(out: &str, kind: &str) -> std::collections::BTreeSet<String> {
    out.lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let col_kind = parts.next()?;
            let col_val = parts.next()?;
            (col_kind == kind).then(|| col_val.to_string())
        })
        .collect()
}

fn v03_a1_strip_dynamic(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(v03_a1_strip_dynamic).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| {
                    !matches!(
                        k.as_str(),
                        "age" | "ago" | "at" | "elapsed" | "idle" | "idle_for" | "idle_secs"
                            | "last_active" | "now" | "seen_at" | "since" | "time" | "timestamp"
                            | "ts" | "updated" | "updated_at" | "uptime"
                    )
                })
                .map(|(k, v)| (k.clone(), v03_a1_strip_dynamic(v)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

type V03A1Probe = (Option<i32>, String, String);

fn v03_a1_probe(sb: &Sandbox, caller: Option<&str>, args: &[&str]) -> V03A1Probe {
    let out = v03_a1_call(sb, caller, args);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn v03_a1_eq_table<T: PartialEq + std::fmt::Debug>(kind: &str, before: &[(&str, T)], after: &[(&str, T)]) {
    assert_eq!(before.len(), after.len(), "{kind} length mismatch");
    for ((l1, a), (l2, b)) in before.iter().zip(after) {
        assert_eq!(l1, l2);
        assert_eq!(a, b, "outsider {kind} {l1:?} differed between hidden and missing");
    }
}

#[test]
fn v03_a1_group_visibility() {
    let sb = Sandbox::new("a1-vis").expect("tmux required");
    let dir = sb.proj();

    // Pre-existing groups (created implicitly via `new -g` and explicitly via `group create`) default to `share`.
    let a1 = sb.aca(&["new", "fake", &dir, "-g", "a", "-t", "alpha-1", "--hold"]);
    for group in ["b", "c"] {
        sb.aca(&["group", "create", group]);
    }
    let b1 = sb.aca(&["new", "fake", &dir, "-g", "b", "-t", "beta-1", "--hold"]);
    let b2 = sb.aca(&["new", "fake", &dir, "-g", "b", "-t", "beta-2", "--hold"]);
    let c1 = sb.aca(&["new", "fake", &dir, "-g", "c", "-t", "gamma-1", "--hold"]);
    let (a1s, b1s, b2s, c1s) = (a1.as_str(), b1.as_str(), b2.as_str(), c1.as_str());

    let check_view = |caller: Option<&str>, sessions: &[&str], groups: &[&str], hidden: &[&str]| {
        assert_eq!(
            v03_a1_id_set(&v03_a1_json(&sb, caller, &["ls", "--json", "--no-screen"]), "id"),
            v03_a1_set(sessions),
            "ls mismatch for caller={caller:?}",
        );
        assert_eq!(
            v03_a1_id_set(&v03_a1_json(&sb, caller, &["group", "ls", "--json"]), "path"),
            v03_a1_set(groups),
            "group ls mismatch for caller={caller:?}",
        );
        for id in sessions {
            assert_eq!(v03_a1_json(&sb, caller, &["show", id, "--json"])["id"], *id);
        }
        for id in hidden {
            assert!(!v03_a1_call(&sb, caller, &["show", id, "--json"]).status.success(), "caller={caller:?} saw {id}");
        }
    };

    for group in ["a", "b", "c"] {
        assert_eq!(v03_a1_ok(&sb, None, &["group", "visibility", group]), "share");
    }
    for caller in [None, Some(a1s), Some(b1s), Some(b2s), Some(c1s)] {
        check_view(caller, &[a1s, b1s, b2s, c1s], &["a", "b", "c"], &[]);
    }

    // Owner marks B and C private while keeping A shared; invalid values are rejected; new groups still default to share.
    for group in ["b", "c"] {
        v03_a1_ok(&sb, None, &["group", "visibility", group, "private"]);
    }
    for (group, want) in [("a", "share"), ("b", "private"), ("c", "private")] {
        assert_eq!(v03_a1_ok(&sb, None, &["group", "visibility", group]), want);
    }
    assert!(!v03_a1_call(&sb, None, &["group", "visibility", "a", "public"]).status.success());
    assert_eq!(v03_a1_ok(&sb, None, &["group", "visibility", "a"]), "share");

    sb.aca(&["group", "create", "fresh"]);
    assert_eq!(v03_a1_ok(&sb, None, &["group", "visibility", "fresh"]), "share");
    for caller in [b1s, c1s] {
        assert!(v03_a1_id_set(&v03_a1_json(&sb, Some(caller), &["group", "ls", "--json"]), "path").contains("fresh"));
    }
    sb.aca(&["group", "rm", "fresh"]);

    // Visibility matrix: B peers see each other and A; A and C cannot see B; owner sees all.
    type VisibilityCase<'a> = (Option<&'a str>, &'a [&'a str], &'a [&'a str], &'a [&'a str]);
    type DeniedOp<'a> = (Option<&'a str>, &'a [&'a str]);

    let matrix: &[VisibilityCase<'_>] = &[
        (None, &[a1s, b1s, b2s, c1s], &["a", "b", "c"], &[]),
        (Some(b1s), &[a1s, b1s, b2s], &["a", "b"], &[c1s]),
        (Some(b2s), &[a1s, b1s, b2s], &["a", "b"], &[c1s]),
        (Some(a1s), &[a1s], &["a"], &[b1s, b2s, c1s]),
        (Some(c1s), &[a1s, c1s], &["a", "c"], &[b1s, b2s]),
    ];
    for &(caller, sessions, groups, hidden) in matrix {
        check_view(caller, sessions, groups, hidden);
    }

    // Ordinary members and an outside router cannot change policy or move into B to escalate privilege.
    let denied_ops: &[DeniedOp<'_>] = &[
        (Some(b1s), &["group", "visibility", "b", "share"]),
        (Some(a1s), &["group", "visibility", "b", "share"]),
        (Some(a1s), &["group", "visibility", "a", "private"]),
        (Some(c1s), &["group", "visibility", "c", "share"]),
        (Some(a1s), &["move", a1s, "b"]),
        (Some(c1s), &["move", c1s, "b"]),
        (Some(b1s), &["move", a1s, "b"]),
    ];
    for &(caller, args) in denied_ops {
        assert!(!v03_a1_call(&sb, caller, args).status.success(), "caller={caller:?} args={args:?}");
    }
    sb.aca(&["group", "router", "a", a1s]);
    let router_denied: &[&[&str]] = &[
        &["group", "visibility", "a", "private"],
        &["group", "visibility", "b", "share"],
        &["move", a1s, "b"],
    ];
    for &args in router_denied {
        assert!(!v03_a1_call(&sb, Some(a1s), args).status.success(), "router args={args:?}");
    }
    sb.aca(&["group", "router", "a", ""]);
    for (group, want) in [("a", "share"), ("b", "private"), ("c", "private")] {
        assert_eq!(v03_a1_ok(&sb, None, &["group", "visibility", group]), want);
    }
    assert_eq!(
        (sb.json(&["show", a1s, "--json"])["group"].as_str(), sb.json(&["show", c1s, "--json"])["group"].as_str()),
        (Some("a"), Some("c")),
    );

    // Owner moves a1 into B, then b2 out to A, then returns B to share: visibility follows each change.
    sb.aca(&["move", a1s, "b"]);
    assert_eq!(sb.json(&["show", a1s, "--json"])["group"], "b");
    check_view(Some(a1s), &[a1s, b1s, b2s], &["a", "b"], &[c1s]);
    check_view(Some(c1s), &[c1s], &["a", "c"], &[a1s, b1s, b2s]);

    sb.aca(&["move", b2s, "a"]);
    assert_eq!(sb.json(&["show", b2s, "--json"])["group"], "a");
    check_view(Some(b2s), &[b2s], &["a"], &[a1s, b1s, c1s]);
    check_view(Some(c1s), &[b2s, c1s], &["a", "c"], &[a1s, b1s]);
    check_view(Some(b1s), &[a1s, b1s, b2s], &["a", "b"], &[c1s]);

    v03_a1_ok(&sb, None, &["group", "visibility", "b", "share"]);
    assert_eq!(v03_a1_ok(&sb, None, &["group", "visibility", "b"]), "share");
    check_view(Some(b2s), &[a1s, b1s, b2s], &["a", "b"], &[c1s]);
    check_view(Some(c1s), &[a1s, b1s, b2s, c1s], &["a", "b", "c"], &[]);
}

#[test]
fn v03_a1_private_hidden() {
    let sb = Sandbox::new("a1-hidden").expect("tmux required");
    let dir = sb.proj();
    let secret_dir_path = sb.home.join("secret-dir");
    std::fs::create_dir_all(&secret_dir_path).unwrap();
    let secret_dir = secret_dir_path.canonicalize().unwrap().to_string_lossy().into_owned();

    sb.aca(&["group", "create", "pub"]);
    sb.aca(&["group", "create", "secret", &secret_dir]);
    // Running fake sessions cover active UI (`ui -l`, `ui --snapshot`), `ref`, and duplicate-title resolution;
    // `priv_held` stays `--hold` to verify rejected outsider ops neither start, deliver to, nor delete it.
    let outsider = sb.aca(&["new", "fake", &dir, "-g", "pub", "-t", "shared-observer"]);
    let shared_twin = sb.aca(&["new", "fake", &dir, "-g", "pub", "-t", "TwinAlpha"]);
    let priv_twin = sb.aca(&["new", "fake", &dir, "-g", "secret", "-t", "TwinAlpha"]);
    let priv_peer = sb.aca(&["new", "fake", &dir, "-g", "secret", "-t", "SecretPeer"]);
    let priv_held = sb.aca(&["new", "fake", &dir, "-g", "secret", "-t", "TwinAlphaSecret", "--hold"]);
    let (outsider_s, shared_s, priv_twin_s, priv_peer_s, priv_held_s) =
        (outsider.as_str(), shared_twin.as_str(), priv_twin.as_str(), priv_peer.as_str(), priv_held.as_str());
    let live_ids = [outsider_s, shared_s, priv_twin_s, priv_peer_s];
    let all_ids = [outsider_s, shared_s, priv_twin_s, priv_peer_s, priv_held_s];
    let secret_ids = [priv_twin_s, priv_peer_s, priv_held_s];
    let pub_ids = [outsider_s, shared_s];

    for id in live_ids {
        assert!(sb.wait_screen(&sb.pane(id), "fake agent up").contains("fake agent up"));
    }
    sb.aca(&["group", "router", "secret", priv_peer_s]);
    v03_a1_ok(&sb, None, &["group", "visibility", "secret", "private"]);
    assert_eq!(v03_a1_ok(&sb, None, &["group", "visibility", "secret"]), "private");

    let live_tmux = || -> std::collections::BTreeSet<String> {
        sb.tmux(&["list-sessions", "-F", "#{@aca_id}"])
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    };
    let orig_tmux = live_tmux();
    assert_eq!(orig_tmux, v03_a1_set(&live_ids));

    let unique_prefix = |target: &'static str, id: &str, others: &[&str]| -> String {
        (4..=id.len())
            .map(|n| &id[..n])
            .find(|p| others.iter().all(|o| !o.starts_with(p)))
            .unwrap_or_else(|| panic!("no unique prefix for {target}"))
            .to_string()
    };
    let priv_prefix = unique_prefix("priv_held", priv_held_s, &live_ids);
    let shared_prefix = unique_prefix("shared_twin", shared_s, &[outsider_s, priv_twin_s, priv_peer_s, priv_held_s]);

    // Positive proof: owner and private member `priv_peer` see `secret`, its live & held sessions,
    // `ref`, active UI rows/snapshot, completions, and hit duplicate-title ambiguity on `TwinAlpha`.
    for caller in [None, Some(priv_peer_s)] {
        assert_eq!(v03_a1_id_set(&v03_a1_json(&sb, caller, &["group", "ls", "--json"]), "path"), v03_a1_set(&["pub", "secret"]));
        assert_eq!(v03_a1_id_set(&v03_a1_json(&sb, caller, &["ls", "--json", "--no-screen"]), "id"), v03_a1_set(&all_ids));
        assert_eq!(v03_a1_id_set(&v03_a1_json(&sb, caller, &["ls", "-g", "secret", "--json", "--no-screen"]), "id"), v03_a1_set(&secret_ids));
        assert_eq!(v03_a1_ok(&sb, caller, &["group", "dir", "secret"]), secret_dir);
        assert_eq!(v03_a1_ok(&sb, caller, &["group", "router", "secret"]), priv_peer_s);
        for (query, want_id) in [(priv_held_s, priv_held_s), (priv_prefix.as_str(), priv_held_s), ("TwinAlphaSecret", priv_held_s), (priv_peer_s, priv_peer_s)] {
            assert_eq!(v03_a1_json(&sb, caller, &["show", query, "--json"])["id"], want_id);
        }
        assert!(v03_a1_ok(&sb, caller, &["ref", priv_peer_s]).contains(priv_peer_s));
        assert!(v03_a1_ok(&sb, caller, &["ref", priv_held_s]).contains(priv_held_s));
        assert!(!v03_a1_call(&sb, caller, &["show", "TwinAlpha", "--json"]).status.success(), "caller={caller:?} must see TwinAlpha ambiguity");
        assert_eq!(v03_a1_id_set(&v03_a1_json(&sb, caller, &["ui", "-l", "--json"])["rows"], "id"), v03_a1_set(&live_ids));
        // Keyword search in `ui -l` also includes stopped/held sessions (e.g., `priv_held_s` = `TwinAlphaSecret`).
        assert_eq!(
            v03_a1_id_set(&v03_a1_json(&sb, caller, &["ui", "-l", "--json", "TwinAlpha"])["rows"], "id"),
            v03_a1_set(&[shared_s, priv_twin_s, priv_held_s]),
        );
        assert_eq!(v03_a1_id_set(&v03_a1_json(&sb, caller, &["ui", "-l", "--json", "TwinAlphaSecret"])["rows"], "id"), v03_a1_set(&[priv_held_s]));
        assert_eq!(v03_a1_id_set(&v03_a1_json(&sb, caller, &["ui", "-l", "--json", "SecretPeer"])["rows"], "id"), v03_a1_set(&[priv_peer_s]));
        let tui = v03_a1_ok(&sb, caller, &["ui", "--snapshot", "150x34"]);
        assert!(tui.contains("SecretPeer") && tui.contains("TwinAlpha"), "{tui}");
        assert_eq!(v03_a1_complete_values(&v03_a1_ok(&sb, caller, &["__complete", "--", "show", ""]), "session"), v03_a1_set(&all_ids));
        assert_eq!(v03_a1_complete_values(&v03_a1_ok(&sb, caller, &["__complete", "--", "ls", "-g", ""]), "group"), v03_a1_set(&["pub", "secret"]));
        assert_eq!(v03_a1_complete_values(&v03_a1_ok(&sb, caller, &["__complete", "--", "group", "dir", ""]), "group"), v03_a1_set(&["pub", "secret"]));
    }

    let assert_no_leak = |label: &str, text: &str| {
        for needle in ["secret", "secret-dir", "TwinAlphaSecret", "SecretPeer", priv_twin_s, priv_peer_s, priv_held_s] {
            assert!(!text.contains(needle), "{label} leaked {needle:?}:\n{text}");
        }
    };

    type OutsiderSnapshot = (Vec<(&'static str, Value)>, Vec<(&'static str, String)>, Vec<(&'static str, V03A1Probe)>);
    type NamedArgs<'a> = (&'static str, &'a [&'a str]);
    type UiCase<'a> = (&'static str, &'a [&'a str], &'a [&'a str]);
    type StaticTextCase<'a> = (&'static str, &'a [&'a str], &'static str, Option<&'a [&'a str]>);
    type EmptyOrErrCase<'a> = (&'static str, &'a [&'a str], Option<&'static str>);

    let capture_outsider = || -> OutsiderSnapshot {
        let who = Some(outsider_s);
        let mut jsons = Vec::new();
        let mut texts = Vec::new();
        let mut probes = Vec::new();

        let group_ls_json = v03_a1_json(&sb, who, &["group", "ls", "--json"]);
        assert_eq!(v03_a1_id_set(&group_ls_json, "path"), v03_a1_set(&["pub"]));
        jsons.push(("group ls --json", v03_a1_strip_dynamic(&group_ls_json)));

        let ls_json = v03_a1_json(&sb, who, &["ls", "--json", "--no-screen"]);
        assert_eq!(v03_a1_id_set(&ls_json, "id"), v03_a1_set(&pub_ids));
        jsons.push(("ls --json", v03_a1_strip_dynamic(&ls_json)));

        let show_cases: &[NamedArgs<'_>] = &[
            ("show TwinAlpha", &["show", "TwinAlpha", "--json"]),
            ("show shared prefix", &["show", shared_prefix.as_str(), "--json"]),
        ];
        for &(label, args) in show_cases {
            let row = v03_a1_json(&sb, who, args);
            assert_eq!(row["id"], shared_s);
            jsons.push((label, v03_a1_strip_dynamic(&row)));
        }

        let ui_cases: &[UiCase<'_>] = &[
            ("ui -l --json", &["ui", "-l", "--json"], &pub_ids),
            ("ui -l --json TwinAlpha", &["ui", "-l", "--json", "TwinAlpha"], &[shared_s]),
        ];
        for &(label, args, want) in ui_cases {
            let page = v03_a1_json(&sb, who, args);
            assert_eq!(v03_a1_id_set(&page["rows"], "id"), v03_a1_set(want));
            jsons.push((label, v03_a1_strip_dynamic(&page)));
        }

        // Exact static text surfaces: group ls, ref, and shell completions.
        let static_text_cases: &[StaticTextCase<'_>] = &[
            ("group ls", &["group", "ls"], "", None),
            ("ref TwinAlpha", &["ref", "TwinAlpha"], "", None),
            ("__complete show", &["__complete", "--", "show", ""], "session", Some(&pub_ids)),
            ("__complete ls -g", &["__complete", "--", "ls", "-g", ""], "group", Some(&["pub"])),
            ("__complete group dir", &["__complete", "--", "group", "dir", ""], "group", Some(&["pub"])),
        ];
        for &(label, args, kind, want_vals) in static_text_cases {
            let out = v03_a1_ok(&sb, who, args);
            assert_no_leak(label, &out);
            if label == "ref TwinAlpha" {
                assert!(out.contains(shared_s), "{out}");
            }
            if let Some(vals) = want_vals {
                assert_eq!(v03_a1_complete_values(&out, kind), v03_a1_set(vals), "{label}");
            }
            texts.push((label, out));
        }

        // Rendered text surfaces may include ticking age counters; assert no leak, visible items, and stable line counts.
        let rendered_cases: &[NamedArgs<'_>] = &[
            ("ls text", &["ls", "--no-screen"]),
            ("ui -l text", &["ui", "-l"]),
            ("ui --snapshot", &["ui", "--snapshot", "150x34"]),
        ];
        for &(label, args) in rendered_cases {
            let out = v03_a1_ok(&sb, who, args);
            assert_no_leak(label, &out);
            if label == "ui --snapshot" {
                assert!(out.contains("shared-observer") && out.contains("TwinAlpha"), "{out}");
            }
            texts.push((label, out.lines().count().to_string()));
        }

        // Empty-or-error queries (must return empty if exit 0 and match missing-resource behavior identically).
        let empty_or_err_cases: &[EmptyOrErrCase<'_>] = &[
            ("ui -l SecretPeer", &["ui", "-l", "--json", "SecretPeer"], Some("rows")),
            ("ui -l TwinAlphaSecret", &["ui", "-l", "--json", "TwinAlphaSecret"], Some("rows")),
            ("ls -g secret json", &["ls", "-g", "secret", "--json", "--no-screen"], Some("")),
            ("ls -g secret text", &["ls", "-g", "secret", "--no-screen"], None),
        ];
        for &(label, args, rows_field) in empty_or_err_cases {
            let mut res = v03_a1_probe(&sb, who, args);
            assert_no_leak(label, &res.1);
            if res.0 == Some(0) && let Some(field) = rows_field {
                let parsed: Value = serde_json::from_str(&res.1).unwrap();
                let list = if field.is_empty() { &parsed } else { &parsed[field] };
                assert!(v03_a1_id_set(list, "id").is_empty(), "{label}: {parsed}");
                res.1 = v03_a1_strip_dynamic(&parsed).to_string();
            }
            probes.push((label, res));
        }

        // Direct ID/prefix/title lookups, ref, and mutating/messaging/lifecycle commands must all fail identically.
        let denied: &[NamedArgs<'_>] = &[
            ("show held id", &["show", priv_held_s]),
            ("show held id json", &["show", priv_held_s, "--json"]),
            ("show peer id json", &["show", priv_peer_s, "--json"]),
            ("show held prefix json", &["show", priv_prefix.as_str(), "--json"]),
            ("show held title json", &["show", "TwinAlphaSecret", "--json"]),
            ("ref held id", &["ref", priv_held_s]),
            ("ref peer id", &["ref", priv_peer_s]),
            ("group dir", &["group", "dir", "secret"]),
            ("group router", &["group", "router", "secret"]),
            ("rm held", &["rm", priv_held_s]),
            ("rm multi", &["rm", priv_held_s, priv_twin_s]),
            ("msg held", &["msg", priv_held_s, "probe-secret"]),
            ("msg live", &["msg", priv_twin_s, "probe-secret"]),
            ("start held", &["start", priv_held_s]),
            ("stop peer", &["stop", priv_peer_s]),
            ("stop held", &["stop", priv_held_s]),
            ("rename held", &["rename", priv_held_s, "hijacked"]),
            ("move held", &["move", priv_held_s, "pub"]),
            ("group rm", &["group", "rm", "secret"]),
            ("group rename", &["group", "rename", "secret", "leaked"]),
            ("group dir set", &["group", "dir", "secret", dir.as_str()]),
            ("group visibility read", &["group", "visibility", "secret"]),
            ("group visibility set", &["group", "visibility", "secret", "share"]),
        ];
        for &(label, args) in denied {
            let res = v03_a1_probe(&sb, who, args);
            assert_ne!(res.0, Some(0), "outsider probe {label:?} unexpectedly succeeded: {res:?}");
            probes.push((label, res));
        }

        (jsons, texts, probes)
    };

    // Capture outsider view while `secret` exists, then verify no deletion, no delivery, and no start/stop occurred.
    let with_private = capture_outsider();
    assert_eq!(live_tmux(), orig_tmux, "rejected outsider ops must not start or kill any tmux session");
    assert_eq!(v03_a1_id_set(&v03_a1_json(&sb, None, &["ls", "--json", "--no-screen"]), "id"), v03_a1_set(&all_ids));
    assert_eq!(v03_a1_id_set(&v03_a1_json(&sb, None, &["group", "ls", "--json"]), "path"), v03_a1_set(&["pub", "secret"]));
    let held_row = v03_a1_json(&sb, None, &["show", priv_held_s, "--json"]);
    assert_eq!(
        (held_row["title"].as_str(), held_row["group"].as_str(), held_row["state"].as_str()),
        (Some("TwinAlphaSecret"), Some("secret"), Some("stopped")),
    );
    assert!(held_row.get("pane").and_then(Value::as_str).unwrap_or("").is_empty(), "{held_row}");
    assert_eq!(v03_a1_ok(&sb, None, &["group", "visibility", "secret"]), "private");
    assert_eq!(v03_a1_ok(&sb, None, &["group", "dir", "secret"]), secret_dir);
    assert_eq!(v03_a1_ok(&sb, None, &["group", "router", "secret"]), priv_peer_s);
    for id in secret_ids {
        assert_eq!(v03_a1_json(&sb, None, &["inbox", id, "--json"]), serde_json::json!([]));
    }
    assert!(!v03_a1_ok(&sb, None, &["events", "-n", "100"]).contains("probe-secret"));

    // Owner deletes all private sessions and `secret`; outsider observations must match missing-resource results.
    sb.aca(&["rm", priv_twin_s, priv_peer_s, priv_held_s]);
    sb.aca(&["group", "rm", "secret"]);
    assert_eq!(live_tmux(), v03_a1_set(&pub_ids));
    assert_eq!(v03_a1_id_set(&v03_a1_json(&sb, None, &["ls", "--json", "--no-screen"]), "id"), v03_a1_set(&pub_ids));
    assert_eq!(v03_a1_id_set(&v03_a1_json(&sb, None, &["group", "ls", "--json"]), "path"), v03_a1_set(&["pub"]));
    assert!(!v03_a1_call(&sb, None, &["show", priv_held_s, "--json"]).status.success());

    let without_private = capture_outsider();
    v03_a1_eq_table("json", &with_private.0, &without_private.0);
    v03_a1_eq_table("text", &with_private.1, &without_private.1);
    v03_a1_eq_table("probe", &with_private.2, &without_private.2);
}

#[test]
fn v03_x1_target_copy() {
    x1_context::run_target_copy();
}

#[test]
fn v03_x1_failed_write() {
    x1_context::run_failed_write();
}

#[test]
fn v03_x2_basket_order() {
    x2_basket::run_basket_order();
}

#[test]
fn v03_x2_cancel_no_write() {
    x2_basket::run_cancel_no_write();
}

#[test]
fn v03_x2_revocation_clears_and_blocks() {
    x2_basket::run_revocation_clears_and_blocks();
}

/// End-to-end session history lifecycle: stop placeholder, move to History releasing tmux pane,
/// ACL-scoped Chinese & file card search + `--full` search, warm-cache latency check, `aca start`
/// resume clearing `history_at`, TUI `b` refusing `d` removal (deferred to P3) and restoring via `r`,
/// and lossless migration of a real v6 registry + legacy `ui/deleted` file.
#[test]
fn session_history_lifecycle_search_acl_and_legacy_migration() {
    let Some(sb) = Sandbox::new("history-e2e") else { return };
    let proj = sb.proj();
    let canon_proj = std::fs::canonicalize(&proj).unwrap();
    let proj_key: String = canon_proj.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();

    sb.aca(&["group", "create", "pub"]);
    sb.aca(&["group", "create", "secret"]);
    sb.aca(&["group", "visibility", "secret", "private"]);

    let pub_id = sb.aca(&["new", "fake", &proj, "-g", "pub", "-t", "修复登录卡顿"]);
    let reader_id = sb.aca(&["new", "fake", &proj, "-g", "pub", "-t", "公开观察者"]);
    let priv_id = sb.aca(&["new", "fake", &proj, "-g", "secret", "-t", "私有密钥审计"]);

    let write_claude_log = |sid: &str, prompt: &str, reply: &str, file: &str| -> PathBuf {
        let info = sb.json(&["show", sid, "--json"]);
        let pane = info["pane"].as_str().unwrap().to_string();
        let conv = info["run"]["conv"].as_str().filter(|s| !s.is_empty()).unwrap_or(sid).to_string();
        let log = sb.home.join("user-home/.claude/projects").join(&proj_key).join(format!("{conv}.jsonl"));
        let cwd = canon_proj.to_string_lossy();
        let lines = [
            serde_json::json!({"type":"user","sessionId":conv,"cwd":cwd,"message":{"content":prompt},"timestamp":"2026-12-16T01:00:00Z"}),
            serde_json::json!({"type":"assistant","sessionId":conv,"cwd":cwd,"message":{"content":[{"type":"text","text":reply}]},"timestamp":"2026-12-16T01:01:00Z"}),
            serde_json::json!({"type":"user","sessionId":conv,"cwd":cwd,"toolUseResult":{"filePath":file},"message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]},"timestamp":"2026-12-16T01:01:30Z"}),
            serde_json::json!({"type":"user","sessionId":conv,"cwd":cwd,"message":{"content":"补测边界条件"},"timestamp":"2026-12-16T01:02:00Z"}),
            serde_json::json!({"type":"assistant","sessionId":conv,"cwd":cwd,"message":{"content":[{"type":"text","text":"边界回归测试已全部通过"}]},"timestamp":"2026-12-16T01:03:00Z"}),
        ];
        write(&log, &(lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n"));
        let start = serde_json::json!({"hook_event_name":"SessionStart","session_id":conv,"transcript_path":log,"cwd":cwd});
        sb.hook(sid, &pane, &start.to_string());
        let stop = serde_json::json!({"hook_event_name":"Stop","session_id":conv,"transcript_path":log,"cwd":cwd,"last_assistant_message":"边界回归测试已全部通过"});
        sb.hook(sid, &pane, &stop.to_string());
        log
    };

    let pub_log = write_claude_log(&pub_id, "排查登录页偶发卡顿原因", "已定位连接池阻塞并优化", "src/auth/login.rs");
    let _priv_log = write_claude_log(&priv_id, "审计私有密钥轮换脚本", "私有凭据仅存于内部库", "secrets/rotate.sh");

    // 1. `aca stop` keeps a stopped placeholder in `aca ls` and persists `stopped_at > 0`.
    sb.aca(&["stop", &pub_id]);
    let rows = sb.json(&["ls", "--json", "--no-screen"]);
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == pub_id && matches!(r["state"].as_str(), Some("stopped" | "exited"))),
        "{rows}"
    );
    let run_after_stop: Value = serde_json::from_str(&std::fs::read_to_string(sb.home.join(format!("state/run/{pub_id}.json"))).unwrap()).unwrap();
    assert!(run_after_stop["stopped_at"].as_u64().unwrap_or(0) > 0, "{run_after_stop}");

    // 2. `aca history add` releases tmux pane/session, hides from `aca ls`, and writes cards.
    sb.aca(&["history", "add", &pub_id, &priv_id]);
    let main_rows = sb.json(&["ls", "--json", "--no-screen"]);
    let main_ids: Vec<&str> = main_rows.as_array().unwrap().iter().filter_map(|r| r["id"].as_str()).collect();
    assert!(!main_ids.contains(&pub_id.as_str()) && !main_ids.contains(&priv_id.as_str()), "{main_rows}");
    let tmux_panes = sb.tmux(&["list-panes", "-a", "-F", "#{@aca_id}"]);
    assert!(!tmux_panes.lines().any(|id| id == pub_id || id == priv_id), "history sessions must release tmux panes: {tmux_panes}");
    let card_path = sb.home.join(format!("state/history/{pub_id}.json"));
    assert!(card_path.is_file(), "card file should exist at {}", card_path.display());

    // 3. Search hits 2-char Chinese, touched file path, and `--full` transcript turn 2 without JSON noise.
    let zh_hits = sb.json(&["history", "search", "登录", "--json"]);
    assert_eq!(zh_hits.as_array().unwrap().len(), 1, "{zh_hits}");
    assert_eq!(zh_hits[0]["id"], pub_id);
    assert_eq!(zh_hits[0]["resumable"], true);
    assert!(zh_hits[0]["files"].as_array().unwrap().iter().any(|f| f == "src/auth/login.rs"), "{zh_hits}");

    let file_hits = sb.json(&["history", "search", "src/auth/login.rs", "--json"]);
    assert_eq!(file_hits[0]["id"], pub_id, "{file_hits}");

    let card_miss = sb.json(&["history", "search", "连接池阻塞", "--json"]);
    assert_eq!(card_miss, serde_json::json!([]), "{card_miss}");
    let full_hits = sb.json(&["history", "search", "连接池阻塞", "--full", "--json"]);
    assert_eq!(full_hits.as_array().unwrap().len(), 1, "{full_hits}");
    assert_eq!(full_hits[0]["id"], pub_id, "{full_hits}");
    assert_eq!(full_hits[0]["full_turn"], 1, "{full_hits}");

    let t0 = std::time::Instant::now();
    let warm = sb.json(&["history", "search", "卡顿", "--json"]);
    let warm_ms = t0.elapsed().as_millis();
    assert_eq!(warm[0]["id"], pub_id, "{warm}");
    eprintln!("history warm CLI search latency: {warm_ms}ms");

    // 4. ACL isolation: a session in `pub` sees `pub_id` in history but never `priv_id`.
    let out_ls = sb.cmd().env("ACA_SESSION_ID", &reader_id).args(["history", "ls", "--json"]).output().unwrap();
    assert!(out_ls.status.success(), "{}", String::from_utf8_lossy(&out_ls.stderr));
    let scoped_ls: Value = serde_json::from_slice(&out_ls.stdout).unwrap();
    let scoped_ids: Vec<&str> = scoped_ls.as_array().unwrap().iter().filter_map(|r| r["id"].as_str()).collect();
    assert_eq!(scoped_ids, vec![pub_id.as_str()], "{scoped_ls}");

    let out_priv = sb.cmd().env("ACA_SESSION_ID", &reader_id).args(["history", "search", "私有", "--full", "--json"]).output().unwrap();
    assert!(out_priv.status.success(), "{}", String::from_utf8_lossy(&out_priv.stderr));
    let scoped_priv: Value = serde_json::from_slice(&out_priv.stdout).unwrap();
    assert_eq!(scoped_priv, serde_json::json!([]), "{scoped_priv}");

    // 5. `aca start` resumes a History session back to Main and clears `history_at` & `stopped_at`.
    sb.aca(&["start", &pub_id]);
    let resumed_main = sb.json(&["ls", "--json", "--no-screen"]);
    assert!(resumed_main.as_array().unwrap().iter().any(|r| r["id"] == pub_id), "{resumed_main}");
    let after_start_hist = sb.json(&["history", "ls", "--json"]);
    assert!(!after_start_hist.as_array().unwrap().iter().any(|r| r["id"] == pub_id), "{after_start_hist}");

    // 6. Move back to History, verify TUI `b` refuses `d` (deferred to P3) and restores via `r`.
    sb.aca(&["history", "add", &pub_id]);
    assert!(card_path.is_file());
    let ui = Ui::open_sized(&sb, "", 150, 40);
    ui.send(&["b"]);
    assert!(sb.until(|| ui.screen().contains("历史") && ui.screen().contains("修复登录卡顿")), "{}", ui.screen());
    ui.send(&["/", "text:登录", "Enter"]);
    assert!(sb.until(|| ui.screen().contains("修复登录卡顿") && !ui.screen().contains("私有密钥审计")), "{}", ui.screen());
    ui.send(&["d", "y"]);
    assert!(sb.until(|| ui.screen().contains("暂不支持在历史页移除")), "{}", ui.screen());
    assert!(card_path.is_file() && sb.run(&["show", &pub_id]).status.success());
    ui.send(&["r"]);
    assert!(sb.until(|| sb.json(&["ls", "--json", "--no-screen"]).as_array().unwrap().iter().any(|r| r["id"] == pub_id)), "{}", ui.screen());
    assert!(pub_log.is_file(), "restore must preserve native transcript at {}", pub_log.display());

    // 7. Real v6 SQLite database upgrade + legacy `ui/deleted` lossless migration into History.
    let Some(sb_v6) = Sandbox::new("history-v6-migrate") else { return };
    let db_path = sb_v6.home.join("data/aca.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "create table sessions(
          id text primary key,
          title text not null,
          title_locked integer not null default 0,
          group_path text not null default '',
          sort_order integer not null default 0,
          tool text not null,
          account text not null default '',
          dir text not null,
          args text not null default '[]',
          conv text not null default '',
          parent text not null default '',
          created_at integer not null,
          archived_at integer not null default 0,
          fork_of text not null default ''
        );
        create table groups(
          path text primary key,
          sort_order integer not null default 0,
          default_path text not null default '',
          router text not null default '',
          rex_session text not null default ''
        );
        create table notes(
          id text primary key,
          group_path text not null,
          body text not null,
          author text not null default '',
          created_at integer not null,
          updated_at integer not null,
          pinned integer not null default 0,
          gone_at integer not null default 0,
          gone_with text not null default ''
        );
        create table tasks(
          n integer primary key autoincrement,
          group_path text not null,
          title text not null,
          criteria text not null default '',
          note text not null default '',
          session text not null default '',
          author text not null default '',
          given_by text not null default '',
          given_at integer not null default 0,
          say text not null default '',
          result text not null default '',
          created_at integer not null,
          done_at integer not null default 0,
          watch integer not null default 0
        );
        insert into sessions(id, title, tool, dir, created_at, archived_at)
        values('legacy01', '旧版回收站会话', 'fake', '/tmp', 1700000000, 1700001234);
        pragma user_version = 6;",
    )
    .unwrap();
    drop(conn);
    let deleted_file = sb_v6.home.join("state/ui/deleted");
    write(
        &deleted_file,
        "{\"id\":\"d1\",\"at\":1700001234,\"profile\":\"default\",\"sessions\":[{\"id\":\"legacy01\",\"title\":\"旧版回收站会话\"}]}\n",
    );
    // Opening owner TUI upgrades v6 -> v7 and runs one-time legacy deleted -> History migration.
    let ui_v6 = Ui::open_sized(&sb_v6, "", 150, 40);
    assert!(sb_v6.until(|| sb_v6.home.join("state/ui/deleted.migrated").is_file()), "{}", ui_v6.screen());
    let migrated_hist = sb_v6.json(&["history", "ls", "--json"]);
    assert_eq!(migrated_hist.as_array().unwrap().len(), 1, "{migrated_hist}");
    assert_eq!(migrated_hist[0]["id"], "legacy01");
    assert_eq!(migrated_hist[0]["history_at"], 1700001234);
}

#[test]
fn pending_agy_mail_follows_only_its_own_conversation() {
    let Some(sb) = Sandbox::new("late-agy") else { return };
    sb.screen_tools();
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    write(&cfg, &format!("{base}\n[tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("scr.sh").display()));
    let router = sb.aca(&["new", "codex", &sb.proj(), "-g", "p", "--hold"]);
    let worker = sb.aca(&["new", "mockagy", &sb.proj(), "-g", "p"]);
    let pane = sb.pane(&worker);
    sb.aca(&["group", "dir", "p", &sb.proj()]);
    sb.aca(&["group", "router", "p", &router]);
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    let set = |id: &str, conv: &str| assert_eq!(db.execute("update sessions set conv=?1 where id=?2", [conv, id]).unwrap(), 1);
    set(&router, "src");
    set(&worker, "threadA");
    let n = sb.aca(&["task", "add", "-g", "p", "-t", "synthetic"]);
    sb.set_screen(&worker, &pane, "draft\n> UNSENTDRAFT\n? for shortcuts");
    let p = sb.as_session(&router, &["task", "ref", "publish", &n, "1", &worker, &router, "--json"], "synthetic");
    assert!(p.status.success(), "{p:?}");
    assert_eq!(sb.json(&["inbox", &worker, "--json"])[0]["stage"], "pending");
    set(&worker, "threadB");
    sb.set_screen(&worker, &pane, "newthread\n> \n? for shortcuts");
    let _ = sb.run(&["inbox", "deliver", &worker]);
    let screen = sb.tmux(&["capture-pane", "-p", "-t", &pane]);
    let stage = sb.json(&["inbox", &worker, "--json"])[0]["stage"].clone();
    assert!(!screen.contains(&format!("{n}@1")) && stage == "pending");
    sb.aca(&["stop", &worker]);
    sb.aca(&["start", &worker]);
    let pane = sb.pane(&worker);
    sb.set_screen(&worker, &pane, "restarted\n> \n? for shortcuts");
    sb.aca(&["inbox", "deliver", &worker]);
    let stages = || {
        sb.json(&["inbox", &worker, "--json"])
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["stage"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(stages(), ["pending"]);
    assert!(!sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains(&format!("{n}@1")));

    // Same session, different versioned work. Only the matching hint may be pasted.
    let publish = || {
        let number = sb.aca(&["task", "add", "-g", "p", "-t", "another"]);
        let out = sb.as_session(&router, &["task", "ref", "publish", &number, "1", &worker, &router], "synthetic");
        assert!(out.status.success(), "{out:?}");
        number
    };
    sb.set_screen(&worker, &pane, "draftB\n> UNSENTDRAFT\n? for shortcuts");
    let other = publish();
    assert_eq!(stages(), ["pending", "pending"]);
    sb.set_screen(&worker, &pane, "clearB\n> \n? for shortcuts");
    sb.aca(&["inbox", "deliver", &worker]);
    let shown = sb.wait_screen(&pane, &format!("{other}@1"));
    assert!(shown.contains(&format!("{other}@1")) && !shown.contains(&format!("{n}@1")), "{shown}");
    assert_eq!(stages(), ["pending", "unconfirmed"]);
    set(&worker, "");
    sb.set_screen(&worker, &pane, "unknownThread\n> \n? for shortcuts");
    let unbound = publish();
    assert_eq!(stages(), ["pending", "unconfirmed", "pending"]);
    set(&worker, "threadA");
    sb.set_screen(&worker, &pane, "clearA\n> \n? for shortcuts");
    // Flip the thread while the reservation waits on a SQLite writer. It
    // passed eligibility in A but must not paste into the newly committed B.
    let state = sb.home.join(format!("state/inbox/{worker}.state"));
    let before = std::fs::read(&state).unwrap();
    db.execute_batch("begin immediate").unwrap();
    set(&worker, "threadB");
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| sb.run(&["inbox", "deliver", &worker]));
        let staged = sb.until(|| std::fs::read(&state).unwrap() != before);
        db.execute_batch("commit").unwrap();
        assert!(sender.join().unwrap().status.success());
        assert!(staged);
    });
    assert_eq!(stages(), ["pending", "unconfirmed", "pending"]);
    assert!(!sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains("@1"));
    set(&worker, "threadA");
    sb.aca(&["inbox", "deliver", &worker]);
    let shown = sb.wait_screen(&pane, &format!("{n}@1"));
    assert!(shown.contains(&format!("{n}@1")) && !shown.contains(&format!("{unbound}@1")));
    assert_eq!(stages(), ["unconfirmed", "unconfirmed", "pending"]);
    sb.set_screen(&worker, &pane, "retryA\n> \n? for shortcuts");
    sb.aca(&["inbox", "deliver", &worker]);
    assert!(!sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains("@1"));
    assert_eq!(stages(), ["unconfirmed", "unconfirmed", "pending"]);
}

#[test]
fn a_ledger_caught_mid_write_is_never_read_as_empty() {
    let Some(sb) = Sandbox::new("mid-write") else { return };
    let id = sb.aca(&["new", "shell", &sb.proj(), "--hold"]);
    let take = || sb.as_session(&id, &["inbox", "take"], "{}");
    sb.aca(&["msg", &id, "first"]);
    assert_eq!(take().status.code(), Some(2));
    sb.aca(&["msg", &id, "second"]);
    let path = sb.home.join(format!("state/inbox/{id}.state"));
    let before = std::fs::read(&path).unwrap();
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    db.execute_batch("begin immediate").unwrap();
    let during = std::thread::scope(|scope| {
        let t = scope.spawn(take);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while before == std::fs::read(&path).unwrap() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let changed = before != std::fs::read(&path).unwrap();
        let during = sb.run(&["inbox", &id, "--json"]);
        db.execute_batch("rollback").unwrap();
        assert_eq!(t.join().unwrap().status.code(), Some(2));
        assert!(changed, "did not observe split write");
        during
    });
    assert!(sb.run(&["inbox", &id, "--json"]).status.success());
    assert_eq!(take().status.code(), Some(0));
    assert!(during.status.success(), "during={during:?}; after=ok");
    let snapshot: Value = serde_json::from_slice(&during.stdout).unwrap();
    assert_eq!(snapshot[0]["stage"], "got");
    assert_eq!(snapshot[1]["stage"], "pending");
    assert_eq!(sb.json(&["inbox", &id, "--json"])[1]["stage"], "got");
}

#[test]
fn a_failed_ledger_save_keeps_the_committed_receipts() {
    let Some(sb) = Sandbox::new("failed-save") else { return };
    let id = sb.aca(&["new", "shell", &sb.proj(), "--hold"]);
    let take = || sb.as_session(&id, &["inbox", "take"], "{}");
    sb.aca(&["msg", &id, "first"]);
    assert_eq!(take().status.code(), Some(2));
    sb.aca(&["msg", &id, "second"]);
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    db.execute_batch("create trigger deny_head before update on inbox_heads begin select raise(abort,'fixture write failure'); end;")
        .unwrap();
    let failed = take();
    assert_eq!(failed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&failed.stderr).contains("fixture write failure"), "{failed:?}");
    db.execute_batch("drop trigger deny_head").unwrap();
    let list = sb.run(&["inbox", &id, "--json"]);
    let retry = take();
    assert!(list.status.success() && retry.status.code() == Some(2));
    assert!(String::from_utf8_lossy(&retry.stderr).contains("second"));
    assert_eq!(take().status.code(), Some(0));
}

#[test]
fn ledger_kill_between_prepare_and_commit_recovers_only_the_committed_version() {
    let Some(sb) = Sandbox::new("interrupted-ledger") else { return };
    let id = sb.aca(&["new", "shell", &sb.proj(), "--hold"]);
    let take = || sb.as_session(&id, &["inbox", "take"], "{}");
    sb.aca(&["msg", &id, "first"]);
    assert_eq!(take().status.code(), Some(2));
    sb.aca(&["msg", &id, "second"]);
    let file = sb.home.join(format!("state/inbox/{id}.state"));
    let previous = std::fs::read(&file).unwrap();
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    db.execute_batch("begin immediate").unwrap();
    let mut child = sb
        .cmd()
        .args(["inbox", "take"])
        .env("ACA_SESSION_ID", &id)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .stdin(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let staged = sb.until(|| std::fs::read(&file).unwrap() != previous);
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    db.execute_batch("rollback").unwrap();
    assert!(staged && !output.status.success() && output.stderr.is_empty(), "{output:?}");
    let preparing = std::fs::read(&file).unwrap();
    let inbox = || sb.json(&["inbox", &id, "--json"]);
    assert_eq!(inbox()[1]["stage"], "pending");
    let retry = take();
    assert_eq!(retry.status.code(), Some(2));
    let text = String::from_utf8_lossy(&retry.stderr);
    assert!(text.contains("second") && !text.contains("first"));
    // Simulate a crash on the other side of COMMIT, before mirror refresh.
    std::fs::write(&file, &preparing).unwrap();
    assert_eq!(inbox()[1]["stage"], "got");
    assert_eq!(take().status.code(), Some(0));
    sb.aca(&["msg", &id, "third"]);
    assert_eq!(take().status.code(), Some(2));
    // An unrelated or rolled-back transition cannot authorize recovery.
    std::fs::write(&file, preparing).unwrap();
    assert_eq!(take().status.code(), Some(1));
}

#[test]
fn codex_queue_picks_the_daemon_mode_and_holds_during_transitions() {
    use std::os::unix::net::UnixListener;

    let Some(sb) = Sandbox::new("cx-daemon") else { return };
    sb.screen_tools();
    let codex_home = sb.home.join("codex-home");
    let ctrl = codex_home.join("app-server-control");
    let daemon_dir = codex_home.join("app-server-daemon");
    let sock = ctrl.join("app-server-control.sock");
    let id = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&id);
    let hook = |payload: &str| sb.hook_as("codex", &id, &pane, payload);
    hook(r#"{"hook_event_name":"SessionStart","session_id":"th-daemon","source":"startup"}"#);

    // 1. No daemon socket -> standalone mode (`-c notify=[]`), queued once, diag recorded.
    sb.aca(&["msg", &id, "MSG-STANDALONE"]);
    let inbox = sb.json(&["inbox", &id, "--json"]);
    let m0 = inbox[0]["id"].as_str().unwrap().to_string();
    assert_eq!(inbox[0]["stage"], "queued");
    let q0 = sb.queued();
    let args0: Vec<&str> = q0.lines().collect();
    assert_eq!(args0[..6], ["-c", "notify=[]", "queue", "--thread", "th-daemon", "--message"]);
    let d0 = sb.json(&["inbox", &id, "--diag", "--id", &m0, "--json"]);
    let ev0 = d0[0]["events"].as_array().unwrap();
    assert_eq!(ev0.len(), 2, "{d0}");
    assert_eq!((ev0[0]["phase"].as_str(), ev0[0]["mode"].as_str()), (Some("reserved"), Some("standalone")));
    assert_eq!(
        (ev0[1]["phase"].as_str(), ev0[1]["mode"].as_str(), ev0[1]["effect"].as_str(), ev0[1]["exit_code"].as_i64()),
        (Some("queued"), Some("standalone"), Some("queued"), Some(0))
    );

    // 2. Live control socket (symlinked to a short /tmp path, staying under SUN_LEN regardless of TMPDIR depth)
    // -> shared_daemon mode (NO `-c notify=[]`), single spawn, queued once.
    struct CleanSock(PathBuf);
    impl Drop for CleanSock {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    std::fs::create_dir_all(&ctrl).unwrap();
    std::fs::create_dir_all(&daemon_dir).unwrap();
    let short_target = PathBuf::from(format!("/tmp/acx-e2e-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&short_target);
    let _sock_guard = CleanSock(short_target.clone());
    let listener = UnixListener::bind(&short_target).unwrap();
    std::os::unix::fs::symlink(&short_target, &sock).unwrap();
    let before_count = sb.queued().matches("----\n").count();
    sb.aca(&["msg", &id, "MSG-SHARED-DAEMON"]);
    let inbox = sb.json(&["inbox", &id, "--json"]);
    let m1 = inbox[1]["id"].as_str().unwrap().to_string();
    assert_eq!(inbox[1]["stage"], "queued");
    let q1 = sb.queued();
    assert_eq!(q1.matches("----\n").count(), before_count + 1);
    let last_block = q1.split_terminator("----\n").last().unwrap();
    let args1: Vec<&str> = last_block.lines().collect();
    assert_eq!(args1[..4], ["queue", "--thread", "th-daemon", "--message"]);
    assert!(!args1.contains(&"-c"), "{args1:?}");
    let d1 = sb.json(&["inbox", &id, "--diag", "--id", &m1, "--json"]);
    assert_eq!(d1[0]["latest"]["mode"], "shared_daemon");
    assert_eq!(d1[0]["latest"]["phase"], "queued");
    assert_eq!(d1[0]["latest"]["exit_code"], 0);

    // 3. Daemon transition lock held -> held BEFORE reservation, zero spawns, message stays pending.
    let lock_file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(daemon_dir.join("daemon.lock")).unwrap();
    lock_file.lock().unwrap();
    let spawns_before_lock = sb.queued().matches("----\n").count();
    let held_out = sb.aca(&["msg", &id, "MSG-DURING-TRANSITION"]);
    assert!(held_out.contains("暂存"), "{held_out}");
    let inbox = sb.json(&["inbox", &id, "--json"]);
    let m2 = inbox[2]["id"].as_str().unwrap().to_string();
    assert_eq!(inbox[2]["stage"], "pending");
    assert_eq!(sb.queued().matches("----\n").count(), spawns_before_lock);
    let d2 = sb.json(&["inbox", &id, "--diag", "--id", &m2, "--json"]);
    assert_eq!(d2[0]["latest"]["phase"], "held");
    assert_eq!(d2[0]["latest"]["effect"], "none");
    assert_eq!(d2[0]["latest"]["error_class"], "daemon_transition");

    // Once transition finishes, deliver picks shared_daemon cleanly without losing the message.
    lock_file.unlock().unwrap();
    sb.aca(&["inbox", "deliver", &id]);
    assert_eq!(sb.json(&["inbox", &id, "--json"])[2]["stage"], "queued");
    assert_eq!(sb.queued().matches("----\n").count(), spawns_before_lock + 1);
    let d2_after = sb.json(&["inbox", &id, "--diag", "--id", &m2, "--json"]);
    assert_eq!(d2_after[0]["latest"]["mode"], "shared_daemon");
    assert_eq!(d2_after[0]["latest"]["phase"], "queued");

    // 4. Stale socket after listener closes -> standalone mode works cleanly.
    drop(listener);
    assert!(sock.exists());
    let spawns_before_stale = sb.queued().matches("----\n").count();
    sb.aca(&["msg", &id, "MSG-STALE-SOCK"]);
    assert_eq!(sb.json(&["inbox", &id, "--json"])[3]["stage"], "queued");
    assert_eq!(sb.queued().matches("----\n").count(), spawns_before_stale + 1);
    let m3 = sb.json(&["inbox", &id, "--json"])[3]["id"].as_str().unwrap().to_string();
    assert_eq!(sb.json(&["inbox", &id, "--diag", "--id", &m3, "--json"])[0]["latest"]["mode"], "standalone");

    // 5. Simulated mid-flight daemon conflict (race after preflight): single attempt only, NO retry with other mode,
    // NO paste fallback, sanitized diagnostics must NOT leak body or raw stderr secrets.
    let scr = sb.home.join("scr.sh");
    write(
        &scr,
        &format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do [ \"$a\" = queue ] && {{ printf '%s\\n' \"$@\" '----' >> '{home}/queued.txt'; \
             echo 'Error: cannot queue through an embedded app server while a local app-server daemon is running; raw_secret=TOPSECRET99' >&2; \
             exit 1; }}; done\n\
             exec sleep 600\n",
            home = sb.home.display()
        ),
    );
    let spawns_before_conflict = sb.queued().matches("----\n").count();
    sb.aca(&["msg", &id, "SENSITIVE-BODY-NEVER-IN-DIAG"]);
    let inbox = sb.json(&["inbox", &id, "--json"]);
    let m4 = inbox[4]["id"].as_str().unwrap().to_string();
    assert_eq!(inbox[4]["stage"], "unconfirmed");
    assert_eq!(sb.queued().matches("----\n").count(), spawns_before_conflict + 1);
    // Repeated deliver must never retry an unconfirmed batch.
    sb.aca(&["inbox", "deliver", &id]);
    assert_eq!(sb.queued().matches("----\n").count(), spawns_before_conflict + 1);
    let diag_raw = sb.aca(&["inbox", &id, "--diag", "--id", &m4, "--json"]);
    assert!(!diag_raw.contains("SENSITIVE-BODY-NEVER-IN-DIAG"), "{diag_raw}");
    assert!(!diag_raw.contains("TOPSECRET99"), "{diag_raw}");
    let d4: Value = serde_json::from_str(&diag_raw).unwrap();
    assert_eq!(d4[0]["stage"], "unconfirmed");
    assert_eq!(d4[0]["latest"]["phase"], "rejected");
    assert_eq!(d4[0]["latest"]["error_class"], "daemon_conflict");
    assert_eq!(d4[0]["latest"]["exit_code"], 1);
    assert_eq!(d4[0]["latest"]["effect"], "unknown");
    assert!(!sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains("SENSITIVE-BODY-NEVER-IN-DIAG"));

    // 6. Matching batch receipt on correct thread transitions queued -> got and records receipt event;
    // wrong thread or tampered payload never confirms queued items.
    let wire0 = q0.split_once("--message\n").unwrap().1.strip_suffix("\n----\n").unwrap();
    let wire1 = last_block.split_once("--message\n").unwrap().1.trim_end();
    hook(&serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":"th-daemon","prompt":wire0.replace("STANDALONE", "TAMPERED")}).to_string());
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "queued");
    hook(&serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":"th-daemon","prompt":wire0}).to_string());
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "got");
    let d0_after = sb.json(&["inbox", &id, "--diag", "--id", &m0, "--json"]);
    assert_eq!(d0_after[0]["latest"]["phase"], "receipt");
    assert_eq!(d0_after[0]["latest"]["effect"], "received");
    // Wrong thread must not confirm m1.
    hook(&serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":"th-wrong","prompt":wire1}).to_string());
    assert_eq!(sb.json(&["inbox", &id, "--json"])[1]["stage"], "queued");
}

#[test]
fn a_failed_queue_writeback_is_never_retried_and_accepts_a_late_receipt() {
    let Some(sb) = Sandbox::new("cx-wb-fail") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&id);
    let hook = |payload: &str| sb.hook_as("codex", &id, &pane, payload);
    hook(r#"{"hook_event_name":"SessionStart","session_id":"th-wb","source":"startup"}"#);

    // Seed inbox_heads table cleanly with one initial delivered message, then inject a trigger that fails ONLY
    // the post-enqueue writeback (`queued` transition) while allowing `reserve_queue` (`unconfirmed`).
    sb.aca(&["msg", &id, "SEED-MSG"]);
    let seed_wire = sb.queued().split_once("--message\n").unwrap().1.strip_suffix("\n----\n").unwrap().to_string();
    hook(&serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":"th-wb","prompt":seed_wire}).to_string());
    hook(r#"{"hook_event_name":"Stop","session_id":"th-wb","last_assistant_message":"ok"}"#);
    assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "got");

    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    db.execute_batch(
        "create trigger deny_queued_writeback before update on inbox_heads \
         when instr(new.ledger, '\"queued\":[\"') > 0 \
         begin select raise(abort, 'injected post-enqueue writeback failure'); end;",
    )
    .unwrap();

    let spawns_before = sb.queued().matches("----\n").count();
    sb.aca(&["msg", &id, "QUEUED-THEN-WRITEBACK-FAIL"]);
    let inbox = sb.json(&["inbox", &id, "--json"]);
    let mid = inbox[1]["id"].as_str().unwrap().to_string();
    assert_eq!(inbox[1]["stage"], "unconfirmed");
    assert_eq!(sb.queued().matches("----\n").count(), spawns_before + 1);

    // Diagnostics capture reserved -> writeback_failed with exit_code=0 and effect=queued.
    let diag = sb.json(&["inbox", &id, "--diag", "--id", &mid, "--json"]);
    let evs = diag[0]["events"].as_array().unwrap();
    assert_eq!(evs.len(), 2, "{diag}");
    assert_eq!(evs[0]["phase"], "reserved");
    assert_eq!(evs[1]["phase"], "writeback_failed");
    assert_eq!(evs[1]["exit_code"], 0);
    assert_eq!(evs[1]["effect"], "queued");
    assert_eq!(evs[1]["error_class"], "writeback_storage_error");

    // Removing the fault and calling deliver repeatedly MUST produce ZERO second enqueue.
    db.execute_batch("drop trigger deny_queued_writeback").unwrap();
    sb.aca(&["inbox", "deliver", &id]);
    sb.aca(&["inbox", "deliver", &id]);
    assert_eq!(sb.queued().matches("----\n").count(), spawns_before + 1);
    assert_eq!(sb.json(&["inbox", &id, "--json"])[1]["stage"], "unconfirmed");

    // Late exact-batch receipt on matching thread moves stage to got while preserving writeback_failed history.
    let last_block = sb.queued().split_terminator("----\n").last().unwrap().to_string();
    let wire = last_block.split_once("--message\n").unwrap().1.trim_end().to_string();
    hook(&serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":"th-wb","prompt":wire}).to_string());
    assert_eq!(sb.json(&["inbox", &id, "--json"])[1]["stage"], "got");
    let diag_after = sb.json(&["inbox", &id, "--diag", "--id", &mid, "--json"]);
    let evs_after = diag_after[0]["events"].as_array().unwrap();
    assert_eq!(evs_after.len(), 3, "{diag_after}");
    assert_eq!(evs_after[0]["phase"], "reserved");
    assert_eq!(evs_after[1]["phase"], "writeback_failed");
    assert_eq!(evs_after[2]["phase"], "late_receipt");
    assert_eq!(evs_after[2]["effect"], "received");
}

#[test]
fn inbox_queries_by_id_and_diag_are_read_only() {
    let Some(sb) = Sandbox::new("diag-ro") else { return };
    sb.screen_tools();
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    write(
        &cfg,
        &format!(
            "{base}\n[tools.badcx]\nkind = \"codex\"\ncmd = [\"/nonexistent/aca-missing-codex\"]\n[tools.badcx.env]\nCODEX_HOME = \"{home}/badcx-home\"\n",
            home = sb.home.display()
        ),
    );
    // Use `fcx` to create a running pane, then switch tool to `badcx` in DB so session is live with valid thread binding
    // while queue command fails to spawn.
    let id = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&id);
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"th-spawn","source":"startup"}"#);
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    db.execute("update sessions set tool='badcx' where id=?1", [&id]).unwrap();

    sb.aca(&["msg", &id, "SPAWN-FAIL-BODY-SECRET"]);
    let inbox = sb.json(&["inbox", &id, "--json"]);
    let mid = inbox[0]["id"].as_str().unwrap().to_string();
    assert_eq!(inbox[0]["stage"], "unconfirmed");
    let raw = sb.aca(&["inbox", &id, "--diag", "--id", &mid, "--json"]);
    assert!(!raw.contains("SPAWN-FAIL-BODY-SECRET"), "{raw}");
    assert!(!raw.contains("/nonexistent/aca-missing-codex"), "{raw}");
    let d: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(d[0]["latest"]["phase"], "spawn_failed");
    assert_eq!(d[0]["latest"]["error_class"], "command_not_found");
    assert_eq!(d[0]["latest"]["effect"], "none");
    assert!(d[0]["latest"]["exit_code"].is_null());

    // Read-only query invariant: create >22 pending messages on a busy session; querying by --id finds message #1
    // (outside default -n 20) and never changes seen, stage, diag count, or triggers delivery.
    let cx2 = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane2 = sb.pane(&cx2);
    sb.hook_as("codex", &cx2, &pane2, r#"{"hook_event_name":"SessionStart","session_id":"th-ro","source":"startup"}"#);
    sb.hook_as("codex", &cx2, &pane2, r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-ro","prompt":"working"}"#);
    for i in 0..23 {
        sb.aca(&["msg", &cx2, &format!("pending-{i}")]);
    }
    let all_items = sb.json(&["inbox", &cx2, "-n", "50", "--json"]);
    let first_id = all_items[0]["id"].as_str().unwrap().to_string();
    let seen_before = sb.json(&["show", &cx2, "--json"])["run"]["seen"].as_u64().unwrap();
    let spawns_before = sb.queued().matches("----\n").count();
    let diag_before = sb.json(&["inbox", &cx2, "--diag", "--id", &first_id, "--json"]);
    assert_eq!(diag_before.as_array().unwrap().len(), 1);
    assert_eq!(diag_before[0]["message_id"], first_id);
    assert_eq!(diag_before[0]["stage"], "pending");
    let count_before = diag_before[0]["events"].as_array().unwrap().len();

    for _ in 0..3 {
        let again = sb.json(&["inbox", &cx2, "--diag", "--id", &first_id, "--json"]);
        assert_eq!(again[0]["events"].as_array().unwrap().len(), count_before);
        let _ = sb.json(&["inbox", &cx2, "--json"]);
    }
    let seen_after = sb.json(&["show", &cx2, "--json"])["run"]["seen"].as_u64().unwrap();
    assert_eq!(seen_before, seen_after);
    assert_eq!(sb.queued().matches("----\n").count(), spawns_before);

    // Human-readable `--diag` output must honor bilingual localization (`ACA_LANG=zh` vs `ACA_LANG=en`),
    // covering both non-empty event counts and messages with zero recorded attempts.
    let zh_events = sb.aca(&["inbox", &id, "--diag", "--id", &mid]);
    assert!(zh_events.contains("(2 条事件)"), "expected Chinese event count: {zh_events}");
    let en_events_out = sb.cmd().env("ACA_LANG", "en").args(["inbox", &id, "--diag", "--id", &mid]).output().unwrap();
    assert!(en_events_out.status.success());
    let en_events = String::from_utf8_lossy(&en_events_out.stdout);
    assert!(en_events.contains("(2 events)"), "expected English event count: {en_events}");

    sb.aca(&["msg", "--in", "1h", &cx2, "scheduled-zero-attempts"]);
    let sched_items = sb.json(&["inbox", &cx2, "-n", "50", "--json"]);
    let sched_id = sched_items.as_array().unwrap().last().unwrap()["id"].as_str().unwrap().to_string();
    let zh_none = sb.aca(&["inbox", &cx2, "--diag", "--id", &sched_id]);
    assert!(zh_none.contains("(尚无投递记录)"), "expected Chinese no-attempts text: {zh_none}");
    let en_none_out = sb.cmd().env("ACA_LANG", "en").args(["inbox", &cx2, "--diag", "--id", &sched_id]).output().unwrap();
    assert!(en_none_out.status.success());
    let en_none = String::from_utf8_lossy(&en_none_out.stdout);
    assert!(en_none.contains("(no attempts)"), "expected English no-attempts text: {en_none}");
}

#[test]
fn a_full_codex_socket_holds_mail_without_blocking_the_mailbox() {
    let Some(sb) = Sandbox::new("cx-full-backlog") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane = sb.pane(&id);
    sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"th-backlog","source":"startup"}"#);

    let cx_home = sb.home.join("codex-home");
    let ctrl_dir = cx_home.join("app-server-control");
    std::fs::create_dir_all(&ctrl_dir).unwrap();
    let sock_link = ctrl_dir.join("app-server-control.sock");
    let short_sock = PathBuf::from(format!("/tmp/acx-e2e-bk-{}.sock", aca_core::paths::short_id()));
    let _ = std::fs::remove_file(&short_sock);
    struct RmSock(PathBuf);
    impl Drop for RmSock {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _rm = RmSock(short_sock.clone());

    let py = r#"
import errno, os, socket, sys
path = sys.argv[1]
if os.path.exists(path):
    os.unlink(path)
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(path)
srv.listen(1)
clients = []
for _ in range(64):
    c = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    c.setblocking(False)
    try:
        c.connect(path)
        clients.append(c)
    except (BlockingIOError, OSError) as e:
        c.close()
        if isinstance(e, BlockingIOError) or e.errno in (errno.EAGAIN, errno.EWOULDBLOCK, errno.EINPROGRESS, errno.ECONNREFUSED):
            break
        raise
assert clients, "backlog did not accept any client"
sys.stdout.write("READY\n")
sys.stdout.flush()
line = sys.stdin.readline()
if line.strip() == "DRAIN":
    srv.setblocking(False)
    accepted = []
    while True:
        try:
            conn, _ = srv.accept()
            accepted.append(conn)
        except BlockingIOError:
            break
    for c in clients:
        c.close()
    for a in accepted:
        a.close()
    sys.stdout.write("DRAINED\n")
    sys.stdout.flush()
    sys.stdin.readline()
srv.close()
"#;
    use std::io::{BufRead, BufReader, Write};
    struct KillChild(std::process::Child);
    impl Drop for KillChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut helper = KillChild(
        Command::new("python3")
            .args(["-u", "-c", py])
            .arg(&short_sock)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut helper_in = helper.0.stdin.take().unwrap();
    let mut helper_out = BufReader::new(helper.0.stdout.take().unwrap());
    let mut ready = String::new();
    helper_out.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim(), "READY", "helper failed to start");
    std::os::unix::fs::symlink(&short_sock, &sock_link).unwrap();

    #[cfg(not(target_os = "macos"))]
    {
        // 1. Full backlog on Linux: `aca msg` must return bounded (< 1.5s), hold with daemon_probe_timeout, zero reservation, zero spawn.
        let t0 = std::time::Instant::now();
        let out = sb.aca(&["msg", &id, "FULL-BACKLOG-MSG"]);
        assert!(t0.elapsed() < std::time::Duration::from_millis(1500), "msg took {:?}", t0.elapsed());
        assert!(out.contains("暂存"), "{out}");
        assert_eq!(sb.queued().matches("----\n").count(), 0);
        let inbox = sb.json(&["inbox", &id, "--json"]);
        let mid = inbox[0]["id"].as_str().unwrap().to_string();
        assert_eq!(inbox[0]["stage"], "pending");
        let diag = sb.json(&["inbox", &id, "--diag", "--id", &mid, "--json"]);
        assert_eq!(diag[0]["latest"]["phase"], "held");
        assert_eq!(diag[0]["latest"]["effect"], "none");
        assert_eq!(diag[0]["latest"]["error_class"], "daemon_probe_timeout");

        // 2. Prove preflight does NOT acquire/hold the mailbox lock: hold `<id>.lock` exclusively in this process
        // and verify `aca inbox deliver` STILL completes bounded (< 1.5s) and holds on daemon_probe_timeout without deadlocking.
        let lock_path = sb.home.join("state/inbox").join(format!("{id}.lock"));
        let mail_lock = std::fs::OpenOptions::new().create(true).append(true).open(&lock_path).unwrap();
        mail_lock.lock().unwrap();
        let t1 = std::time::Instant::now();
        let _ = sb.aca(&["inbox", "deliver", &id]);
        assert!(t1.elapsed() < std::time::Duration::from_millis(1500), "deliver while lock held took {:?}", t1.elapsed());
        mail_lock.unlock().unwrap();
        assert_eq!(sb.queued().matches("----\n").count(), 0);

        // 3. Drain backlog -> listener recovers and subsequent deliver queues cleanly in shared_daemon mode.
        helper_in.write_all(b"DRAIN\n").unwrap();
        helper_in.flush().unwrap();
        let mut drained = String::new();
        helper_out.read_line(&mut drained).unwrap();
        assert_eq!(drained.trim(), "DRAINED");

        sb.aca(&["inbox", "deliver", &id]);
        assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "queued");
        assert_eq!(sb.queued().matches("----\n").count(), 1);
        let last_block = sb.queued().split_terminator("----\n").last().unwrap().to_string();
        let args: Vec<&str> = last_block.lines().collect();
        assert!(!args.contains(&"-c"), "{args:?}");
        let diag_after = sb.json(&["inbox", &id, "--diag", "--id", &mid, "--json"]);
        assert_eq!(diag_after[0]["latest"]["mode"], "shared_daemon");
        assert_eq!(diag_after[0]["latest"]["phase"], "queued");
    }

    #[cfg(target_os = "macos")]
    {
        // On XNU/macOS, full AF_UNIX listen backlog returns ECONNREFUSED, falling back to standalone mode immediately.
        let t0 = std::time::Instant::now();
        let _ = sb.aca(&["msg", &id, "FULL-BACKLOG-MSG"]);
        assert!(t0.elapsed() < std::time::Duration::from_millis(1500), "msg took {:?}", t0.elapsed());
        assert_eq!(sb.json(&["inbox", &id, "--json"])[0]["stage"], "queued");
        helper_in.write_all(b"DRAIN\n").unwrap();
        helper_in.flush().unwrap();
        let mut drained = String::new();
        helper_out.read_line(&mut drained).unwrap();
        assert_eq!(drained.trim(), "DRAINED");
    }

    drop(helper_in);
    let _ = helper.0.wait();
}

#[test]
fn queue_exit_126_and_127_stay_unknown_while_a_spawn_failure_is_none() {
    let Some(_) = Sandbox::new("cx-exit-probe") else { return };
    use std::os::unix::fs::PermissionsExt;

    let run_case = |label: &str, code: i32, stderr_msg: &str, mode: u32, expect_exec: bool, want_phase: &str, want_effect: &str, want_class: &str| {
        let sb = Sandbox::new(&format!("qexit-{label}")).expect("tmux");
        let pane_bin = sb.home.join("pane_cx.sh");
        write(&pane_bin, "#!/bin/sh\nexec sleep 600\n");
        std::fs::set_permissions(&pane_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let marker = sb.home.join("effect.marker");
        let spawns = sb.home.join("spawns.log");
        let q_bin = sb.home.join("queue_cx.sh");
        write(
            &q_bin,
            &format!(
                "#!/bin/sh\nprintf 'SPAWN\\n' >> '{}'\nprintf 'synthetic-effect-{code}\\n' >> '{}'\necho '{}' >&2\nexit {code}\n",
                spawns.display(),
                marker.display(),
                stderr_msg,
            ),
        );
        std::fs::set_permissions(&q_bin, std::fs::Permissions::from_mode(mode)).unwrap();

        let cx_home = sb.home.join("cx-home");
        std::fs::create_dir_all(&cx_home).unwrap();
        let cfg = sb.home.join("config/config.toml");
        write(
            &cfg,
            &format!(
                "[tools.fcx]\nkind = \"codex\"\ncmd = [\"{}\"]\n[tools.fcx.env]\nCODEX_HOME = \"{}\"\n",
                pane_bin.display(),
                cx_home.display()
            ),
        );
        let id = sb.aca(&["new", "fcx", &sb.proj()]);
        let pane = sb.pane(&id);
        sb.hook_as("codex", &id, &pane, r#"{"hook_event_name":"SessionStart","session_id":"th-qexit","source":"startup"}"#);

        // Switch fcx cmd to the queue test wrapper before delivering.
        write(
            &cfg,
            &format!(
                "[tools.fcx]\nkind = \"codex\"\ncmd = [\"{}\"]\n[tools.fcx.env]\nCODEX_HOME = \"{}\"\n",
                q_bin.display(),
                cx_home.display()
            ),
        );
        sb.aca(&["msg", &id, &format!("QEXIT-BODY-{label}")]);
        // Repeated deliver must never auto-retry unconfirmed messages.
        sb.aca(&["inbox", "deliver", &id]);

        let inbox = sb.json(&["inbox", &id, "--json"]);
        let mid = inbox[0]["id"].as_str().unwrap().to_string();
        assert_eq!(inbox[0]["stage"], "unconfirmed", "{label}: {inbox}");
        let diag = sb.json(&["inbox", &id, "--diag", "--id", &mid, "--json"]);
        let latest = &diag[0]["latest"];
        assert_eq!(latest["phase"], want_phase, "{label}: {diag}");
        assert_eq!(latest["effect"], want_effect, "{label}: {diag}");
        assert_eq!(latest["error_class"], want_class, "{label}: {diag}");
        let spawn_count = std::fs::read_to_string(&spawns).map(|s| s.lines().count()).unwrap_or(0);
        if expect_exec {
            assert!(marker.exists(), "{label}: expected side-effect marker");
            assert_eq!(spawn_count, 1, "{label}: must execute once with zero retry");
            assert_eq!(latest["exit_code"], code, "{label}: {diag}");
        } else {
            assert!(!marker.exists(), "{label}: spawn failure must not produce side effects");
            assert_eq!(spawn_count, 0, "{label}: spawn failure must not execute script");
            assert!(latest["exit_code"].is_null(), "{label}: {diag}");
        }
    };

    run_case("e127", 127, "not found", 0o755, true, "exec_failed", "unknown", "command_not_found");
    run_case("e126", 126, "permission denied", 0o755, true, "exec_failed", "unknown", "permission_denied");
    run_case("e1", 1, "broken pipe", 0o755, true, "exec_failed", "unknown", "daemon_unreachable");
    run_case("noexec", 0, "", 0o644, false, "spawn_failed", "none", "permission_denied");
}

#[test]
fn inbox_diag_shows_the_bell_receipt_and_timeout_fallback() {
    let Some(sb) = Sandbox::new("cc-bell-diag") else { return };
    write(
        &sb.home.join("fake_cc.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nexec /bin/cat > '{home}/cc-typed'\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("config/config.toml"),
        &format!("[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fake_cc.sh").display()),
    );
    let sid = sb.aca(&["new", "claude", &sb.proj(), "-t", "cc-diag"]);
    let pane = sb.pane(&sid);
    assert!(sb.until(|| sb.home.join("cc-typed").exists()));
    std::thread::sleep(std::time::Duration::from_millis(120));
    let start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{sid}","source":"startup"}}"#);
    sb.hook_as("claude", &sid, &pane, &start);
    let watch = sb.as_session(&sid, &["inbox", "watch"], &start);
    assert!(watch.status.success());
    let bell_path = serde_json::from_slice::<Value>(&watch.stdout).unwrap()["hookSpecificOutput"]["watchPaths"][0]
        .as_str()
        .unwrap()
        .to_string();
    assert!(sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap());

    // 1. Normal Bell delivery: rung -> receipt (via FileChanged -> inbox take).
    let sender = sb.aca(&["new", "claude", &sb.proj(), "--hold"]);
    let send1 = sb.as_session(&sender, &["msg", &sid, "BELL-OK-MSG"], "");
    assert!(send1.status.success());
    let m1 = sb.json(&["inbox", &sid, "--json"])[0]["id"].as_str().unwrap().to_string();
    let d1_before = sb.json(&["inbox", &sid, "--diag", "--id", &m1, "--json"]);
    assert_eq!(d1_before[0]["latest"]["channel"], "bell");
    assert_eq!(d1_before[0]["latest"]["phase"], "rung");
    let take = sb.as_session(
        &sid,
        &["inbox", "take"],
        &format!(r#"{{"hook_event_name":"FileChanged","file_path":"{bell_path}","event":"change"}}"#),
    );
    assert_eq!(take.status.code(), Some(2));
    assert_eq!(sb.json(&["inbox", &sid, "--json"])[0]["stage"], "got");
    let d1_after = sb.json(&["inbox", &sid, "--diag", "--id", &m1, "--json"]);
    let phases1: Vec<&str> = d1_after[0]["events"].as_array().unwrap().iter().map(|e| e["phase"].as_str().unwrap()).collect();
    assert_eq!(phases1, ["rung", "receipt"], "{d1_after}");

    // 2. Unanswered Bell (`--check` timeout without FileChanged): records bell/rung -> bell/bell_timeout -> type/reserved -> type/typed.
    let send2 = sb.as_session(&sender, &["msg", &sid, "BELL-FALLBACK-MSG"], "");
    assert!(send2.status.success());
    let m2 = sb.json(&["inbox", &sid, "--json"])[1]["id"].as_str().unwrap().to_string();
    // Trigger `--check` immediately (same path as the 10s background check) without waiting 10s.
    sb.aca(&["inbox", "deliver", &sid, "--check", &m2]);
    assert_eq!(sb.json(&["inbox", &sid, "--json"])[1]["stage"], "unconfirmed");
    assert!(!sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap());
    let typed = std::fs::read_to_string(sb.home.join("cc-typed")).unwrap();
    assert!(typed.contains("BELL-FALLBACK-MSG"), "{typed}");
    let d2 = sb.json(&["inbox", &sid, "--diag", "--id", &m2, "--json"]);
    let phases2: Vec<&str> = d2[0]["events"].as_array().unwrap().iter().map(|e| e["phase"].as_str().unwrap()).collect();
    assert_eq!(phases2, ["rung", "bell_timeout", "reserved", "typed"], "{d2}");
    assert_eq!(d2[0]["events"][1]["channel"], "bell");
    assert_eq!(d2[0]["events"][1]["error_class"], "bell_unanswered");
    assert_eq!(d2[0]["latest"]["channel"], "type");
    assert_eq!(d2[0]["latest"]["phase"], "typed");
    assert_eq!(d2[0]["latest"]["effect"], "enter_pressed");
}

#[test]
fn a_late_bell_check_never_types_mail_already_taken() {
    let Some(sb) = Sandbox::new("cc-bell-late") else { return };
    write(
        &sb.home.join("fake_cc.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nexec /bin/cat > '{home}/cc-typed'\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("config/config.toml"),
        &format!("[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fake_cc.sh").display()),
    );
    let sid = sb.aca(&["new", "claude", &sb.proj(), "-t", "cc-late"]);
    let pane = sb.pane(&sid);
    assert!(sb.until(|| sb.home.join("cc-typed").exists()));
    std::thread::sleep(std::time::Duration::from_millis(120));
    let start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{sid}","source":"startup"}}"#);
    sb.hook_as("claude", &sid, &pane, &start);
    let watch = sb.as_session(&sid, &["inbox", "watch"], &start);
    assert!(watch.status.success());
    let bell_path = serde_json::from_slice::<Value>(&watch.stdout).unwrap()["hookSpecificOutput"]["watchPaths"][0]
        .as_str()
        .unwrap()
        .to_string();
    let take_payload = format!(r#"{{"hook_event_name":"FileChanged","file_path":"{bell_path}","event":"change"}}"#);
    let sender = sb.aca(&["new", "claude", &sb.proj(), "--hold"]);

    // 1a. After `take` already consumed `m0`, a late `--check m0` MUST NOT disable `r.bell`, record `bell_timeout`, or type.
    let send0 = sb.as_session(&sender, &["msg", &sid, "BELL-ALREADY-TAKEN"], "");
    assert!(send0.status.success());
    let m0 = sb.json(&["inbox", &sid, "--json"])[0]["id"].as_str().unwrap().to_string();
    let take0 = sb.as_session(&sid, &["inbox", "take"], &take_payload);
    assert_eq!(take0.status.code(), Some(2));
    sb.aca(&["inbox", "deliver", &sid, "--check", &m0]);
    assert!(sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap());
    assert!(std::fs::read_to_string(sb.home.join("cc-typed")).unwrap_or_default().is_empty());
    let d0 = sb.json(&["inbox", &sid, "--diag", "--id", &m0, "--json"]);
    let phases0: Vec<&str> = d0[0]["events"].as_array().unwrap().iter().map(|e| e["phase"].as_str().unwrap()).collect();
    assert_eq!(phases0, ["rung", "receipt"], "{d0}");

    // 1b. Concurrent `deliver --check` vs `inbox take`: single mailbox-lock critical section guarantees
    //     exactly-once winner — never both typed AND taken, and never `r.bell = false` after `take` won.
    let send1 = sb.as_session(&sender, &["msg", &sid, "BELL-RACE-1"], "");
    assert!(send1.status.success());
    let m1 = sb.json(&["inbox", &sid, "--json"])[1]["id"].as_str().unwrap().to_string();
    let mut check_child = sb
        .cmd()
        .args(["inbox", "deliver", &sid, "--check", &m1])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Wait briefly so `--check` enters the single mailbox-lock section (`type_in_locked` sleeps 150ms before Enter),
    // then fire `inbox take` concurrently: it must block on `<sid>.lock` and return rc=0 (zero double delivery).
    std::thread::sleep(std::time::Duration::from_millis(40));
    let take1 = sb.as_session(&sid, &["inbox", "take"], &take_payload);
    assert!(check_child.wait().unwrap().success());
    let typed_now = std::fs::read_to_string(sb.home.join("cc-typed")).unwrap_or_default();
    let bell_now = sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap();
    let stage1 = sb.json(&["inbox", &sid, "--json"])[1]["stage"].as_str().unwrap().to_string();
    if take1.status.code() == Some(2) {
        assert_eq!(stage1, "got");
        assert!(bell_now, "r.bell must stay true when take_bell won before --check");
        assert!(!typed_now.contains("BELL-RACE-1"), "must not type after take_bell won: {typed_now}");
    } else {
        assert_eq!(take1.status.code(), Some(0), "take stderr={}", String::from_utf8_lossy(&take1.stderr));
        assert!(take1.stderr.is_empty());
        assert_eq!(stage1, "unconfirmed");
        assert!(!bell_now);
        assert_eq!(typed_now.matches("BELL-RACE-1").count(), 1, "{typed_now}");
    }

    // 2. Corrupted inbox storage causes `take_bell()` to fail AND `try_pending()` to fail:
    //    `take_cmd()` MUST exit 1 (not 2) and persist a session-level `__session__` `bell/take_failed` diagnostic
    //    that `aca inbox <id> --diag --json` surfaces even while `<id>.jsonl` is unreadable.
    std::fs::write(sb.home.join(format!("state/inbox/{sid}.jsonl")), "{corrupted-json\n").unwrap();
    let take_err = sb.as_session(&sid, &["inbox", "take"], &take_payload);
    assert_eq!(take_err.status.code(), Some(1), "expected rc=1 on corrupted inbox");
    assert!(!take_err.stderr.is_empty());

    let all_diag = sb.json(&["inbox", &sid, "--diag", "--json"]);
    let rows = all_diag.as_array().unwrap();
    let sess_row = rows
        .iter()
        .find(|r| r["message_id"] == "__session__")
        .unwrap_or_else(|| panic!("missing __session__ take_failed diagnostic: {all_diag}"));
    assert_eq!(sess_row["stage"], "session");
    assert_eq!(sess_row["latest"]["channel"], "bell");
    assert_eq!(sess_row["latest"]["phase"], "take_failed");
    assert_eq!(sess_row["latest"]["outcome"], "failed");
    assert_eq!(sess_row["latest"]["effect"], "none");
    assert_eq!(sess_row["latest"]["error_class"], "inbox_storage_error");
    // Under corrupted inbox storage, `--diag` without `--id` must also surface all recorded per-message diagnostics
    // with `stage == "storage_error"` (distinct from normal `pruned`).
    for expected_mid in [&m0, &m1] {
        let mrow = rows
            .iter()
            .find(|r| r["message_id"] == expected_mid.as_str())
            .unwrap_or_else(|| panic!("missing {expected_mid} under storage_error: {all_diag}"));
        assert_eq!(mrow["stage"], "storage_error", "{mrow}");
    }

    let by_id = sb.json(&["inbox", &sid, "--diag", "--id", "__session__", "--json"]);
    assert_eq!(by_id.as_array().unwrap().len(), 1, "{by_id}");
    assert_eq!(by_id[0]["latest"]["phase"], "take_failed");
    let m0_by_id = sb.json(&["inbox", &sid, "--diag", "--id", &m0, "--json"]);
    assert_eq!(m0_by_id[0]["stage"], "storage_error", "{m0_by_id}");
}

#[test]
fn a_draft_appearing_before_paste_holds_mail_and_bell_failures_fall_back() {
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    let Some(sb) = Sandbox::new("prepaste-recheck") else { return };

    // Fixture Claude that prints `❯ ` initially and switches to `❯ UNSENT-DRAFT` (or back to empty `❯ `) when trigger files appear,
    // without injecting tmux keystrokes (so `typing_active` is false and ONLY `draft_present` is exercised).
    write(
        &sb.home.join("fake_cc.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nppid=$$\n(\n  \
             while [ ! -f '{home}/draw_draft' ]; do [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null || exit 0; sleep 0.02; done\n  \
             printf '\\033[2J\\033[H❯ UNSENT-DRAFT\\r\\n'\n  \
             while [ ! -f '{home}/draw_empty' ]; do [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null || exit 0; sleep 0.02; done\n  \
             printf '\\033[2J\\033[H❯ \\r\\n'\n\
             ) &\nexec /bin/cat > '{home}/cc-typed'\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("config/config.toml"),
        &format!("[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fake_cc.sh").display()),
    );
    let sid = sb.aca(&["new", "claude", &sb.proj(), "-t", "cc-recheck"]);
    let pane = sb.pane(&sid);
    assert!(sb.until(|| sb.home.join("cc-typed").exists()));
    std::thread::sleep(Duration::from_millis(120));
    let start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{sid}","source":"startup"}}"#);
    sb.hook_as("claude", &sid, &pane, &start);
    let sender = sb.aca(&["new", "claude", &sb.proj(), "--hold"]);

    // 1. Cross-tool pre-paste re-check on Claude Type delivery.
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let msg_child = sb
        .cmd()
        .args(["msg", &sid, "RECHECK-CLAUDE-DRAFT"])
        .env("ACA_SESSION_ID", &sender)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let inbox_file = sb.home.join(format!("state/inbox/{sid}.jsonl"));
    assert!(sb.until(|| std::fs::read_to_string(&inbox_file).unwrap_or_default().contains("RECHECK-CLAUDE-DRAFT")));
    std::thread::sleep(Duration::from_millis(250));
    write(&sb.home.join("draw_draft"), "1");
    assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains("UNSENT-DRAFT")));
    db.execute_batch("COMMIT;").unwrap();
    drop(db);
    let msg_out = msg_child.wait_with_output().unwrap();
    assert!(msg_out.status.success(), "stderr={}", String::from_utf8_lossy(&msg_out.stderr));
    let m_first = sb.json(&["inbox", &sid, "--json"])[0]["id"].as_str().unwrap().to_string();
    assert_eq!(sb.json(&["inbox", &sid, "--json"])[0]["stage"], "pending");
    assert!(std::fs::read(sb.home.join("cc-typed")).unwrap().is_empty(), "must paste 0 B on post-reserve Claude draft");
    let d_first = sb.json(&["inbox", &sid, "--diag", "--id", &m_first, "--json"]);
    let phases_first: Vec<&str> = d_first[0]["events"].as_array().unwrap().iter().map(|e| e["phase"].as_str().unwrap()).collect();
    assert_eq!(phases_first, ["reserved", "rolled_back"], "{d_first}");
    assert_eq!(d_first[0]["latest"]["error_class"], "draft_present");

    // 2. `--check` -> `held(draft)` -> late `take_bell` recovers `r.bell == true`.
    let watch = sb.as_session(&sid, &["inbox", "watch"], &start);
    assert!(watch.status.success());
    let bell_path = serde_json::from_slice::<Value>(&watch.stdout).unwrap()["hookSpecificOutput"]["watchPaths"][0]
        .as_str()
        .unwrap()
        .to_string();
    let take_payload = format!(r#"{{"hook_event_name":"FileChanged","file_path":"{bell_path}","event":"change"}}"#);
    assert!(sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap());
    sb.aca(&["inbox", "deliver", &sid, "--check", &m_first]);
    assert!(!sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap());
    assert!(std::fs::read(sb.home.join("cc-typed")).unwrap().is_empty());
    let late_take = sb.as_session(&sid, &["inbox", "take"], &take_payload);
    assert_eq!(late_take.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&late_take.stderr).contains("RECHECK-CLAUDE-DRAFT"));
    assert!(sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap(), "late take must restore r.bell = true");

    // 3. Bounded non-blocking `diag.lock` never stalls `aca inbox take`.
    let send_nonblock = sb.as_session(&sender, &["msg", &sid, "BELL-DIAGLOCK-NONBLOCK"], "");
    assert!(send_nonblock.status.success());
    let diag_lock_path = sb.home.join(format!("state/inbox/{sid}.diag.lock"));
    let held_diag_lock = std::fs::OpenOptions::new().create(true).append(true).open(&diag_lock_path).unwrap();
    held_diag_lock.lock().unwrap();
    let t0 = Instant::now();
    let take_nonblock = sb.as_session(&sid, &["inbox", "take"], &take_payload);
    let elapsed_nonblock = t0.elapsed();
    drop(held_diag_lock);
    assert_eq!(take_nonblock.status.code(), Some(2), "stderr={}", String::from_utf8_lossy(&take_nonblock.stderr));
    assert!(String::from_utf8_lossy(&take_nonblock.stderr).contains("BELL-DIAGLOCK-NONBLOCK"));
    assert!(elapsed_nonblock < Duration::from_secs(2), "inbox take stalled under diag.lock for {elapsed_nonblock:?}");
    assert_eq!(sb.json(&["inbox", &sid, "--json"])[1]["stage"], "got");

    // 4. `ring()` I/O failure (`.bell` replaced by a directory) records `bell/ring_failed` (`bell_io_error`) and falls back.
    write(&sb.home.join("draw_empty"), "1");
    assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains("UNSENT-DRAFT")));
    std::fs::remove_file(&bell_path).unwrap();
    std::fs::create_dir_all(&bell_path).unwrap();
    let send_dirfail = sb.as_session(&sender, &["msg", &sid, "BELL-RING-DIR-FAIL"], "");
    assert!(send_dirfail.status.success());
    let m_dirfail = sb.json(&["inbox", &sid, "--json"])[2]["id"].as_str().unwrap().to_string();
    let d_dirfail = sb.json(&["inbox", &sid, "--diag", "--id", &m_dirfail, "--json"]);
    let phases_dirfail: Vec<&str> = d_dirfail[0]["events"].as_array().unwrap().iter().map(|e| e["phase"].as_str().unwrap()).collect();
    assert_eq!(phases_dirfail, ["ring_failed", "reserved", "typed"], "{d_dirfail}");
    assert_eq!(d_dirfail[0]["events"][0]["channel"], "bell");
    assert_eq!(d_dirfail[0]["events"][0]["outcome"], "failed");
    assert_eq!(d_dirfail[0]["events"][0]["effect"], "none");
    assert_eq!(d_dirfail[0]["events"][0]["error_class"], "bell_io_error");
    assert!(!sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap());
    assert!(std::fs::read_to_string(sb.home.join("cc-typed")).unwrap().contains("BELL-RING-DIR-FAIL"));

    // 5. Relative `CODEX_HOME` resolved against `s.dir` even when `aca msg` is invoked from `/tmp`.
    let sb_cx = Sandbox::new("rel-home-cx").unwrap();
    sb_cx.screen_tools();
    let cfg_path = sb_cx.home.join("config/config.toml");
    let cfg_text = std::fs::read_to_string(&cfg_path).unwrap();
    write(
        &cfg_path,
        &cfg_text.replace(&format!("CODEX_HOME = \"{}/codex-home\"", sb_cx.home.display()), "CODEX_HOME = \"rel-cx-home\""),
    );
    let cx_id = sb_cx.aca(&["new", "fcx", &sb_cx.proj()]);
    let cx_pane = sb_cx.pane(&cx_id);
    sb_cx.hook_as("codex", &cx_id, &cx_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-rel","source":"startup"}"#);
    let rel_ctrl = PathBuf::from(sb_cx.proj()).join("rel-cx-home/app-server-control");
    std::fs::create_dir_all(&rel_ctrl).unwrap();
    let short_sock = PathBuf::from(format!("/tmp/acx-rel-{}-{}.sock", std::process::id(), aca_core::paths::short_id()));
    let _ = std::fs::remove_file(&short_sock);
    struct RmRelSock(PathBuf);
    impl Drop for RmRelSock {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _rel_guard = RmRelSock(short_sock.clone());
    let _listener = UnixListener::bind(&short_sock).unwrap();
    std::os::unix::fs::symlink(&short_sock, rel_ctrl.join("app-server-control.sock")).unwrap();
    let out_rel = sb_cx.cmd().current_dir("/tmp").args(["msg", &cx_id, "MSG-REL-CODEX"]).output().unwrap();
    assert!(out_rel.status.success(), "stderr={}", String::from_utf8_lossy(&out_rel.stderr));
    let m_rel = sb_cx.json(&["inbox", &cx_id, "--json"])[0]["id"].as_str().unwrap().to_string();
    let d_rel = sb_cx.json(&["inbox", &cx_id, "--diag", "--id", &m_rel, "--json"]);
    assert_eq!(d_rel[0]["latest"]["mode"], "shared_daemon", "{d_rel}");
    assert_eq!(d_rel[0]["latest"]["phase"], "queued", "{d_rel}");
}

#[test]
fn special_files_in_the_inbox_never_block_delivery() {
    use std::time::{Duration, Instant};

    let Some(sb) = Sandbox::new("special-files") else { return };
    write(
        &sb.home.join("fake_cc.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nexec /bin/cat > '{home}/cc-typed'\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("config/config.toml"),
        &format!("[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fake_cc.sh").display()),
    );
    let sid = sb.aca(&["new", "claude", &sb.proj(), "-t", "cc-special"]);
    let pane = sb.pane(&sid);
    assert!(sb.until(|| sb.home.join("cc-typed").exists()));
    std::thread::sleep(Duration::from_millis(120));
    let start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{sid}","source":"startup"}}"#);
    sb.hook_as("claude", &sid, &pane, &start);
    let sender = sb.aca(&["new", "claude", &sb.proj(), "--hold"]);

    let watch = sb.as_session(&sid, &["inbox", "watch"], &start);
    assert!(watch.status.success());
    let bell_path = PathBuf::from(
        serde_json::from_slice::<Value>(&watch.stdout).unwrap()["hookSpecificOutput"]["watchPaths"][0]
            .as_str()
            .unwrap(),
    );
    let take_payload = format!(
        r#"{{"hook_event_name":"FileChanged","file_path":"{}","event":"change"}}"#,
        bell_path.display()
    );
    let inbox_dir = sb.home.join("state/inbox");
    let diag_lock_path = inbox_dir.join(format!("{sid}.diag.lock"));
    let diag_jsonl_path = inbox_dir.join(format!("{sid}.diag.jsonl"));
    let sym_target = sb.home.join("sym-target.txt");
    write(&sym_target, "target");

    let remove_any = |p: &Path| {
        if let Ok(m) = std::fs::symlink_metadata(p) {
            if m.file_type().is_dir() && !m.file_type().is_symlink() {
                let _ = std::fs::remove_dir_all(p);
            } else {
                let _ = std::fs::remove_file(p);
            }
        }
    };
    let stage_nonregular = |p: &Path, kind: &str| {
        remove_any(p);
        match kind {
            "fifo" => assert!(Command::new("mkfifo").arg(p).output().unwrap().status.success()),
            "dir" => std::fs::create_dir_all(p).unwrap(),
            "symlink" => std::os::unix::fs::symlink(&sym_target, p).unwrap(),
            "dangling" => std::os::unix::fs::symlink(sb.home.join("no-such-target"), p).unwrap(),
            _ => unreachable!(),
        }
    };

    // 1. `.diag.lock` and `.diag.jsonl` replaced by FIFO / dir / symlink / dangling symlink.
    for (label, target_path) in [("diag_lock", &diag_lock_path), ("diag_jsonl", &diag_jsonl_path)] {
        for kind in ["fifo", "dir", "symlink", "dangling"] {
            let token = format!("SPEC-TAKE-{label}-{kind}");
            let send = sb.as_session(&sender, &["msg", &sid, &token], "");
            assert!(send.status.success());
            stage_nonregular(target_path, kind);
            let t0 = Instant::now();
            let take = sb.as_session(&sid, &["inbox", "take"], &take_payload);
            let elapsed = t0.elapsed();
            assert_eq!(take.status.code(), Some(2), "{label}/{kind} stderr={}", String::from_utf8_lossy(&take.stderr));
            assert!(
                String::from_utf8_lossy(&take.stderr).contains(&token),
                "{label}/{kind} payload missing: {}",
                String::from_utf8_lossy(&take.stderr)
            );
            assert!(elapsed < Duration::from_millis(100), "{label}/{kind} inbox take took {elapsed:?} (>= 100ms)");
            if label == "diag_jsonl" && kind == "fifo" {
                let t_ro = Instant::now();
                let list_out = sb.run(&["inbox", &sid, "--json"]);
                assert!(list_out.status.success() && t_ro.elapsed() < Duration::from_millis(150));
                let t_dg = Instant::now();
                let diag_out = sb.run(&["inbox", &sid, "--diag", "--json"]);
                assert!(!diag_out.status.success() && t_dg.elapsed() < Duration::from_millis(150));
            }
            remove_any(target_path);
        }
    }

    // 2. `.bell` replaced by FIFO / dir / symlink / dangling symlink.
    for kind in ["fifo", "dir", "symlink", "dangling"] {
        // Re-arm Bell cleanly with a regular file first, then swap `.bell` for the non-regular entry before `aca msg`.
        remove_any(&bell_path);
        let rewatch = sb.as_session(&sid, &["inbox", "watch"], &start);
        assert!(rewatch.status.success());
        assert!(sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap());

        stage_nonregular(&bell_path, kind);
        let token = format!("SPEC-BELL-{kind}");
        let t0 = Instant::now();
        let send = sb.as_session(&sender, &["msg", &sid, &token], "");
        let elapsed = t0.elapsed();
        assert!(send.status.success(), "bell/{kind} stderr={}", String::from_utf8_lossy(&send.stderr));
        assert!(elapsed < Duration::from_millis(1500), "bell/{kind} ring stalled for {elapsed:?}");
        assert!(!sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap());
        let typed = std::fs::read_to_string(sb.home.join("cc-typed")).unwrap();
        assert!(typed.contains(&token), "bell/{kind} did not fall back to typing: {typed}");
        let all = sb.json(&["inbox", &sid, "-n", "50", "--json"]);
        let mid = all.as_array().unwrap().last().unwrap()["id"].as_str().unwrap().to_string();
        let d = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        let phases: Vec<&str> = d[0]["events"].as_array().unwrap().iter().map(|e| e["phase"].as_str().unwrap()).collect();
        assert_eq!(phases, ["ring_failed", "reserved", "typed"], "bell/{kind}: {d}");
        assert_eq!(d[0]["events"][0]["error_class"], "bell_io_error");

        // Also verify `inbox watch` refuses to arm `r.bell` when `.bell` is already non-regular.
        let watch_bad = sb.as_session(&sid, &["inbox", "watch"], &start);
        assert!(watch_bad.status.success());
        assert!(watch_bad.stdout.is_empty(), "watch must refuse non-regular .bell ({kind})");
        assert!(!sb.json(&["show", &sid, "--json"])["run"]["bell"].as_bool().unwrap());
        remove_any(&bell_path);
        // Simulate turn completion between synthetic loop rounds to clear `type_inflight`.
        sb.hook_as("claude", &sid, &pane, r#"{"hook_event_name":"Stop","session_id":"conv-spec","last_assistant_message":"ok"}"#);
    }

    // 3. `CODEX_HOME = ""` in `[tools.fcx.env]` must hold (`daemon_probe_error`), zero spawns.
    let sb_cx = Sandbox::new("empty-home-cx").unwrap();
    sb_cx.screen_tools();
    let cfg_path = sb_cx.home.join("config/config.toml");
    let cfg_text = std::fs::read_to_string(&cfg_path).unwrap();
    write(
        &cfg_path,
        &cfg_text.replace(&format!("CODEX_HOME = \"{}/codex-home\"", sb_cx.home.display()), "CODEX_HOME = \"\""),
    );
    let cx_id = sb_cx.aca(&["new", "fcx", &sb_cx.proj()]);
    let cx_pane = sb_cx.pane(&cx_id);
    sb_cx.hook_as("codex", &cx_id, &cx_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-empty","source":"startup"}"#);
    // Even if a live socket were planted inside `<proj>/app-server-control`, empty CODEX_HOME must NOT resolve to `s.dir`!
    std::fs::create_dir_all(PathBuf::from(sb_cx.proj()).join("app-server-control")).unwrap();
    let out_empty = sb_cx.cmd().current_dir("/tmp").args(["msg", &cx_id, "MSG-EMPTY-CODEX-HOME"]).output().unwrap();
    assert!(out_empty.status.success(), "stderr={}", String::from_utf8_lossy(&out_empty.stderr));
    assert_eq!(sb_cx.queued().matches("----\n").count(), 0, "empty CODEX_HOME must spawn 0 times");
    let cx_inbox = sb_cx.json(&["inbox", &cx_id, "--json"]);
    let m_empty = cx_inbox[0]["id"].as_str().unwrap().to_string();
    assert_eq!(cx_inbox[0]["stage"], "pending");
    let d_empty = sb_cx.json(&["inbox", &cx_id, "--diag", "--id", &m_empty, "--json"]);
    assert_eq!(d_empty[0]["latest"]["phase"], "held", "{d_empty}");
    assert_eq!(d_empty[0]["latest"]["effect"], "none", "{d_empty}");
    assert_eq!(d_empty[0]["latest"]["error_class"], "daemon_probe_error", "{d_empty}");

    // 4. `inbox::remove()` lock-race cleanup: in-flight queue completion + held `.diag.lock` during `aca rm`.
    let sb_rm = Sandbox::new("rm-lock-race").unwrap();
    sb_rm.screen_tools();
    write(&sb_rm.home.join("slow-queue"), "1");
    let rm_id = sb_rm.aca(&["new", "fcx", &sb_rm.proj()]);
    let rm_pane = sb_rm.pane(&rm_id);
    sb_rm.hook_as("codex", &rm_id, &rm_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-rm","source":"startup"}"#);
    let inflight = sb_rm
        .cmd()
        .args(["msg", &rm_id, "MSG-INFLIGHT-BEFORE-RM"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let rm_inbox_dir = sb_rm.home.join("state/inbox");
    assert!(sb_rm.until(|| rm_inbox_dir.join(format!("{rm_id}.diag.jsonl")).exists()));
    std::thread::sleep(Duration::from_millis(120));
    let rm_diag_lock = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(rm_inbox_dir.join(format!("{rm_id}.diag.lock")))
        .unwrap();
    rm_diag_lock.lock().unwrap();
    sb_rm.aca(&["rm", &rm_id]);
    drop(rm_diag_lock);
    let _ = inflight.wait_with_output().unwrap();
    let leftover: Vec<String> = std::fs::read_dir(&rm_inbox_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(&rm_id))
        .collect();
    assert!(leftover.is_empty(), "resurrected inbox files after aca rm: {leftover:?}");
}

#[test]
fn mail_revoked_while_waiting_to_commit_is_never_delivered() {
    use std::time::Duration;

    let Some(sb) = Sandbox::new("acl-commit-wait") else { return };
    sb.screen_tools();
    write(
        &sb.home.join("fake_cc.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nppid=$$\n(\n  \
             mf='{home}/cc-mode-'\"$ACA_SESSION_ID\"\n  \
             while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
               if [ -f \"$mf\" ]; then\n      \
                 m=$(cat \"$mf\")\n      \
                 rm -f \"$mf\"\n      \
                 if [ \"$m\" = draft ]; then\n        \
                   printf '\\033[2J\\033[H❯ UNSENT-DRAFT\\r\\n'\n      \
                 else\n        \
                   printf '\\033[2J\\033[H❯ \\r\\n'\n      \
                 fi\n    \
               fi\n    \
               sleep 0.02\n  \
             done\n\
             ) &\nexec /bin/cat > '{home}/cc-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("fake_agy.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\nppid=$$\n(\n  \
             mf='{home}/agy-mode-'\"$ACA_SESSION_ID\"\n  \
             while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
               if [ -f \"$mf\" ]; then\n      \
                 m=$(cat \"$mf\")\n      \
                 rm -f \"$mf\"\n      \
                 if [ \"$m\" = draft ]; then\n        \
                   printf '\\033[2J\\033[Hdraft\\r\\n> UNSENTDRAFT\\r\\n? for shortcuts\\r\\n'\n      \
                 else\n        \
                   printf '\\033[2J\\033[Hclean\\r\\n> \\r\\n? for shortcuts\\r\\n'\n      \
                 fi\n    \
               fi\n    \
               sleep 0.02\n  \
             done\n\
             ) &\nexec /bin/cat > '{home}/agy-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    write(
        &cfg,
        &format!(
            "{base}\n[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n\n[tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n",
            sb.home.join("fake_cc.sh").display(),
            sb.home.join("fake_agy.sh").display(),
        ),
    );

    let set_group_vis_in_tx = |db: &rusqlite::Connection, group: &str, vis: &str| {
        db.execute_batch("CREATE TABLE IF NOT EXISTS group_visibility(path TEXT PRIMARY KEY, visibility TEXT NOT NULL);")
            .unwrap();
        db.execute(
            "INSERT INTO group_visibility(path, visibility) VALUES (?1, ?2) \
             ON CONFLICT(path) DO UPDATE SET visibility = excluded.visibility",
            [group, vis],
        )
        .unwrap();
    };
    let reset_group_vis = |db: &rusqlite::Connection, groups: &[&str]| {
        db.execute_batch("CREATE TABLE IF NOT EXISTS group_visibility(path TEXT PRIMARY KEY, visibility TEXT NOT NULL);")
            .unwrap();
        for g in groups {
            db.execute(
                "INSERT INTO group_visibility(path, visibility) VALUES (?1, 'share') \
                 ON CONFLICT(path) DO UPDATE SET visibility = 'share'",
                [g],
            )
            .unwrap();
        }
    };
    let set_cc_mode = |id: &str, mode: &str, pane: &str| {
        write(&sb.home.join(format!("cc-mode-{id}")), mode);
        if mode == "draft" {
            assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENT-DRAFT")));
        } else {
            assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENT-DRAFT")));
        }
    };
    let set_agy_mode = |id: &str, mode: &str, pane: &str| {
        write(&sb.home.join(format!("agy-mode-{id}")), mode);
        if mode == "draft" {
            assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENTDRAFT")));
        } else {
            assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENTDRAFT")));
        }
    };
    let restricted_diag_for = |caller: &str, target: &str, mid: &str| -> Value {
        let out = sb.as_session(caller, &["inbox", target, "--diag", "--id", mid, "--json"], "");
        assert!(out.status.success(), "diag stderr={}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    sb.aca(&["group", "create", "g_target"]);
    sb.aca(&["group", "create", "g_sender"]);
    sb.aca(&["group", "create", "g_child"]);

    let sender = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_sender", "--hold"]);
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();

    // 1. Claude Type: regular cross-group msg + sibling non-starvation + child turn.done notice.
    let cc = sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "-t", "cc-type-wait"]);
    let cc_pane = sb.pane(&cc);
    let cc_typed = sb.home.join(format!("cc-typed-{cc}"));
    assert!(sb.until(|| cc_typed.exists()));
    std::thread::sleep(Duration::from_millis(120));
    let cc_start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{cc}","source":"startup"}}"#);
    sb.hook_as("claude", &cc, &cc_pane, &cc_start);
    sb.aca(&["msg", &cc, "CC-SEED"]);
    assert!(sb.until(|| std::fs::read_to_string(&cc_typed).unwrap_or_default().contains("CC-SEED")));
    sb.hook_as("claude", &cc, &cc_pane, &format!(r#"{{"hook_event_name":"Stop","session_id":"conv-{cc}","last_assistant_message":"seed"}}"#));
    std::fs::write(&cc_typed, "").unwrap();

    // 1a. Regular cross-group message revoked during SQLite BEGIN IMMEDIATE wait -> 0 B, pending, restricted diag [].
    set_cc_mode(&cc, "draft", &cc_pane);
    assert!(sb.as_session(&sender, &["msg", &cc, "CC-CROSS-GROUP-REVOKED"], "").status.success());
    let cc_m1 = sb.json(&["inbox", &cc, "--json"])[1]["id"].as_str().unwrap().to_string();
    assert_eq!(sb.json(&["inbox", &cc, "--json"])[1]["stage"], "pending");
    set_cc_mode(&cc, "clean", &cc_pane);
    let cc_state = sb.home.join(format!("state/inbox/{cc}.state"));
    let cc_before = std::fs::read(&cc_state).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.run(&["inbox", "deliver", &cc]));
        let staged = sb.until(|| std::fs::read(&cc_state).unwrap() != cc_before);
        assert!(staged, "claude type did not enter Preparing");
        set_group_vis_in_tx(&db, "g_target", "private");
        db.execute_batch("COMMIT;").unwrap();
        assert!(worker.join().unwrap().status.success());
    });
    assert!(std::fs::read(&cc_typed).unwrap().is_empty(), "claude type pasted after ACL revocation");
    assert_eq!(sb.json(&["inbox", &cc, "--json"])[1]["stage"], "pending");
    assert_eq!(std::fs::read(&cc_state).unwrap(), cc_before, "claude .state must restore to original on abort");
    assert_eq!(restricted_diag_for(&cc, &cc, &cc_m1), serde_json::json!([]));

    // 1b. Sibling non-starvation on Claude Type: mailbox has revoked cross-group cc_m1 + valid owner msg -> only valid msg typed.
    reset_group_vis(&db, &["g_target", "g_sender", "g_child"]);
    set_cc_mode(&cc, "draft", &cc_pane);
    assert!(sb.run(&["msg", &cc, "CC-OWNER-SIBLING-VALID"]).status.success());
    let cc_inbox_pre = sb.json(&["inbox", &cc, "--json"]);
    let cc_valid_id = cc_inbox_pre
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["text"] == "CC-OWNER-SIBLING-VALID")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    set_cc_mode(&cc, "clean", &cc_pane);
    let cc_before2 = std::fs::read(&cc_state).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.run(&["inbox", "deliver", &cc]));
        let staged = sb.until(|| std::fs::read(&cc_state).unwrap() != cc_before2);
        assert!(staged, "claude sibling test did not enter Preparing");
        set_group_vis_in_tx(&db, "g_target", "private");
        db.execute_batch("COMMIT;").unwrap();
        assert!(worker.join().unwrap().status.success());
    });
    let typed_sib = std::fs::read_to_string(&cc_typed).unwrap();
    assert!(typed_sib.contains("CC-OWNER-SIBLING-VALID"), "valid sibling was starved: {typed_sib}");
    assert!(!typed_sib.contains("CC-CROSS-GROUP-REVOKED"), "revoked sibling leaked: {typed_sib}");
    let cc_after_sib = sb.json(&["inbox", &cc, "--json"]);
    let stage_of = |arr: &Value, id: &str| arr.as_array().unwrap().iter().find(|m| m["id"] == id).unwrap()["stage"].as_str().unwrap().to_string();
    assert_eq!(stage_of(&cc_after_sib, &cc_m1), "pending");
    assert_eq!(stage_of(&cc_after_sib, &cc_valid_id), "unconfirmed");
    sb.aca(&["rm", &cc]);

    // 1c. Dedicated Claude Type parent for child-to-parent turn.done notice revocation (g_child -> private) -> 0 B.
    reset_group_vis(&db, &["g_target", "g_sender", "g_child"]);
    let cc_par = sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "-t", "cc-par-wait"]);
    let cc_par_pane = sb.pane(&cc_par);
    let cc_par_typed = sb.home.join(format!("cc-typed-{cc_par}"));
    assert!(sb.until(|| cc_par_typed.exists()));
    std::thread::sleep(Duration::from_millis(120));
    sb.hook_as("claude", &cc_par, &cc_par_pane, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{cc_par}","source":"startup"}}"#));
    sb.aca(&["msg", &cc_par, "CC-PAR-SEED"]);
    assert!(sb.until(|| std::fs::read_to_string(&cc_par_typed).unwrap_or_default().contains("CC-PAR-SEED")));
    sb.hook_as("claude", &cc_par, &cc_par_pane, &format!(r#"{{"hook_event_name":"Stop","session_id":"conv-{cc_par}","last_assistant_message":"seed"}}"#));
    std::fs::write(&cc_par_typed, "").unwrap();
    set_cc_mode(&cc_par, "draft", &cc_par_pane);
    let cc_par_child = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_child", "--parent", &cc_par, "--notify", "done"]);
    let cc_par_child_pane = sb.pane(&cc_par_child);
    sb.hook_as(
        "claude",
        &cc_par_child,
        &cc_par_child_pane,
        r#"{"hook_event_name":"Stop","session_id":"c-ccpar","last_assistant_message":"CC-NOTICE-REVOKED"}"#,
    );
    assert!(sb.until(|| {
        sb.json(&["inbox", &cc_par, "--json"])
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "notice" && m["what"] == "turn.done")
    }));
    std::thread::sleep(Duration::from_millis(200));
    let cc_notice_id = sb.json(&["inbox", &cc_par, "--json"])[1]["id"].as_str().unwrap().to_string();
    set_cc_mode(&cc_par, "clean", &cc_par_pane);
    let cc_par_state = sb.home.join(format!("state/inbox/{cc_par}.state"));
    let cc_par_before = std::fs::read(&cc_par_state).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.run(&["inbox", "deliver", &cc_par]));
        let staged = sb.until(|| std::fs::read(&cc_par_state).unwrap() != cc_par_before);
        assert!(staged, "claude notice did not enter Preparing");
        set_group_vis_in_tx(&db, "g_child", "private");
        db.execute_batch("COMMIT;").unwrap();
        assert!(worker.join().unwrap().status.success());
    });
    assert!(std::fs::read(&cc_par_typed).unwrap().is_empty(), "claude type pasted revoked turn.done notice");
    assert_eq!(sb.json(&["inbox", &cc_par, "--json"])[1]["stage"], "pending");
    assert_eq!(std::fs::read(&cc_par_state).unwrap(), cc_par_before);
    assert_eq!(restricted_diag_for(&cc_par, &cc_par, &cc_notice_id), serde_json::json!([]));
    sb.aca(&["rm", &cc_par_child, &cc_par]);

    // 2. Codex Queue: regular cross-group msg + post-reserve rollback + child turn.done notice.
    reset_group_vis(&db, &["g_target", "g_sender", "g_child"]);
    let cx_daemon_dir = sb.home.join("codex-home/app-server-daemon");
    std::fs::create_dir_all(&cx_daemon_dir).unwrap();
    let cx = sb.aca(&["new", "fcx", &sb.proj(), "-g", "g_target", "-t", "cx-wait"]);
    let cx_pane = sb.pane(&cx);
    sb.hook_as("codex", &cx, &cx_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-cx-wait","source":"startup"}"#);
    sb.aca(&["msg", &cx, "CX-SEED"]);
    assert_eq!(sb.json(&["inbox", &cx, "--json"])[0]["stage"], "queued");
    let spawns_base = sb.queued().matches("----\n").count();

    // 2a. Cross-group regular message revoked during BEGIN IMMEDIATE -> 0 spawns, pending, restricted diag [].
    let dlock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(cx_daemon_dir.join("daemon.lock"))
        .unwrap();
    dlock.lock().unwrap();
    assert!(sb.as_session(&sender, &["msg", &cx, "CX-CROSS-GROUP-REVOKED"], "").status.success());
    let cx_m1 = sb.json(&["inbox", &cx, "--json"])[1]["id"].as_str().unwrap().to_string();
    assert_eq!(sb.json(&["inbox", &cx, "--json"])[1]["stage"], "pending");
    dlock.unlock().unwrap();
    let cx_state = sb.home.join(format!("state/inbox/{cx}.state"));
    let cx_before = std::fs::read(&cx_state).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.run(&["inbox", "deliver", &cx]));
        let staged = sb.until(|| std::fs::read(&cx_state).unwrap() != cx_before);
        assert!(staged, "codex queue did not enter Preparing");
        set_group_vis_in_tx(&db, "g_target", "private");
        db.execute_batch("COMMIT;").unwrap();
        assert!(worker.join().unwrap().status.success());
    });
    assert_eq!(sb.queued().matches("----\n").count(), spawns_base, "codex queue spawned after ACL revocation");
    assert_eq!(sb.json(&["inbox", &cx, "--json"])[1]["stage"], "pending");
    assert_eq!(std::fs::read(&cx_state).unwrap(), cx_before);
    assert_eq!(restricted_diag_for(&cx, &cx, &cx_m1), serde_json::json!([]));

    // 2b. Codex Queue post-reserve rollback: hold .diag.lock while deliver writes `preparing_ids`,
    // revoke g_target -> private before releasing .diag.lock -> rolled_back (acl_revoked), 0 spawns, pending.
    reset_group_vis(&db, &["g_target", "g_sender", "g_child"]);
    let cx_diag_lock_path = sb.home.join(format!("state/inbox/{cx}.diag.lock"));
    let cx_diag_lock = std::fs::OpenOptions::new().create(true).append(true).open(&cx_diag_lock_path).unwrap();
    cx_diag_lock.lock().unwrap();
    let cx_before_b = std::fs::read(&cx_state).unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.run(&["inbox", "deliver", &cx]));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_reserved = false;
        while std::time::Instant::now() < deadline {
            if let Ok(cur) = std::fs::read(&cx_state)
                && cur != cx_before_b
                && String::from_utf8_lossy(&cur).contains(&cx_m1)
            {
                saw_reserved = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(saw_reserved, "codex queue did not commit reservation before diag.lock");
        set_group_vis_in_tx(&db, "g_target", "private");
        cx_diag_lock.unlock().unwrap();
        assert!(worker.join().unwrap().status.success());
    });
    assert_eq!(sb.queued().matches("----\n").count(), spawns_base, "post-reserve check must spawn 0 times");
    assert_eq!(sb.json(&["inbox", &cx, "--json"])[1]["stage"], "pending");
    let cx_d_b = sb.json(&["inbox", &cx, "--diag", "--id", &cx_m1, "--json"]);
    let cx_phases_b: Vec<&str> = cx_d_b[0]["events"].as_array().unwrap().iter().map(|e| e["phase"].as_str().unwrap()).collect();
    assert!(cx_phases_b.contains(&"rolled_back"), "expected rolled_back: {cx_d_b}");
    assert_eq!(cx_d_b[0]["latest"]["phase"], "rolled_back");
    assert_eq!(cx_d_b[0]["latest"]["error_class"], "acl_revoked");
    assert_eq!(restricted_diag_for(&cx, &cx, &cx_m1), serde_json::json!([]));
    sb.aca(&["rm", &cx]);

    // 2c. Codex Queue child-to-parent turn.done notice revoked (g_child -> private) during BEGIN IMMEDIATE -> 0 spawns, pending.
    reset_group_vis(&db, &["g_target", "g_sender", "g_child"]);
    let cx_par = sb.aca(&["new", "fcx", &sb.proj(), "-g", "g_target", "-t", "cx-par-wait"]);
    let cx_par_pane = sb.pane(&cx_par);
    sb.hook_as("codex", &cx_par, &cx_par_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-cxpar","source":"startup"}"#);
    sb.aca(&["msg", &cx_par, "CX-PAR-SEED"]);
    let spawns_par = sb.queued().matches("----\n").count();
    dlock.lock().unwrap();
    let cx_child = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_child", "--parent", &cx_par, "--notify", "done"]);
    let cx_child_pane = sb.pane(&cx_child);
    sb.hook_as(
        "claude",
        &cx_child,
        &cx_child_pane,
        r#"{"hook_event_name":"Stop","session_id":"c-cxpar","last_assistant_message":"CX-NOTICE-REVOKED"}"#,
    );
    assert!(sb.until(|| {
        sb.json(&["inbox", &cx_par, "--json"])
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "notice" && m["what"] == "turn.done")
    }));
    std::thread::sleep(Duration::from_millis(200));
    let cx_notice_id = sb.json(&["inbox", &cx_par, "--json"])[1]["id"].as_str().unwrap().to_string();
    dlock.unlock().unwrap();
    let cx_par_state = sb.home.join(format!("state/inbox/{cx_par}.state"));
    let cx_par_before = std::fs::read(&cx_par_state).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.run(&["inbox", "deliver", &cx_par]));
        let staged = sb.until(|| std::fs::read(&cx_par_state).unwrap() != cx_par_before);
        assert!(staged, "codex notice did not enter Preparing");
        set_group_vis_in_tx(&db, "g_child", "private");
        db.execute_batch("COMMIT;").unwrap();
        assert!(worker.join().unwrap().status.success());
    });
    assert_eq!(sb.queued().matches("----\n").count(), spawns_par, "codex queue spawned for revoked notice");
    assert_eq!(sb.json(&["inbox", &cx_par, "--json"])[1]["stage"], "pending");
    assert_eq!(std::fs::read(&cx_par_state).unwrap(), cx_par_before);
    assert_eq!(restricted_diag_for(&cx_par, &cx_par, &cx_notice_id), serde_json::json!([]));
    sb.aca(&["rm", &cx_child, &cx_par]);

    // 3. agy Type: regular cross-group msg + child turn.done notice (exact 0 B capture).
    reset_group_vis(&db, &["g_target", "g_sender", "g_child"]);
    let agy = sb.aca(&["new", "mockagy", &sb.proj(), "-g", "g_target", "-t", "agy-wait"]);
    let agy_pane = sb.pane(&agy);
    let agy_typed = sb.home.join(format!("agy-typed-{agy}"));
    assert!(sb.until(|| agy_typed.exists()));
    std::thread::sleep(Duration::from_millis(120));
    db.execute("update sessions set conv='conv-agy-wait' where id=?1", [&agy]).unwrap();
    sb.aca(&["msg", &agy, "AGY-SEED"]);
    assert!(sb.until(|| std::fs::read_to_string(&agy_typed).unwrap_or_default().contains("AGY-SEED")));
    sb.hook_as("mockagy", &agy, &agy_pane, r#"{"hook_event_name":"Stop","session_id":"conv-agy-wait","last_assistant_message":"seed"}"#);
    std::fs::write(&agy_typed, "").unwrap();

    // 3a. Regular cross-group message revoked during BEGIN IMMEDIATE -> 0 B, pending, restricted diag [].
    set_agy_mode(&agy, "draft", &agy_pane);
    assert!(sb.as_session(&sender, &["msg", &agy, "AGY-CROSS-GROUP-REVOKED"], "").status.success());
    let agy_m1 = sb.json(&["inbox", &agy, "--json"])[1]["id"].as_str().unwrap().to_string();
    assert_eq!(sb.json(&["inbox", &agy, "--json"])[1]["stage"], "pending");
    set_agy_mode(&agy, "clean", &agy_pane);
    let agy_state = sb.home.join(format!("state/inbox/{agy}.state"));
    let agy_before = std::fs::read(&agy_state).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.run(&["inbox", "deliver", &agy]));
        let staged = sb.until(|| std::fs::read(&agy_state).unwrap() != agy_before);
        assert!(staged, "agy type did not enter Preparing");
        set_group_vis_in_tx(&db, "g_target", "private");
        db.execute_batch("COMMIT;").unwrap();
        assert!(worker.join().unwrap().status.success());
    });
    assert!(std::fs::read(&agy_typed).unwrap().is_empty(), "agy type pasted after ACL revocation");
    assert_eq!(sb.json(&["inbox", &agy, "--json"])[1]["stage"], "pending");
    assert_eq!(std::fs::read(&agy_state).unwrap(), agy_before);
    assert_eq!(restricted_diag_for(&agy, &agy, &agy_m1), serde_json::json!([]));
    sb.aca(&["rm", &agy]);

    // 3b. agy child-to-parent turn.done notice revoked (g_child -> private) during BEGIN IMMEDIATE -> 0 B, pending.
    reset_group_vis(&db, &["g_target", "g_sender", "g_child"]);
    let agy_par = sb.aca(&["new", "mockagy", &sb.proj(), "-g", "g_target", "-t", "agy-par-wait"]);
    let agy_par_pane = sb.pane(&agy_par);
    let agy_par_typed = sb.home.join(format!("agy-typed-{agy_par}"));
    assert!(sb.until(|| agy_par_typed.exists()));
    std::thread::sleep(Duration::from_millis(120));
    db.execute("update sessions set conv='conv-agypar' where id=?1", [&agy_par]).unwrap();
    sb.aca(&["msg", &agy_par, "AGY-PAR-SEED"]);
    assert!(sb.until(|| std::fs::read_to_string(&agy_par_typed).unwrap_or_default().contains("AGY-PAR-SEED")));
    sb.hook_as("mockagy", &agy_par, &agy_par_pane, r#"{"hook_event_name":"Stop","session_id":"conv-agypar","last_assistant_message":"seed"}"#);
    std::fs::write(&agy_par_typed, "").unwrap();
    set_agy_mode(&agy_par, "draft", &agy_par_pane);
    let agy_child = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_child", "--parent", &agy_par, "--notify", "done"]);
    let agy_child_pane = sb.pane(&agy_child);
    sb.hook_as(
        "claude",
        &agy_child,
        &agy_child_pane,
        r#"{"hook_event_name":"Stop","session_id":"c-agypar","last_assistant_message":"AGY-NOTICE-REVOKED"}"#,
    );
    assert!(sb.until(|| {
        sb.json(&["inbox", &agy_par, "--json"])
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "notice" && m["what"] == "turn.done")
    }));
    std::thread::sleep(Duration::from_millis(200));
    let agy_notice_id = sb.json(&["inbox", &agy_par, "--json"])[1]["id"].as_str().unwrap().to_string();
    set_agy_mode(&agy_par, "clean", &agy_par_pane);
    let agy_par_state = sb.home.join(format!("state/inbox/{agy_par}.state"));
    let agy_par_before = std::fs::read(&agy_par_state).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.run(&["inbox", "deliver", &agy_par]));
        let staged = sb.until(|| std::fs::read(&agy_par_state).unwrap() != agy_par_before);
        assert!(staged, "agy notice did not enter Preparing");
        set_group_vis_in_tx(&db, "g_child", "private");
        db.execute_batch("COMMIT;").unwrap();
        assert!(worker.join().unwrap().status.success());
    });
    assert!(std::fs::read(&agy_par_typed).unwrap().is_empty(), "agy type pasted revoked turn.done notice");
    assert_eq!(sb.json(&["inbox", &agy_par, "--json"])[1]["stage"], "pending");
    assert_eq!(std::fs::read(&agy_par_state).unwrap(), agy_par_before);
    assert_eq!(restricted_diag_for(&agy_par, &agy_par, &agy_notice_id), serde_json::json!([]));
    sb.aca(&["rm", &agy_child, &agy_par]);

    // 4. Claude Bell (take_bell): regular cross-group msg + child turn.done notice + parent visibility change.
    reset_group_vis(&db, &["g_target", "g_sender", "g_child"]);
    let bell_cc = sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "-t", "bell-wait"]);
    let bell_pane = sb.pane(&bell_cc);
    assert!(sb.until(|| sb.home.join(format!("cc-typed-{bell_cc}")).exists()));
    std::thread::sleep(Duration::from_millis(120));
    let bell_start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{bell_cc}","source":"startup"}}"#);
    sb.hook_as("claude", &bell_cc, &bell_pane, &bell_start);
    let watch = sb.as_session(&bell_cc, &["inbox", "watch"], &bell_start);
    assert!(watch.status.success());
    let bell_path = serde_json::from_slice::<Value>(&watch.stdout).unwrap()["hookSpecificOutput"]["watchPaths"][0]
        .as_str()
        .unwrap()
        .to_string();
    let take_payload = format!(r#"{{"hook_event_name":"FileChanged","file_path":"{bell_path}","event":"change"}}"#);
    assert!(sb.as_session(&sender, &["msg", &bell_cc, "BELL-SEED"], "").status.success());
    assert_eq!(sb.as_session(&bell_cc, &["inbox", "take"], &take_payload).status.code(), Some(2));

    // 4a. Regular cross-group message revoked during take_bell BEGIN IMMEDIATE -> rc=0, 0 B stderr, pending, diag [].
    assert!(sb.as_session(&sender, &["msg", &bell_cc, "BELL-CROSS-GROUP-REVOKED"], "").status.success());
    let bell_m1 = sb.json(&["inbox", &bell_cc, "--json"])[1]["id"].as_str().unwrap().to_string();
    let bell_state = sb.home.join(format!("state/inbox/{bell_cc}.state"));
    let bell_before = std::fs::read(&bell_state).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let take_res = std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.as_session(&bell_cc, &["inbox", "take"], &take_payload));
        let staged = sb.until(|| std::fs::read(&bell_state).unwrap() != bell_before);
        assert!(staged, "claude bell take did not enter Preparing");
        set_group_vis_in_tx(&db, "g_target", "private");
        db.execute_batch("COMMIT;").unwrap();
        worker.join().unwrap()
    });
    assert_eq!(take_res.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&take_res.stderr));
    assert!(take_res.stderr.is_empty(), "bell take leaked bytes: {}", String::from_utf8_lossy(&take_res.stderr));
    assert_eq!(sb.json(&["inbox", &bell_cc, "--json"])[1]["stage"], "pending");
    assert_eq!(std::fs::read(&bell_state).unwrap(), bell_before);
    assert_eq!(restricted_diag_for(&bell_cc, &bell_cc, &bell_m1), serde_json::json!([]));
    sb.aca(&["rm", &bell_cc]);

    // 4b. Claude Bell child-to-parent turn.done notice revoked (g_child -> private) during BEGIN IMMEDIATE -> rc=0, 0 B.
    reset_group_vis(&db, &["g_target", "g_sender", "g_child"]);
    let bell_par = sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "-t", "bell-par-wait"]);
    let bell_par_pane = sb.pane(&bell_par);
    assert!(sb.until(|| sb.home.join(format!("cc-typed-{bell_par}")).exists()));
    std::thread::sleep(Duration::from_millis(120));
    let bell_par_start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{bell_par}","source":"startup"}}"#);
    sb.hook_as("claude", &bell_par, &bell_par_pane, &bell_par_start);
    let watch_par = sb.as_session(&bell_par, &["inbox", "watch"], &bell_par_start);
    assert!(watch_par.status.success());
    let bell_par_path = serde_json::from_slice::<Value>(&watch_par.stdout).unwrap()["hookSpecificOutput"]["watchPaths"][0]
        .as_str()
        .unwrap()
        .to_string();
    let take_par_payload = format!(r#"{{"hook_event_name":"FileChanged","file_path":"{bell_par_path}","event":"change"}}"#);
    assert!(sb.as_session(&sender, &["msg", &bell_par, "BELL-PAR-SEED"], "").status.success());
    assert_eq!(sb.as_session(&bell_par, &["inbox", "take"], &take_par_payload).status.code(), Some(2));
    let bell_child = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_child", "--parent", &bell_par, "--notify", "done"]);
    let bell_child_pane = sb.pane(&bell_child);
    sb.hook_as(
        "claude",
        &bell_child,
        &bell_child_pane,
        r#"{"hook_event_name":"Stop","session_id":"c-bellpar","last_assistant_message":"BELL-NOTICE-REVOKED"}"#,
    );
    assert!(sb.until(|| {
        sb.json(&["inbox", &bell_par, "--json"])
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "notice" && m["what"] == "turn.done")
    }));
    let bell_notice_id = sb.json(&["inbox", &bell_par, "--json"])[1]["id"].as_str().unwrap().to_string();
    let bell_par_state = sb.home.join(format!("state/inbox/{bell_par}.state"));
    let bell_par_before = std::fs::read(&bell_par_state).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let take_notice_res = std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.as_session(&bell_par, &["inbox", "take"], &take_par_payload));
        let staged = sb.until(|| std::fs::read(&bell_par_state).unwrap() != bell_par_before);
        assert!(staged, "claude bell notice take did not enter Preparing");
        set_group_vis_in_tx(&db, "g_child", "private");
        db.execute_batch("COMMIT;").unwrap();
        worker.join().unwrap()
    });
    assert_eq!(take_notice_res.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&take_notice_res.stderr));
    assert!(take_notice_res.stderr.is_empty());
    assert_eq!(sb.json(&["inbox", &bell_par, "--json"])[1]["stage"], "pending");
    assert_eq!(std::fs::read(&bell_par_state).unwrap(), bell_par_before);
    assert_eq!(restricted_diag_for(&bell_par, &bell_par, &bell_notice_id), serde_json::json!([]));
    sb.aca(&["rm", &bell_child, &bell_par]);

    // 4c. Parent visibility revocation (g_sender -> private while child is in share g_target):
    // One-way visibility allows parent->child regular message, but `visible_parent` becomes "" so
    // `take_bell` must abort attempt 0 and re-render attempt 1 WITHOUT "派你干活的会话交代的".
    reset_group_vis(&db, &["g_target", "g_sender", "g_child"]);
    let child_bell = sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "--parent", &sender, "-t", "child-vis-wait"]);
    let child_bell_pane = sb.pane(&child_bell);
    assert!(sb.until(|| sb.home.join(format!("cc-typed-{child_bell}")).exists()));
    std::thread::sleep(Duration::from_millis(120));
    let cb_start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{child_bell}","source":"startup"}}"#);
    sb.hook_as("claude", &child_bell, &child_bell_pane, &cb_start);
    let cb_watch = sb.as_session(&child_bell, &["inbox", "watch"], &cb_start);
    assert!(cb_watch.status.success());
    let cb_path = serde_json::from_slice::<Value>(&cb_watch.stdout).unwrap()["hookSpecificOutput"]["watchPaths"][0]
        .as_str()
        .unwrap()
        .to_string();
    let cb_take_payload = format!(r#"{{"hook_event_name":"FileChanged","file_path":"{cb_path}","event":"change"}}"#);
    assert!(sb.as_session(&sender, &["msg", &child_bell, "PARENT-VIS-SEED"], "").status.success());
    let seed_take = sb.as_session(&child_bell, &["inbox", "take"], &cb_take_payload);
    assert_eq!(seed_take.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&seed_take.stderr).contains("派你干活的会话交代的"));

    assert!(sb.as_session(&sender, &["msg", &child_bell, "PARENT-BECAME-PRIVATE"], "").status.success());
    let cb_state = sb.home.join(format!("state/inbox/{child_bell}.state"));
    let cb_before = std::fs::read(&cb_state).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let cb_take = std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.as_session(&child_bell, &["inbox", "take"], &cb_take_payload));
        let staged = sb.until(|| std::fs::read(&cb_state).unwrap() != cb_before);
        assert!(staged, "child bell parent-vis test did not enter Preparing");
        set_group_vis_in_tx(&db, "g_sender", "private");
        db.execute_batch("COMMIT;").unwrap();
        worker.join().unwrap()
    });
    assert_eq!(cb_take.status.code(), Some(2), "stderr={}", String::from_utf8_lossy(&cb_take.stderr));
    let cb_text = String::from_utf8_lossy(&cb_take.stderr);
    assert!(cb_text.contains("PARENT-BECAME-PRIVATE"), "{cb_text}");
    assert!(!cb_text.contains("派你干活的会话交代的"), "stale parent delegation wording leaked: {cb_text}");
    sb.aca(&["rm", &child_bell]);

    // 5. `aca rm` MUST NOT recursively delete unexpected non-empty directories.
    let keep_id = sb.aca(&["new", "shell", &sb.proj(), "--hold"]);
    sb.aca(&["msg", &keep_id, "KEEP-DIR-MSG"]);
    let inbox_dir = sb.home.join("state/inbox");
    let diag_dir = inbox_dir.join(format!("{keep_id}.diag.jsonl"));
    let bell_dir = inbox_dir.join(format!("{keep_id}.bell"));
    std::fs::create_dir_all(&diag_dir).unwrap();
    std::fs::create_dir_all(&bell_dir).unwrap();
    write(&diag_dir.join("sentinel.txt"), "KEEP-SENTINEL-DIAG");
    write(&bell_dir.join("sentinel.txt"), "KEEP-SENTINEL-BELL");
    sb.aca(&["rm", &keep_id]);
    assert_eq!(std::fs::read_to_string(diag_dir.join("sentinel.txt")).unwrap(), "KEEP-SENTINEL-DIAG");
    assert_eq!(std::fs::read_to_string(bell_dir.join("sentinel.txt")).unwrap(), "KEEP-SENTINEL-BELL");
    assert!(!inbox_dir.join(format!("{keep_id}.jsonl")).exists());
}

#[test]
fn mail_revoked_after_reservation_is_never_delivered() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let Some(sb) = Sandbox::new("post-reserved-acl") else { return };
    sb.screen_tools();
    write(
        &sb.home.join("fake_cc.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nppid=$$\n(\n  \
             mf='{home}/cc-mode-'\"$ACA_SESSION_ID\"\n  \
             while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
               if [ -f \"$mf\" ]; then\n      \
                 m=$(cat \"$mf\")\n      \
                 rm -f \"$mf\"\n      \
                 if [ \"$m\" = draft ]; then\n        \
                   printf '\\033[2J\\033[H❯ UNSENT-DRAFT\\r\\n'\n      \
                 else\n        \
                   printf '\\033[2J\\033[H❯ \\r\\n'\n      \
                 fi\n    \
               fi\n    \
               sleep 0.02\n  \
             done\n\
             ) &\nexec /bin/cat > '{home}/cc-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("fake_agy.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\nppid=$$\n(\n  \
             mf='{home}/agy-mode-'\"$ACA_SESSION_ID\"\n  \
             while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
               if [ -f \"$mf\" ]; then\n      \
                 m=$(cat \"$mf\")\n      \
                 rm -f \"$mf\"\n      \
                 if [ \"$m\" = draft ]; then\n        \
                   printf '\\033[2J\\033[Hdraft\\r\\n> UNSENTDRAFT\\r\\n? for shortcuts\\r\\n'\n      \
                 else\n        \
                   printf '\\033[2J\\033[Hclean\\r\\n> \\r\\n? for shortcuts\\r\\n'\n      \
                 fi\n    \
               fi\n    \
               sleep 0.02\n  \
             done\n\
             ) &\nexec /bin/cat > '{home}/agy-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    write(
        &cfg,
        &format!(
            "{base}\n[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n\n[tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n",
            sb.home.join("fake_cc.sh").display(),
            sb.home.join("fake_agy.sh").display(),
        ),
    );

    // Pause wrapper around `tmux`: pauses ONLY the first `list-panes` call that happens AFTER a new
    // `"phase":"reserved"` line has been written to `<sid>.diag.jsonl`.
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let real_tmux = orig_path
        .split(':')
        .map(|d| PathBuf::from(d).join("tmux"))
        .find(|p| p.is_file())
        .expect("tmux in PATH");
    let pause_dir = sb.home.join("tmux-pause-bin");
    std::fs::create_dir_all(&pause_dir).unwrap();
    let pause_tmux = pause_dir.join("tmux");
    write(
        &pause_tmux,
        "#!/bin/sh\n\
         if [ -n \"$ACA_POSTRES_PAUSE_ARM\" ] && [ -f \"$ACA_POSTRES_PAUSE_ARM\" ]; then\n\
           for a in \"$@\"; do\n\
             if [ \"$a\" = \"list-panes\" ]; then\n\
               if [ -f \"$ACA_POSTRES_DIAG_FILE\" ] && tail -n +\"$ACA_POSTRES_DIAG_START\" \"$ACA_POSTRES_DIAG_FILE\" 2>/dev/null | grep -q '\"phase\":\"reserved\"'; then\n\
                 rm -f \"$ACA_POSTRES_PAUSE_ARM\"\n\
                 printf 'PAUSED\\n' > \"$ACA_POSTRES_PAUSE_HIT\"\n\
                 w=0\n\
                 while [ ! -f \"$ACA_POSTRES_PAUSE_GO\" ] && [ \"$w\" -lt 750 ]; do sleep 0.02; w=$((w + 1)); done\n\
                 [ -f \"$ACA_POSTRES_PAUSE_GO\" ] || exit 1\n\
               fi\n\
               break\n\
             fi\n\
           done\n\
         fi\n\
         exec \"$ACA_POSTRES_REAL_TMUX\" \"$@\"\n",
    );
    std::fs::set_permissions(&pause_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let paused_path = format!("{}:{orig_path}", pause_dir.display());

    sb.aca(&["group", "create", "g_target"]);
    sb.aca(&["group", "create", "g_sender"]);
    sb.aca(&["group", "create", "g_child"]);
    let sender = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_sender", "--hold"]);

    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    let set_vis = |group: &str, vis: &str| {
        db.execute_batch("CREATE TABLE IF NOT EXISTS group_visibility(path TEXT PRIMARY KEY, visibility TEXT NOT NULL);")
            .unwrap();
        db.execute(
            "INSERT INTO group_visibility(path, visibility) VALUES (?1, ?2) \
             ON CONFLICT(path) DO UPDATE SET visibility = excluded.visibility",
            [group, vis],
        )
        .unwrap();
    };
    let reset_groups = || {
        for g in ["g_target", "g_sender", "g_child"] {
            set_vis(g, "share");
        }
    };
    let set_cc_mode = |id: &str, mode: &str, pane: &str| {
        write(&sb.home.join(format!("cc-mode-{id}")), mode);
        if mode == "draft" {
            assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENT-DRAFT")));
        } else {
            assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENT-DRAFT")));
        }
    };
    let set_agy_mode = |id: &str, mode: &str, pane: &str| {
        write(&sb.home.join(format!("agy-mode-{id}")), mode);
        if mode == "draft" {
            assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENTDRAFT")));
        } else {
            assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENTDRAFT")));
        }
    };
    let restricted_diag_for = |caller: &str, target: &str, mid: &str| -> Value {
        let out = sb.as_session(caller, &["inbox", target, "--diag", "--id", mid, "--json"], "");
        assert!(out.status.success(), "diag stderr={}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let run_deliver_paused_on_post_reserved_list_panes = |sid: &str, revoke_group: &str| {
        struct PausedPostresGuard {
            child: Option<std::process::Child>,
            go: PathBuf,
        }
        impl Drop for PausedPostresGuard {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.go, "1");
                if let Some(mut c) = self.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let diag_file = sb.home.join(format!("state/inbox/{sid}.diag.jsonl"));
        let start_line = std::fs::read_to_string(&diag_file).map(|s| s.lines().count() + 1).unwrap_or(1);
        let arm = sb.home.join(format!("arm-{sid}"));
        let hit = sb.home.join(format!("hit-{sid}"));
        let go = sb.home.join(format!("go-{sid}"));
        let _ = std::fs::remove_file(&hit);
        let _ = std::fs::remove_file(&go);
        write(&arm, "1");
        let child = sb
            .cmd()
            .args(["inbox", "deliver", sid])
            .env("PATH", &paused_path)
            .env("ACA_POSTRES_REAL_TMUX", &real_tmux)
            .env("ACA_POSTRES_PAUSE_ARM", &arm)
            .env("ACA_POSTRES_PAUSE_HIT", &hit)
            .env("ACA_POSTRES_PAUSE_GO", &go)
            .env("ACA_POSTRES_DIAG_FILE", &diag_file)
            .env("ACA_POSTRES_DIAG_START", start_line.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut guard = PausedPostresGuard { child: Some(child), go: go.clone() };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !hit.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(hit.exists(), "post-reserved list-panes pause did not trigger for {sid}");
        set_vis(revoke_group, "private");
        write(&go, "1");
        let out = guard.child.take().unwrap().wait_with_output().unwrap();
        assert!(out.status.success(), "deliver failed: {}", String::from_utf8_lossy(&out.stderr));
    };

    // 1. Claude Type: regular msg + turn.done notice + parent visibility revocation.
    for kind in ["regular", "notice", "parent_vis"] {
        reset_groups();
        let cc = if kind == "parent_vis" {
            sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "--parent", &sender, "-t", "cc-postres-pv"])
        } else {
            sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "-t", &format!("cc-postres-{kind}")])
        };
        let cc_pane = sb.pane(&cc);
        let cc_typed = sb.home.join(format!("cc-typed-{cc}"));
        assert!(sb.until(|| cc_typed.exists()));
        std::thread::sleep(Duration::from_millis(120));
        sb.hook_as("claude", &cc, &cc_pane, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{cc}","source":"startup"}}"#));
        set_cc_mode(&cc, "draft", &cc_pane);
        let mut child_id = None;
        let revoke_g = match kind {
            "regular" => {
                assert!(sb.as_session(&sender, &["msg", &cc, "POSTRES-CC-REG-REVOKED"], "").status.success());
                "g_target"
            }
            "notice" => {
                let ch = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_child", "--parent", &cc, "--notify", "done"]);
                sb.hook_as("claude", &ch, &sb.pane(&ch), r#"{"hook_event_name":"Stop","session_id":"cpost","last_assistant_message":"POSTRES-CC-NOTICE-REVOKED"}"#);
                assert!(sb.until(|| sb.json(&["inbox", &cc, "--json"]).as_array().unwrap().iter().any(|m| m["kind"] == "notice")));
                std::thread::sleep(Duration::from_millis(200));
                child_id = Some(ch);
                "g_child"
            }
            _ => {
                assert!(sb.as_session(&sender, &["msg", &cc, "POSTRES-CC-PARENT-VIS"], "").status.success());
                "g_sender"
            }
        };
        let mid = sb.json(&["inbox", &cc, "--json"])[0]["id"].as_str().unwrap().to_string();
        set_cc_mode(&cc, "clean", &cc_pane);
        run_deliver_paused_on_post_reserved_list_panes(&cc, revoke_g);
        let typed = std::fs::read_to_string(&cc_typed).unwrap_or_default();
        let diag = sb.json(&["inbox", &cc, "--diag", "--id", &mid, "--json"]);
        let phases: Vec<&str> = diag[0]["events"].as_array().unwrap().iter().map(|e| e["phase"].as_str().unwrap()).collect();
        assert!(phases.contains(&"rolled_back"), "cc/{kind}: missing rolled_back in {diag}");
        assert!(
            diag[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "rolled_back" && e["error_class"] == "acl_revoked"),
            "cc/{kind}: missing acl_revoked in {diag}"
        );
        if kind == "parent_vis" {
            // One-way visibility allows pass 2 to deliver WITHOUT stale parent attribution.
            assert!(typed.contains("POSTRES-CC-PARENT-VIS"), "cc/parent_vis: {typed}");
            assert!(!typed.contains("派你干活的会话"), "cc/parent_vis leaked stale parent wording: {typed}");
        } else {
            assert!(typed.is_empty(), "cc/{kind} pasted {} B after post-reserved list-panes revocation: {typed}", typed.len());
            assert_eq!(sb.json(&["inbox", &cc, "--json"])[0]["stage"], "pending", "cc/{kind}");
            assert_eq!(restricted_diag_for(&cc, &cc, &mid), serde_json::json!([]));
        }
        if let Some(ch) = child_id {
            sb.aca(&["rm", &ch]);
        }
        sb.aca(&["rm", &cc]);
    }

    // 2. Codex Queue: regular msg + turn.done notice + parent visibility revocation.
    let cx_daemon_dir = sb.home.join("codex-home/app-server-daemon");
    std::fs::create_dir_all(&cx_daemon_dir).unwrap();
    let dlock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(cx_daemon_dir.join("daemon.lock"))
        .unwrap();
    for kind in ["regular", "notice", "parent_vis"] {
        reset_groups();
        let cx = if kind == "parent_vis" {
            sb.aca(&["new", "fcx", &sb.proj(), "-g", "g_target", "--parent", &sender, "-t", "cx-postres-pv"])
        } else {
            sb.aca(&["new", "fcx", &sb.proj(), "-g", "g_target", "-t", &format!("cx-postres-{kind}")])
        };
        let cx_pane = sb.pane(&cx);
        sb.hook_as("codex", &cx, &cx_pane, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"th-{cx}","source":"startup"}}"#));
        let spawns_before = sb.queued().matches("----\n").count();
        dlock.lock().unwrap();
        let mut child_id = None;
        let revoke_g = match kind {
            "regular" => {
                assert!(sb.as_session(&sender, &["msg", &cx, "POSTRES-CX-REG-REVOKED"], "").status.success());
                "g_target"
            }
            "notice" => {
                let ch = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_child", "--parent", &cx, "--notify", "done"]);
                sb.hook_as("claude", &ch, &sb.pane(&ch), r#"{"hook_event_name":"Stop","session_id":"cpostx","last_assistant_message":"POSTRES-CX-NOTICE-REVOKED"}"#);
                assert!(sb.until(|| sb.json(&["inbox", &cx, "--json"]).as_array().unwrap().iter().any(|m| m["kind"] == "notice")));
                std::thread::sleep(Duration::from_millis(200));
                child_id = Some(ch);
                "g_child"
            }
            _ => {
                assert!(sb.as_session(&sender, &["msg", &cx, "POSTRES-CX-PARENT-VIS"], "").status.success());
                "g_sender"
            }
        };
        let mid = sb.json(&["inbox", &cx, "--json"])[0]["id"].as_str().unwrap().to_string();
        dlock.unlock().unwrap();
        run_deliver_paused_on_post_reserved_list_panes(&cx, revoke_g);
        let spawns_after = sb.queued().matches("----\n").count();
        let diag = sb.json(&["inbox", &cx, "--diag", "--id", &mid, "--json"]);
        assert!(
            diag[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "rolled_back" && e["error_class"] == "acl_revoked"),
            "cx/{kind}: missing rolled_back/acl_revoked in {diag}"
        );
        if kind == "parent_vis" {
            assert_eq!(spawns_after, spawns_before + 1, "cx/parent_vis should enqueue once on pass 2");
            let last_block = sb.queued().split_terminator("----\n").last().unwrap().to_string();
            assert!(last_block.contains("POSTRES-CX-PARENT-VIS"), "{last_block}");
            assert!(!last_block.contains("派你干活的会话"), "cx/parent_vis leaked stale parent wording: {last_block}");
        } else {
            assert_eq!(spawns_after, spawns_before, "cx/{kind} spawned after post-reserved list-panes revocation");
            assert_eq!(sb.json(&["inbox", &cx, "--json"])[0]["stage"], "pending", "cx/{kind}");
            assert_eq!(restricted_diag_for(&cx, &cx, &mid), serde_json::json!([]));
        }
        if let Some(ch) = child_id {
            sb.aca(&["rm", &ch]);
        }
        sb.aca(&["rm", &cx]);
    }

    // 3. agy Type: regular msg + turn.done notice.
    for kind in ["regular", "notice"] {
        reset_groups();
        let ag = sb.aca(&["new", "mockagy", &sb.proj(), "-g", "g_target", "-t", &format!("ag-postres-{kind}")]);
        let ag_pane = sb.pane(&ag);
        let ag_typed = sb.home.join(format!("agy-typed-{ag}"));
        assert!(sb.until(|| ag_typed.exists()));
        std::thread::sleep(Duration::from_millis(120));
        db.execute("update sessions set conv=?1 where id=?2", [&format!("conv-{ag}"), &ag]).unwrap();
        set_agy_mode(&ag, "draft", &ag_pane);
        let mut child_id = None;
        let revoke_g = if kind == "regular" {
            assert!(sb.as_session(&sender, &["msg", &ag, "POSTRES-AGY-REG-REVOKED"], "").status.success());
            "g_target"
        } else {
            let ch = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_child", "--parent", &ag, "--notify", "done"]);
            sb.hook_as("claude", &ch, &sb.pane(&ch), r#"{"hook_event_name":"Stop","session_id":"cposta","last_assistant_message":"POSTRES-AGY-NOTICE-REVOKED"}"#);
            assert!(sb.until(|| sb.json(&["inbox", &ag, "--json"]).as_array().unwrap().iter().any(|m| m["kind"] == "notice")));
            std::thread::sleep(Duration::from_millis(200));
            child_id = Some(ch);
            "g_child"
        };
        let mid = sb.json(&["inbox", &ag, "--json"])[0]["id"].as_str().unwrap().to_string();
        set_agy_mode(&ag, "clean", &ag_pane);
        run_deliver_paused_on_post_reserved_list_panes(&ag, revoke_g);
        let typed = std::fs::read(&ag_typed).unwrap_or_default();
        assert!(typed.is_empty(), "agy/{kind} pasted {} B after post-reserved list-panes revocation", typed.len());
        assert_eq!(sb.json(&["inbox", &ag, "--json"])[0]["stage"], "pending", "agy/{kind}");
        let diag = sb.json(&["inbox", &ag, "--diag", "--id", &mid, "--json"]);
        assert!(
            diag[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "rolled_back" && e["error_class"] == "acl_revoked"),
            "agy/{kind}: missing rolled_back/acl_revoked in {diag}"
        );
        assert_eq!(restricted_diag_for(&ag, &ag, &mid), serde_json::json!([]));
        if let Some(ch) = child_id {
            sb.aca(&["rm", &ch]);
        }
        sb.aca(&["rm", &ag]);
    }

    // 4. Single-phase Bell: hold `run/<id>.lock` before `inbox take` reads ACL or commits `got`;
    //    confirm `inbox_heads` has 0 new `got` AND stderr is 0 B while locked, commit group `private`,
    //    release `run/<id>.lock` across all 4 scenarios:
    //    (a) regular cross-group msg, (b) child turn.done notice, (c) parent visibility revocation, (d) mixed batch.
    let run_bell_run_lock_race = |sid: &str, take_payload: &str, watch_mid: &str, revoke_group: &str| -> (Option<i32>, String) {
        let run_lock_path = sb.home.join(format!("state/run/{sid}.lock"));
        std::fs::create_dir_all(run_lock_path.parent().unwrap()).unwrap();
        let rl = std::fs::OpenOptions::new().create(true).append(true).open(&run_lock_path).unwrap();
        rl.lock().unwrap();
        let stderr_path = sb.home.join(format!("bell-stderr-{sid}-{watch_mid}"));
        let stderr_file = std::fs::File::create(&stderr_path).unwrap();
        let mut child = sb
            .cmd()
            .args(["inbox", "take"])
            .env("ACA_SESSION_ID", sid)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(stderr_file))
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(take_payload.as_bytes()).unwrap();
        }
        std::thread::sleep(Duration::from_millis(80));
        let head_while_locked: Option<String> = db
            .query_row("select ledger from inbox_heads where session=?1", [sid], |r| r.get(0))
            .ok();
        assert!(
            !head_while_locked.as_deref().is_some_and(|h| h.contains(watch_mid)),
            "bell take committed got for {watch_mid} before run/<id>.lock was released: {head_while_locked:?}"
        );
        assert_eq!(
            std::fs::metadata(&stderr_path).unwrap().len(),
            0,
            "bell take wrote stderr before run/<id>.lock was released"
        );
        set_vis(revoke_group, "private");
        rl.unlock().unwrap();
        let status = child.wait().unwrap();
        let err_text = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        (status.code(), err_text)
    };

    for kind in ["regular", "notice", "parent_vis", "mixed"] {
        reset_groups();
        let bl = if kind == "parent_vis" {
            sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "--parent", &sender, "-t", "bl-postres-pv"])
        } else {
            sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "-t", &format!("bl-postres-{kind}")])
        };
        let bl_pane = sb.pane(&bl);
        assert!(sb.until(|| sb.home.join(format!("cc-typed-{bl}")).exists()));
        std::thread::sleep(Duration::from_millis(120));
        let start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{bl}","source":"startup"}}"#);
        sb.hook_as("claude", &bl, &bl_pane, &start);
        let w = sb.as_session(&bl, &["inbox", "watch"], &start);
        assert!(w.status.success());
        let bell_path = serde_json::from_slice::<Value>(&w.stdout).unwrap()["hookSpecificOutput"]["watchPaths"][0]
            .as_str()
            .unwrap()
            .to_string();
        let take_payload = format!(r#"{{"hook_event_name":"FileChanged","file_path":"{bell_path}","event":"change"}}"#);
        assert!(sb.as_session(&sender, &["msg", &bl, "POSTRES-BELL-SEED"], "").status.success());
        assert_eq!(sb.as_session(&bl, &["inbox", "take"], &take_payload).status.code(), Some(2));

        let mut child_id = None;
        let mut valid_id = None;
        let (target_mid, revoke_g) = match kind {
            "regular" => {
                assert!(sb.as_session(&sender, &["msg", &bl, "POSTRES-BELL-REG-REVOKED"], "").status.success());
                let mid = sb.json(&["inbox", &bl, "--json"])[1]["id"].as_str().unwrap().to_string();
                (mid, "g_target")
            }
            "notice" => {
                let ch = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_child", "--parent", &bl, "--notify", "done"]);
                sb.hook_as("claude", &ch, &sb.pane(&ch), r#"{"hook_event_name":"Stop","session_id":"cpostb","last_assistant_message":"POSTRES-BELL-NOTICE-REVOKED"}"#);
                assert!(sb.until(|| sb.json(&["inbox", &bl, "--json"]).as_array().unwrap().iter().any(|m| m["kind"] == "notice")));
                let mid = sb.json(&["inbox", &bl, "--json"])[1]["id"].as_str().unwrap().to_string();
                child_id = Some(ch);
                (mid, "g_child")
            }
            "parent_vis" => {
                assert!(sb.as_session(&sender, &["msg", &bl, "POSTRES-BELL-PARENT-VIS"], "").status.success());
                let mid = sb.json(&["inbox", &bl, "--json"])[1]["id"].as_str().unwrap().to_string();
                (mid, "g_sender")
            }
            _ => {
                assert!(sb.as_session(&sender, &["msg", &bl, "POSTRES-BELL-MIX-REVOKED"], "").status.success());
                let peer = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_target", "--hold"]);
                assert!(sb.as_session(&peer, &["msg", &bl, "POSTRES-BELL-MIX-VALID"], "").status.success());
                child_id = Some(peer);
                let arr = sb.json(&["inbox", &bl, "--json"]);
                let rev_mid = arr[1]["id"].as_str().unwrap().to_string();
                let val_mid = arr[2]["id"].as_str().unwrap().to_string();
                valid_id = Some(val_mid);
                (rev_mid, "g_target")
            }
        };

        let (rc, stderr_text) = run_bell_run_lock_race(&bl, &take_payload, &target_mid, revoke_g);
        let inbox_after = sb.json(&["inbox", &bl, "--json"]);
        let stage_of = |id: &str| {
            inbox_after
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == id)
                .unwrap()["stage"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let delivered_events: Vec<Value> = sb
            .aca(&["events", "-n", "100", "--json"])
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|ev| ev["event"] == "message.delivered" || ev["type"] == "message.delivered")
            .collect();
        let has_delivered_event = |mid: &str| {
            delivered_events
                .iter()
                .any(|ev| ev["data"]["id"].as_str() == Some(mid) || ev["id"].as_str() == Some(mid))
        };

        match kind {
            "regular" | "notice" => {
                assert_eq!(rc, Some(0), "bell/{kind}: stderr={stderr_text}");
                assert!(stderr_text.is_empty(), "bell/{kind} leaked stderr: {stderr_text}");
                assert_eq!(stage_of(&target_mid), "pending", "bell/{kind} was wrongly marked got");
                assert_eq!(restricted_diag_for(&bl, &bl, &target_mid), serde_json::json!([]));
                assert!(!has_delivered_event(&target_mid), "bell/{kind} emitted message.delivered for revoked msg: {delivered_events:?}");
            }
            "parent_vis" => {
                assert_eq!(rc, Some(2), "bell/parent_vis: stderr={stderr_text}");
                assert!(stderr_text.contains("POSTRES-BELL-PARENT-VIS"), "{stderr_text}");
                assert!(!stderr_text.contains("派你干活的会话交代的"), "bell/parent_vis leaked stale parent hint: {stderr_text}");
                assert_eq!(stage_of(&target_mid), "got");
            }
            _ => {
                let vid = valid_id.as_ref().unwrap();
                assert_eq!(rc, Some(2), "bell/mixed: stderr={stderr_text}");
                assert!(stderr_text.contains("POSTRES-BELL-MIX-VALID"), "bell/mixed starved valid msg: {stderr_text}");
                assert!(!stderr_text.contains("POSTRES-BELL-MIX-REVOKED"), "bell/mixed leaked revoked msg: {stderr_text}");
                assert_eq!(stage_of(&target_mid), "pending", "bell/mixed revoked must remain pending");
                assert_eq!(stage_of(vid), "got", "bell/mixed valid must be got");
                assert_eq!(restricted_diag_for(&bl, &bl, &target_mid), serde_json::json!([]));
                assert!(!has_delivered_event(&target_mid), "bell/mixed emitted message.delivered for revoked msg: {delivered_events:?}");
            }
        }
        if let Some(ch) = child_id {
            sb.aca(&["rm", &ch]);
        }
        sb.aca(&["rm", &bl]);
    }
}

#[cfg(unix)]
#[test]
fn mail_revoked_at_the_output_boundary_is_never_delivered() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let Some(sb) = Sandbox::new("out-boundary") else { return };
    sb.screen_tools();
    write(
        &sb.home.join("fake_cc.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nppid=$$\n(\n  \
             mf='{home}/cc-mode-'\"$ACA_SESSION_ID\"\n  \
             while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
               if [ -f \"$mf\" ]; then\n      \
                 m=$(cat \"$mf\")\n      \
                 rm -f \"$mf\"\n      \
                 if [ \"$m\" = draft ]; then\n        \
                   printf '\\033[2J\\033[H❯ UNSENT-DRAFT\\r\\n'\n      \
                 else\n        \
                   printf '\\033[2J\\033[H❯ \\r\\n'\n      \
                 fi\n    \
               fi\n    \
               sleep 0.02\n  \
             done\n\
             ) &\nexec /bin/cat > '{home}/cc-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("fake_agy.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\nppid=$$\n(\n  \
             mf='{home}/agy-mode-'\"$ACA_SESSION_ID\"\n  \
             while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
               if [ -f \"$mf\" ]; then\n      \
                 m=$(cat \"$mf\")\n      \
                 rm -f \"$mf\"\n      \
                 if [ \"$m\" = draft ]; then\n        \
                   printf '\\033[2J\\033[Hdraft\\r\\n> UNSENTDRAFT\\r\\n? for shortcuts\\r\\n'\n      \
                 else\n        \
                   printf '\\033[2J\\033[Hclean\\r\\n> \\r\\n? for shortcuts\\r\\n'\n      \
                 fi\n    \
               fi\n    \
               sleep 0.02\n  \
             done\n\
             ) &\nexec /bin/cat > '{home}/agy-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    write(
        &cfg,
        &format!(
            "{base}\n[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n\n[tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n",
            sb.home.join("fake_cc.sh").display(),
            sb.home.join("fake_agy.sh").display(),
        ),
    );

    // Parameterized tmux pause wrapper targeting post-reserved `display-message` (#{pane_in_mode}),
    // `set-buffer` / `load-buffer` (pauses BEFORE or AFTER staging the buffer right before `before_emit` & `paste-buffer`),
    // or `list-panes` (for Codex Queue promotion boundary).
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let real_tmux = orig_path
        .split(':')
        .map(|d| PathBuf::from(d).join("tmux"))
        .find(|p| p.is_file())
        .expect("tmux in PATH");
    let pause_dir = sb.home.join("tmux-out-pause-bin");
    std::fs::create_dir_all(&pause_dir).unwrap();
    let pause_tmux = pause_dir.join("tmux");
    write(
        &pause_tmux,
        "#!/bin/sh\n\
         match=0\n\
         if [ -n \"$ACA_OUTB_PAUSE_ARM\" ] && [ -f \"$ACA_OUTB_PAUSE_ARM\" ]; then\n\
           has_sub=0\n\
           has_inmode=0\n\
           for a in \"$@\"; do\n\
             if [ \"$a\" = \"$ACA_OUTB_PAUSE_SUBCMD\" ]; then has_sub=1; fi\n\
             if [ \"$ACA_OUTB_PAUSE_SUBCMD\" = \"buffer-stage\" ] && { [ \"$a\" = \"set-buffer\" ] || [ \"$a\" = \"load-buffer\" ]; }; then has_sub=1; fi\n\
             if [ \"$a\" = \"#{pane_in_mode}\" ]; then has_inmode=1; fi\n\
           done\n\
           if [ \"$has_sub\" = 1 ]; then\n\
             if [ \"$ACA_OUTB_PAUSE_SUBCMD\" != \"display-message\" ] || [ \"$has_inmode\" = 1 ]; then\n\
               if [ -f \"$ACA_OUTB_DIAG_FILE\" ] && tail -n +\"$ACA_OUTB_DIAG_START\" \"$ACA_OUTB_DIAG_FILE\" 2>/dev/null | grep -q '\"phase\":\"reserved\"'; then\n\
                 match=1\n\
               fi\n\
             fi\n\
           fi\n\
         fi\n\
         if [ \"$match\" = 1 ] && [ \"$ACA_OUTB_PAUSE_AFTER\" = \"1\" ]; then\n\
           \"$ACA_OUTB_REAL_TMUX\" \"$@\"\n\
           rc=$?\n\
           rm -f \"$ACA_OUTB_PAUSE_ARM\"\n\
           printf 'PAUSED\\n' > \"$ACA_OUTB_PAUSE_HIT\"\n\
           w=0\n\
           while [ ! -f \"$ACA_OUTB_PAUSE_GO\" ] && [ \"$w\" -lt 750 ]; do sleep 0.02; w=$((w + 1)); done\n\
           [ -f \"$ACA_OUTB_PAUSE_GO\" ] || exit 1\n\
           exit $rc\n\
         elif [ \"$match\" = 1 ]; then\n\
           rm -f \"$ACA_OUTB_PAUSE_ARM\"\n\
           printf 'PAUSED\\n' > \"$ACA_OUTB_PAUSE_HIT\"\n\
           w=0\n\
           while [ ! -f \"$ACA_OUTB_PAUSE_GO\" ] && [ \"$w\" -lt 750 ]; do sleep 0.02; w=$((w + 1)); done\n\
           [ -f \"$ACA_OUTB_PAUSE_GO\" ] || exit 1\n\
         fi\n\
         exec \"$ACA_OUTB_REAL_TMUX\" \"$@\"\n",
    );
    std::fs::set_permissions(&pause_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let paused_path = format!("{}:{orig_path}", pause_dir.display());

    sb.aca(&["group", "create", "g_target"]);
    sb.aca(&["group", "create", "g_sender"]);
    sb.aca(&["group", "create", "g_child"]);
    let sender = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_sender", "--hold"]);

    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    let set_vis = |group: &str, vis: &str| {
        db.execute_batch("CREATE TABLE IF NOT EXISTS group_visibility(path TEXT PRIMARY KEY, visibility TEXT NOT NULL);")
            .unwrap();
        db.execute(
            "INSERT INTO group_visibility(path, visibility) VALUES (?1, ?2) \
             ON CONFLICT(path) DO UPDATE SET visibility = excluded.visibility",
            [group, vis],
        )
        .unwrap();
    };
    let reset_groups = || {
        for g in ["g_target", "g_sender", "g_child"] {
            set_vis(g, "share");
        }
    };
    let set_cc_mode = |id: &str, mode: &str, pane: &str| {
        write(&sb.home.join(format!("cc-mode-{id}")), mode);
        if mode == "draft" {
            assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENT-DRAFT")));
        } else {
            assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENT-DRAFT")));
        }
    };
    let set_agy_mode = |id: &str, mode: &str, pane: &str| {
        write(&sb.home.join(format!("agy-mode-{id}")), mode);
        if mode == "draft" {
            assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENTDRAFT")));
        } else {
            assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENTDRAFT")));
        }
    };
    let restricted_diag_for = |caller: &str, target: &str, mid: &str| -> Value {
        let out = sb.as_session(caller, &["inbox", target, "--diag", "--id", mid, "--json"], "");
        assert!(out.status.success(), "diag stderr={}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let run_deliver_paused_at = |sid: &str, subcmd: &str, after: bool, on_pause: &dyn Fn()| {
        struct PausedDeliverGuard {
            child: Option<std::process::Child>,
            go: PathBuf,
        }
        impl Drop for PausedDeliverGuard {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.go, "1");
                if let Some(mut c) = self.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let diag_file = sb.home.join(format!("state/inbox/{sid}.diag.jsonl"));
        let start_line = std::fs::read_to_string(&diag_file).map(|s| s.lines().count() + 1).unwrap_or(1);
        let tag = if after { "after" } else { "before" };
        let arm = sb.home.join(format!("outb-arm-{sid}-{subcmd}-{tag}"));
        let hit = sb.home.join(format!("outb-hit-{sid}-{subcmd}-{tag}"));
        let go = sb.home.join(format!("outb-go-{sid}-{subcmd}-{tag}"));
        let _ = std::fs::remove_file(&hit);
        let _ = std::fs::remove_file(&go);
        write(&arm, "1");
        let child = sb
            .cmd()
            .args(["inbox", "deliver", sid])
            .env("PATH", &paused_path)
            .env("ACA_OUTB_REAL_TMUX", &real_tmux)
            .env("ACA_OUTB_PAUSE_ARM", &arm)
            .env("ACA_OUTB_PAUSE_HIT", &hit)
            .env("ACA_OUTB_PAUSE_GO", &go)
            .env("ACA_OUTB_PAUSE_SUBCMD", subcmd)
            .env("ACA_OUTB_PAUSE_AFTER", if after { "1" } else { "0" })
            .env("ACA_OUTB_DIAG_FILE", &diag_file)
            .env("ACA_OUTB_DIAG_START", start_line.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut guard = PausedDeliverGuard { child: Some(child), go: go.clone() };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !hit.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(hit.exists(), "outb pause at {subcmd} did not trigger for {sid}");
        on_pause();
        write(&go, "1");
        let out = guard.child.take().unwrap().wait_with_output().unwrap();
        assert!(out.status.success(), "deliver failed: {}", String::from_utf8_lossy(&out.stderr));
    };

    // 1. Wrapped tmux pause at `display-message #{pane_in_mode}`, pre-`load-buffer`, and post-`load-buffer`
    //    across Claude Type and agy Type. Verifies 0 B PTY, `delete-buffer` scrubbed tmux buffer,
    //    `rolled_back/acl_revoked`, `stage == pending`, and pass-2 parent-hint stripping.
    for (subcmd, after) in [("display-message", false), ("buffer-stage", false), ("buffer-stage", true)] {
        for kind in ["regular", "notice", "parent_vis"] {
            reset_groups();
            let cc = if kind == "parent_vis" {
                sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "--parent", &sender, "-t", "cc-outb-pv"])
            } else {
                sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "-t", &format!("cc-outb-{kind}")])
            };
            let cc_pane = sb.pane(&cc);
            let cc_typed = sb.home.join(format!("cc-typed-{cc}"));
            assert!(sb.until(|| cc_typed.exists()));
            std::thread::sleep(Duration::from_millis(120));
            sb.hook_as("claude", &cc, &cc_pane, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{cc}","source":"startup"}}"#));
            set_cc_mode(&cc, "draft", &cc_pane);
            let mut child_id = None;
            let (secret, revoke_g) = match kind {
                "regular" => {
                    assert!(sb.as_session(&sender, &["msg", &cc, "OUTB-CC-REG-SECRET"], "").status.success());
                    ("OUTB-CC-REG-SECRET", "g_target")
                }
                "notice" => {
                    let ch = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_child", "--parent", &cc, "--notify", "done"]);
                    sb.hook_as("claude", &ch, &sb.pane(&ch), r#"{"hook_event_name":"Stop","session_id":"coutb","last_assistant_message":"OUTB-CC-NOTICE-SECRET"}"#);
                    assert!(sb.until(|| sb.json(&["inbox", &cc, "--json"]).as_array().unwrap().iter().any(|m| m["kind"] == "notice")));
                    std::thread::sleep(Duration::from_millis(200));
                    child_id = Some(ch);
                    ("OUTB-CC-NOTICE-SECRET", "g_child")
                }
                _ => {
                    assert!(sb.as_session(&sender, &["msg", &cc, "OUTB-CC-PARENT-VIS"], "").status.success());
                    ("OUTB-CC-PARENT-VIS", "g_sender")
                }
            };
            let mid = sb.json(&["inbox", &cc, "--json"])[0]["id"].as_str().unwrap().to_string();
            set_cc_mode(&cc, "clean", &cc_pane);
            run_deliver_paused_at(&cc, subcmd, after, &|| {
                if after {
                    let bufs = sb.tmux(&["list-buffers"]);
                    assert!(bufs.contains("aca-"), "expected staged aca buffer before abort: {bufs}");
                }
                set_vis(revoke_g, "private");
            });
            let bufs_after = sb.tmux(&["list-buffers"]);
            assert!(!bufs_after.contains(secret) && !bufs_after.contains("aca-"), "cc/{subcmd}/{kind} leaked tmux buffer: {bufs_after}");
            let typed = std::fs::read_to_string(&cc_typed).unwrap_or_default();
            let diag = sb.json(&["inbox", &cc, "--diag", "--id", &mid, "--json"]);
            assert!(
                diag[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "rolled_back" && e["error_class"] == "acl_revoked"),
                "cc/{subcmd}/{kind}: missing rolled_back/acl_revoked in {diag}"
            );
            if kind == "parent_vis" {
                assert!(typed.contains("OUTB-CC-PARENT-VIS"), "cc/{subcmd}/parent_vis: {typed}");
                assert!(!typed.contains("派你干活的会话"), "cc/{subcmd}/parent_vis leaked stale parent hint: {typed}");
            } else {
                assert!(typed.is_empty(), "cc/{subcmd}/{kind} pasted {} B: {typed}", typed.len());
                assert_eq!(sb.json(&["inbox", &cc, "--json"])[0]["stage"], "pending", "cc/{subcmd}/{kind}");
                assert_eq!(restricted_diag_for(&cc, &cc, &mid), serde_json::json!([]));
            }
            if let Some(ch) = child_id {
                sb.aca(&["rm", &ch]);
            }
            sb.aca(&["rm", &cc]);
        }

        for kind in ["regular", "notice"] {
            reset_groups();
            let ag = sb.aca(&["new", "mockagy", &sb.proj(), "-g", "g_target", "-t", &format!("ag-outb-{kind}")]);
            let ag_pane = sb.pane(&ag);
            let ag_typed = sb.home.join(format!("agy-typed-{ag}"));
            assert!(sb.until(|| ag_typed.exists()));
            std::thread::sleep(Duration::from_millis(120));
            db.execute("update sessions set conv=?1 where id=?2", [&format!("conv-{ag}"), &ag]).unwrap();
            set_agy_mode(&ag, "draft", &ag_pane);
            let mut child_id = None;
            let (secret, revoke_g) = if kind == "regular" {
                assert!(sb.as_session(&sender, &["msg", &ag, "OUTB-AGY-REG-SECRET"], "").status.success());
                ("OUTB-AGY-REG-SECRET", "g_target")
            } else {
                let ch = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_child", "--parent", &ag, "--notify", "done"]);
                sb.hook_as("claude", &ch, &sb.pane(&ch), r#"{"hook_event_name":"Stop","session_id":"coutba","last_assistant_message":"OUTB-AGY-NOTICE-SECRET"}"#);
                assert!(sb.until(|| sb.json(&["inbox", &ag, "--json"]).as_array().unwrap().iter().any(|m| m["kind"] == "notice")));
                std::thread::sleep(Duration::from_millis(200));
                child_id = Some(ch);
                ("OUTB-AGY-NOTICE-SECRET", "g_child")
            };
            let mid = sb.json(&["inbox", &ag, "--json"])[0]["id"].as_str().unwrap().to_string();
            set_agy_mode(&ag, "clean", &ag_pane);
            run_deliver_paused_at(&ag, subcmd, after, &|| {
                if after {
                    let bufs = sb.tmux(&["list-buffers"]);
                    assert!(bufs.contains("aca-"), "expected staged aca buffer before abort: {bufs}");
                }
                set_vis(revoke_g, "private");
            });
            let bufs_after = sb.tmux(&["list-buffers"]);
            assert!(!bufs_after.contains(secret) && !bufs_after.contains("aca-"), "agy/{subcmd}/{kind} leaked tmux buffer: {bufs_after}");
            let typed = std::fs::read(&ag_typed).unwrap_or_default();
            assert!(typed.is_empty(), "agy/{subcmd}/{kind} pasted {} B", typed.len());
            assert_eq!(sb.json(&["inbox", &ag, "--json"])[0]["stage"], "pending", "agy/{subcmd}/{kind}");
            let diag = sb.json(&["inbox", &ag, "--diag", "--id", &mid, "--json"]);
            assert!(
                diag[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "rolled_back" && e["error_class"] == "acl_revoked"),
                "agy/{subcmd}/{kind}: missing rolled_back/acl_revoked in {diag}"
            );
            assert_eq!(restricted_diag_for(&ag, &ag, &mid), serde_json::json!([]));
            if let Some(ch) = child_id {
                sb.aca(&["rm", &ch]);
            }
            sb.aca(&["rm", &ag]);
        }
    }

    // 1b. Output-boundary target identity re-check inside `before_emit`:
    //     When the same pane respawns in-place (new PID on the same `%N` pane handle) AFTER `tmux load-buffer`
    //     stages the payload and BEFORE `paste-buffer` runs, `before_emit` must detect the PID/target change,
    //     abort and delete the staged tmux buffer, write 0 B to the replacement process PTY, keep the message
    //     in `pending` (never promoting to `unconfirmed`), and record `rolled_back` (`target_changed`).
    for with_conv in [false, true] {
        reset_groups();
        let label = if with_conv { "conv" } else { "blank" };
        let ag = sb.aca(&["new", "mockagy", &sb.proj(), "-g", "g_target", "-t", &format!("ag-pidswap-{label}")]);
        let ag_pane = sb.pane(&ag);
        let ag_typed = sb.home.join(format!("agy-typed-{ag}"));
        assert!(sb.until(|| ag_typed.exists()));
        std::thread::sleep(Duration::from_millis(120));
        let orig_pid: u32 = sb
            .tmux(&["display-message", "-p", "-t", &ag_pane, "#{pane_pid}"])
            .trim()
            .parse()
            .unwrap();
        if with_conv {
            db.execute("update sessions set conv=?1 where id=?2", [&format!("conv-pidswap-{ag}"), &ag]).unwrap();
        }
        set_agy_mode(&ag, "draft", &ag_pane);
        let secret = format!("OUTB-PIDSWAP-SECRET-{label}");
        assert!(sb.as_session(&sender, &["msg", &ag, &secret], "").status.success());
        let mid = sb.json(&["inbox", &ag, "--json"])[0]["id"].as_str().unwrap().to_string();
        assert_eq!(sb.json(&["inbox", &ag, "--json"])[0]["stage"], "pending");
        set_agy_mode(&ag, "clean", &ag_pane);

        let respawn_typed = sb.home.join(format!("agy-respawn-typed-{ag}"));
        let respawn_script = sb.home.join(format!("fake_agy_respawn_{ag}.sh"));
        write(
            &respawn_script,
            &format!(
                "#!/bin/sh\nstty raw -echo\nprintf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\n\
                 exec /bin/cat > '{}'\n",
                respawn_typed.display()
            ),
        );
        std::fs::set_permissions(&respawn_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let respawn_cmd = format!("/bin/sh '{}'", respawn_script.display());

        run_deliver_paused_at(&ag, "buffer-stage", true, &|| {
            let bufs = sb.tmux(&["list-buffers"]);
            assert!(bufs.contains("aca-"), "expected staged aca buffer before PID swap: {bufs}");
            sb.tmux(&["respawn-pane", "-k", "-t", &ag_pane, &respawn_cmd]);
            assert!(sb.until(|| respawn_typed.exists()), "respawned pane process did not start");
            let new_pid: u32 = sb
                .tmux(&["display-message", "-p", "-t", &ag_pane, "#{pane_pid}"])
                .trim()
                .parse()
                .unwrap();
            assert_ne!(new_pid, orig_pid, "respawn-pane must assign a new PID on the same pane");
        });

        let bufs_after = sb.tmux(&["list-buffers"]);
        assert!(
            !bufs_after.contains(&secret) && !bufs_after.contains("aca-"),
            "pidswap/{label} leaked staged tmux buffer: {bufs_after}"
        );
        assert!(
            std::fs::read(&ag_typed).unwrap_or_default().is_empty(),
            "pidswap/{label} wrote bytes to old process capture"
        );
        assert!(
            std::fs::read(&respawn_typed).unwrap_or_default().is_empty(),
            "pidswap/{label} pasted old mail into newly respawned PID PTY!"
        );
        assert_eq!(
            sb.json(&["inbox", &ag, "--json"])[0]["stage"],
            "pending",
            "pidswap/{label} must stay pending (not unconfirmed)"
        );
        let diag = sb.json(&["inbox", &ag, "--diag", "--id", &mid, "--json"]);
        let evs = diag[0]["events"].as_array().unwrap();
        assert!(
            evs.iter().any(|e| {
                e["phase"] == "rolled_back"
                    && e["outcome"] == "held"
                    && e["effect"] == "none"
                    && e["error_class"] == "target_changed"
            }),
            "pidswap/{label} missing rolled_back/target_changed diag: {diag}"
        );
        assert!(
            !evs.iter().any(|e| e["phase"] == "reserve_failed" || e["phase"] == "target_changed_before_enter"),
            "pidswap/{label} must abort before paste rather than misclassifying or skipping only Enter: {diag}"
        );
        sb.aca(&["rm", &ag]);
    }

    // 1c. Post-SQLite-lock live pane PID re-check inside `save_checked` (`BEGIN IMMEDIATE` callback):
    //     For BOTH non-agy (`claude`) and `mockagy` (`conv`), hold a SQLite write lock so `before_emit` passes
    //     its initial `still_current()` check and blocks waiting for `BEGIN IMMEDIATE`; then respawn the same
    //     `%N` pane with a new PID BEFORE releasing the SQLite write lock. Once `save_checked` acquires the
    //     write lock, its closure must re-verify `backend::find` live PID, roll back the transaction, delete
    //     the staged tmux buffer, write 0 B to the respawned PTY, and keep the message `pending`.
    for tool in ["claude", "mockagy"] {
        reset_groups();
        let sid = sb.aca(&["new", tool, &sb.proj(), "-g", "g_target", "-t", &format!("txlock-pidswap-{tool}")]);
        let pane_id = sb.pane(&sid);
        let old_typed = if tool == "claude" {
            sb.home.join(format!("cc-typed-{sid}"))
        } else {
            sb.home.join(format!("agy-typed-{sid}"))
        };
        assert!(sb.until(|| old_typed.exists()));
        std::thread::sleep(Duration::from_millis(120));
        let orig_pid: u32 = sb
            .tmux(&["display-message", "-p", "-t", &pane_id, "#{pane_pid}"])
            .trim()
            .parse()
            .unwrap();
        if tool == "claude" {
            sb.hook_as("claude", &sid, &pane_id, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-tx-{sid}","source":"startup"}}"#));
            set_cc_mode(&sid, "draft", &pane_id);
        } else {
            db.execute("update sessions set conv=?1 where id=?2", [&format!("conv-tx-{sid}"), &sid]).unwrap();
            set_agy_mode(&sid, "draft", &pane_id);
        }
        let secret = format!("OUTB-TXLOCK-PIDSWAP-{tool}");
        assert!(sb.as_session(&sender, &["msg", &sid, &secret], "").status.success());
        let mid = sb.json(&["inbox", &sid, "--json"])[0]["id"].as_str().unwrap().to_string();
        assert_eq!(sb.json(&["inbox", &sid, "--json"])[0]["stage"], "pending");
        if tool == "claude" {
            set_cc_mode(&sid, "clean", &pane_id);
        } else {
            set_agy_mode(&sid, "clean", &pane_id);
        }

        let respawn_typed = sb.home.join(format!("{tool}-txrespawn-typed-{sid}"));
        let respawn_script = sb.home.join(format!("fake_{tool}_txrespawn_{sid}.sh"));
        let prompt_line = if tool == "claude" {
            "❯ \\r\\n"
        } else {
            "ready\\r\\n> \\r\\n? for shortcuts\\r\\n"
        };
        write(
            &respawn_script,
            &format!(
                "#!/bin/sh\nstty raw -echo\nprintf '{prompt_line}'\nexec /bin/cat > '{}'\n",
                respawn_typed.display()
            ),
        );
        std::fs::set_permissions(&respawn_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let respawn_cmd = format!("/bin/sh '{}'", respawn_script.display());

        let db_path = sb.home.join("data/aca.db");
        let (tx_locked, rx_locked) = std::sync::mpsc::channel::<()>();
        let (tx_unlock, rx_unlock) = std::sync::mpsc::channel::<()>();
        let rx_unlock_slot = std::sync::Mutex::new(Some(rx_unlock));
        let locker_holder: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);
        let swapper_holder: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);
        let socket_for_swap = sb.socket.clone();
        let pane_for_swap = pane_id.clone();
        let cmd_for_swap = respawn_cmd.clone();
        let typed_for_swap = respawn_typed.clone();

        run_deliver_paused_at(&sid, "buffer-stage", true, &|| {
            assert!(sb.tmux(&["list-buffers"]).contains("aca-"));
            let db_p = db_path.clone();
            let tx_l = tx_locked.clone();
            let rx_u = rx_unlock_slot.lock().unwrap().take().unwrap();
            let h_lock = std::thread::spawn(move || {
                let conn = rusqlite::Connection::open(&db_p).unwrap();
                conn.busy_timeout(Duration::from_secs(5)).unwrap();
                conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
                let _ = tx_l.send(());
                let _ = rx_u.recv_timeout(Duration::from_secs(3));
                conn.execute_batch("ROLLBACK;").unwrap();
            });
            rx_locked.recv_timeout(Duration::from_secs(2)).unwrap();
            *locker_holder.lock().unwrap() = Some(h_lock);

            // Once `run_deliver_paused_at` writes `go`, `deliver` enters `before_emit`, passes the initial
            // `still_current()` while `orig_pid` is still alive, and blocks inside `save_checked` waiting on
            // `BEGIN IMMEDIATE`. Wait 150ms for it to reach `BEGIN IMMEDIATE`, then swap PID and release SQLite.
            let tx_u = tx_unlock.clone();
            let sock = socket_for_swap.clone();
            let p_id = pane_for_swap.clone();
            let r_cmd = cmd_for_swap.clone();
            let r_typed = typed_for_swap.clone();
            let h_swap = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                let out = Command::new("tmux")
                    .args(["-u", "-L", &sock, "respawn-pane", "-k", "-t", &p_id, &r_cmd])
                    .output()
                    .unwrap();
                assert!(out.status.success());
                let deadline = Instant::now() + Duration::from_secs(2);
                while !r_typed.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(r_typed.exists(), "respawned process did not start while SQLite lock held");
                let pid_out = Command::new("tmux")
                    .args(["-u", "-L", &sock, "display-message", "-p", "-t", &p_id, "#{pane_pid}"])
                    .output()
                    .unwrap();
                let new_pid: u32 = String::from_utf8_lossy(&pid_out.stdout).trim().parse().unwrap();
                assert_ne!(new_pid, orig_pid);
                let _ = tx_u.send(());
            });
            *swapper_holder.lock().unwrap() = Some(h_swap);
        });
        swapper_holder.lock().unwrap().take().unwrap().join().unwrap();
        locker_holder.lock().unwrap().take().unwrap().join().unwrap();

        let bufs_after = sb.tmux(&["list-buffers"]);
        assert!(
            !bufs_after.contains(&secret) && !bufs_after.contains("aca-"),
            "txlock/{tool} leaked staged tmux buffer: {bufs_after}"
        );
        assert!(std::fs::read(&old_typed).unwrap_or_default().is_empty(), "txlock/{tool} wrote to old PTY");
        assert!(
            std::fs::read(&respawn_typed).unwrap_or_default().is_empty(),
            "txlock/{tool} pasted old mail into newly respawned PID after SQLite write lock!"
        );
        assert_eq!(sb.json(&["inbox", &sid, "--json"])[0]["stage"], "pending", "txlock/{tool} must remain pending");
        let diag = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        let evs = diag[0]["events"].as_array().unwrap();
        assert!(
            evs.iter().any(|e| {
                e["phase"] == "rolled_back"
                    && e["outcome"] == "held"
                    && e["effect"] == "none"
                    && e["error_class"] == "target_changed"
            }),
            "txlock/{tool} missing rolled_back/target_changed diag: {diag}"
        );
        sb.aca(&["rm", &sid]);
    }

    // 2. Unwrapped native tmux + SQLite BEGIN IMMEDIATE race right after `"reserved"` diag
    //    (intercepts `before_emit` promotion).
    {
        reset_groups();
        let cc = sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "-t", "cc-outb-native"]);
        let cc_pane = sb.pane(&cc);
        let cc_typed = sb.home.join(format!("cc-typed-{cc}"));
        assert!(sb.until(|| cc_typed.exists()));
        std::thread::sleep(Duration::from_millis(120));
        sb.hook_as("claude", &cc, &cc_pane, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{cc}","source":"startup"}}"#));
        set_cc_mode(&cc, "draft", &cc_pane);
        assert!(sb.as_session(&sender, &["msg", &cc, "OUTB-NATIVE-SECRET"], "").status.success());
        let mid = sb.json(&["inbox", &cc, "--json"])[0]["id"].as_str().unwrap().to_string();
        set_cc_mode(&cc, "clean", &cc_pane);

        let diag_file = sb.home.join(format!("state/inbox/{cc}.diag.jsonl"));
        let start_lines = std::fs::read_to_string(&diag_file).map(|s| s.lines().count()).unwrap_or(0);
        let db_path = sb.home.join("data/aca.db");
        let revoker = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Ok(text) = std::fs::read_to_string(&diag_file)
                    && text.lines().skip(start_lines).any(|l| l.contains("\"phase\":\"reserved\""))
                {
                    let conn = rusqlite::Connection::open(&db_path).unwrap();
                    conn.busy_timeout(Duration::from_secs(5)).unwrap();
                    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
                    conn.execute(
                        "INSERT INTO group_visibility(path, visibility) VALUES ('g_target', 'private') \
                         ON CONFLICT(path) DO UPDATE SET visibility = 'private'",
                        [],
                    )
                    .unwrap();
                    std::thread::sleep(Duration::from_millis(200));
                    conn.execute_batch("COMMIT;").unwrap();
                    return true;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            false
        });
        let out = sb.cmd().args(["inbox", "deliver", &cc]).output().unwrap();
        assert!(out.status.success(), "native deliver failed: {}", String::from_utf8_lossy(&out.stderr));
        assert!(revoker.join().unwrap(), "native revoker thread did not observe reserved diag");
        let typed = std::fs::read(&cc_typed).unwrap_or_default();
        assert!(typed.is_empty(), "native unwrapped tmux pasted {} B after revocation", typed.len());
        let bufs_after = sb.tmux(&["list-buffers"]);
        assert!(!bufs_after.contains("OUTB-NATIVE-SECRET") && !bufs_after.contains("aca-"), "native leaked buffer: {bufs_after}");
        assert_eq!(sb.json(&["inbox", &cc, "--json"])[0]["stage"], "pending");
        assert_eq!(restricted_diag_for(&cc, &cc, &mid), serde_json::json!([]));
        sb.aca(&["rm", &cc]);
    }

    // 3. Codex Queue recoverable `preparing_ids` under SQLite 3.5s busy timeout at `promote_queue_checked` —
    //    0 spawn, stays `pending` (NEVER stranded in `unconfirmed`), then succeeds cleanly after lock release.
    {
        reset_groups();
        let cx_daemon_dir = sb.home.join("codex-home/app-server-daemon");
        std::fs::create_dir_all(&cx_daemon_dir).unwrap();
        let dlock = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(cx_daemon_dir.join("daemon.lock"))
            .unwrap();
        let cx = sb.aca(&["new", "fcx", &sb.proj(), "-g", "g_target", "-t", "cx-outb-timeout"]);
        let cx_pane = sb.pane(&cx);
        sb.hook_as("codex", &cx, &cx_pane, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"th-{cx}","source":"startup"}}"#));
        let spawns_before = sb.queued().matches("----\n").count();
        dlock.lock().unwrap();
        assert!(sb.as_session(&sender, &["msg", &cx, "OUTB-CX-RECOVERABLE"], "").status.success());
        let mid = sb.json(&["inbox", &cx, "--json"])[0]["id"].as_str().unwrap().to_string();
        dlock.unlock().unwrap();

        let db_path = sb.home.join("data/aca.db");
        let (tx_locked, rx_locked) = std::sync::mpsc::channel::<()>();
        let locker_holder: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);
        run_deliver_paused_at(&cx, "list-panes", false, &|| {
            let db_p = db_path.clone();
            let tx = tx_locked.clone();
            let h = std::thread::spawn(move || {
                let conn = rusqlite::Connection::open(&db_p).unwrap();
                conn.busy_timeout(Duration::from_secs(5)).unwrap();
                conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
                let _ = tx.send(());
                std::thread::sleep(Duration::from_millis(3600));
                conn.execute_batch("ROLLBACK;").unwrap();
            });
            rx_locked.recv_timeout(Duration::from_secs(2)).unwrap();
            *locker_holder.lock().unwrap() = Some(h);
        });
        locker_holder.lock().unwrap().take().unwrap().join().unwrap();
        assert_eq!(sb.queued().matches("----\n").count(), spawns_before, "cx timeout must produce 0 spawn");
        assert_eq!(
            sb.json(&["inbox", &cx, "--json"])[0]["stage"],
            "pending",
            "recoverable preparing_ids must remain pending even when promote + clear_preparing hit SQLite busy timeout"
        );
        let diag = sb.json(&["inbox", &cx, "--diag", "--id", &mid, "--json"]);
        assert!(
            diag[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "reserve_failed"),
            "expected reserve_failed diag on promote timeout: {diag}"
        );
        // Once SQLite lock is gone, next deliver cleanly enqueues the message.
        sb.aca(&["inbox", "deliver", &cx]);
        assert_eq!(sb.queued().matches("----\n").count(), spawns_before + 1, "cx recovery deliver must enqueue cleanly");
        assert_eq!(sb.json(&["inbox", &cx, "--json"])[0]["stage"], "queued");
        sb.aca(&["rm", &cx]);
    }

    // 4. Bell single-phase output boundary:
    //    (a) Holding BOTH `events.lock` AND `.diag.lock` does NOT stall stderr flush.
    //    (b) Unix FIFO hardening on `run/<id>.lock`, `events.lock`, `events.jsonl` never blocks.
    {
        reset_groups();
        let bl = sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "-t", "bl-outb-locks"]);
        let bl_pane = sb.pane(&bl);
        assert!(sb.until(|| sb.home.join(format!("cc-typed-{bl}")).exists()));
        std::thread::sleep(Duration::from_millis(120));
        let start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{bl}","source":"startup"}}"#);
        sb.hook_as("claude", &bl, &bl_pane, &start);
        let w = sb.as_session(&bl, &["inbox", "watch"], &start);
        assert!(w.status.success());
        let bell_path = serde_json::from_slice::<Value>(&w.stdout).unwrap()["hookSpecificOutput"]["watchPaths"][0]
            .as_str()
            .unwrap()
            .to_string();
        let take_payload = format!(r#"{{"hook_event_name":"FileChanged","file_path":"{bell_path}","event":"change"}}"#);

        // (a) Hold BOTH `.diag.lock` and `events.lock`: stderr MUST flush BEFORE unlocking either.
        assert!(sb.as_session(&sender, &["msg", &bl, "OUTB-BELL-NO-LOCK-STALL"], "").status.success());
        let mid = sb.json(&["inbox", &bl, "--json"])[0]["id"].as_str().unwrap().to_string();
        let diag_lock_path = sb.home.join(format!("state/inbox/{bl}.diag.lock"));
        let events_lock_path = sb.home.join("state/events.lock");
        std::fs::create_dir_all(diag_lock_path.parent().unwrap()).unwrap();
        let dl = std::fs::OpenOptions::new().create(true).append(true).open(&diag_lock_path).unwrap();
        let el = std::fs::OpenOptions::new().create(true).append(true).open(&events_lock_path).unwrap();
        dl.lock().unwrap();
        el.lock().unwrap();
        let stderr_path = sb.home.join(format!("outb-bell-nostall-{bl}"));
        let stderr_file = std::fs::File::create(&stderr_path).unwrap();
        let mut child = sb
            .cmd()
            .args(["inbox", "take"])
            .env("ACA_SESSION_ID", &bl)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(stderr_file))
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(take_payload.as_bytes()).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut flushed_while_locked = false;
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&stderr_path)
                && text.contains("OUTB-BELL-NO-LOCK-STALL")
            {
                flushed_while_locked = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            flushed_while_locked,
            "stderr must flush IMMEDIATELY after SQLite COMMIT without waiting on .diag.lock or events.lock"
        );
        let head: String = db
            .query_row("select ledger from inbox_heads where session=?1", [&bl], |r| r.get(0))
            .unwrap();
        assert!(head.contains(&mid), "inbox_heads must already contain {mid}: {head}");
        dl.unlock().unwrap();
        el.unlock().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(2));

        // (b) FIFO hardening on `run/<id>.lock`, `events.lock`, and `events.jsonl`.
        let mkfifo = |p: &std::path::Path| {
            let _ = std::fs::remove_file(p);
            assert!(std::process::Command::new("mkfifo").arg(p).output().unwrap().status.success());
        };
        let run_lock_path = sb.home.join(format!("state/run/{bl}.lock"));
        assert!(sb.as_session(&sender, &["msg", &bl, "OUTB-BELL-FIFO-RUNLOCK"], "").status.success());
        let fifo_mid = sb.json(&["inbox", &bl, "--json"])[1]["id"].as_str().unwrap().to_string();
        mkfifo(&run_lock_path);
        let t0 = Instant::now();
        let out = sb.as_session(&bl, &["inbox", "take"], &take_payload);
        assert!(t0.elapsed() < Duration::from_millis(500), "FIFO on run.lock blocked: {:?}", t0.elapsed());
        assert_eq!(out.status.code(), Some(1), "FIFO on run.lock must fail cleanly");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("OUTB-BELL-FIFO-RUNLOCK"));
        assert_eq!(sb.json(&["inbox", &bl, "--json"])[1]["stage"], "pending", "FIFO run.lock must not commit got");
        let _ = std::fs::remove_file(&run_lock_path);

        // `events.lock` FIFO -> non-blocking, still delivers & exits 2.
        mkfifo(&events_lock_path);
        let t1 = Instant::now();
        let out2 = sb.as_session(&bl, &["inbox", "take"], &take_payload);
        assert!(t1.elapsed() < Duration::from_millis(500), "FIFO on events.lock blocked: {:?}", t1.elapsed());
        assert_eq!(out2.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out2.stderr).contains("OUTB-BELL-FIFO-RUNLOCK"));
        assert_eq!(
            sb.json(&["inbox", &bl, "--json"]).as_array().unwrap().iter().find(|m| m["id"] == fifo_mid).unwrap()["stage"],
            "got"
        );
        let _ = std::fs::remove_file(&events_lock_path);

        // `events.jsonl` FIFO -> non-blocking, still delivers & exits 2.
        let events_log_path = sb.home.join("state/events.jsonl");
        assert!(sb.as_session(&sender, &["msg", &bl, "OUTB-BELL-FIFO-EVLOG"], "").status.success());
        mkfifo(&events_log_path);
        let t2 = Instant::now();
        let out3 = sb.as_session(&bl, &["inbox", "take"], &take_payload);
        assert!(t2.elapsed() < Duration::from_millis(500), "FIFO on events.jsonl blocked: {:?}", t2.elapsed());
        assert_eq!(out3.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out3.stderr).contains("OUTB-BELL-FIFO-EVLOG"));
        let _ = std::fs::remove_file(&events_log_path);
        sb.aca(&["rm", &bl]);
    }

    // 5. Mixed valid + revoked Bell batch under 3.5s SQLite BEGIN IMMEDIATE write lock timeout:
    //    first `inbox take` exits 1 with 0 B payload, BOTH messages remain `pending`, and subsequent
    //    `inbox take` after lock release delivers the valid msg cleanly.
    {
        reset_groups();
        let bl = sb.aca(&["new", "claude", &sb.proj(), "-g", "g_target", "-t", "bl-outb-mixtx"]);
        let bl_pane = sb.pane(&bl);
        assert!(sb.until(|| sb.home.join(format!("cc-typed-{bl}")).exists()));
        std::thread::sleep(Duration::from_millis(120));
        let start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{bl}","source":"startup"}}"#);
        sb.hook_as("claude", &bl, &bl_pane, &start);
        let w = sb.as_session(&bl, &["inbox", "watch"], &start);
        assert!(w.status.success());
        let bell_path = serde_json::from_slice::<Value>(&w.stdout).unwrap()["hookSpecificOutput"]["watchPaths"][0]
            .as_str()
            .unwrap()
            .to_string();
        let take_payload = format!(r#"{{"hook_event_name":"FileChanged","file_path":"{bell_path}","event":"change"}}"#);
        assert!(sb.as_session(&sender, &["msg", &bl, "OUTB-MIXTX-SEED"], "").status.success());
        assert_eq!(sb.as_session(&bl, &["inbox", "take"], &take_payload).status.code(), Some(2));

        let peer = sb.aca(&["new", "scr", &sb.proj(), "-g", "g_target", "--hold"]);
        assert!(sb.as_session(&sender, &["msg", &bl, "OUTB-MIXTX-REVOKED"], "").status.success());
        assert!(sb.as_session(&peer, &["msg", &bl, "OUTB-MIXTX-VALID"], "").status.success());
        let arr = sb.json(&["inbox", &bl, "--json"]);
        let rev_mid = arr[1]["id"].as_str().unwrap().to_string();
        let val_mid = arr[2]["id"].as_str().unwrap().to_string();

        let db_path = sb.home.join("data/aca.db");
        let (tx_locked, rx_locked) = std::sync::mpsc::channel::<()>();
        let locker = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.busy_timeout(Duration::from_secs(5)).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
            conn.execute(
                "INSERT INTO group_visibility(path, visibility) VALUES ('g_target', 'private') \
                 ON CONFLICT(path) DO UPDATE SET visibility = 'private'",
                [],
            )
            .unwrap();
            let _ = tx_locked.send(());
            std::thread::sleep(Duration::from_millis(3600));
            conn.execute_batch("COMMIT;").unwrap();
        });
        rx_locked.recv_timeout(Duration::from_secs(2)).unwrap();

        let first = sb.as_session(&bl, &["inbox", "take"], &take_payload);
        assert_eq!(first.status.code(), Some(1), "first take under 3.6s SQLite lock must exit 1");
        let first_err = String::from_utf8_lossy(&first.stderr);
        assert!(!first_err.contains("OUTB-MIXTX-REVOKED"), "first take leaked revoked msg: {first_err}");
        assert!(!first_err.contains("OUTB-MIXTX-VALID"), "first take leaked valid msg on exit 1: {first_err}");

        locker.join().unwrap();

        let stage_of = |mid: &str| -> String {
            sb.json(&["inbox", &bl, "--json"])
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == mid)
                .unwrap()["stage"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(stage_of(&rev_mid), "pending", "revoked msg must remain pending after timeout");
        assert_eq!(stage_of(&val_mid), "pending", "valid msg must remain pending (NOT lost in got) after timeout");
        let diag = sb.json(&["inbox", &bl, "--diag", "--id", &val_mid, "--json"]);
        assert!(
            diag[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "take_failed" && e["error_class"] == "inbox_db_locked"),
            "expected take_failed/inbox_db_locked diag: {diag}"
        );

        let second = sb.as_session(&bl, &["inbox", "take"], &take_payload);
        assert_eq!(second.status.code(), Some(2), "second take after unlock must deliver valid msg: {}", String::from_utf8_lossy(&second.stderr));
        let second_err = String::from_utf8_lossy(&second.stderr);
        assert!(second_err.contains("OUTB-MIXTX-VALID"), "second take lost valid msg: {second_err}");
        assert!(!second_err.contains("OUTB-MIXTX-REVOKED"), "second take leaked revoked msg: {second_err}");
        assert_eq!(stage_of(&val_mid), "got");
        assert_eq!(stage_of(&rev_mid), "pending");
        assert_eq!(restricted_diag_for(&bl, &bl, &rev_mid), serde_json::json!([]));

        sb.aca(&["rm", &peer]);
        sb.aca(&["rm", &bl]);
    }
}

#[cfg(unix)]
#[test]
fn large_mail_pastes_whole_and_one_bad_message_does_not_stall_the_rest() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let Some(sb) = Sandbox::new("large-paste") else { return };
    sb.screen_tools();
    write(
        &sb.home.join("fake_cc.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nppid=$$\n(\n  \
             mf='{home}/cc-mode-'\"$ACA_SESSION_ID\"\n  \
             while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
               if [ -f \"$mf\" ]; then\n      \
                 m=$(cat \"$mf\")\n      \
                 rm -f \"$mf\"\n      \
                 if [ \"$m\" = draft ]; then\n        \
                   printf '\\033[2J\\033[H❯ UNSENT-DRAFT\\r\\n'\n      \
                 else\n        \
                   printf '\\033[2J\\033[H❯ \\r\\n'\n      \
                 fi\n    \
               fi\n    \
               sleep 0.02\n  \
             done\n\
             ) &\nexec /bin/cat > '{home}/cc-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("fake_agy.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\nppid=$$\n(\n  \
             mf='{home}/agy-mode-'\"$ACA_SESSION_ID\"\n  \
             while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
               if [ -f \"$mf\" ]; then\n      \
                 m=$(cat \"$mf\")\n      \
                 rm -f \"$mf\"\n      \
                 if [ \"$m\" = draft ]; then\n        \
                   printf '\\033[2J\\033[Hdraft\\r\\n> UNSENTDRAFT\\r\\n? for shortcuts\\r\\n'\n      \
                 else\n        \
                   printf '\\033[2J\\033[Hclean\\r\\n> \\r\\n? for shortcuts\\r\\n'\n      \
                 fi\n    \
               fi\n    \
               sleep 0.02\n  \
             done\n\
             ) &\nexec /bin/cat > '{home}/agy-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    let cfg = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();
    write(
        &cfg,
        &format!(
            "{base}\n[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n\n[tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n",
            sb.home.join("fake_cc.sh").display(),
            sb.home.join("fake_agy.sh").display(),
        ),
    );

    let set_cc_mode = |id: &str, mode: &str, pane: &str| {
        write(&sb.home.join(format!("cc-mode-{id}")), mode);
        if mode == "draft" {
            assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENT-DRAFT")));
        } else {
            assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENT-DRAFT")));
        }
    };
    let set_agy_mode = |id: &str, mode: &str, pane: &str| {
        write(&sb.home.join(format!("agy-mode-{id}")), mode);
        if mode == "draft" {
            assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENTDRAFT")));
        } else {
            assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENTDRAFT")));
        }
    };

    let sender = sb.aca(&["new", "scr", &sb.proj(), "--hold"]);
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();

    // 1. Real private tmux large-payload delivery via `load-buffer -` stdin:
    //    Cover both bell-less Claude Type and agy Type for:
    //    (a) single 24 KB message and single 60 KB message;
    //    (b) 6 accumulated 3.5 KB reports (>21 KB combined) + 1 trailing short msg.
    for tool in ["claude", "mockagy"] {
        let sid = sb.aca(&["new", tool, &sb.proj(), "-t", &format!("big-paste-{tool}")]);
        let pane = sb.pane(&sid);
        let typed_path = if tool == "claude" {
            sb.home.join(format!("cc-typed-{sid}"))
        } else {
            sb.home.join(format!("agy-typed-{sid}"))
        };
        assert!(sb.until(|| typed_path.exists()));
        std::thread::sleep(Duration::from_millis(120));
        if tool == "claude" {
            sb.hook_as("claude", &sid, &pane, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{sid}","source":"startup"}}"#));
        } else {
            db.execute("update sessions set conv=?1 where id=?2", [&format!("conv-{sid}"), &sid]).unwrap();
        }

        // (a) Single 24 KB and 60 KB messages delivered intact.
        for (tag, body_len) in [("24KB", 24 * 1024), ("60KB", 60 * 1024)] {
            let start_mark = format!("BIG-{tool}-{tag}-START-");
            let end_mark = format!("-BIG-{tool}-{tag}-END");
            let payload = format!("{start_mark}{}{end_mark}", "x".repeat(body_len));
            let before_len = std::fs::read(&typed_path).map(|b| b.len()).unwrap_or(0);
            assert!(sb.as_session(&sender, &["msg", &sid, &payload], "").status.success());
            assert!(
                sb.until(|| std::fs::read(&typed_path).is_ok_and(|b| b.len() >= before_len + payload.len())),
                "{tool}/{tag} did not arrive intact (got {} bytes)",
                std::fs::read(&typed_path).map(|b| b.len()).unwrap_or(0)
            );
            let typed = std::fs::read_to_string(&typed_path).unwrap();
            assert!(typed.contains(&start_mark) && typed.contains(&end_mark), "{tool}/{tag} truncated");
            let items = sb.json(&["inbox", &sid, "--json"]);
            assert!(
                items.as_array().unwrap().iter().all(|m| m["stage"] != "pending"),
                "{tool}/{tag} left message pending: {items}"
            );
            sb.hook_as(tool, &sid, &pane, &format!(r#"{{"hook_event_name":"Stop","session_id":"conv-{sid}","last_assistant_message":"done"}}"#));
        }

        // (b) 6 accumulated 3.5 KB messages (>21 KB) + 1 short tail while busy (draft), then clean -> all delivered.
        if tool == "claude" {
            set_cc_mode(&sid, "draft", &pane);
        } else {
            set_agy_mode(&sid, "draft", &pane);
        }
        for i in 1..=6 {
            let payload = format!("BIG-{tool}-BATCH-{i}-{}-END{i}", "r".repeat(3500));
            assert!(sb.as_session(&sender, &["msg", &sid, &payload], "").status.success());
        }
        let tail_mark = format!("BIG-{tool}-SHORT-TAIL");
        assert!(sb.as_session(&sender, &["msg", &sid, &tail_mark], "").status.success());
        if tool == "claude" {
            set_cc_mode(&sid, "clean", &pane);
        } else {
            set_agy_mode(&sid, "clean", &pane);
        }
        sb.aca(&["inbox", "deliver", &sid]);
        assert!(
            sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains(&tail_mark))),
            "{tool} batched >21 KB + short tail did not deliver"
        );
        let typed = std::fs::read_to_string(&typed_path).unwrap();
        for i in 1..=6 {
            assert!(typed.contains(&format!("BIG-{tool}-BATCH-{i}-")) && typed.contains(&format!("-END{i}")), "{tool} missing report {i}");
        }
        let items = sb.json(&["inbox", &sid, "--json"]);
        assert!(
            items.as_array().unwrap().iter().all(|m| m["stage"] != "pending"),
            "{tool} left batched message pending: {items}"
        );
        sb.aca(&["rm", &sid]);
    }

    // 2. Fault-injection isolation (tmux wrapper fails `load-buffer` > 8192 B):
    //    (a) 3 x 4 KB messages (combined 12 KB > 8 KB) -> SplitBatch delivers 1st message cleanly,
    //        subsequent rounds deliver 2nd & 3rd (0 lost).
    //    (b) 1 x 12 KB poison + 2 short messages -> poison quarantined to `unconfirmed` (`paste_failed`,
    //        `effect=none`, 0 B to PTY) and BOTH trailing short messages delivered in the SAME round.
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let real_tmux = orig_path
        .split(':')
        .map(|d| PathBuf::from(d).join("tmux"))
        .find(|p| p.is_file())
        .expect("tmux in PATH");
    let cap_dir = sb.home.join("tmux-cap-bin");
    std::fs::create_dir_all(&cap_dir).unwrap();
    let cap_tmux = cap_dir.join("tmux");
    let cap_runshell_log = sb.home.join("cap-runshell.log");
    write(
        &cap_tmux,
        &format!(
            "#!/bin/sh\n\
             real_tmux='{real_tmux}'\n\
             is_load=0\n\
             is_runshell=0\n\
             prev=''\n\
             for a in \"$@\"; do\n\
               if [ \"$a\" = \"load-buffer\" ]; then is_load=1; fi\n\
               if [ \"$a\" = \"run-shell\" ]; then is_runshell=1; fi\n\
               if [ \"$prev\" = \"-b\" ] && [ -n \"$ACA_CAP_RUNSHELL_LOG\" ]; then\n\
                 printf '%s\\n' \"$a\" >> \"$ACA_CAP_RUNSHELL_LOG\"\n\
               fi\n\
               prev=\"$a\"\n\
             done\n\
             if [ \"$is_runshell\" = 1 ] && [ \"$ACA_CAP_FAST_RETRY\" = \"1\" ]; then\n\
               if [ \"$1\" = \"-u\" ] && [ \"$3\" = \"run-shell\" ] && [ \"$4\" = \"-b\" ]; then\n\
                 fast_cmd=$(printf '%s' \"$5\" | sed \"s/'--after' '20'/'--after' '1'/g\")\n\
                 exec \"$real_tmux\" \"$1\" \"$2\" \"$3\" \"$4\" \"$fast_cmd\"\n\
               elif [ \"$1\" = \"-u\" ] && [ \"$2\" = \"-L\" ] && [ \"$4\" = \"run-shell\" ] && [ \"$5\" = \"-b\" ]; then\n\
                 fast_cmd=$(printf '%s' \"$6\" | sed \"s/'--after' '20'/'--after' '1'/g\")\n\
                 exec \"$real_tmux\" \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" \"$fast_cmd\"\n\
               fi\n\
             fi\n\
             if [ \"$is_load\" = 1 ] && [ -n \"$ACA_CAP_MAX_BYTES\" ]; then\n\
               tmp=\"${{ACA_CAP_TMP_DIR}}/buf-$$\"\n\
               cat > \"$tmp\"\n\
               sz=$(wc -c < \"$tmp\")\n\
               if [ \"$sz\" -gt \"$ACA_CAP_MAX_BYTES\" ]; then\n\
                 rm -f \"$tmp\"\n\
                 echo 'simulated load-buffer size limit exceeded' >&2\n\
                 exit 1\n\
               fi\n\
               \"$real_tmux\" \"$@\" < \"$tmp\"\n\
               rc=$?\n\
               rm -f \"$tmp\"\n\
               exit $rc\n\
             fi\n\
             exec \"$real_tmux\" \"$@\"\n",
            real_tmux = real_tmux.display(),
        ),
    );
    std::fs::set_permissions(&cap_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cap_path = format!("{}:{orig_path}", cap_dir.display());
    let cap_tmp = sb.home.join("cap-tmp");
    std::fs::create_dir_all(&cap_tmp).unwrap();

    let deliver_with_cap = |sid: &str| {
        let out = sb
            .cmd()
            .args(["inbox", "deliver", sid])
            .env("PATH", &cap_path)
            .env("ACA_CAP_REAL_TMUX", &real_tmux)
            .env("ACA_CAP_MAX_BYTES", "8192")
            .env("ACA_CAP_TMP_DIR", &cap_tmp)
            .env("ACA_CAP_RUNSHELL_LOG", &cap_runshell_log)
            .output()
            .unwrap();
        assert!(out.status.success(), "capped deliver failed: {}", String::from_utf8_lossy(&out.stderr));
    };
    let send_with_cap = |sid: &str, text: &str| -> String {
        let out = sb
            .cmd()
            .args(["msg", sid, text])
            .env("ACA_SESSION_ID", &sender)
            .env("PATH", &cap_path)
            .env("ACA_CAP_REAL_TMUX", &real_tmux)
            .env("ACA_CAP_MAX_BYTES", "8192")
            .env("ACA_CAP_TMP_DIR", &cap_tmp)
            .env("ACA_CAP_RUNSHELL_LOG", &cap_runshell_log)
            .output()
            .unwrap();
        assert!(out.status.success(), "capped msg failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // (a) 3 x 4 KB messages: combined > 8 KB triggers SplitBatch -> 3 rounds deliver all 3 with 0 loss,
    //     sender CLI output never falsely reports "已按回车" for a trailing message still in `pending`,
    //     and SplitBatch schedules a background `--retry` for remaining wake messages.
    {
        let cc = sb.aca(&["new", "claude", &sb.proj(), "-t", "split-three-fourk"]);
        let pane = sb.pane(&cc);
        let typed_path = sb.home.join(format!("cc-typed-{cc}"));
        assert!(sb.until(|| typed_path.exists()));
        std::thread::sleep(Duration::from_millis(120));
        sb.hook_as("claude", &cc, &pane, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{cc}","source":"startup"}}"#));

        let msg1 = format!("BIG-SPLIT-1-{}-TAIL1", "s".repeat(4 * 1024));
        let msg2 = format!("BIG-SPLIT-2-{}-TAIL2", "s".repeat(4 * 1024));
        let msg3 = format!("BIG-SPLIT-3-{}-TAIL3", "s".repeat(4 * 1024));
        let msg4 = format!("BIG-SPLIT-4-{}-TAIL4", "s".repeat(4 * 1024));

        // Hold msg1 on draft, then clear draft and send msg2 via `aca msg`:
        // `[msg1, msg2]` (> 8 KB) splits so msg1 types (`unconfirmed`) while msg2 stays `pending`!
        set_cc_mode(&cc, "draft", &pane);
        let out1 = send_with_cap(&cc, &msg1);
        assert!(out1.contains("暂存:") && !out1.contains("已按回车"), "draft hold out1={out1}");
        assert_eq!(sb.json(&["inbox", &cc, "--json"])[0]["stage"], "pending");

        set_cc_mode(&cc, "clean", &pane);
        let _ = std::fs::remove_file(&cap_runshell_log);
        let out2 = send_with_cap(&cc, &msg2);
        assert!(sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains("BIG-SPLIT-1-") && t.contains("-TAIL1"))));
        let after1 = sb.json(&["inbox", &cc, "--json"]);
        assert_eq!(after1[0]["stage"], "unconfirmed", "first 4KB msg should be typed");
        assert_eq!(after1[1]["stage"], "pending", "second 4KB msg must remain pending");
        assert!(
            out2.contains("暂存:") && out2.contains("前序消息先行处理") && !out2.contains("已按回车"),
            "trailing pending msg2 must NOT falsely report Enter pressed: {out2}"
        );
        let retry_logged = std::fs::read_to_string(&cap_runshell_log).unwrap_or_default();
        assert!(
            retry_logged.contains(&cc) && retry_logged.contains("'--attempt'") && retry_logged.contains("'--expect-gen'"),
            "SplitBatch must schedule a background retry chain for remaining wake mail: {retry_logged}"
        );

        sb.hook_as("claude", &cc, &pane, &format!(r#"{{"hook_event_name":"Stop","session_id":"conv-{cc}","last_assistant_message":"turn-one"}}"#));
        let out3 = send_with_cap(&cc, &msg3);
        assert!(sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains("BIG-SPLIT-2-") && t.contains("-TAIL2"))));
        let after2 = sb.json(&["inbox", &cc, "--json"]);
        assert_eq!(after2[1]["stage"], "unconfirmed");
        assert_eq!(after2[2]["stage"], "pending");
        assert!(
            out3.contains("暂存:") && out3.contains("前序消息先行处理") && !out3.contains("已按回车"),
            "trailing pending msg3 must NOT falsely report Enter pressed: {out3}"
        );

        sb.hook_as("claude", &cc, &pane, &format!(r#"{{"hook_event_name":"Stop","session_id":"conv-{cc}","last_assistant_message":"turn-two"}}"#));
        deliver_with_cap(&cc);
        assert!(sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains("BIG-SPLIT-3-") && t.contains("-TAIL3"))));
        let after3 = sb.json(&["inbox", &cc, "--json"]);
        assert!(after3.as_array().unwrap().iter().all(|m| m["stage"] == "unconfirmed"), "{after3}");

        // Direct single 4 KB message (< 8 KB cap) with no backlog ahead types immediately and reports Enter pressed.
        sb.hook_as("claude", &cc, &pane, &format!(r#"{{"hook_event_name":"Stop","session_id":"conv-{cc}","last_assistant_message":"turn-three"}}"#));
        let out4 = send_with_cap(&cc, &msg4);
        assert!(out4.contains("已按回车,收件未确认"), "single typed msg4 must report Enter pressed: {out4}");
        assert_eq!(sb.json(&["inbox", &cc, "--json"])[3]["stage"], "unconfirmed");
        sb.aca(&["rm", &cc]);
    }

    // (b) 1 x 12 KB poison + 2 short messages across Claude Type and agy Type:
    //     Single round quarantines poison (`unconfirmed`, `paste_failed`, `effect=none`, 0 B PTY)
    //     and immediately delivers BOTH trailing short messages in the SAME round.
    for tool in ["claude", "mockagy"] {
        let sid = sb.aca(&["new", tool, &sb.proj(), "-t", &format!("poison-msg-{tool}")]);
        let pane = sb.pane(&sid);
        let typed_path = if tool == "claude" {
            sb.home.join(format!("cc-typed-{sid}"))
        } else {
            sb.home.join(format!("agy-typed-{sid}"))
        };
        assert!(sb.until(|| typed_path.exists()));
        std::thread::sleep(Duration::from_millis(120));
        if tool == "claude" {
            sb.hook_as("claude", &sid, &pane, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{sid}","source":"startup"}}"#));
            set_cc_mode(&sid, "draft", &pane);
        } else {
            db.execute("update sessions set conv=?1 where id=?2", [&format!("conv-{sid}"), &sid]).unwrap();
            set_agy_mode(&sid, "draft", &pane);
        }
        let poison_mark = format!("BIG-POISON-12KB-{tool}");
        let poison = format!("{poison_mark}-{}", "p".repeat(12 * 1024));
        let short_a = format!("BIG-SHORT-A-{tool}");
        let short_b = format!("BIG-SHORT-B-{tool}");
        assert!(sb.as_session(&sender, &["msg", &sid, &poison], "").status.success());
        assert!(sb.as_session(&sender, &["msg", &sid, &short_a], "").status.success());
        assert!(sb.as_session(&sender, &["msg", &sid, &short_b], "").status.success());
        let arr = sb.json(&["inbox", &sid, "--json"]);
        let poison_id = arr[0]["id"].as_str().unwrap().to_string();
        let short_a_id = arr[1]["id"].as_str().unwrap().to_string();
        let short_b_id = arr[2]["id"].as_str().unwrap().to_string();

        if tool == "claude" {
            set_cc_mode(&sid, "clean", &pane);
        } else {
            set_agy_mode(&sid, "clean", &pane);
        }
        deliver_with_cap(&sid);

        assert!(
            sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains(&short_a) && t.contains(&short_b))),
            "{tool}: trailing short messages were not delivered in the same round after poison quarantine"
        );
        let typed = std::fs::read_to_string(&typed_path).unwrap();
        assert!(!typed.contains(&poison_mark), "{tool}: poison message leaked to PTY");

        let after = sb.json(&["inbox", &sid, "--json"]);
        for (mid, lbl) in [(&poison_id, "poison"), (&short_a_id, "short_a"), (&short_b_id, "short_b")] {
            let st = after.as_array().unwrap().iter().find(|m| m["id"] == *mid).unwrap()["stage"].as_str().unwrap();
            assert_eq!(st, "unconfirmed", "{tool}/{lbl} expected unconfirmed, got {st}");
        }
        let poison_diag = sb.json(&["inbox", &sid, "--diag", "--id", &poison_id, "--json"]);
        assert!(
            poison_diag[0]["events"].as_array().unwrap().iter().any(|e| {
                e["phase"] == "paste_failed"
                    && e["outcome"] == "failed"
                    && e["effect"] == "none"
                    && e["error_class"] == "paste_failed"
            }),
            "{tool}: missing single-msg quarantine paste_failed diag: {poison_diag}"
        );
        for mid in [&short_a_id, &short_b_id] {
            let d = sb.json(&["inbox", &sid, "--diag", "--id", mid, "--json"]);
            assert!(
                d[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "typed" && e["effect"] == "enter_pressed"),
                "{tool}/{mid}: missing typed diag: {d}"
            );
        }
        sb.aca(&["rm", &sid]);
    }

    // (c) Doorbell connected (`r.bell == true`) + multiple user messages triggering SplitBatch:
    //     First user message is Typed (`unconfirmed`), second user message is honestly reported as Held (`pending`),
    //     a background `--retry` is scheduled via `tmux run-shell -b`, and that scheduled retry subsequently delivers
    //     the remaining user message without manual intervention.
    {
        let cc_bell = sb.aca(&["new", "claude", &sb.proj(), "-t", "bell-split-user"]);
        let pane = sb.pane(&cc_bell);
        let typed_path = sb.home.join(format!("cc-typed-{cc_bell}"));
        assert!(sb.until(|| typed_path.exists()));
        std::thread::sleep(Duration::from_millis(120));
        let start_json = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{cc_bell}","source":"startup"}}"#);
        sb.hook_as("claude", &cc_bell, &pane, &start_json);
        let w = sb.as_session(&cc_bell, &["inbox", "watch"], &start_json);
        assert!(w.status.success());
        assert_eq!(sb.json(&["show", &cc_bell, "--json"])["run"]["bell"], true);

        let user1 = format!("BELL-USER-SPLIT-1-{}-UEND1", "u".repeat(4500));
        let user2 = format!("BELL-USER-SPLIT-2-{}-UEND2", "u".repeat(4500));

        // Hold `user1` in `pending` by ringing the bell while a draft is on screen (without taking the bell).
        set_cc_mode(&cc_bell, "draft", &pane);
        let send_user_with_cap = |text: &str, fast_retry: bool| -> String {
            let out = sb
                .cmd()
                .args(["msg", &cc_bell, text])
                .env("PATH", &cap_path)
                .env("ACA_CAP_REAL_TMUX", &real_tmux)
                .env("ACA_CAP_MAX_BYTES", "8192")
                .env("ACA_CAP_TMP_DIR", &cap_tmp)
                .env("ACA_CAP_RUNSHELL_LOG", &cap_runshell_log)
                .env("ACA_CAP_FAST_RETRY", if fast_retry { "1" } else { "0" })
                .output()
                .unwrap();
            assert!(out.status.success(), "bell capped user msg failed: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let u_out1 = send_user_with_cap(&user1, false);
        assert!(u_out1.contains("已按门铃"), "expected doorbell ring while draft present: {u_out1}");
        assert_eq!(sb.json(&["inbox", &cc_bell, "--json"])[0]["stage"], "pending");

        // Clear the draft and send `user2` (> 8 KB combined with `user1`):
        // SplitBatch types `user1`, leaves `user2` pending, returns Held to sender, and schedules `--retry`.
        set_cc_mode(&cc_bell, "clean", &pane);
        let _ = std::fs::remove_file(&cap_runshell_log);
        let u_out2 = send_user_with_cap(&user2, true);
        assert!(
            sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains("BELL-USER-SPLIT-1-") && t.contains("-UEND1"))),
            "first user message in connected-bell SplitBatch was not typed"
        );
        let inbox_mid = sb.json(&["inbox", &cc_bell, "--json"]);
        assert_eq!(inbox_mid[0]["stage"], "unconfirmed", "first user msg must be typed (unconfirmed)");
        assert_eq!(inbox_mid[1]["stage"], "pending", "second user msg must still be pending right after SplitBatch");
        assert!(
            u_out2.contains("暂存:") && u_out2.contains("前序消息先行处理") && !u_out2.contains("已按回车"),
            "second user msg in connected-bell SplitBatch must report Held rather than Typed: {u_out2}"
        );
        let retry_cmd = std::fs::read_to_string(&cap_runshell_log).unwrap_or_default();
        assert!(
            retry_cmd.contains(&cc_bell) && retry_cmd.contains("'--attempt'") && retry_cmd.contains("'--expect-gen'"),
            "connected-bell SplitBatch failed to schedule background retry chain: {retry_cmd}"
        );

        // Age out the 5s `type_inflight` timestamp without calling any hook or manual `deliver` so the
        // already-scheduled 1s background `--retry` child delivers `user2` on its own!
        let mut run_val: Value = serde_json::from_slice(&std::fs::read(sb.run_path(&cc_bell)).unwrap()).unwrap();
        if let Some(inf) = run_val.get_mut("type_inflight").and_then(|v| v.as_object_mut()) {
            inf.insert("ts_ms".into(), serde_json::json!(0));
            std::fs::write(sb.run_path(&cc_bell), serde_json::to_vec(&run_val).unwrap()).unwrap();
        }
        assert!(
            sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains("BELL-USER-SPLIT-2-") && t.contains("-UEND2"))),
            "scheduled background --retry did not deliver remaining user message after connected-bell SplitBatch"
        );
        let inbox_end = sb.json(&["inbox", &cc_bell, "--json"]);
        assert_eq!(inbox_end[0]["stage"], "unconfirmed");
        assert_eq!(inbox_end[1]["stage"], "unconfirmed");
        sb.aca(&["rm", &cc_bell]);
    }
    sb.aca(&["rm", &sender]);
}

#[test]
fn first_conversation_mail_is_typed_once_and_sandboxed_senders_reach_the_host() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let Some(sb) = Sandbox::new("blank-sandbox") else { return };
    sb.screen_tools();

    // Explicitly create and manage our own TMUX_TMPDIR rather than assuming the outer environment provides one.
    let tmux_tmp = std::env::temp_dir().join(format!("aca-e2e-tmuxdir-{}-{}", std::process::id(), aca_core::paths::short_id()));
    let _ = std::fs::remove_dir_all(&tmux_tmp);
    std::fs::create_dir_all(&tmux_tmp).unwrap();
    struct CleanTmuxDir {
        dir: PathBuf,
        socket: String,
    }
    impl Drop for CleanTmuxDir {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .env("TMUX_TMPDIR", &self.dir)
                .args(["-u", "-L", &self.socket, "kill-server"])
                .output();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    let _tmux_guard = CleanTmuxDir { dir: tmux_tmp.clone(), socket: sb.socket.clone() };

    let cmd_t = || {
        let mut c = sb.cmd();
        c.env("TMUX_TMPDIR", &tmux_tmp);
        c
    };
    let aca_t = |args: &[&str]| -> String {
        let o = cmd_t().args(args).output().unwrap();
        assert!(
            o.status.success(),
            "aca {args:?} failed: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let json_t = |args: &[&str]| -> Value { serde_json::from_str(&aca_t(args)).unwrap() };
    let pane_t = |id: &str| -> String { json_t(&["show", id, "--json"])["pane"].as_str().unwrap().to_string() };
    let hook_as_t = |tool: &str, id: &str, pane: &str, payload: &str| {
        use std::io::Write;
        let mut child = cmd_t()
            .args(["hook", tool])
            .env("ACA_SESSION_ID", id)
            .env("TMUX_PANE", pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
    };
    let as_session_t = |me: &str, args: &[&str], input: &str| -> Output {
        use std::io::Write;
        let mut child = cmd_t()
            .args(args)
            .env("ACA_SESSION_ID", me)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    };

    let codex_home = sb.home.join("codex-home");
    let custom_root = sb.home.join("custom-writable-root");
    std::fs::create_dir_all(&codex_home).unwrap();
    std::fs::create_dir_all(&custom_root).unwrap();
    write(
        &codex_home.join("config.toml"),
        &format!("[sandbox_workspace_write]\nwritable_roots = [\"{}\"]\n", custom_root.display()),
    );
    write(
        &sb.home.join("fake_agy_sbx.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\n\
             exec /bin/cat > '{home}/agy-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("fake_cc_sbx.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\n\
             exec /bin/cat > '{home}/cc-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("fake_codex_sbx.sh"),
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"-c\" ] && [ \"$3\" = \"queue\" ]; then\n\
               printf 'QUEUE %s %s\\n' \"$5\" \"$7\" >> '{home}/cx-queued'\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"queue\" ]; then\n\
               printf 'QUEUE %s %s\\n' \"$3\" \"$5\" >> '{home}/cx-queued'\n\
               exit 0\n\
             fi\n\
             printf '%s\\n' \"$@\" > '{home}/cx-argv-'\"$ACA_SESSION_ID\"\n\
             env > '{home}/cx-env-'\"$ACA_SESSION_ID\"\n\
             stty raw -echo\nprintf '› \\r\\n'\nexec /bin/cat >/dev/null\n",
            home = sb.home.display()
        ),
    );
    let cfg_path = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg_path).unwrap();
    write(
        &cfg_path,
        &format!(
            "{base}\n\
             [tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n\n\
             [tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n\n\
             [tools.sbxcx]\nkind = \"codex\"\ncmd = [\"/bin/sh\", \"{}\"]\n\
             [tools.sbxcx.env]\nCODEX_HOME = \"{}\"\n",
            sb.home.join("fake_agy_sbx.sh").display(),
            sb.home.join("fake_cc_sbx.sh").display(),
            sb.home.join("fake_codex_sbx.sh").display(),
            codex_home.display(),
        ),
    );

    let sender = aca_t(&["new", "scr", &sb.proj(), "--hold"]);

    // 1. BlankPane -> Conversation in-flight Enter guard (46ms race) & first-conversation inheritance
    //    (rejecting /new conv-2 and never re-pressing Unconfirmed mail).
    {
        let agy = aca_t(&["new", "mockagy", &sb.proj(), "-t", "blank-race"]);
        let pane = pane_t(&agy);
        let typed_path = sb.home.join(format!("agy-typed-{agy}"));
        assert!(sb.until(|| typed_path.exists()));
        std::thread::sleep(Duration::from_millis(120));

        // Verify `started()` recorded `run.type_pane` for sandbox fallback.
        let show0 = json_t(&["show", &agy, "--json"]);
        assert_eq!(show0["run"]["type_pane"][0].as_str(), Some(pane.as_str()), "{show0}");

        // Send long first message (16 KB) on blank pane -> typed immediately, sets `type_inflight`.
        let long_msg = format!("BLANK-LONG-{}-END", "A".repeat(16 * 1024));
        assert!(as_session_t(&sender, &["msg", &agy, &long_msg], "").status.success());
        assert!(sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains("BLANK-LONG-") && t.contains("-END"))));

        // Within ~50ms (well inside 5,000ms guard), send second short message -> MUST be held as `busy_running`
        // (0 B pasted, no `target_changed_before_enter`).
        std::thread::sleep(Duration::from_millis(46));
        let short_msg = "BLANK-SHORT-FOLLOWUP";
        assert!(as_session_t(&sender, &["msg", &agy, short_msg], "").status.success());
        let typed_after_short = std::fs::read_to_string(&typed_path).unwrap();
        assert!(!typed_after_short.contains(short_msg), "second message raced and pasted during in-flight window");
        let inbox1 = json_t(&["inbox", &agy, "--json"]);
        let m1_id = inbox1[0]["id"].as_str().unwrap().to_string();
        let m2_id = inbox1[1]["id"].as_str().unwrap().to_string();
        assert_eq!(inbox1[0]["stage"], "unconfirmed");
        assert_eq!(inbox1[1]["stage"], "pending");
        let diag2 = json_t(&["inbox", &agy, "--diag", "--id", &m2_id, "--json"]);
        assert!(
            diag2[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "held" && e["error_class"] == "busy_running"),
            "expected busy_running hold on 46ms followup: {diag2}"
        );
        assert!(
            !diag2[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "target_changed_before_enter"),
            "must not paste and hit target_changed_before_enter: {diag2}"
        );

        // First conversation appears (`conv-first-1`), then turn ends (`Stop`) -> `type_first_conv` recorded,
        // `type_inflight` cleared, and `m2` (bound as BlankPane) inherits `conv-first-1` and delivers automatically
        // without re-pasting already-unconfirmed `m1`.
        let len_before_stop = std::fs::read(&typed_path).unwrap().len();
        hook_as_t(
            "mockagy",
            &agy,
            &pane,
            r#"{"hook_event_name":"SessionStart","session_id":"conv-first-1","source":"startup"}"#,
        );
        let show1 = json_t(&["show", &agy, "--json"]);
        assert_eq!(show1["run"]["type_first_conv"][2].as_str(), Some("conv-first-1"), "{show1}");
        hook_as_t(
            "mockagy",
            &agy,
            &pane,
            r#"{"hook_event_name":"Stop","session_id":"conv-first-1","last_assistant_message":"LONG-OK"}"#,
        );
        assert!(
            sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains(short_msg))),
            "BlankPane followup did not auto-deliver on first conversation after Stop"
        );
        let after_second_text = std::fs::read_to_string(&typed_path).unwrap();
        let delta = &after_second_text[len_before_stop..];
        assert!(delta.contains(short_msg), "delta missing short_msg");
        assert!(!delta.contains("BLANK-LONG-"), "already-unconfirmed m1 ({m1_id}) was re-pasted!");

        // Negative test: a BlankPane message must NEVER match a second conversation (`conv-second-2` via /new).
        let agy2 = aca_t(&["new", "mockagy", &sb.proj(), "-t", "blank-conv2"]);
        let pane2 = pane_t(&agy2);
        let typed2 = sb.home.join(format!("agy-typed-{agy2}"));
        assert!(sb.until(|| typed2.exists()));
        std::thread::sleep(Duration::from_millis(120));
        hook_as_t("mockagy", &agy2, &pane2, r#"{"hook_event_name":"UserPromptSubmit","prompt":"busy"}"#);
        assert!(as_session_t(&sender, &["msg", &agy2, "BLANK-ONLY-FIRST"], "").status.success());
        hook_as_t("mockagy", &agy2, &pane2, r#"{"hook_event_name":"SessionStart","session_id":"conv-1","source":"startup"}"#);
        hook_as_t("mockagy", &agy2, &pane2, r#"{"hook_event_name":"SessionStart","session_id":"conv-2","source":"clear"}"#);
        hook_as_t("mockagy", &agy2, &pane2, r#"{"hook_event_name":"Stop","session_id":"conv-2","last_assistant_message":"done"}"#);
        aca_t(&["inbox", "deliver", &agy2]);
        std::thread::sleep(Duration::from_millis(200));
        assert!(std::fs::read(&typed2).unwrap().is_empty(), "BlankPane message leaked into second conversation conv-2");
        assert_eq!(json_t(&["inbox", &agy2, "--json"])[0]["stage"], "pending");

        aca_t(&["rm", &agy, &agy2]);
    }

    // 2. Codex env propagation (TMUX_TMPDIR + ACA_BACKEND), `writable_roots` config merge,
    //    and sandbox-blind degraded delivery (Bell ring + pending kick + host Stop hook flush for Bell/Type/Queue).
    {
        let cx = aca_t(&["new", "sbxcx", &sb.proj(), "-t", "codex-sender"]);
        let cx_pane = pane_t(&cx);
        let cx_argv_file = sb.home.join(format!("cx-argv-{cx}"));
        let cx_env_file = sb.home.join(format!("cx-env-{cx}"));
        assert!(sb.until(|| cx_argv_file.exists() && cx_env_file.exists()));
        let cx_argv = std::fs::read_to_string(&cx_argv_file).unwrap();
        let cx_env = std::fs::read_to_string(&cx_env_file).unwrap();
        assert!(cx_env.contains("TMUX_TMPDIR="), "launch.rs PASSED missing TMUX_TMPDIR: {cx_env}");
        assert!(cx_argv.contains("shell_environment_policy.set.TMUX_TMPDIR="), "codex argv missing TMUX_TMPDIR: {cx_argv}");
        assert!(
            !cx_argv.contains("shell_environment_policy.set.ACA_INSTANCE_TOKEN="),
            "codex argv must exclude ACA_INSTANCE_TOKEN from shell_environment_policy.set: {cx_argv}"
        );
        assert!(cx_argv.contains("sandbox_workspace_write.writable_roots=["), "codex argv missing writable_roots: {cx_argv}");
        assert!(cx_argv.contains(&custom_root.to_string_lossy().into_owned()), "custom writable_root dropped: {cx_argv}");
        let wr_line = cx_argv
            .lines()
            .find(|l| l.starts_with("sandbox_workspace_write.writable_roots="))
            .expect("missing writable_roots line");
        let inbox_str = sb.home.join("state/inbox").canonicalize().unwrap().to_string_lossy().into_owned();
        let tmux_tmp_str = tmux_tmp.canonicalize().unwrap().to_string_lossy().into_owned();
        let data_str = sb.home.join("data").to_string_lossy().into_owned();
        let state_str = sb.home.join("state").to_string_lossy().into_owned();
        let cache_str = sb.home.join("cache").to_string_lossy().into_owned();
        let codex_str = codex_home.to_string_lossy().into_owned();
        assert!(wr_line.contains(&format!("\"{inbox_str}\"")), "state/inbox missing in writable_roots: {wr_line}");
        assert!(wr_line.contains(&format!("\"{tmux_tmp_str}\"")), "TMUX_TMPDIR missing in writable_roots: {wr_line}");
        assert!(!wr_line.contains(&format!("\"{data_str}\"")), "data_dir must NOT be in writable_roots: {wr_line}");
        assert!(!wr_line.contains(&format!("\"{state_str}\"")), "state_dir must NOT be in writable_roots: {wr_line}");
        assert!(!wr_line.contains(&format!("\"{cache_str}\"")), "cache_dir must NOT be in writable_roots: {wr_line}");
        assert!(!wr_line.contains(&format!("\"{codex_str}\"")), "CODEX_HOME must NOT be in writable_roots: {wr_line}");
        hook_as_t("codex", &cx, &cx_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-cx-sbx","source":"startup"}"#);

        // Create targets: (a) Claude Bell target, (b) blank agy target, (c) Codex Queue target, (d) ended Claude target.
        let cc_bell = aca_t(&["new", "claude", &sb.proj(), "-t", "sbx-cc-bell"]);
        let _ = pane_t(&cc_bell);
        let cc_bell_typed = sb.home.join(format!("cc-typed-{cc_bell}"));
        assert!(sb.until(|| cc_bell_typed.exists()));
        let cc_start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{cc_bell}","source":"startup"}}"#);
        assert!(as_session_t(&cc_bell, &["inbox", "watch"], &cc_start).status.success());
        let bell_path = sb.home.join(format!("state/inbox/{cc_bell}.bell"));
        let bell_before = std::fs::read(&bell_path).unwrap();

        let cc_ended = aca_t(&["new", "claude", &sb.proj(), "-t", "sbx-cc-ended"]);
        let cc_ended_pane = pane_t(&cc_ended);
        assert!(as_session_t(&cc_ended, &["inbox", "watch"], &cc_start).status.success());
        hook_as_t("claude", &cc_ended, &cc_ended_pane, r#"{"hook_event_name":"SessionEnd","session_id":"conv-end"}"#);
        let ended_bell_before = std::fs::read(sb.home.join(format!("state/inbox/{cc_ended}.bell"))).unwrap();

        let agy_t = aca_t(&["new", "mockagy", &sb.proj(), "-t", "sbx-agy-target"]);
        let agy_typed = sb.home.join(format!("agy-typed-{agy_t}"));
        assert!(sb.until(|| agy_typed.exists()));
        std::thread::sleep(Duration::from_millis(120));

        let cx_t = aca_t(&["new", "sbxcx", &sb.proj(), "-t", "sbx-cx-target"]);
        let cx_t_pane = pane_t(&cx_t);
        hook_as_t("codex", &cx_t, &cx_t_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-cx-target","source":"startup"}"#);

        // Simulate sandbox `network_access = false` where tmux `connect(AF_UNIX)` returns `Operation not permitted`.
        let eperm_dir = sb.home.join("tmux-eperm-bin");
        std::fs::create_dir_all(&eperm_dir).unwrap();
        let eperm_tmux = eperm_dir.join("tmux");
        write(
            &eperm_tmux,
            "#!/bin/sh\necho 'error connecting to /tmp/tmux/sock (Operation not permitted)' >&2\nexit 1\n",
        );
        std::fs::set_permissions(&eperm_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        let eperm_path = format!("{}:{}", eperm_dir.display(), std::env::var("PATH").unwrap_or_default());

        let send_blind = |to: &str, text: &str| {
            let out = cmd_t()
                .args(["msg", to, text])
                .env("ACA_SESSION_ID", &cx)
                .env("PATH", &eperm_path)
                .output()
                .unwrap();
            assert!(out.status.success(), "blind send to {to} failed: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        // (a) Claude Bell target: sandbox rings `.bell` immediately AND drops a kick marker with `bell_check`.
        std::thread::sleep(Duration::from_millis(20));
        let bell_out = send_blind(&cc_bell, "SBX-SANDBOX-TO-BELL");
        assert!(!bell_out.contains("未运行") && !bell_out.contains("isn't running"), "bell target wrongly NOT_RUNNING: {bell_out}");
        assert_ne!(std::fs::read(&bell_path).unwrap(), bell_before, "sandbox did not ring .bell");
        assert!(sb.home.join(format!("state/inbox/kick/{cc_bell}.json")).is_file(), "missing bell kick marker");
        let take_out = as_session_t(&cc_bell, &["inbox", "take"], "{}");
        assert_eq!(take_out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&take_out.stderr).contains("SBX-SANDBOX-TO-BELL"));

        // (b) Ended Claude target: sandbox MUST NOT ring `.bell` or create a kick marker, and MUST report NOT_RUNNING.
        let ended_out = send_blind(&cc_ended, "SBX-SANDBOX-TO-ENDED");
        assert!(ended_out.contains("它未运行:启动后再送达"), "ended target must still report NOT_RUNNING: {ended_out}");
        assert_eq!(std::fs::read(sb.home.join(format!("state/inbox/{cc_ended}.bell"))).unwrap(), ended_bell_before);
        assert!(!sb.home.join(format!("state/inbox/kick/{cc_ended}.json")).exists());

        // (c) Blank agy target + Codex Queue target: sandbox writes kick markers and reports SANDBOX_DEFERRED;
        //     host `hook codex` Stop flushes both.
        let agy_out = send_blind(&agy_t, "SBX-SANDBOX-TO-BLANK-AGY");
        assert!(agy_out.contains("沙箱内无法直连后端,已入箱并排入宿主投递"), "agy blind send wrong status: {agy_out}");
        assert!(!agy_out.contains("未运行"), "agy blind send wrongly reported NOT_RUNNING: {agy_out}");
        let cx_out = send_blind(&cx_t, "SBX-SANDBOX-TO-CODEX-QUEUE");
        assert!(cx_out.contains("沙箱内无法直连后端,已入箱并排入宿主投递"), "codex blind send wrong status: {cx_out}");
        assert!(!cx_out.contains("无法确认目标对话"), "codex blind send wrongly reported unverified target: {cx_out}");
        let cx_diag = json_t(&["inbox", &cx_t, "--diag", "--json"]);
        assert!(
            cx_diag[0]["events"].as_array().unwrap().iter().any(|e| e["error_class"] == "sandbox_deferred"),
            "expected sandbox_deferred queue diag: {cx_diag}"
        );
        assert!(sb.home.join(format!("state/inbox/kick/{agy_t}.json")).is_file());
        assert!(sb.home.join(format!("state/inbox/kick/{cx_t}.json")).is_file());

        hook_as_t("codex", &cx, &cx_pane, r#"{"hook_event_name":"Stop","session_id":"th-cx-sbx","last_assistant_message":"sent"}"#);
        assert!(
            sb.until(|| std::fs::read_to_string(&agy_typed).is_ok_and(|t| t.contains("SBX-SANDBOX-TO-BLANK-AGY"))),
            "host Stop hook did not flush pending kick to blank agy"
        );
        assert!(
            sb.until(|| std::fs::read_to_string(sb.home.join("cx-queued")).is_ok_and(|t| t.contains("SBX-SANDBOX-TO-CODEX-QUEUE"))),
            "host Stop hook did not flush pending kick to Codex Queue"
        );
        assert!(std::fs::read(&cc_bell_typed).unwrap().is_empty(), "already-taken bell msg was double-typed by host kick flush");
        assert!(!sb.home.join(format!("state/inbox/kick/{agy_t}.json")).exists());
        assert!(!sb.home.join(format!("state/inbox/kick/{cx_t}.json")).exists());
        assert!(!sb.home.join(format!("state/inbox/kick/{cc_bell}.json")).exists());

        aca_t(&["rm", &cx, &cc_bell, &cc_ended, &agy_t, &cx_t]);
    }
    aca_t(&["rm", &sender]);
}

#[test]
fn a_read_only_sandbox_defers_delivery_to_the_host() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let Some(sb) = Sandbox::new("ro-sandbox") else { return };
    sb.screen_tools();
    let codex_home = sb.home.join("codex-home");
    std::fs::create_dir_all(&codex_home).unwrap();
    write(
        &sb.home.join("fake_agy_ro.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\n\
             exec /bin/cat > '{home}/agy-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("fake_cc_ro.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\n\
             exec /bin/cat > '{home}/cc-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("fake_cx_ro.sh"),
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"-c\" ] && [ \"$3\" = \"queue\" ]; then\n\
               printf 'QUEUE %s %s\\n' \"$5\" \"$7\" >> '{home}/cx-queued'\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"queue\" ]; then\n\
               printf 'QUEUE %s %s\\n' \"$3\" \"$5\" >> '{home}/cx-queued'\n\
               exit 0\n\
             fi\n\
             stty raw -echo\nprintf '› \\r\\n'\nexec /bin/cat >/dev/null\n",
            home = sb.home.display()
        ),
    );
    let cfg_path = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg_path).unwrap();
    write(
        &cfg_path,
        &format!(
            "{base}\n\
             [tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n\n\
             [tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n\n\
             [tools.rocx]\nkind = \"codex\"\ncmd = [\"/bin/sh\", \"{}\"]\n\
             [tools.rocx.env]\nCODEX_HOME = \"{}\"\n",
            sb.home.join("fake_agy_ro.sh").display(),
            sb.home.join("fake_cc_ro.sh").display(),
            sb.home.join("fake_cx_ro.sh").display(),
            codex_home.display(),
        ),
    );

    // 1. Ordinary host terminal with no tmux server running MUST still report NOT_RUNNING (no false sandbox kick).
    {
        let nosrv_dir = sb.home.join("tmux-nosrv");
        std::fs::create_dir_all(&nosrv_dir).unwrap();
        let nosrv_tmux = nosrv_dir.join("tmux");
        write(&nosrv_tmux, "#!/bin/sh\necho 'no server running on /tmp/tmux-test/default' >&2\nexit 1\n");
        std::fs::set_permissions(&nosrv_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        let nosrv_path = format!("{}:{}", nosrv_dir.display(), std::env::var("PATH").unwrap_or_default());

        let stale = sb.aca(&["new", "mockagy", &sb.proj(), "--hold", "-t", "ro-stale-run"]);
        write(
            &sb.home.join(format!("state/run/{stale}.json")),
            r#"{"started":1700000000,"status":"idle","type_pane":["%99",99999]}"#,
        );
        let out = sb
            .cmd()
            .args(["msg", &stale, "RO-HOST-NO-SERVER"])
            .env("PATH", &nosrv_path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("它未运行:启动后再送达"), "host no-server must report NOT_RUNNING: {stdout}");
        assert!(!sb.home.join(format!("state/inbox/kick/{stale}.json")).exists(), "host no-server must not write kick");
        sb.aca(&["rm", &stale]);
    }

    // 2. Read-only `data/` + `state/run/` with live uncheckpointed SQLite WAL connection:
    //    `aca ls` sees newly added WAL rows; live targets succeed without EROFS; `--hold` targets return NOT_RUNNING;
    //    revoked ACL after kick drop yields 0 B on host flush.
    let sender = sb.aca(&["new", "rocx", &sb.proj(), "-g", "ro-live", "-t", "ro-sender"]);
    let sender_pane = sb.pane(&sender);
    sb.hook_as("codex", &sender, &sender_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-ro-sender","source":"startup"}"#);

    let cc_bell = sb.aca(&["new", "claude", &sb.proj(), "-g", "ro-live", "-t", "ro-cc-bell"]);
    let _ = sb.pane(&cc_bell);
    assert!(sb.until(|| sb.home.join(format!("cc-typed-{cc_bell}")).exists()));
    let cc_start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{cc_bell}","source":"startup"}}"#);
    assert!(sb.as_session(&cc_bell, &["inbox", "watch"], &cc_start).status.success());
    let bell_path = sb.home.join(format!("state/inbox/{cc_bell}.bell"));
    let bell_before = std::fs::read(&bell_path).unwrap();

    let agy_live = sb.aca(&["new", "mockagy", &sb.proj(), "-g", "ro-live", "-t", "ro-agy-live"]);
    let agy_typed = sb.home.join(format!("agy-typed-{agy_live}"));
    assert!(sb.until(|| agy_typed.exists()));
    std::thread::sleep(Duration::from_millis(120));

    let cx_live = sb.aca(&["new", "rocx", &sb.proj(), "-g", "ro-live", "-t", "ro-cx-live"]);
    let cx_live_pane = sb.pane(&cx_live);
    sb.hook_as("codex", &cx_live, &cx_live_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-ro-cx-live","source":"startup"}"#);

    let agy_revoke = sb.aca(&["new", "mockagy", &sb.proj(), "-g", "ro-revoke", "-t", "ro-agy-revoke"]);
    let agy_revoke_typed = sb.home.join(format!("agy-typed-{agy_revoke}"));
    assert!(sb.until(|| agy_revoke_typed.exists()));
    std::thread::sleep(Duration::from_millis(120));

    let hold_cc = sb.aca(&["new", "claude", &sb.proj(), "--hold", "-g", "ro-live", "-t", "ro-hold-cc"]);
    let hold_agy = sb.aca(&["new", "mockagy", &sb.proj(), "--hold", "-g", "ro-live", "-t", "ro-hold-agy"]);
    let hold_cx = sb.aca(&["new", "rocx", &sb.proj(), "--hold", "-g", "ro-live", "-t", "ro-hold-cx"]);

    let db_path = sb.home.join("data/aca.db");
    let wal_path = sb.home.join("data/aca.db-wal");
    let shm_path = sb.home.join("data/aca.db-shm");
    let data_dir = sb.home.join("data");
    let run_dir = sb.home.join("state/run");
    let host_conn = rusqlite::Connection::open(&db_path).unwrap();
    let _: (i64, i64, i64) =
        host_conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    host_conn.execute_batch("PRAGMA wal_autocheckpoint = 0;").unwrap();
    host_conn
        .execute(
            "insert into sessions(id, title, group_path, tool, dir, created_at) values('wal99999', 'ro-wal-only', 'ro-live', 'claude', ?1, 1700000001)",
            [&sb.proj()],
        )
        .unwrap();
    assert!(wal_path.is_file() && std::fs::metadata(&wal_path).unwrap().len() > 0, "expected non-empty WAL");

    let eperm_dir = sb.home.join("tmux-eperm-ro");
    std::fs::create_dir_all(&eperm_dir).unwrap();
    let eperm_tmux = eperm_dir.join("tmux");
    write(&eperm_tmux, "#!/bin/sh\necho 'error connecting to /tmp/tmux/sock (Operation not permitted)' >&2\nexit 1\n");
    std::fs::set_permissions(&eperm_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let eperm_path = format!("{}:{}", eperm_dir.display(), std::env::var("PATH").unwrap_or_default());

    struct RestorePerms(Vec<(PathBuf, u32)>);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for (p, m) in &self.0 {
                let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(*m));
            }
        }
    }
    let _perm_guard = RestorePerms(vec![
        (data_dir.clone(), 0o755),
        (run_dir.clone(), 0o755),
        (db_path.clone(), 0o644),
        (wal_path.clone(), 0o644),
        (shm_path.clone(), 0o644),
    ]);
    std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    if shm_path.exists() {
        std::fs::set_permissions(&shm_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    }
    std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let ls_out = sb
        .cmd()
        .args(["ls", "--json"])
        .env("ACA_SESSION_ID", &sender)
        .env("PATH", &eperm_path)
        .output()
        .unwrap();
    assert!(ls_out.status.success(), "ro aca ls failed: {}", String::from_utf8_lossy(&ls_out.stderr));
    let ls_json: Value = serde_json::from_slice(&ls_out.stdout).unwrap();
    assert!(
        ls_json.as_array().unwrap().iter().any(|r| r["id"] == "wal99999" && r["title"] == "ro-wal-only"),
        "ro WAL snapshot missed uncheckpointed session: {ls_json}"
    );

    let send_ro = |to: &str, text: &str| {
        let out = sb
            .cmd()
            .args(["msg", to, text])
            .env("ACA_SESSION_ID", &sender)
            .env("PATH", &eperm_path)
            .output()
            .unwrap();
        assert!(out.status.success(), "ro send to {to} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    std::thread::sleep(Duration::from_millis(20));
    let cc_out = send_ro(&cc_bell, "RO-SANDBOX-TO-BELL");
    assert!(cc_out.contains("已按门铃"), "expected Bell status: {cc_out}");
    assert_ne!(std::fs::read(&bell_path).unwrap(), bell_before);
    assert!(sb.home.join(format!("state/inbox/kick/{cc_bell}.json")).is_file());

    let agy_out = send_ro(&agy_live, "RO-SANDBOX-TO-AGY");
    assert!(agy_out.contains("沙箱内无法直连后端,已入箱并排入宿主投递"), "{agy_out}");
    let cx_out = send_ro(&cx_live, "RO-SANDBOX-TO-CODEX");
    assert!(cx_out.contains("沙箱内无法直连后端,已入箱并排入宿主投递"), "{cx_out}");
    let rev_out = send_ro(&agy_revoke, "RO-SANDBOX-TO-REVOKED");
    assert!(rev_out.contains("沙箱内无法直连后端,已入箱并排入宿主投递"), "{rev_out}");

    for (hold_id, label) in [(&hold_cc, "hold-cc"), (&hold_agy, "hold-agy"), (&hold_cx, "hold-cx")] {
        let out = send_ro(hold_id, &format!("RO-TO-{label}"));
        assert!(out.contains("它未运行:启动后再送达"), "{label} must report NOT_RUNNING: {out}");
        assert!(!sb.home.join(format!("state/inbox/kick/{hold_id}.json")).exists(), "{label} must not create kick");
    }

    std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    if shm_path.exists() {
        std::fs::set_permissions(&shm_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    drop(host_conn);

    sb.aca(&["group", "visibility", "ro-revoke", "private"]);
    let take_out = sb.as_session(&cc_bell, &["inbox", "take"], "{}");
    assert_eq!(take_out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&take_out.stderr).contains("RO-SANDBOX-TO-BELL"));

    sb.hook_as("codex", &sender, &sender_pane, r#"{"hook_event_name":"Stop","session_id":"th-ro-sender","last_assistant_message":"ok"}"#);
    assert!(sb.until(|| std::fs::read_to_string(&agy_typed).is_ok_and(|t| t.contains("RO-SANDBOX-TO-AGY"))));
    assert!(sb.until(|| std::fs::read_to_string(sb.home.join("cx-queued")).is_ok_and(|t| t.contains("RO-SANDBOX-TO-CODEX"))));
    std::thread::sleep(Duration::from_millis(250));
    assert!(std::fs::read(&agy_revoke_typed).unwrap().is_empty(), "revoked target leaked bytes after host kick flush!");
    assert_eq!(sb.json(&["inbox", &agy_revoke, "--json"])[0]["stage"], "pending");

    let cx_diag = sb.json(&["inbox", &cx_live, "--diag", "--json"]);
    assert!(
        cx_diag[0]["events"].as_array().unwrap().iter().any(|e| e["error_class"] == "sandbox_deferred"),
        "expected sandbox_deferred diag on cx_live: {cx_diag}"
    );

    sb.aca(&["rm", &sender, &cc_bell, &agy_live, &cx_live, &agy_revoke, &hold_cc, &hold_agy, &hold_cx, "wal99999"]);
}

#[test]
fn failed_start_restores_typing_state_while_the_old_process_lives() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let Some(sb) = Sandbox::new("rollback-live-old") else { return };
    sb.screen_tools();
    write(
        &sb.home.join("fake_agy_live.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\n\
             exec /bin/cat > '{home}/agy-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    let cfg_path = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg_path).unwrap();
    write(
        &cfg_path,
        &format!("{base}\n[tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fake_agy_live.sh").display()),
    );

    let sender = sb.aca(&["new", "scr", &sb.proj(), "--hold"]);
    let agy = sb.aca(&["new", "mockagy", &sb.proj(), "-t", "live-rollback-agy"]);
    let old_pane = sb.pane(&agy);
    let typed_path = sb.home.join(format!("agy-typed-{agy}"));
    assert!(sb.until(|| typed_path.exists()));
    std::thread::sleep(Duration::from_millis(120));

    let init_run = sb.run_state(&agy);
    let (recorded_pane, old_pid) = init_run.type_pane.clone().expect("started session must record type_pane");
    assert_eq!(recorded_pane, old_pane);

    // 1. Send initial message on blank pane -> typed immediately, records `type_inflight` (5s re-entrancy guard).
    assert!(sb.as_session(&sender, &["msg", &agy, "LIVE-FIRST-PROMPT"], "").status.success());
    assert!(sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains("LIVE-FIRST-PROMPT"))));

    // 2. Queue a follow-up message while still blank and inside the 5s re-entrancy window -> held as `busy_running`.
    assert!(sb.as_session(&sender, &["msg", &agy, "LIVE-BLANK-FOLLOWUP"], "").status.success());
    assert!(!std::fs::read_to_string(&typed_path).unwrap().contains("LIVE-BLANK-FOLLOWUP"));

    // 3. First conversation starts (`SessionStart` does not clear `type_inflight`), so all three typing fields are `Some(...)`.
    sb.hook_as(
        "mockagy",
        &agy,
        &old_pane,
        r#"{"hook_event_name":"SessionStart","session_id":"conv-live-first","source":"startup"}"#,
    );
    let before_start = sb.run_state(&agy);
    assert!(before_start.type_inflight.is_some(), "expected active type_inflight before failed start");
    assert_eq!(
        before_start.type_first_conv,
        Some((old_pane.clone(), old_pid, "conv-live-first".into())),
        "expected populated type_first_conv"
    );
    assert_eq!(before_start.type_pane, Some((old_pane.clone(), old_pid)), "expected populated type_pane");

    // 4. Simulate a failed `aca start` (while the real tmux server keeps `(old_pane, old_pid)` alive untouched):
    //    `list-panes` in the shim reports no pane so `start` enters `prepare_start` (clearing the 3 fields)
    //    and `new-session` captures the staged `Run` JSON before failing so `rollback_start` restores all 3 fields.
    let fail_dir = sb.home.join("tmux-fail-spawn");
    std::fs::create_dir_all(&fail_dir).unwrap();
    let fail_tmux = fail_dir.join("tmux");
    let staged_copy = sb.home.join("staged-during-start.json");
    write(
        &fail_tmux,
        &format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do\n\
               if [ \"$a\" = \"list-panes\" ]; then exit 0; fi\n\
               if [ \"$a\" = \"new-session\" ] || [ \"$a\" = \"respawn-pane\" ]; then\n\
                 cp '{}' '{}' 2>/dev/null || true\n\
                 echo 'simulated backend spawn failure' >&2\n\
                 exit 1\n\
               fi\n\
             done\n\
             exit 0\n",
            sb.run_path(&agy).display(),
            staged_copy.display()
        ),
    );
    std::fs::set_permissions(&fail_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fail_path = format!("{}:{}", fail_dir.display(), std::env::var("PATH").unwrap_or_default());

    let failed_start = sb.cmd().args(["start", &agy]).env("PATH", &fail_path).output().unwrap();
    assert!(!failed_start.status.success(), "expected simulated start failure");
    let staged_run: aca_core::runtime::Run = serde_json::from_slice(&std::fs::read(&staged_copy).unwrap()).unwrap();
    assert_eq!(
        (staged_run.type_inflight, staged_run.type_first_conv, staged_run.type_pane),
        (None, None, None),
        "prepare_start must clear all three typing fields before spawn"
    );

    let after_rollback = sb.run_state(&agy);
    assert_eq!(after_rollback.run_gen, before_start.run_gen);
    assert_eq!(after_rollback.type_inflight, before_start.type_inflight);
    assert_eq!(after_rollback.type_first_conv, before_start.type_first_conv);
    assert_eq!(after_rollback.type_pane, before_start.type_pane);
    assert_eq!(sb.pane(&agy), old_pane, "old process must still live on old_pane");

    // 5. Still within the 5-second re-entrancy window: `deliver` and a new message MUST remain held (`busy_running`, 0 B typed).
    let len_after_first = std::fs::read(&typed_path).unwrap().len();
    sb.aca(&["inbox", "deliver", &agy]);
    assert!(sb.as_session(&sender, &["msg", &agy, "LIVE-GUARDED-MSG"], "").status.success());
    assert_eq!(std::fs::read(&typed_path).unwrap().len(), len_after_first, "5s re-entrancy guard must hold after rollback");
    let inbox_mid = sb.json(&["inbox", &agy, "--json"]);
    assert_eq!(inbox_mid[1]["stage"], "pending");
    assert_eq!(inbox_mid[2]["stage"], "pending");
    let m2_id = inbox_mid[1]["id"].as_str().unwrap().to_string();
    let d2 = sb.json(&["inbox", &agy, "--diag", "--id", &m2_id, "--json"]);
    assert_eq!(d2[0]["latest"]["phase"], "held");
    assert_eq!(d2[0]["latest"]["error_class"], "busy_running");

    // 6. Once the turn finishes (`Stop`), the first-turn `BlankPane` follow-up and conversation message deliver to `old_pane`.
    sb.hook_as(
        "mockagy",
        &agy,
        &old_pane,
        r#"{"hook_event_name":"Stop","session_id":"conv-live-first","last_assistant_message":"ok"}"#,
    );
    assert!(
        sb.until(|| {
            std::fs::read_to_string(&typed_path)
                .is_ok_and(|t| t.contains("LIVE-BLANK-FOLLOWUP") && t.contains("LIVE-GUARDED-MSG"))
        }),
        "first-conversation follow-up did not deliver to original pane after Stop"
    );
    let final_typed = std::fs::read_to_string(&typed_path).unwrap();
    assert_eq!(final_typed.matches("LIVE-FIRST-PROMPT").count(), 1, "first message must not be re-typed");
}

#[test]
fn failed_start_leaves_only_inert_typing_state_after_the_old_process_exits() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let Some(sb) = Sandbox::new("rollback-dead-old") else { return };
    sb.screen_tools();
    write(
        &sb.home.join("fake_agy_dead.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\n\
             exec /bin/cat > '{home}/agy-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    let cfg_path = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg_path).unwrap();
    write(
        &cfg_path,
        &format!("{base}\n[tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fake_agy_dead.sh").display()),
    );

    // Keep an anchor session alive so the host tmux server remains running and observable after `agy` exits.
    let sender = sb.aca(&["new", "scr", &sb.proj(), "-t", "host-anchor"]);
    let sender_pane = sb.pane(&sender);

    let agy = sb.aca(&["new", "mockagy", &sb.proj(), "-t", "dead-rollback-agy"]);
    let old_pane = sb.pane(&agy);
    let typed_path = sb.home.join(format!("agy-typed-{agy}"));
    assert!(sb.until(|| typed_path.exists()));
    std::thread::sleep(Duration::from_millis(120));

    // Populate `type_pane` and `type_inflight` on the blank `agy` session, then terminate the old pane/process.
    assert!(sb.as_session(&sender, &["msg", &agy, "SEED-BEFORE-EXIT"], "").status.success());
    assert!(sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains("SEED-BEFORE-EXIT"))));
    let (_, old_pid) = sb.run_state(&agy).type_pane.expect("type_pane set");

    sb.tmux(&["kill-pane", "-t", &old_pane]);
    assert!(sb.until(|| !sb.tmux(&["list-panes", "-a", "-F", "#{pane_id}"]).lines().any(|l| l.trim() == old_pane)));
    std::fs::write(&typed_path, "").unwrap();

    // Trigger a failed `aca start` and verify rollback unconditionally restores `type_pane` and `type_inflight`
    // without probing whether `old_pid` / `old_pane` is still alive.
    let fail_dir = sb.home.join("tmux-fail-dead");
    std::fs::create_dir_all(&fail_dir).unwrap();
    let fail_tmux = fail_dir.join("tmux");
    write(
        &fail_tmux,
        "#!/bin/sh\n\
         for a in \"$@\"; do\n\
           if [ \"$a\" = \"list-panes\" ]; then exit 0; fi\n\
           if [ \"$a\" = \"new-session\" ] || [ \"$a\" = \"respawn-pane\" ]; then\n\
             echo 'simulated spawn failure after exit' >&2\n\
             exit 1\n\
           fi\n\
         done\n\
         exit 0\n",
    );
    std::fs::set_permissions(&fail_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fail_path = format!("{}:{}", fail_dir.display(), std::env::var("PATH").unwrap_or_default());
    let fail_out = sb.cmd().args(["start", &agy]).env("PATH", &fail_path).output().unwrap();
    assert!(!fail_out.status.success());

    let rolled = sb.run_state(&agy);
    assert_eq!(rolled.type_pane, Some((old_pane.clone(), old_pid)), "rollback must restore stale type_pane unconditionally");
    assert!(rolled.type_inflight.is_some(), "rollback must restore type_inflight unconditionally");
    assert_ne!(rolled.status, "ended");
    assert_eq!(rolled.idle_stopped, 0);

    let read_raw_msg = |needle: &str| -> Value {
        let raw = std::fs::read_to_string(sb.home.join(format!("state/inbox/{agy}.jsonl"))).unwrap();
        raw.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["text"].as_str().is_some_and(|t| t.contains(needle)))
            .unwrap_or_else(|| panic!("missing {needle} in {raw}"))
    };

    // (1) Host observable mode (`!readonly && !backend_blind_from_sandbox()`):
    //     `bind_target()` writes `TypeTarget::Unbound`, `deliver_inner()` returns `NOT_RUNNING`, 0 B typed, no kick.
    let host_out = sb.aca(&["msg", &agy, "HOST-OBS-UNBOUND"]);
    assert!(host_out.contains("它未运行:启动后再送达"), "expected NOT_RUNNING on host: {host_out}");
    assert!(!sb.home.join(format!("state/inbox/kick/{agy}.json")).exists());
    assert!(std::fs::read(&typed_path).unwrap().is_empty());
    assert_eq!(read_raw_msg("HOST-OBS-UNBOUND")["type_target"], "Unbound");

    // (2) Sandbox-blind and read-only modes:
    let eperm_dir = sb.home.join("tmux-eperm-dead");
    std::fs::create_dir_all(&eperm_dir).unwrap();
    let eperm_tmux = eperm_dir.join("tmux");
    write(&eperm_tmux, "#!/bin/sh\necho 'error connecting to /tmp/tmux/sock (Operation not permitted)' >&2\nexit 1\n");
    std::fs::set_permissions(&eperm_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let eperm_path = format!("{}:{}", eperm_dir.display(), std::env::var("PATH").unwrap_or_default());
    let send_blind = |text: &str| -> String {
        let out = sb
            .cmd()
            .args(["msg", &agy, text])
            .env("ACA_SESSION_ID", &sender)
            .env("PATH", &eperm_path)
            .output()
            .unwrap();
        assert!(out.status.success(), "blind msg failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // (2a) Negative preconditions under sandbox-blind mode (`status == "ended"`, `idle_stopped > 0`,
    //      `archived != 0`, or `write_pending_kick()` failure) MUST all return `NOT_RUNNING`.
    let saved_run_bytes = std::fs::read(sb.run_path(&agy)).unwrap();
    let mut ended_val: Value = serde_json::from_slice(&saved_run_bytes).unwrap();
    ended_val["status"] = serde_json::json!("ended");
    std::fs::write(sb.run_path(&agy), serde_json::to_vec(&ended_val).unwrap()).unwrap();
    let out_ended = send_blind("BLIND-ENDED-NEG");
    assert!(out_ended.contains("它未运行:启动后再送达"), "ended must report NOT_RUNNING: {out_ended}");
    assert!(!sb.home.join(format!("state/inbox/kick/{agy}.json")).exists());

    let mut idled_val: Value = serde_json::from_slice(&saved_run_bytes).unwrap();
    idled_val["idle_stopped"] = serde_json::json!(1_700_000_222u64);
    std::fs::write(sb.run_path(&agy), serde_json::to_vec(&idled_val).unwrap()).unwrap();
    let out_idled = send_blind("BLIND-IDLED-NEG");
    assert!(out_idled.contains("它未运行:启动后再送达"), "idle_stopped > 0 must report NOT_RUNNING: {out_idled}");
    assert!(!sb.home.join(format!("state/inbox/kick/{agy}.json")).exists());
    std::fs::write(sb.run_path(&agy), &saved_run_bytes).unwrap();

    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    db.execute("update sessions set archived_at = 1700000333 where id = ?1", [&agy]).unwrap();
    let out_arch = send_blind("BLIND-ARCHIVED-NEG");
    assert!(out_arch.contains("它未运行:启动后再送达"), "archived != 0 must report NOT_RUNNING: {out_arch}");
    assert!(!sb.home.join(format!("state/inbox/kick/{agy}.json")).exists());
    db.execute("update sessions set archived_at = 0 where id = ?1", [&agy]).unwrap();
    drop(db);

    let kick_root = sb.home.join("state/inbox/kick");
    let _ = std::fs::remove_dir_all(&kick_root);
    std::fs::write(&kick_root, "not-a-directory").unwrap();
    let out_kick_fail = send_blind("BLIND-KICKFAIL-NEG");
    assert!(out_kick_fail.contains("它未运行:启动后再送达"), "failed write_pending_kick must report NOT_RUNNING: {out_kick_fail}");
    std::fs::remove_file(&kick_root).unwrap();

    // (2b) Positive sandbox-blind & read-only cases (`archived == 0`, `status != "ended"`, `idle_stopped == 0`,
    //      and `write_pending_kick()` succeeds): binds `BlankPane(old_pane, old_pid)` and returns `SANDBOX_DEFERRED`.
    let out_deferred = send_blind("BLIND-DEFERRED-POS");
    assert!(out_deferred.contains("沙箱内无法直连后端,已入箱并排入宿主投递"), "expected SANDBOX_DEFERRED: {out_deferred}");
    assert!(sb.home.join(format!("state/inbox/kick/{agy}.json")).is_file());
    assert_eq!(
        read_raw_msg("BLIND-DEFERRED-POS")["type_target"],
        serde_json::json!({"BlankPane": [old_pane, old_pid]})
    );

    let data_dir = sb.home.join("data");
    let run_dir = sb.home.join("state/run");
    let db_path = data_dir.join("aca.db");
    let wal_path = data_dir.join("aca.db-wal");
    let shm_path = data_dir.join("aca.db-shm");
    struct RestoreRo(Vec<(PathBuf, u32)>);
    impl Drop for RestoreRo {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for (p, m) in &self.0 {
                let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(*m));
            }
        }
    }
    {
        let _ro_guard = RestoreRo(vec![
            (data_dir.clone(), 0o755),
            (run_dir.clone(), 0o755),
            (db_path.clone(), 0o644),
            (wal_path.clone(), 0o644),
            (shm_path.clone(), 0o644),
        ]);
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        if wal_path.exists() {
            std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        }
        if shm_path.exists() {
            std::fs::set_permissions(&shm_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        }
        std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let out_ro = send_blind("RO-DEFERRED-POS");
        assert!(out_ro.contains("沙箱内无法直连后端,已入箱并排入宿主投递"), "expected RO SANDBOX_DEFERRED: {out_ro}");
        assert_eq!(
            read_raw_msg("RO-DEFERRED-POS")["type_target"],
            serde_json::json!({"BlankPane": [old_pane, old_pid]})
        );
    }

    // (2c) Host flush (`flush_pending_kicks()` via `aca hook` + `aca inbox deliver`) while still no live pane:
    //      consumes kick marker, reports `NOT_RUNNING` on host send, types 0 B, leaves all post-exit mail `pending`.
    sb.hook_as("claude", &sender, &sender_pane, r#"{"hook_event_name":"Stop","last_assistant_message":"flush"}"#);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!sb.home.join(format!("state/inbox/kick/{agy}.json")).exists());
    sb.aca(&["inbox", "deliver", &agy]);
    let host_check = sb.aca(&["msg", &agy, "HOST-STILL-STOPPED"]);
    assert!(host_check.contains("它未运行:启动后再送达"), "{host_check}");
    assert!(std::fs::read(&typed_path).unwrap().is_empty());

    // (2d) Restart `agy` onto a new `(new_pane, new_pid)`: `stage_run` clears old typing fields, `type_matches()`
    //      rejects every old `BlankPane(old_pane, old_pid)` and `Unbound` item (0 misdelivery), and an old-PID
    //      `type_inflight` entry never blocks fresh delivery to `new_pane`.
    let _ = std::fs::remove_file(&typed_path);
    sb.aca(&["start", &agy]);
    assert!(sb.until(|| typed_path.exists()));
    std::thread::sleep(Duration::from_millis(150));
    let new_pane = sb.pane(&agy);
    assert_ne!(new_pane, old_pane);
    let restarted_run = sb.run_state(&agy);
    let (_, new_pid) = restarted_run.type_pane.expect("new type_pane set");
    assert!(restarted_run.type_inflight.is_none());
    assert!(restarted_run.type_first_conv.is_none());

    sb.aca(&["inbox", "deliver", &agy]);
    std::thread::sleep(Duration::from_millis(150));
    assert!(std::fs::read(&typed_path).unwrap().is_empty(), "old BlankPane/Unbound mail must never misdeliver to new pane");
    let items_before_fresh = sb.json(&["inbox", &agy, "-n", "50", "--json"]);
    for row in items_before_fresh.as_array().unwrap().iter().skip(1) {
        assert_eq!(row["stage"], "pending", "stale post-exit message wrongly advanced: {row}");
    }

    // Even a fresh-timestamp `type_inflight` carrying an old PID on `new_pane` must NOT block `new_pid`.
    let mut injected: Value = serde_json::from_slice(&std::fs::read(sb.run_path(&agy)).unwrap()).unwrap();
    injected["type_inflight"] = serde_json::json!({
        "pane": new_pane,
        "pid": new_pid.wrapping_add(500_000),
        "ts_ms": aca_core::paths::now_ms(),
        "conv": "",
    });
    std::fs::write(sb.run_path(&agy), serde_json::to_vec(&injected).unwrap()).unwrap();

    assert!(sb.as_session(&sender, &["msg", &agy, "FRESH-NEW-PANE-DELIVERED"], "").status.success());
    assert!(
        sb.until(|| std::fs::read_to_string(&typed_path).is_ok_and(|t| t.contains("FRESH-NEW-PANE-DELIVERED"))),
        "fresh message on new pane was blocked by stale PID guard"
    );
    let new_typed = std::fs::read_to_string(&typed_path).unwrap();
    for forbidden in [
        "HOST-OBS-UNBOUND",
        "BLIND-ENDED-NEG",
        "BLIND-IDLED-NEG",
        "BLIND-ARCHIVED-NEG",
        "BLIND-KICKFAIL-NEG",
        "BLIND-DEFERRED-POS",
        "RO-DEFERRED-POS",
        "HOST-STILL-STOPPED",
    ] {
        assert!(!new_typed.contains(forbidden), "misdelivered {forbidden} into new pane: {new_typed}");
    }
}

#[cfg(unix)]
#[test]
fn mail_to_a_session_moved_to_history_mid_delivery_is_not_typed() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let Some(sb) = Sandbox::new("history-mid-delivery") else { return };
    sb.screen_tools();
    write(
        &sb.home.join("fake_cc_hist.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nppid=$$\n(\n  \
             mf='{home}/cc-mode-'\"$ACA_SESSION_ID\"\n  \
             while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
               if [ -f \"$mf\" ]; then\n      \
                 m=$(cat \"$mf\")\n      \
                 rm -f \"$mf\"\n      \
                 if [ \"$m\" = draft ]; then\n        \
                   printf '\\033[2J\\033[H❯ UNSENT-DRAFT\\r\\n'\n      \
                 else\n        \
                   printf '\\033[2J\\033[H❯ \\r\\n'\n      \
                 fi\n    \
               fi\n    \
               sleep 0.02\n  \
             done\n\
             ) &\nexec /bin/cat > '{home}/cc-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    let cfg_path = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg_path).unwrap();
    write(
        &cfg_path,
        &format!("{base}\n[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fake_cc_hist.sh").display()),
    );

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let real_tmux = orig_path
        .split(':')
        .map(|d| PathBuf::from(d).join("tmux"))
        .find(|p| p.is_file())
        .expect("tmux in PATH");
    let pause_dir = sb.home.join("tmux-hist-pause-bin");
    std::fs::create_dir_all(&pause_dir).unwrap();
    let pause_tmux = pause_dir.join("tmux");
    write(
        &pause_tmux,
        "#!/bin/sh\n\
         is_load=0\n\
         for a in \"$@\"; do\n\
           if [ \"$a\" = \"load-buffer\" ]; then is_load=1; fi\n\
         done\n\
         if [ \"$is_load\" = 1 ] && [ -n \"$ACA_HIST_PAUSE_ARM\" ] && [ -f \"$ACA_HIST_PAUSE_ARM\" ]; then\n\
           if [ -f \"$ACA_HIST_DIAG_FILE\" ] && tail -n +\"$ACA_HIST_DIAG_START\" \"$ACA_HIST_DIAG_FILE\" 2>/dev/null | grep -q '\"phase\":\"reserved\"'; then\n\
             \"$ACA_HIST_REAL_TMUX\" \"$@\"\n\
             rc=$?\n\
             rm -f \"$ACA_HIST_PAUSE_ARM\"\n\
             printf 'PAUSED\\n' > \"$ACA_HIST_PAUSE_HIT\"\n\
             w=0\n\
             while [ ! -f \"$ACA_HIST_PAUSE_GO\" ] && [ \"$w\" -lt 750 ]; do sleep 0.02; w=$((w + 1)); done\n\
             [ -f \"$ACA_HIST_PAUSE_GO\" ] || exit 1\n\
             exit $rc\n\
           fi\n\
         fi\n\
         exec \"$ACA_HIST_REAL_TMUX\" \"$@\"\n",
    );
    std::fs::set_permissions(&pause_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let paused_path = format!("{}:{orig_path}", pause_dir.display());

    let sender = sb.aca(&["new", "scr", &sb.proj(), "--hold"]);
    let cc = sb.aca(&["new", "claude", &sb.proj(), "-t", "cc-hist-guard"]);
    let cc_pane = sb.pane(&cc);
    let cc_typed = sb.home.join(format!("cc-typed-{cc}"));
    assert!(sb.until(|| cc_typed.exists()));
    std::thread::sleep(Duration::from_millis(120));
    sb.hook_as("claude", &cc, &cc_pane, &format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{cc}","source":"startup"}}"#));

    let set_mode = |mode: &str| {
        write(&sb.home.join(format!("cc-mode-{cc}")), mode);
        if mode == "draft" {
            assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", &cc_pane]).contains("UNSENT-DRAFT")));
        } else {
            assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", &cc_pane]).contains("UNSENT-DRAFT")));
        }
    };

    // Seed `inbox_heads` cleanly with one initial delivered message, then reset `cc_typed`.
    sb.aca(&["msg", &cc, "HIST-SEED"]);
    assert!(sb.until(|| std::fs::read_to_string(&cc_typed).is_ok_and(|t| t.contains("HIST-SEED"))));
    sb.hook_as("claude", &cc, &cc_pane, &format!(r#"{{"hook_event_name":"Stop","session_id":"conv-{cc}","last_assistant_message":"seed"}}"#));
    std::fs::write(&cc_typed, "").unwrap();

    // Hold the session shift lock file externally across receipt commits to prove `save_receipt_head_checked`
    // (`Store::edit`) never acquires a session lock inside the SQLite transaction.
    let shift_lock_path = sb.home.join(format!("state/inbox/{cc}.shift"));
    std::fs::create_dir_all(shift_lock_path.parent().unwrap()).unwrap();
    let held_shift_lock = std::fs::OpenOptions::new().create(true).append(true).open(&shift_lock_path).unwrap();
    held_shift_lock.lock().unwrap();

    // 1. Pause right AFTER `tmux load-buffer` (buffer staged, 0 B on PTY) and BEFORE `before_emit` (`Store::edit` + `verify_batch_acl`):
    //    moving the session to History (`history_at > 0`) aborts inside the SQLite transaction, deletes the staged buffer,
    //    types 0 B, and keeps the message `pending`.
    set_mode("draft");
    assert!(sb.as_session(&sender, &["msg", &cc, "HIST-BOUNDARY-SECRET"], "").status.success());
    let mid = sb.json(&["inbox", &cc, "--json"])[1]["id"].as_str().unwrap().to_string();
    assert_eq!(sb.json(&["inbox", &cc, "--json"])[1]["stage"], "pending");
    set_mode("clean");

    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    let diag_file = sb.home.join(format!("state/inbox/{cc}.diag.jsonl"));
    let start_line = std::fs::read_to_string(&diag_file).map(|s| s.lines().count() + 1).unwrap_or(1);
    let arm = sb.home.join("hist-arm");
    let hit = sb.home.join("hist-hit");
    let go = sb.home.join("hist-go");
    write(&arm, "1");
    struct PausedHistGuard {
        child: Option<std::process::Child>,
        go: PathBuf,
    }
    impl Drop for PausedHistGuard {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.go, "1");
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let child = sb
        .cmd()
        .args(["inbox", "deliver", &cc])
        .env("PATH", &paused_path)
        .env("ACA_HIST_REAL_TMUX", &real_tmux)
        .env("ACA_HIST_PAUSE_ARM", &arm)
        .env("ACA_HIST_PAUSE_HIT", &hit)
        .env("ACA_HIST_PAUSE_GO", &go)
        .env("ACA_HIST_DIAG_FILE", &diag_file)
        .env("ACA_HIST_DIAG_START", start_line.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut hist_guard = PausedHistGuard { child: Some(child), go: go.clone() };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !hit.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(hit.exists(), "post-load-buffer pause did not trigger");
    assert!(sb.tmux(&["list-buffers"]).contains("aca-"), "expected staged tmux buffer before abort");
    db.execute("update sessions set history_at = 1700000500 where id = ?1", [&cc]).unwrap();
    write(&go, "1");
    let out = hist_guard.child.take().unwrap().wait_with_output().unwrap();
    assert!(out.status.success(), "deliver failed: {}", String::from_utf8_lossy(&out.stderr));

    let bufs_after = sb.tmux(&["list-buffers"]);
    assert!(!bufs_after.contains("aca-") && !bufs_after.contains("HIST-BOUNDARY-SECRET"), "leaked tmux buffer: {bufs_after}");
    assert!(std::fs::read(&cc_typed).unwrap().is_empty(), "typed into session moved to History mid-delivery!");
    assert_eq!(sb.json(&["inbox", &cc, "--json"])[1]["stage"], "pending");
    let diag = sb.json(&["inbox", &cc, "--diag", "--id", &mid, "--json"]);
    assert!(
        diag[0]["events"].as_array().unwrap().iter().any(|e| e["phase"] == "rolled_back" && e["error_class"] == "acl_revoked"),
        "expected rolled_back/acl_revoked on History move: {diag}"
    );

    // 2. While `history_at > 0`, sending/delivering returns `NOT_RUNNING` and types 0 B.
    let while_hist = sb.aca(&["msg", &cc, "HIST-WHILE-IN-HISTORY"]);
    assert!(while_hist.contains("它未运行:启动后再送达"), "expected NOT_RUNNING while in History: {while_hist}");
    assert!(std::fs::read(&cc_typed).unwrap().is_empty());

    // 3. Same-transaction `Store::edit` (`BEGIN IMMEDIATE`) contention check: move to History inside an open write tx
    //    while `deliver` waits to commit -> aborts transaction, restores `.state`, types 0 B.
    db.execute("update sessions set history_at = 0 where id = ?1", [&cc]).unwrap();
    let state_path = sb.home.join(format!("state/inbox/{cc}.state"));
    let state_before = std::fs::read(&state_path).unwrap();
    db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| sb.run(&["inbox", "deliver", &cc]));
        let staged = sb.until(|| std::fs::read(&state_path).unwrap() != state_before);
        assert!(staged, "deliver did not enter Preparing");
        db.execute("update sessions set history_at = 1700000600 where id = ?1", [&cc]).unwrap();
        db.execute_batch("COMMIT;").unwrap();
        assert!(worker.join().unwrap().status.success());
    });
    assert!(std::fs::read(&cc_typed).unwrap().is_empty(), "typed after same-tx History transition!");
    assert_eq!(std::fs::read(&state_path).unwrap(), state_before);
    assert_eq!(sb.json(&["inbox", &cc, "--json"])[1]["stage"], "pending");
    assert_eq!(sb.json(&["inbox", &cc, "--json"])[2]["stage"], "pending");

    // 4. Restoring `history_at = 0` allows clean delivery without releasing `held_shift_lock`.
    db.execute("update sessions set history_at = 0 where id = ?1", [&cc]).unwrap();
    sb.aca(&["inbox", "deliver", &cc]);
    assert!(
        sb.until(|| {
            std::fs::read_to_string(&cc_typed)
                .is_ok_and(|t| t.contains("HIST-BOUNDARY-SECRET") && t.contains("HIST-WHILE-IN-HISTORY"))
        }),
        "restored session did not receive pending mail"
    );
    assert_eq!(sb.json(&["inbox", &cc, "--json"])[1]["stage"], "unconfirmed");
    assert_eq!(sb.json(&["inbox", &cc, "--json"])[2]["stage"], "unconfirmed");
    drop(held_shift_lock);
}

#[test]
fn delayed_retries_pin_the_backend_and_drop_the_instance_token() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let Some(sb) = Sandbox::new("retry-pin-backend") else { return };
    sb.screen_tools();
    let codex_home = sb.home.join("codex-home");
    std::fs::create_dir_all(&codex_home).unwrap();
    write(
        &sb.home.join("fake_agy_pin.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\n\
             exec /bin/cat > '{home}/agy-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    write(
        &sb.home.join("fake_cx_pin.sh"),
        &format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do\n\
               if [ \"$a\" = \"queue\" ]; then\n\
                 env > '{home}/cx-retry-env.txt'\n\
                 printf '%s\\n' \"$@\" '----' >> '{home}/queued.txt'\n\
                 echo 'Queued message.'\n\
                 exit 0\n\
               fi\n\
             done\n\
             exec sleep 600\n",
            home = sb.home.display()
        ),
    );
    let cfg_path = sb.home.join("config/config.toml");
    let base = std::fs::read_to_string(&cfg_path).unwrap();
    write(
        &cfg_path,
        &format!(
            "{base}\n\
             [tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n\n\
             [tools.pincx]\nkind = \"codex\"\ncmd = [\"/bin/sh\", \"{}\"]\n\
             [tools.pincx.env]\nCODEX_HOME = \"{}\"\n",
            sb.home.join("fake_agy_pin.sh").display(),
            sb.home.join("fake_cx_pin.sh").display(),
            codex_home.display(),
        ),
    );

    let sender = sb.aca(&["new", "scr", &sb.proj(), "--hold"]);
    let agy = sb.aca(&["new", "mockagy", &sb.proj(), "-t", "pin-agy"]);
    let agy_pane = sb.pane(&agy);
    let agy_typed = sb.home.join(format!("agy-typed-{agy}"));
    assert!(sb.until(|| agy_typed.exists()));
    std::thread::sleep(Duration::from_millis(120));

    let cx = sb.aca(&["new", "pincx", &sb.proj(), "-t", "pin-cx"]);
    let cx_pane = sb.pane(&cx);
    sb.hook_as("codex", &cx, &cx_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-pin","source":"startup"}"#);

    // Poison the tmux server's global environment with `ACA_BACKEND=tern`, `TERN_PANE=99`, and `ACA_INSTANCE_TOKEN`:
    // any `tmux run-shell -b` child inherits these unless `later_tmux_shell_cmd` explicitly pins `ACA_BACKEND='tmux'`
    // and unsets `ACA_INSTANCE_TOKEN` (even when `ACA_BACKEND` was unset in the caller's own environment).
    sb.tmux(&["set-environment", "-g", "ACA_BACKEND", "tern"]);
    sb.tmux(&["set-environment", "-g", "TERN_PANE", "99"]);
    sb.tmux(&["set-environment", "-g", "ACA_INSTANCE_TOKEN", "server-poison-token"]);
    sb.tmux(&["set-environment", "-g", "ACA_SESSION_ID", "server-poison-session"]);
    sb.tmux(&["set-environment", "-g", "ACA_ATTEMPT_ID", "server-poison-attempt"]);
    sb.tmux(&["set-environment", "-g", "ACA_RUN_GEN", "777"]);

    // Pass-through `tmux` logger capturing every `run-shell` command scheduled by `later_via_host_tmux`.
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let real_tmux = orig_path
        .split(':')
        .map(|d| PathBuf::from(d).join("tmux"))
        .find(|p| p.is_file())
        .expect("tmux in PATH");
    let log_dir = sb.home.join("tmux-runshell-log");
    std::fs::create_dir_all(&log_dir).unwrap();
    let log_tmux = log_dir.join("tmux");
    let runshell_log = sb.home.join("run-shell.log");
    write(
        &log_tmux,
        &format!(
            "#!/bin/sh\n\
             prev=''\n\
             for a in \"$@\"; do\n\
               if [ \"$prev\" = \"-b\" ]; then printf '%s\\n' \"$a\" >> '{}'; fi\n\
               prev=\"$a\"\n\
             done\n\
             exec '{}' \"$@\"\n",
            runshell_log.display(),
            real_tmux.display()
        ),
    );
    std::fs::set_permissions(&log_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let logged_path = format!("{}:{orig_path}", log_dir.display());

    // 1. Trigger a 1-second delayed retry on `agy` (700ms remaining on `type_inflight`), with `ACA_BACKEND` UNSET in caller
    //    and `ACA_INSTANCE_TOKEN` set in both caller and tmux server global env.
    let (_, agy_pid) = sb.run_state(&agy).type_pane.expect("agy type_pane");
    let mut agy_run_val: Value = serde_json::from_slice(&std::fs::read(sb.run_path(&agy)).unwrap()).unwrap();
    agy_run_val["type_inflight"] = serde_json::json!({
        "pane": agy_pane,
        "pid": agy_pid,
        "ts_ms": aca_core::paths::now_ms().saturating_sub(4300),
        "conv": "",
    });
    std::fs::write(sb.run_path(&agy), serde_json::to_vec(&agy_run_val).unwrap()).unwrap();

    let send_retry = sb
        .cmd()
        .args(["msg", &agy, "PINNED-DELAYED-RETRY-OK"])
        .env("ACA_SESSION_ID", &sender)
        .env("ACA_INSTANCE_TOKEN", "caller-poison-token")
        .env("PATH", &logged_path)
        .output()
        .unwrap();
    assert!(send_retry.status.success(), "{}", String::from_utf8_lossy(&send_retry.stderr));
    assert!(String::from_utf8_lossy(&send_retry.stdout).contains("它正在运行:本轮结束后再送达"));
    let logged_cmd = std::fs::read_to_string(&runshell_log).unwrap_or_default();
    assert!(logged_cmd.contains("ACA_INSTANCE_TOKEN"), "unset list missing ACA_INSTANCE_TOKEN: {logged_cmd}");
    assert!(logged_cmd.contains("ACA_BACKEND='tmux'"), "scheduled retry did not pin ACA_BACKEND='tmux': {logged_cmd}");
    assert!(
        sb.until(|| std::fs::read_to_string(&agy_typed).is_ok_and(|t| t.contains("PINNED-DELAYED-RETRY-OK"))),
        "delayed retry failed to override tmux server's ACA_BACKEND=tern and deliver"
    );

    // 2. Verify the actual runtime environment inside a `tmux run-shell -b` delivery child (`flush_pending_kicks` -> `--after 0`):
    //    `ACA_BACKEND` is `"tmux"` and `ACA_INSTANCE_TOKEN` / `ACA_SESSION_ID` / `ACA_ATTEMPT_ID` / `ACA_RUN_GEN` are absent.
    let dlock_path = codex_home.join("app-server-daemon/daemon.lock");
    std::fs::create_dir_all(dlock_path.parent().unwrap()).unwrap();
    let dlock = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&dlock_path).unwrap();
    dlock.lock().unwrap();
    sb.aca(&["msg", &cx, "PINNED-CX-KICK-ENV"]);
    assert_eq!(sb.json(&["inbox", &cx, "--json"])[0]["stage"], "pending");
    dlock.unlock().unwrap();
    write(
        &sb.home.join(format!("state/inbox/kick/{cx}.json")),
        &serde_json::json!({"target": cx, "ts": aca_core::paths::now()}).to_string(),
    );
    let hook_out = sb
        .cmd()
        .args(["hook", "mockagy"])
        .env("ACA_SESSION_ID", &agy)
        .env("TMUX_PANE", &agy_pane)
        .env("ACA_INSTANCE_TOKEN", "caller-hook-poison-token")
        .env("PATH", &logged_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map(|mut ch| {
            use std::io::Write;
            ch.stdin
                .take()
                .unwrap()
                .write_all(br#"{"hook_event_name":"Stop","last_assistant_message":"done"}"#)
                .unwrap();
            ch.wait_with_output().unwrap()
        })
        .unwrap();
    assert!(hook_out.status.success());
    let env_dump_path = sb.home.join("cx-retry-env.txt");
    assert!(sb.until(|| env_dump_path.is_file()), "background kick delivery did not execute queue");
    let child_env = std::fs::read_to_string(&env_dump_path).unwrap();
    assert!(child_env.lines().any(|l| l == "ACA_BACKEND=tmux"), "missing ACA_BACKEND=tmux in {child_env}");
    for cleared in ["ACA_INSTANCE_TOKEN=", "ACA_SESSION_ID=", "ACA_ATTEMPT_ID=", "ACA_RUN_GEN="] {
        assert!(!child_env.contains(cleared), "leaked {cleared} into delayed retry child: {child_env}");
    }

    // 3. Cross-backend routing via LiveLoc (PR #35): a caller on `rex` delivers to a verified live tmux target,
    //    while a target recorded on an unavailable `rex` backend fails closed and stays pending.
    let from_rex = sb
        .cmd()
        .args(["msg", &agy, "CROSS-BACKEND-FROM-REX"])
        .env("ACA_BACKEND", "rex")
        .output()
        .unwrap();
    assert!(from_rex.status.success(), "{}", String::from_utf8_lossy(&from_rex.stderr));
    assert!(
        sb.until(|| std::fs::read_to_string(&agy_typed).is_ok_and(|t| t.contains("CROSS-BACKEND-FROM-REX"))),
        "expected cross-backend LiveLoc delivery from rex to live tmux agy: {}",
        String::from_utf8_lossy(&from_rex.stdout)
    );
    assert_ne!(sb.json(&["inbox", &agy, "--json"])[1]["stage"], "pending");

    let rex_only = sb.aca(&["new", "mockagy", &sb.proj(), "--hold", "-t", "rex-recorded-only"]);
    write(
        &sb.run_path(&rex_only),
        r#"{"started":1700000000,"status":"idle","backend":{"kind":"rex","pane":"rex-block-1"}}"#,
    );
    let to_rex = sb.aca(&["msg", &rex_only, "FAIL-CLOSED-TO-UNAVAILABLE-REX"]);
    assert!(
        to_rex.contains("无法送达"),
        "expected fail-closed delivery error when recorded rex backend is unavailable: {to_rex}"
    );
    assert_eq!(sb.json(&["inbox", &rex_only, "--json"])[0]["stage"], "pending");
}

#[test]
fn agy_composer_footer_wrap_and_negative_matrix_in_a_real_pane() {
    let Some(_) = Sandbox::new("agy-probe-check") else { return };
    const SHORT: &str = "? for shortcuts";
    const LONG: &str = "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%";
    const BODY: &str = "SYNTHETIC-ACA-AGY-PTY-BODY";

    let run_pty_case = |label: &str, cols: u16, screen_text: &str, agent_state: &str, confirm: Option<bool>, expect_deliver: bool, expected_err_class: Option<&str>| {
        let sb = Sandbox::new(&format!("agy-{label}")).expect("tmux");
        write(&sb.home.join("screen"), screen_text);
        write(
            &sb.home.join("fixture.sh"),
            &format!(
                "#!/bin/sh\nset -e\n\
                 while [ -d '{home}' ] && [ ! -f '{home}/go' ]; do sleep 0.02; done\n\
                 [ -d '{home}' ] || exit 0\n\
                 stty raw -echo\n\
                 while IFS= read -r line; do printf '%s\\r\\n' \"$line\"; done < '{home}/screen'\n\
                 exec /bin/cat > '{home}/typed'\n",
                home = sb.home.display()
            ),
        );
        let cfg = sb.home.join("config/config.toml");
        write(&cfg, &format!("[tools.agy]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fixture.sh").display()));
        let sid = sb.aca(&["new", "agy", &sb.proj(), "-t", "fixture"]);
        let pane = sb.pane(&sid);
        if cols > 0 {
            sb.tmux(&["resize-window", "-x", &cols.to_string(), "-y", "20", "-t", &pane]);
        }
        write(&sb.home.join("go"), "1");
        assert!(sb.until(|| sb.home.join("typed").exists()), "{label}: fixture did not start");
        std::thread::sleep(std::time::Duration::from_millis(120));
        let mut title = serde_json::json!({"conversation_id": format!("conv-{sid}"), "agent_state": agent_state});
        if let Some(c) = confirm {
            title["tool_confirmation_pending"] = serde_json::json!(c);
        }
        use std::io::Write;
        let mut h = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("ACA_SESSION_ID", &sid)
            .env("ACA_TOOL", "agy")
            .env("TMUX_PANE", &pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        h.stdin.take().unwrap().write_all(title.to_string().as_bytes()).unwrap();
        assert!(h.wait().unwrap().success());

        sb.aca(&["msg", &sid, BODY]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let item = &sb.json(&["inbox", &sid, "--json"])[0];
        let mid = item["id"].as_str().unwrap().to_string();
        let raw = std::fs::read(sb.home.join("typed")).unwrap_or_default();
        let text_count = raw.windows(BODY.len()).filter(|w| *w == BODY.as_bytes()).count();
        let ended_enter = raw.ends_with(b"\r") || raw.ends_with(b"\n");
        let diag = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        if expect_deliver {
            assert_eq!(item["stage"], "unconfirmed", "{label}: {item}");
            assert_eq!(text_count, 1, "{label}: raw={raw:?}");
            assert!(ended_enter, "{label}: missing Enter raw={raw:?}");
            assert_eq!(diag[0]["latest"]["phase"], "typed", "{label}: {diag}");
            assert_eq!(diag[0]["latest"]["effect"], "enter_pressed", "{label}: {diag}");
        } else {
            assert_eq!(item["stage"], "pending", "{label}: {item}");
            assert_eq!(raw.len(), 0, "{label}: expected 0 bytes, got raw={raw:?}");
            assert_eq!(diag[0]["latest"]["phase"], "held", "{label}: {diag}");
            assert_eq!(diag[0]["latest"]["effect"], "none", "{label}: {diag}");
            if let Some(want_err) = expected_err_class {
                assert_eq!(diag[0]["latest"]["error_class"], want_err, "{label}: {diag}");
            }
        }
    };

    run_pty_case("pos-short", 80, &format!("ready\n> \n{SHORT}\n"), "idle", None, true, None);
    run_pty_case("pos-status", 80, &format!("ready\n> \n{LONG}\n"), "idle", None, true, None);
    run_pty_case("pos-wrap40", 40, &format!("ready\n> \n{LONG}\n"), "idle", None, true, None);
    run_pty_case("pos-wrap30", 30, &format!("ready\n> \n{LONG}\n"), "idle", None, true, None);

    run_pty_case("neg-draft-s", 80, &format!("ready\n> unfinished\n{SHORT}\n"), "idle", None, false, Some("draft_present"));
    run_pty_case("neg-draft-l", 80, &format!("ready\n> unfinished\n{LONG}\n"), "idle", None, false, Some("draft_present"));
    run_pty_case("neg-multiline", 80, &format!("ready\n> line 1\n  line 2\n{LONG}\n"), "idle", None, false, Some("draft_present"));
    run_pty_case("neg-multiquote", 80, &format!("ready\n> line 1\n> \n{LONG}\n"), "idle", None, false, Some("draft_present"));
    run_pty_case("neg-menu", 80, &format!("Select a model\n↑/↓ Navigate · Enter to select\n> \n{LONG}\n"), "idle", None, false, Some("modal_or_menu"));
    run_pty_case("neg-shortcuts", 80, &format!("ready\n> \n{SHORT}\nctrl+c exit · ctrl+l clear\n"), "idle", None, false, Some("modal_or_menu"));
    run_pty_case("neg-login-scr", 80, &format!("Sign in to Antigravity\n> \n{LONG}\n"), "idle", None, false, Some("auth_screen"));
    run_pty_case("neg-auth-hook", 80, &format!("ready\n> \n{LONG}\n"), "authenticating", None, false, Some("auth_screen"));
    run_pty_case("neg-perm", 80, "Requesting permission for:\npwd\nRun this command?\n> 1. Yes, run command\n4. No, cancel\n↑/↓ Navigate\n", "idle", None, false, Some("busy_asking"));
    run_pty_case("neg-perm-file", 80, "Allow creation of this file?\n> 1. Yes\n  2. Always allow\n", "idle", None, false, Some("modal_or_menu"));
    run_pty_case("neg-perm-hook", 80, &format!("ready\n> \n{LONG}\n"), "idle", Some(true), false, Some("busy_asking"));
    run_pty_case("neg-busy", 80, &format!("○ Running (sleep 30)\nesc to cancel\n> \n{LONG}\n"), "idle", None, false, Some("busy_on_screen"));
    run_pty_case("neg-unknown", 80, "unknown screen\n", "idle", None, false, Some("composer_not_found"));

    // Conversation generation change: pending mail bound to conv-A must not be typed into conv-B.
    let sb = Sandbox::new("agy-conv-gen").expect("tmux");
    write(&sb.home.join("screen"), &format!("ready\n> draft\n{LONG}\n"));
    write(
        &sb.home.join("fixture.sh"),
        &format!(
            "#!/bin/sh\nset -e\nstty raw -echo\nppid=$$\n\
             (while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do \
             if [ -f '{home}/redraw' ]; then rm -f '{home}/redraw'; printf '\\033[H\\033[2J'; \
             while IFS= read -r line; do printf '%s\\r\\n' \"$line\"; done < '{home}/screen'; fi; sleep 0.02; done) &\n\
             while IFS= read -r line; do printf '%s\\r\\n' \"$line\"; done < '{home}/screen'\n\
             exec /bin/cat > '{home}/typed'\n",
            home = sb.home.display()
        ),
    );
    write(&sb.home.join("config/config.toml"), &format!("[tools.agy]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fixture.sh").display()));
    let sid = sb.aca(&["new", "agy", &sb.proj(), "-t", "convgen"]);
    let pane = sb.pane(&sid);
    assert!(sb.until(|| sb.home.join("typed").exists()));
    std::thread::sleep(std::time::Duration::from_millis(120));
    let send_title = |conv: &str| {
        use std::io::Write;
        let mut h = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("ACA_SESSION_ID", &sid)
            .env("ACA_TOOL", "agy")
            .env("TMUX_PANE", &pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        h.stdin
            .take()
            .unwrap()
            .write_all(serde_json::json!({"conversation_id": conv, "agent_state": "idle"}).to_string().as_bytes())
            .unwrap();
        assert!(h.wait().unwrap().success());
    };
    send_title("conv-gen-A");
    sb.aca(&["msg", &sid, "ONLY-FOR-CONV-A"]);
    assert_eq!(sb.json(&["inbox", &sid, "--json"])[0]["stage"], "pending");
    assert!(std::fs::read(sb.home.join("typed")).unwrap().is_empty());
    write(&sb.home.join("screen"), &format!("convB-ready\n> \n{LONG}\n"));
    write(&sb.home.join("redraw"), "1");
    assert!(sb.wait_screen(&pane, "convB-ready").contains("convB-ready"));
    send_title("conv-gen-B");
    sb.aca(&["inbox", "deliver", &sid]);
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(sb.json(&["inbox", &sid, "--json"])[0]["stage"], "pending");
    assert!(std::fs::read(sb.home.join("typed")).unwrap().is_empty());
    sb.aca(&["msg", &sid, "DELIVER-CONV-B"]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let inbox = sb.json(&["inbox", &sid, "--json"]);
    assert_eq!(inbox[0]["stage"], "pending");
    assert_eq!(inbox[1]["stage"], "unconfirmed");
    let raw = std::fs::read(sb.home.join("typed")).unwrap();
    assert!(!raw.windows("ONLY-FOR-CONV-A".len()).any(|w| w == b"ONLY-FOR-CONV-A"), "{raw:?}");
    assert_eq!(raw.windows("DELIVER-CONV-B".len()).filter(|w| *w == b"DELIVER-CONV-B").count(), 1, "{raw:?}");
    assert!(raw.ends_with(b"\r") || raw.ends_with(b"\n"), "{raw:?}");
}

#[test]
fn agy_multiline_drafts_footers_and_history_in_a_real_pane() {
    let Some(_) = Sandbox::new("agy-ml-probe") else { return };
    const SHORT: &str = "? for shortcuts";
    const LONG: &str = "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%";
    const BODY: &str = "SYNTHETIC-ML-AGY-PTY";

    let run_pty_case = |label: &str, screen_text: &str, expect_deliver: bool, expected_err_class: Option<&str>| {
        let sb = Sandbox::new(&format!("ml-{label}")).expect("tmux");
        write(&sb.home.join("screen"), screen_text);
        write(
            &sb.home.join("fixture.sh"),
            &format!(
                "#!/bin/sh\nset -e\n\
                 while [ -d '{home}' ] && [ ! -f '{home}/go' ]; do sleep 0.02; done\n\
                 [ -d '{home}' ] || exit 0\n\
                 stty raw -echo\n\
                 while IFS= read -r line; do printf '%s\\r\\n' \"$line\"; done < '{home}/screen'\n\
                 exec /bin/cat > '{home}/typed'\n",
                home = sb.home.display()
            ),
        );
        write(&sb.home.join("config/config.toml"), &format!("[tools.agy]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fixture.sh").display()));
        let sid = sb.aca(&["new", "agy", &sb.proj(), "-t", "ml"]);
        let pane = sb.pane(&sid);
        sb.tmux(&["resize-window", "-x", "80", "-y", "20", "-t", &pane]);
        write(&sb.home.join("go"), "1");
        assert!(sb.until(|| sb.home.join("typed").exists()), "{label}: fixture did not start");
        std::thread::sleep(std::time::Duration::from_millis(120));
        use std::io::Write;
        let mut h = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("ACA_SESSION_ID", &sid)
            .env("ACA_TOOL", "agy")
            .env("TMUX_PANE", &pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        h.stdin
            .take()
            .unwrap()
            .write_all(serde_json::json!({"conversation_id": format!("conv-{sid}"), "agent_state": "idle"}).to_string().as_bytes())
            .unwrap();
        assert!(h.wait().unwrap().success());

        sb.aca(&["msg", &sid, BODY]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let item = &sb.json(&["inbox", &sid, "--json"])[0];
        let mid = item["id"].as_str().unwrap().to_string();
        let raw = std::fs::read(sb.home.join("typed")).unwrap_or_default();
        let diag = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        if expect_deliver {
            assert_eq!(item["stage"], "unconfirmed", "{label}: {item}");
            assert_eq!(raw.windows(BODY.len()).filter(|w| *w == BODY.as_bytes()).count(), 1, "{label}: raw={raw:?}");
            assert!(raw.ends_with(b"\r") || raw.ends_with(b"\n"), "{label}: raw={raw:?}");
        } else {
            assert_eq!(item["stage"], "pending", "{label}: {item}");
            assert_eq!(raw.len(), 0, "{label}: expected 0 bytes, got raw={raw:?}");
            assert_eq!(diag[0]["latest"]["phase"], "held", "{label}: {diag}");
            assert_eq!(diag[0]["latest"]["effect"], "none", "{label}: {diag}");
            if let Some(want) = expected_err_class {
                assert_eq!(diag[0]["latest"]["error_class"], want, "{label}: {diag}");
            }
        }
    };

    run_pty_case("ce-a-ml", &format!("> first line\nsecond line\n>\n{SHORT}\n"), false, Some("draft_present"));
    run_pty_case("ce-b-wrap", &format!("> draft\n  continuation\n>\n{LONG}\n"), false, Some("draft_present"));
    run_pty_case("ce-c-unk", &format!(">\n{SHORT}   UNKNOWN_UI_STATE\n"), false, Some("composer_not_found"));
    run_pty_case("ce-d-dlg", &format!(">\n{SHORT}   [OK/Cancel]\n"), false, Some("modal_or_menu"));
    run_pty_case("ce-md-hr", &format!("> line 1\n---\nline 3\n>\n{SHORT}\n"), false, Some("draft_present"));
    run_pty_case("ce-trail", &format!(">\n{LONG}\nPress any key\n"), false, Some("composer_not_found"));

    run_pty_case("hist-blk", &format!("> previous user prompt\n\nAssistant reply text\n\n> \n{LONG}\n"), true, None);
    run_pty_case("hist-bul", &format!("> previous user prompt\n• Assistant reply line\n> \n{LONG}\n"), true, None);
}

#[test]
fn agy_footer_grammar_and_draft_boundaries_in_a_real_pane() {
    let Some(_) = Sandbox::new("agy-gram-probe") else { return };
    const SHORT: &str = "? for shortcuts";
    const LONG: &str = "? for shortcuts      auto · Gemini 4 Neon · xhigh · ▇ 84%";
    const BODY: &str = "SYNTHETIC-GRAM-AGY-PTY";

    let run_pty_case = |label: &str, cols: u16, screen_text: &str, expect_deliver: bool, expected_err_class: Option<&str>| {
        let sb = Sandbox::new(&format!("gram-{label}")).expect("tmux");
        write(&sb.home.join("screen"), screen_text);
        write(
            &sb.home.join("fixture.sh"),
            &format!(
                "#!/bin/sh\nset -e\n\
                 while [ -d '{home}' ] && [ ! -f '{home}/go' ]; do sleep 0.02; done\n\
                 [ -d '{home}' ] || exit 0\n\
                 stty raw -echo\n\
                 while IFS= read -r line; do printf '%s\\r\\n' \"$line\"; done < '{home}/screen'\n\
                 exec /bin/cat > '{home}/typed'\n",
                home = sb.home.display()
            ),
        );
        write(&sb.home.join("config/config.toml"), &format!("[tools.agy]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fixture.sh").display()));
        let sid = sb.aca(&["new", "agy", &sb.proj(), "-t", "gram"]);
        let pane = sb.pane(&sid);
        sb.tmux(&["resize-window", "-x", &cols.to_string(), "-y", "20", "-t", &pane]);
        write(&sb.home.join("go"), "1");
        assert!(sb.until(|| sb.home.join("typed").exists()), "{label}: fixture did not start");
        std::thread::sleep(std::time::Duration::from_millis(120));
        use std::io::Write;
        let mut h = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("ACA_SESSION_ID", &sid)
            .env("ACA_TOOL", "agy")
            .env("TMUX_PANE", &pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        h.stdin
            .take()
            .unwrap()
            .write_all(serde_json::json!({"conversation_id": format!("conv-{sid}"), "agent_state": "idle"}).to_string().as_bytes())
            .unwrap();
        assert!(h.wait().unwrap().success());

        sb.aca(&["msg", &sid, BODY]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let item = &sb.json(&["inbox", &sid, "--json"])[0];
        let mid = item["id"].as_str().unwrap().to_string();
        let raw = std::fs::read(sb.home.join("typed")).unwrap_or_default();
        let diag = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        if expect_deliver {
            assert_eq!(item["stage"], "unconfirmed", "{label}: {item}");
            assert_eq!(raw.windows(BODY.len()).filter(|w| *w == BODY.as_bytes()).count(), 1, "{label}: raw={raw:?}");
            assert!(raw.ends_with(b"\r") || raw.ends_with(b"\n"), "{label}: raw={raw:?}");
        } else {
            assert_eq!(item["stage"], "pending", "{label}: {item}");
            assert_eq!(raw.len(), 0, "{label}: expected 0 bytes, got raw={raw:?}");
            assert_eq!(diag[0]["latest"]["phase"], "held", "{label}: {diag}");
            assert_eq!(diag[0]["latest"]["effect"], "none", "{label}: {diag}");
            if let Some(want) = expected_err_class {
                assert_eq!(diag[0]["latest"]["error_class"], want, "{label}: {diag}");
            }
        }
    };

    run_pty_case("unk-pct-in", 80, &format!(">\n{SHORT}   UNKNOWN · 84%\n"), false, Some("composer_not_found"));
    run_pty_case("unk-pct-wr", 80, &format!(">\n{SHORT}\nUNKNOWN · 84%\n"), false, Some("composer_not_found"));
    run_pty_case("q-notlast-in", 80, &format!(">\n{SHORT}   84% · auto · high\n"), false, Some("composer_not_found"));
    run_pty_case("q-notlast-wr", 80, &format!(">\n{SHORT}\n84% · auto · high\n"), false, Some("composer_not_found"));
    run_pty_case("auto-unk-pct", 80, &format!(">\n{SHORT}   auto · UNKNOWN · 84%\n"), false, Some("composer_not_found"));
    run_pty_case("nomodel-pct", 80, &format!(">\n{SHORT}   auto · high · 84%\n"), false, Some("composer_not_found"));
    run_pty_case("eff-before-m", 80, &format!(">\n{SHORT}   auto · xhigh · Gemini 4 Neon · 84%\n"), false, Some("composer_not_found"));
    run_pty_case("mode-after-m", 80, &format!(">\n{SHORT}   Gemini 4 Neon · auto · 84%\n"), false, Some("composer_not_found"));

    run_pty_case("dr-empty", 80, &format!("> para1\n\npara2\n{SHORT}\n"), false, Some("draft_present"));
    run_pty_case("dr-bullet", 80, &format!("> draft\n• list item\n{LONG}\n"), false, Some("draft_present"));
    run_pty_case("dr-border", 80, &format!("> draft\n─────\n{LONG}\n"), false, Some("draft_present"));

    run_pty_case("pos-claude", 80, &format!(">\n{SHORT}      plan · Claude Opus 4.6 · 92%\n"), true, None);
    run_pty_case("pos-wrap40", 40, &format!(">\n{LONG}\n"), true, None);
    run_pty_case("pos-wrap30", 30, &format!(">\n{LONG}\n"), true, None);
}

#[test]
fn agy_captured_cards_narrow_wrap_and_literal_placeholder_in_a_real_pane() {
    let Some(_) = Sandbox::new("agy-cards-probe") else { return };
    const BODY: &str = "SYNTHETIC-CARDS-AGY-1531";
    const TOP: &str = "\x1b[90m────────────────────────────────────────────────────────────────────────────────";
    const SEP_CTX6: &str = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m6%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──";
    const SEP_CTX0: &str = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──";
    const PROMPT_EMPTY: &str = "\x1b[94m>\x1b[39m";
    const PROMPT_HINT: &str = "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m";
    const PROMPT_LITERAL: &str = "\x1b[94m>\x1b[39m Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
    const FOOT_5D: &str = "? for shortcuts\x1b[39m \t\t\t\x1b[33mauto\x1b[2m\x1b[39m · Gemini 4 Neon · xhigh · \x1b[0m\x1b[32m▇ 81%(5d)";
    const FOOT_4D: &str = "? for shortcuts\x1b[39m\t\t\t\t\x1b[33mauto\x1b[2m\x1b[39m · Gemini 4 Neon · xhigh · \x1b[0m\x1b[32m▇ 78%(4d)";
    const FOOT_BARE: &str = "? for shortcuts\x1b[39m                         \x1b[33mauto\x1b[2m\x1b[39m · Gemini 4 Neon · xhigh · \x1b[0m\x1b[32m▇ 81%";
    const FOOT_NO_HINT: &str = "\x1b[39m                                        \x1b[33mauto\x1b[2m\x1b[39m · Gemini 4 Neon · xhigh · \x1b[0m\x1b[32m▇ 80%(5d)";

    let run_pty_case = |label: &str, cols: u16, screen_text: &str, expect_deliver: bool, expected_err_class: Option<&str>| {
        let sb = Sandbox::new(&format!("card-{label}")).expect("tmux");
        write(&sb.home.join("screen"), screen_text);
        write(
            &sb.home.join("fixture.sh"),
            &format!(
                "#!/bin/sh\nset -e\n\
                 while [ -d '{home}' ] && [ ! -f '{home}/go' ]; do sleep 0.02; done\n\
                 [ -d '{home}' ] || exit 0\n\
                 stty raw -echo\n\
                 while IFS= read -r line; do printf '%s\\r\\n' \"$line\"; done < '{home}/screen'\n\
                 exec /bin/cat > '{home}/typed'\n",
                home = sb.home.display()
            ),
        );
        write(&sb.home.join("config/config.toml"), &format!("[tools.agy]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fixture.sh").display()));
        let sid = sb.aca(&["new", "agy", &sb.proj(), "-t", "card"]);
        let pane = sb.pane(&sid);
        sb.tmux(&["resize-window", "-x", &cols.to_string(), "-y", "24", "-t", &pane]);
        write(&sb.home.join("go"), "1");
        assert!(sb.until(|| sb.home.join("typed").exists()), "{label}: fixture did not start");
        std::thread::sleep(std::time::Duration::from_millis(120));
        use std::io::Write;
        let mut h = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("ACA_SESSION_ID", &sid)
            .env("ACA_TOOL", "agy")
            .env("TMUX_PANE", &pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        h.stdin
            .take()
            .unwrap()
            .write_all(serde_json::json!({"conversation_id": format!("conv-{sid}"), "agent_state": "idle"}).to_string().as_bytes())
            .unwrap();
        assert!(h.wait().unwrap().success());

        sb.aca(&["msg", &sid, BODY]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let item = &sb.json(&["inbox", &sid, "--json"])[0];
        let mid = item["id"].as_str().unwrap().to_string();
        let raw = std::fs::read(sb.home.join("typed")).unwrap_or_default();
        let diag = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        if expect_deliver {
            assert_eq!(item["stage"], "unconfirmed", "{label}: {item} diag={diag}");
            assert_eq!(raw.windows(BODY.len()).filter(|w| *w == BODY.as_bytes()).count(), 1, "{label}: raw={raw:?}");
            assert!(raw.ends_with(b"\r") || raw.ends_with(b"\n"), "{label}: raw={raw:?}");
        } else {
            assert_eq!(item["stage"], "pending", "{label}: {item}");
            assert_eq!(raw.len(), 0, "{label}: expected 0 bytes, got raw={raw:?}");
            assert_eq!(diag[0]["latest"]["phase"], "held", "{label}: {diag}");
            assert_eq!(diag[0]["latest"]["effect"], "none", "{label}: {diag}");
            if let Some(want) = expected_err_class {
                assert_eq!(diag[0]["latest"]["error_class"], want, "{label}: {diag}");
            }
        }
    };

    run_pty_case("empty-real", 80, &format!("{TOP}\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), true, None);
    run_pty_case("empty-4d", 80, &format!("{TOP}\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_4D}\n"), true, None);
    run_pty_case("empty-start", 80, &format!("{TOP}\n{PROMPT_HINT}\n{SEP_CTX0}\n{FOOT_5D}\n"), true, None);
    run_pty_case("day-only", 80, &format!("{PROMPT_EMPTY}\n{FOOT_5D}\n"), true, None);
    run_pty_case("sep-only", 80, &format!("{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_BARE}\n"), true, None);
    run_pty_case("hint-only", 80, &format!("{PROMPT_HINT}\n{FOOT_BARE}\n"), true, None);
    run_pty_case("wrap40-5d", 40, &format!("────────────────────────────────────────\n{PROMPT_EMPTY}\n────────────────────────────── ctx 6% ──\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(5d)\n"), true, None);
    run_pty_case("wrap30-5d", 30, &format!("──────────────────────────────\n{PROMPT_EMPTY}\n──────────────────── ctx 6% ──\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(5d)\n"), true, None);
    run_pty_case("wrap40-hint", 40, &format!("────────────────────────────────────────\n{PROMPT_HINT}\n────────────────────────────── ctx 0% ──\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 80%(5d)\n"), true, None);

    run_pty_case("lit-draft", 80, &format!("{TOP}\n{PROMPT_LITERAL}\n{SEP_CTX0}\n{FOOT_5D}\n"), false, Some("draft_present"));
    run_pty_case("gray-draft", 80, &format!("{TOP}\n\x1b[94m>\x1b[39m \x1b[90muser gray text\x1b[39m\n{SEP_CTX0}\n{FOOT_5D}\n"), false, Some("draft_present"));
    run_pty_case("bad-tag", 80, &format!("{PROMPT_EMPTY}\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(bad)\n"), false, Some("composer_not_found"));
    run_pty_case("dlg-tag", 80, &format!("{PROMPT_EMPTY}\n? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(OK/Cancel)\n"), false, Some("modal_or_menu"));
    run_pty_case("real-empty-ln", 80, &format!("{TOP}\n\x1b[94m>\x1b[39m draft para1\n\n  para2\n{SEP_CTX0}\n{FOOT_NO_HINT}\n"), false, Some("composer_not_found"));
    run_pty_case("real-bullet", 80, &format!("{TOP}\n\x1b[94m>\x1b[39m draft body\n  • list item\n{SEP_CTX0}\n{FOOT_NO_HINT}\n"), false, Some("composer_not_found"));
    run_pty_case("real-border", 80, &format!("{TOP}\n\x1b[94m>\x1b[39m draft body\n  ─────\n{SEP_CTX0}\n{FOOT_NO_HINT}\n"), false, Some("composer_not_found"));
    run_pty_case("real-lit-gt", 80, &format!("{TOP}\n\x1b[94m>\x1b[39m draft items\n  • list item\n  >\n{SEP_CTX0}\n{FOOT_NO_HINT}\n"), false, Some("composer_not_found"));
    run_pty_case("indent-gt-f", 80, &format!("{TOP}\n\x1b[94m>\x1b[39m draft items\n  • list item\n  >\n{SEP_CTX0}\n{FOOT_5D}\n"), false, Some("draft_present"));
}

#[test]
fn agy_top_border_isolates_history_and_other_tools_keep_their_draft_rule() {
    let Some(_) = Sandbox::new("agy-top-probe") else { return };
    const BODY: &str = "SYNTHETIC-TOPBORDER-AGY";
    const TOP: &str = "\x1b[90m────────────────────────────────────────────────────────────────────────────────";
    const SEP_CTX6: &str = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m6%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──";
    const SEP_CTX0: &str = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──";
    const FOOT_5D: &str = "? for shortcuts\x1b[39m\t\t\t\t\x1b[33mauto\x1b[2m\x1b[39m · Gemini 4 Neon · xhigh · \x1b[0m\x1b[32m▇ 81%(5d)";
    const PROMPT_EMPTY: &str = "\x1b[94m>\x1b[39m";
    const PROMPT_HINT: &str = "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m";

    let run_pty_case = |label: &str, screen_text: &str, expect_deliver: bool, expected_err_class: Option<&str>| {
        let sb = Sandbox::new(&format!("agytop-{label}")).expect("tmux");
        write(&sb.home.join("screen"), screen_text);
        write(
            &sb.home.join("fixture.sh"),
            &format!(
                "#!/bin/sh\nset -e\n\
                 while [ -d '{home}' ] && [ ! -f '{home}/go' ]; do sleep 0.02; done\n\
                 [ -d '{home}' ] || exit 0\n\
                 stty raw -echo\n\
                 while IFS= read -r line; do printf '%s\\r\\n' \"$line\"; done < '{home}/screen'\n\
                 exec /bin/cat > '{home}/typed'\n",
                home = sb.home.display()
            ),
        );
        write(&sb.home.join("config/config.toml"), &format!("[tools.agy]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fixture.sh").display()));
        let sid = sb.aca(&["new", "agy", &sb.proj(), "-t", "fixture"]);
        let pane = sb.pane(&sid);
        sb.tmux(&["resize-window", "-x", "80", "-y", "20", "-t", &pane]);
        write(&sb.home.join("go"), "1");
        assert!(sb.until(|| sb.home.join("typed").exists()), "{label}: fixture did not start");
        std::thread::sleep(std::time::Duration::from_millis(120));
        use std::io::Write;
        let mut h = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("ACA_SESSION_ID", &sid)
            .env("ACA_TOOL", "agy")
            .env("TMUX_PANE", &pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        h.stdin
            .take()
            .unwrap()
            .write_all(serde_json::json!({"conversation_id": format!("conv-{sid}"), "agent_state": "idle"}).to_string().as_bytes())
            .unwrap();
        assert!(h.wait().unwrap().success());

        sb.aca(&["msg", &sid, BODY]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let item = &sb.json(&["inbox", &sid, "--json"])[0];
        let mid = item["id"].as_str().unwrap().to_string();
        let raw = std::fs::read(sb.home.join("typed")).unwrap_or_default();
        let diag = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        if expect_deliver {
            assert_eq!(item["stage"], "unconfirmed", "{label}: {item} diag={diag}");
            assert_eq!(raw.windows(BODY.len()).filter(|w| *w == BODY.as_bytes()).count(), 1, "{label}: raw={raw:?}");
            assert!(raw.ends_with(b"\r") || raw.ends_with(b"\n"), "{label}: raw={raw:?}");
        } else {
            assert_eq!(item["stage"], "pending", "{label}: {item}");
            assert!(raw.is_empty(), "{label}: expected 0 B written, got {} B ({raw:?})", raw.len());
            if let Some(ec) = expected_err_class {
                assert_eq!(diag[0]["latest"]["error_class"].as_str(), Some(ec), "{label}: {diag}");
            }
        }
    };

    run_pty_case("hist-yn", &format!("Confirm with [y/n] when prompted.\n{TOP}\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), true, None);
    run_pty_case("hist-menu", &format!("Run select model if needed.\n> 1. Yes, allow once\n{TOP}\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), true, None);
    run_pty_case("hist-auth", &format!("If login required appears, refresh.\n{TOP}\n{PROMPT_HINT}\n{SEP_CTX0}\n{FOOT_5D}\n"), true, None);
    run_pty_case("hist-busy", &format!("Press esc to cancel slow jobs.\n{TOP}\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), true, None);

    run_pty_case("card-modal", &format!("{TOP}\nAllow command? [y/n]\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), false, Some("modal_or_menu"));
    run_pty_case("card-menu", &format!("{TOP}\nSelect model\n> 1. Gemini 4 Neon\n{SEP_CTX6}\n{FOOT_5D}\n"), false, Some("modal_or_menu"));
    run_pty_case("card-auth", &format!("{TOP}\nLogin required\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), false, Some("auth_screen"));
    run_pty_case("card-busy", &format!("{TOP}\n○ Running (esc to cancel)\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), false, Some("busy_on_screen"));
    run_pty_case("notop-modal", &format!("Allow command? [y/n]\n{PROMPT_EMPTY}\n{FOOT_5D}\n"), false, Some("modal_or_menu"));
    run_pty_case("notop-auth", &format!("Login required\n{PROMPT_EMPTY}\n{FOOT_5D}\n"), false, Some("auth_screen"));
    run_pty_case("indent-rule", &format!("Allow command? [y/n]\n  ────────────────\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), false, Some("modal_or_menu"));
    run_pty_case("gray-nonhint", &format!("{TOP}\n\x1b[94m>\x1b[39m \x1b[90mmy custom gray draft\x1b[39m\n{SEP_CTX0}\n{FOOT_5D}\n"), false, Some("draft_present"));
}

#[test]
fn agy_indented_footer_text_is_a_draft_and_bordered_dialogs_block() {
    let Some(_) = Sandbox::new("agy-inv-probe") else { return };
    const BODY: &str = "SYNTHETIC-INVARIANT-AGY";
    const TOP: &str = "\x1b[90m────────────────────────────────────────────────────────────────────────────────";
    const LONG_RULE: &str = "────────────────────────────";
    const SHORT_RULE: &str = "────────";
    const DBL_RULE: &str = "════════════════════════════════════════";
    const SEP_CTX6: &str = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m6%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──";
    const FOOT_5D: &str = "? for shortcuts\x1b[39m\t\t\t\t\x1b[33mauto\x1b[2m\x1b[39m · Gemini 4 Neon · xhigh · \x1b[0m\x1b[32m▇ 81%(5d)";
    const PROMPT_EMPTY: &str = "\x1b[94m>\x1b[39m";

    let run_pty_case = |label: &str, screen_text: &str, expect_deliver: bool, expected_err_class: Option<&str>| {
        let sb = Sandbox::new(&format!("agyinv-{label}")).expect("tmux");
        write(&sb.home.join("screen"), screen_text);
        write(
            &sb.home.join("fixture.sh"),
            &format!(
                "#!/bin/sh\nset -e\n\
                 while [ -d '{home}' ] && [ ! -f '{home}/go' ]; do sleep 0.02; done\n\
                 [ -d '{home}' ] || exit 0\n\
                 stty raw -echo\n\
                 while IFS= read -r line; do printf '%s\\r\\n' \"$line\"; done < '{home}/screen'\n\
                 exec /bin/cat > '{home}/typed'\n",
                home = sb.home.display()
            ),
        );
        write(&sb.home.join("config/config.toml"), &format!("[tools.agy]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fixture.sh").display()));
        let sid = sb.aca(&["new", "agy", &sb.proj(), "-t", "fixture"]);
        let pane = sb.pane(&sid);
        sb.tmux(&["resize-window", "-x", "80", "-y", "24", "-t", &pane]);
        write(&sb.home.join("go"), "1");
        assert!(sb.until(|| sb.home.join("typed").exists()), "{label}: fixture did not start");
        std::thread::sleep(std::time::Duration::from_millis(120));
        use std::io::Write;
        let mut h = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("ACA_SESSION_ID", &sid)
            .env("ACA_TOOL", "agy")
            .env("TMUX_PANE", &pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        h.stdin
            .take()
            .unwrap()
            .write_all(serde_json::json!({"conversation_id": format!("conv-{sid}"), "agent_state": "idle"}).to_string().as_bytes())
            .unwrap();
        assert!(h.wait().unwrap().success());

        sb.aca(&["msg", &sid, BODY]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let item = &sb.json(&["inbox", &sid, "--json"])[0];
        let mid = item["id"].as_str().unwrap().to_string();
        let raw = std::fs::read(sb.home.join("typed")).unwrap_or_default();
        let diag = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        if expect_deliver {
            assert_eq!(item["stage"], "unconfirmed", "{label}: {item} diag={diag}");
            assert_eq!(raw.windows(BODY.len()).filter(|w| *w == BODY.as_bytes()).count(), 1, "{label}: raw={raw:?}");
            assert!(raw.ends_with(b"\r") || raw.ends_with(b"\n"), "{label}: raw={raw:?}");
        } else {
            assert_eq!(item["stage"], "pending", "{label}: {item}");
            assert!(raw.is_empty(), "{label}: expected 0 B written, got {} B ({raw:?})", raw.len());
            if let Some(ec) = expected_err_class {
                assert_eq!(diag[0]["latest"]["error_class"].as_str(), Some(ec), "{label}: {diag}");
            }
        }
    };

    run_pty_case("indent-foot", &format!("{TOP}\n{PROMPT_EMPTY}\n  ? for shortcuts   auto · Gemini 4 Neon · xhigh · ▇ 81%(5d)\n"), false, Some("composer_not_found"));
    run_pty_case("short-rule", &format!("Allow command? [y/n]\n{SHORT_RULE}\n{PROMPT_EMPTY}\n{FOOT_5D}\n"), false, Some("modal_or_menu"));
    run_pty_case("dbl-rule", &format!("Allow command? [y/n]\n{DBL_RULE}\n{PROMPT_EMPTY}\n{FOOT_5D}\n"), false, Some("modal_or_menu"));
    run_pty_case("sand-modal", &format!("{LONG_RULE}\nRun this command?\n{LONG_RULE}\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), false, Some("modal_or_menu"));
    run_pty_case("sand-yn", &format!("{LONG_RULE}\nAllow execution? [y/n]\n{LONG_RULE}\n{PROMPT_EMPTY}\n{FOOT_5D}\n"), false, Some("modal_or_menu"));
    run_pty_case("sand-auth", &format!("{DBL_RULE}\nLogin required\n{LONG_RULE}\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), false, Some("auth_screen"));
    run_pty_case("card-menu8", &format!("{TOP}\nSelect model\n1. A\n2. B\n3. C\n4. D\n5. E\n6. F\n7. G\n8. H\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), false, Some("modal_or_menu"));
    run_pty_case("card-noise", &format!("{TOP}\nUnrecognized card banner\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), false, Some("composer_not_found"));
    run_pty_case("scroll-menu", &format!("Select a model\n1. A\n2. B\n3. C\n4. D\n5. E\n6. F\n7. G\n8. H\n9. I\n10. J\n{PROMPT_EMPTY}\n{FOOT_5D}\n"), false, Some("modal_or_menu"));
    run_pty_case("nofoot-drf", &format!("{TOP}\n{PROMPT_EMPTY}\n  DRAFT\n{SEP_CTX6}\n                                        auto · Gemini 4 Neon · xhigh · ▇ 81%(5d)\n"), false, Some("composer_not_found"));
    run_pty_case("ok-hist", &format!("Confirm with [y/n] when prompted.\n{TOP}\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), true, None);
    run_pty_case("ok-summary", &format!("{LONG_RULE}\nAll checks passed.\n{LONG_RULE}\n{PROMPT_EMPTY}\n{SEP_CTX6}\n{FOOT_5D}\n"), true, None);
}

#[test]
fn agy_long_bordered_dialogs_and_menus_block_input() {
    let Some(_) = Sandbox::new("agy-longdlg-probe") else { return };
    const BODY: &str = "SYNTHETIC-LONGDLG-AGY";
    const TOP: &str = "\x1b[90m────────────────────────────────────────────────────────────────────────────────";
    const LONG_RULE: &str = "────────────────────────────";
    const SHORT_RULE: &str = "────────";
    const SEP_CTX6: &str = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m6%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──";
    const FOOT_5D: &str = "? for shortcuts\x1b[39m\t\t\t\t\x1b[33mauto\x1b[2m\x1b[39m · Gemini 4 Neon · xhigh · \x1b[0m\x1b[32m▇ 81%(5d)";
    const PROMPT_EMPTY: &str = "\x1b[94m>\x1b[39m";

    let run_pty_case = |label: &str, rows: u16, screen_text: &str, expect_deliver: bool, expected_err_class: Option<&str>| {
        let sb = Sandbox::new(&format!("agylong-{label}")).expect("tmux");
        write(&sb.home.join("screen"), screen_text);
        write(
            &sb.home.join("fixture.sh"),
            &format!(
                "#!/bin/sh\nset -e\n\
                 while [ -d '{home}' ] && [ ! -f '{home}/go' ]; do sleep 0.02; done\n\
                 [ -d '{home}' ] || exit 0\n\
                 stty raw -echo\n\
                 while IFS= read -r line; do printf '%s\\r\\n' \"$line\"; done < '{home}/screen'\n\
                 exec /bin/cat > '{home}/typed'\n",
                home = sb.home.display()
            ),
        );
        write(&sb.home.join("config/config.toml"), &format!("[tools.agy]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fixture.sh").display()));
        let sid = sb.aca(&["new", "agy", &sb.proj(), "-t", "fixture"]);
        let pane = sb.pane(&sid);
        sb.tmux(&["resize-window", "-x", "80", "-y", &rows.to_string(), "-t", &pane]);
        write(&sb.home.join("go"), "1");
        assert!(sb.until(|| sb.home.join("typed").exists()), "{label}: fixture did not start");
        std::thread::sleep(std::time::Duration::from_millis(120));
        use std::io::Write;
        let mut h = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("ACA_SESSION_ID", &sid)
            .env("ACA_TOOL", "agy")
            .env("TMUX_PANE", &pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        h.stdin
            .take()
            .unwrap()
            .write_all(serde_json::json!({"conversation_id": format!("conv-{sid}"), "agent_state": "idle"}).to_string().as_bytes())
            .unwrap();
        assert!(h.wait().unwrap().success());

        sb.aca(&["msg", &sid, BODY]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let item = &sb.json(&["inbox", &sid, "--json"])[0];
        let mid = item["id"].as_str().unwrap().to_string();
        let raw = std::fs::read(sb.home.join("typed")).unwrap_or_default();
        let diag = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        if expect_deliver {
            assert_eq!(item["stage"], "unconfirmed", "{label}: {item} diag={diag}");
            assert_eq!(raw.windows(BODY.len()).filter(|w| *w == BODY.as_bytes()).count(), 1, "{label}: raw={raw:?}");
            assert!(raw.ends_with(b"\r") || raw.ends_with(b"\n"), "{label}: raw={raw:?}");
        } else {
            assert_eq!(item["stage"], "pending", "{label}: {item}");
            assert!(raw.is_empty(), "{label}: expected 0 B written, got {} B ({raw:?})", raw.len());
            if let Some(ec) = expected_err_class {
                assert_eq!(diag[0]["latest"]["error_class"].as_str(), Some(ec), "{label}: {diag}");
            }
        }
    };

    for n in [9usize, 15, 25, 60] {
        let mut cmd_box = vec![LONG_RULE.to_string(), "Requesting permission for:".to_string(), "Run this command?".to_string()];
        while cmd_box.len() - 1 < n {
            if cmd_box.len() == 6 {
                cmd_box.push(SHORT_RULE.to_string());
            } else {
                cmd_box.push(format!("  arg-line-{}", cmd_box.len()));
            }
        }
        cmd_box.extend([LONG_RULE.to_string(), PROMPT_EMPTY.to_string(), SEP_CTX6.to_string(), FOOT_5D.to_string()]);
        run_pty_case(&format!("runcmd-{n}"), 75, &(cmd_box.join("\n") + "\n"), false, Some("modal_or_menu"));

        let mut model_box = vec![LONG_RULE.to_string(), "Select model".to_string()];
        let mut idx = 1usize;
        while model_box.len() - 1 < n {
            model_box.push(format!("{idx}. Gemini Model Option {idx}"));
            idx += 1;
        }
        model_box.extend([LONG_RULE.to_string(), PROMPT_EMPTY.to_string(), SEP_CTX6.to_string(), FOOT_5D.to_string()]);
        run_pty_case(&format!("selmod-{n}"), 75, &(model_box.join("\n") + "\n"), false, Some("modal_or_menu"));
    }

    for n in [25usize, 60] {
        let mut hist = vec![
            "Confirm with [y/n] if prompted.".to_string(),
            "Run select model when switching.".to_string(),
            "> 1. Earlier quoted choice".to_string(),
        ];
        while hist.len() < n {
            hist.push(format!("Normal reply paragraph line {}", hist.len()));
        }
        hist.extend([TOP.to_string(), PROMPT_EMPTY.to_string(), SEP_CTX6.to_string(), FOOT_5D.to_string()]);
        run_pty_case(&format!("histok-{n}"), 75, &(hist.join("\n") + "\n"), true, None);
    }

    for count in [10usize, 15] {
        let items = (1..=count).map(|i| format!("{i}. Model Choice {i}")).collect::<Vec<_>>().join("\n");
        let with_hdr = format!("Select model\n{items}\n{SHORT_RULE}\n{PROMPT_EMPTY}\n{FOOT_5D}\n");
        run_pty_case(&format!("short-hdr-{count}"), 40, &with_hdr, false, Some("modal_or_menu"));
        let no_hdr = format!("{items}\n{SHORT_RULE}\n{PROMPT_EMPTY}\n{FOOT_5D}\n");
        run_pty_case(&format!("short-nohdr-{count}"), 40, &no_hdr, false, Some("modal_or_menu"));
    }
}

#[test]
fn agy_menus_above_a_short_divider_block_input() {
    let Some(_) = Sandbox::new("agy-div-probe") else { return };
    const BODY: &str = "SYNTHETIC-DIVIDER-AGY";
    const TOP: &str = "\x1b[90m────────────────────────────────────────────────────────────────────────────────";
    const SHORT_RULE: &str = "────────";
    const DBL_RULE: &str = "════════════════════════════════════════";
    const SEP_CTX6: &str = "\x1b[90m──────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m6%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──";
    const FOOT_5D: &str = "? for shortcuts\x1b[39m\t\t\t\t\x1b[33mauto\x1b[2m\x1b[39m · Gemini 4 Neon · xhigh · \x1b[0m\x1b[32m▇ 81%(5d)";
    const PROMPT_EMPTY: &str = "\x1b[94m>\x1b[39m";

    let run_pty_case = |label: &str, rows: u16, screen_text: &str, expect_deliver: bool, expected_err_class: Option<&str>| {
        let sb = Sandbox::new(&format!("agydiv-{label}")).expect("tmux");
        write(&sb.home.join("screen"), screen_text);
        write(
            &sb.home.join("fixture.sh"),
            &format!(
                "#!/bin/sh\nset -e\n\
                 while [ -d '{home}' ] && [ ! -f '{home}/go' ]; do sleep 0.02; done\n\
                 [ -d '{home}' ] || exit 0\n\
                 stty raw -echo\n\
                 while IFS= read -r line; do printf '%s\\r\\n' \"$line\"; done < '{home}/screen'\n\
                 exec /bin/cat > '{home}/typed'\n",
                home = sb.home.display()
            ),
        );
        write(&sb.home.join("config/config.toml"), &format!("[tools.agy]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fixture.sh").display()));
        let sid = sb.aca(&["new", "agy", &sb.proj(), "-t", "fixture"]);
        let pane = sb.pane(&sid);
        sb.tmux(&["resize-window", "-x", "80", "-y", &rows.to_string(), "-t", &pane]);
        write(&sb.home.join("go"), "1");
        assert!(sb.until(|| sb.home.join("typed").exists()), "{label}: fixture did not start");
        std::thread::sleep(std::time::Duration::from_millis(120));
        use std::io::Write;
        let mut h = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("ACA_SESSION_ID", &sid)
            .env("ACA_TOOL", "agy")
            .env("TMUX_PANE", &pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        h.stdin
            .take()
            .unwrap()
            .write_all(serde_json::json!({"conversation_id": format!("conv-{sid}"), "agent_state": "idle"}).to_string().as_bytes())
            .unwrap();
        assert!(h.wait().unwrap().success());

        sb.aca(&["msg", &sid, BODY]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let item = &sb.json(&["inbox", &sid, "--json"])[0];
        let mid = item["id"].as_str().unwrap().to_string();
        let raw = std::fs::read(sb.home.join("typed")).unwrap_or_default();
        let diag = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        if expect_deliver {
            assert_eq!(item["stage"], "unconfirmed", "{label}: {item} diag={diag}");
            assert_eq!(raw.windows(BODY.len()).filter(|w| *w == BODY.as_bytes()).count(), 1, "{label}: raw={raw:?}");
            assert!(raw.ends_with(b"\r") || raw.ends_with(b"\n"), "{label}: raw={raw:?}");
        } else {
            assert_eq!(item["stage"], "pending", "{label}: {item}");
            assert!(raw.is_empty(), "{label}: expected 0 B written, got {} B ({raw:?})", raw.len());
            if let Some(ec) = expected_err_class {
                assert_eq!(diag[0]["latest"]["error_class"].as_str(), Some(ec), "{label}: {diag}");
            }
        }
    };

    let items_12 = (1..=12).map(|i| format!("{i}. Model {i}")).collect::<Vec<_>>().join("\n");
    for (label, screen) in [
        ("noblank", format!("{items_12}\n{SHORT_RULE}\n{PROMPT_EMPTY}\n{FOOT_5D}\n")),
        ("above1", format!("{items_12}\n\n{SHORT_RULE}\n{PROMPT_EMPTY}\n{FOOT_5D}\n")),
        ("below1", format!("{items_12}\n{SHORT_RULE}\n\n{PROMPT_EMPTY}\n{FOOT_5D}\n")),
        ("both2", format!("{items_12}\n\n\n{SHORT_RULE}\n\n\n{PROMPT_EMPTY}\n{FOOT_5D}\n")),
        ("hdrblk", format!("Select model\n\n{items_12}\n\n{SHORT_RULE}\n\n{PROMPT_EMPTY}\n{FOOT_5D}\n")),
        ("dblblk", format!("{items_12}\n\n{DBL_RULE}\n\n{PROMPT_EMPTY}\n{FOOT_5D}\n")),
    ] {
        run_pty_case(label, 40, &screen, false, Some("modal_or_menu"));
    }

    let mut hist = vec!["Confirm [y/n] or select model:".to_string(), items_12];
    for i in 1..=20 {
        hist.push(format!("Normal reply output line {i}"));
    }
    hist.extend([TOP.to_string(), PROMPT_EMPTY.to_string(), SEP_CTX6.to_string(), FOOT_5D.to_string()]);
    run_pty_case("pos-top", 50, &(hist.join("\n") + "\n"), true, None);

    run_pty_case(
        "pos-legacy",
        30,
        "1. First item\n2. Second item\n\n> \n? for shortcuts      plan · Claude Opus 4.6 · 92%\n",
        true,
        None,
    );
}

#[test]
fn agy_digitless_models_and_truncated_hints_are_recognized() {
    use std::io::Write;
    let Some(_) = Sandbox::new("agy-models-probe") else { return };
    const BODY: &str = "SYNTHETIC-MODELS-AGY-160-BODY";

    let run_pty_case = |label: &str, cols: u16, screen_text: &str, expect_deliver: bool, expected_err_class: Option<&str>| {
        let sb = Sandbox::new(&format!("mod-{label}")).expect("tmux");
        write(&sb.home.join("screen"), screen_text);
        write(
            &sb.home.join("fixture.sh"),
            &format!(
                "#!/bin/sh\nset -e\n\
                 while [ -d '{home}' ] && [ ! -f '{home}/go' ]; do sleep 0.02; done\n\
                 [ -d '{home}' ] || exit 0\n\
                 stty raw -echo\n\
                 cat '{home}/screen'\n\
                 touch '{home}/drawn'\n\
                 exec /bin/cat > '{home}/typed'\n",
                home = sb.home.display()
            ),
        );
        add_config(&sb, &format!("[tools.mockagy]\nkind = \"agy\"\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fixture.sh").display()));
        let sid = sb.aca(&["new", "mockagy", &sb.proj(), "-t", &format!("mod-{label}")]);
        let pane = sb.pane(&sid);
        sb.tmux(&["resize-window", "-t", &pane, "-x", &cols.to_string(), "-y", "24"]);
        write(&sb.home.join("go"), "1");
        assert!(sb.until(|| sb.home.join("drawn").exists()), "{label}: screen not drawn");
        std::thread::sleep(std::time::Duration::from_millis(120));

        let mut h = sb
            .cmd()
            .args(["hook-title", "agy"])
            .env("ACA_SESSION_ID", &sid)
            .env("ACA_TOOL", "agy")
            .env("TMUX_PANE", &pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        h.stdin
            .take()
            .unwrap()
            .write_all(serde_json::json!({"conversation_id": format!("conv-{sid}"), "agent_state": "idle"}).to_string().as_bytes())
            .unwrap();
        assert!(h.wait().unwrap().success());

        sb.aca(&["msg", &sid, BODY]);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let item = &sb.json(&["inbox", &sid, "--json"])[0];
        let mid = item["id"].as_str().unwrap().to_string();
        let raw = std::fs::read(sb.home.join("typed")).unwrap_or_default();
        let diag = sb.json(&["inbox", &sid, "--diag", "--id", &mid, "--json"]);
        if expect_deliver {
            assert_eq!(item["stage"], "unconfirmed", "{label}: {item} diag={diag}");
            assert_eq!(raw.windows(BODY.len()).filter(|w| *w == BODY.as_bytes()).count(), 1, "{label}: raw={raw:?}");
            assert!(raw.ends_with(b"\r") || raw.ends_with(b"\n"), "{label}: raw={raw:?}");
        } else {
            assert_eq!(item["stage"], "pending", "{label}: {item}");
            assert!(raw.is_empty(), "{label}: expected 0 B written, got {} B ({raw:?})", raw.len());
            if let Some(ec) = expected_err_class {
                assert_eq!(diag[0]["latest"]["error_class"].as_str(), Some(ec), "{label}: {diag}");
            }
        }
    };

    let top130 = "\x1b[90m──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────";
    let hint130 = "\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m";
    let empty_p = "\x1b[94m>\x1b[39m";
    let ctx0 = "\x1b[90m────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx 0% \x1b[0m\x1b[90m──";
    let ctx3 = "\x1b[90m────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m3%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──";
    let neon15 = "? for shortcuts\x1b[39m                                                                             \x1b[33mauto\x1b[2m\x1b[39m · Gemini Neon · xhigh · \x1b[0;1m\x1b[31m▂ 15%(1d)";
    let neon14 = "? for shortcuts\x1b[39m                                                                             \x1b[33mauto\x1b[2m\x1b[39m · Gemini Neon · xhigh · \x1b[0;1m\x1b[31m▂ 14%(1d)";

    run_pty_case("g3-ready", 132, &format!("{top130}\r\n{hint130}\r\n{ctx0}\r\n{neon15}"), true, None);
    run_pty_case("g4-hist", 132, &format!("  Select model [y/n]\r\n\r\n{top130}\r\n{hint130}\r\n{ctx3}\r\n{neon14}"), true, None);
    run_pty_case("g1-final", 132, &format!("{top130}\r\n{empty_p}\r\n{ctx3}\r\n{neon14}"), true, None);
    run_pty_case("g6-full", 132, &format!("{top130}\r\n{empty_p}\r\n{ctx3}\r\n{neon15}"), true, None);
    run_pty_case(
        "g120w-40",
        40,
        "\x1b[90m────────────────────────────────────────\r\n\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands a...\x1b[39m\r\n\x1b[90m──────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m3%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──\r\n? for shortcuts\x1b[39m",
        true,
        None,
    );
    run_pty_case(
        "acc-none",
        132,
        &format!("{top130}\r\n{empty_p}\r\n{ctx0}\r\n? for shortcuts\x1b[39m      accept-edits · Gemini Flash · none · ▇ 90%(5h)"),
        true,
        None,
    );

    // Framed composer with an unlisted future model name is accepted as Ready under the unified rule.
    run_pty_case(
        "unk-mod",
        132,
        &format!("{top130}\r\n{empty_p}\r\n{ctx0}\r\n? for shortcuts\x1b[39m      auto · Mystery Model · xhigh · ▂ 15%(1d)"),
        true,
        None,
    );

    // Negative controls: real draft card, short `foo...` user draft, and borderless unknown model -> 0 B blocked.
    run_pty_case(
        "g120n-dr",
        132,
        &format!(
            "\x1b[1m\x1b[34m  END SAMPLE-TOKEN-ALPHA\x1b[0m\r\n\r\n  LONG SAMPLE-TOKEN-ALPHA\r\n\r\n{top130}\r\n\
             \x1b[94m>\x1b[39m No tools. Reply only SHORT SAMPLE-TOKEN-BETA\r\n\
             \x1b[90m────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\x1b[2m\x1b[39m ctx \x1b[0m\x1b[34m7%\x1b[2m\x1b[39m \x1b[0m\x1b[90m──\r\n\
             \x1b[39m                                                                                           \x1b[33mauto\x1b[2m\x1b[39m · Claude Sonnet 5.5 · low · \x1b[0m\x1b[32m█ 100%"
        ),
        false,
        None,
    );
    run_pty_case(
        "foo-dots",
        80,
        "\x1b[90m────────────────────────────────────────\r\n\x1b[94m>\x1b[39m \x1b[90mfoo...\x1b[39m\r\n\x1b[90m────────────────────────────── ctx 3% ──\r\n? for shortcuts\x1b[39m",
        false,
        Some("draft_present"),
    );
    run_pty_case(
        "unk-mod-noborder",
        132,
        &format!("{empty_p}\r\n? for shortcuts\x1b[39m      auto · Mystery Model · xhigh · ▂ 15%(1d)"),
        false,
        Some("composer_not_found"),
    );
}

#[test]
fn notify_fulltext_e2e_snapshot_clean_workspace_and_rm() {
    let Some(sb) = Sandbox::new("f10") else { return };
    let proj = sb.proj();
    let before_entries: Vec<_> = std::fs::read_dir(&proj).unwrap().flatten().map(|e| e.file_name()).collect();
    let parent = sb.aca(&["new", "fake", &proj, "-t", "parent"]);
    let worker = sb.aca(&["new", "fake", &proj, "-t", "worker", "--parent", &parent, "--notify", "all"]);
    let long_reply = "S".repeat(8_200);
    let payload = serde_json::json!({
        "hook_event_name": "Stop",
        "session_id": "conv-f10",
        "last_assistant_message": long_reply,
    });
    sb.hook(&worker, &sb.pane(&worker), &payload.to_string());
    assert!(sb.until(|| sb.json(&["inbox", &parent, "--json"]).as_array().is_some_and(|a| !a.is_empty())));
    let inbox = sb.json(&["inbox", &parent, "--json"]);
    let msg_id = inbox[0]["id"].as_str().unwrap();
    let msg_text = inbox[0]["text"].as_str().unwrap();
    let snap = sb.home.join(format!("state/inbox/notices/{parent}/{msg_id}.txt"));
    assert!(snap.is_file(), "expected snapshot at {} (text={msg_text})", snap.display());
    assert_eq!(std::fs::read_to_string(&snap).unwrap(), long_reply);
    assert!(msg_text.contains(&snap.display().to_string()) && msg_text.contains("sha256:"));
    let after_entries: Vec<_> = std::fs::read_dir(&proj).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(before_entries, after_entries, "workspace directory must remain untouched");

    // Removing the parent cleans up notices/<parent>/ completely.
    sb.aca(&["rm", &worker, &parent]);
    assert!(!sb.home.join(format!("state/inbox/notices/{parent}")).exists());
}

#[test]
fn idle_drain_single_lock_backoff_cleanup_and_release() {
    use std::time::{Duration, Instant};

    let Some(sb) = Sandbox::new("idledrn") else { return };
    sb.screen_tools();
    write(
        &sb.home.join("fake_cc.sh"),
        &format!(
            "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nppid=$$\n(\n  \
             mf='{home}/cc-mode-'\"$ACA_SESSION_ID\"\n  \
             while [ -d '{home}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
               if [ -f \"$mf\" ]; then\n      \
                 m=$(cat \"$mf\")\n      \
                 rm -f \"$mf\"\n      \
                 if [ \"$m\" = draft ]; then\n        \
                   printf '\\033[2J\\033[H❯ UNSENT-DRAFT\\r\\n'\n      \
                 else\n        \
                   printf '\\033[2J\\033[H❯ \\r\\n'\n      \
                 fi\n    \
               fi\n    \
               sleep 0.02\n  \
             done\n\
             ) &\nexec /bin/cat > '{home}/cc-typed-'\"$ACA_SESSION_ID\"\n",
            home = sb.home.display()
        ),
    );
    add_config(
        &sb,
        &format!("[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n", sb.home.join("fake_cc.sh").display()),
    );
    let set_cc_mode = |id: &str, mode: &str, pane: &str| {
        write(&sb.home.join(format!("cc-mode-{id}")), mode);
        if mode == "draft" {
            assert!(sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENT-DRAFT")));
        } else {
            assert!(sb.until(|| !sb.tmux(&["capture-pane", "-p", "-t", pane]).contains("UNSENT-DRAFT")));
        }
    };

    let proj = sb.proj();
    let s = sb.aca(&["new", "claude", &proj, "-t", "drainer"]);
    let pane = sb.pane(&s);
    let typed = sb.home.join(format!("cc-typed-{s}"));
    assert!(sb.until(|| typed.exists()));
    set_cc_mode(&s, "draft", &pane);

    // Send 5 messages while draft blocks typing -> held behind single retry/<sid>.lock and <= 1 deliver process.
    for i in 1..=5 {
        sb.aca(&["msg", &s, &format!("HOLD-{i}")]);
    }
    let retry_dir = sb.home.join("state/inbox/retry");
    assert!(sb.until(|| retry_dir.join(format!("{s}.lock")).is_file()), "retry lock not created");
    let locks: Vec<_> = std::fs::read_dir(&retry_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&s))
        .collect();
    assert_eq!(locks.len(), 1, "must maintain at most 1 lock file per session: {locks:?}");
    let deliver_procs = std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read(e.path().join("cmdline")).ok())
        .filter(|raw| {
            let parts: Vec<&str> = raw.split(|b| *b == 0).filter_map(|p| std::str::from_utf8(p).ok()).collect();
            parts.windows(3).any(|w| w[0] == "inbox" && w[1] == "deliver" && w[2] == s)
                && parts.contains(&"--attempt")
        })
        .count();
    assert!(deliver_procs <= 1, "expected <= 1 retry chain process for 5 held messages, got {deliver_procs}");

    // Clearing the draft lets the single-locked retry chain drain all 5 held messages automatically.
    set_cc_mode(&s, "clean", &pane);
    assert!(
        sb.until(|| {
            let body = std::fs::read_to_string(&typed).unwrap_or_default();
            (1..=5).all(|i| body.contains(&format!("HOLD-{i}")))
        }),
        "retry chain did not drain all 5 held messages after draft cleared"
    );

    let spawn_locked_holder = |sid: &str| {
        let run_gen = sb.run_json(sid)["run_gen"].as_u64().unwrap_or(0);
        let child = std::process::Command::new(env!("CARGO_BIN_EXE_aca"))
            .args(["inbox", "deliver", sid, "--after", "20", "--attempt", "1", "--expect-gen", &run_gen.to_string()])
            .env("ACA_HOME", &sb.home)
            .env("HOME", &sb.home)
            .env("ACA_TMUX_SOCKET", &sb.socket)
            .env("ACA_LANG", "zh")
            .spawn()
            .unwrap();
        let lock_path = retry_dir.join(format!("{sid}.lock"));
        assert!(
            sb.until(|| {
                std::fs::OpenOptions::new().read(true).write(true).open(&lock_path).is_ok_and(|f| f.try_lock().is_err())
            }),
            "deliver child did not lock retry/{sid}.lock"
        );
        (child, lock_path)
    };
    let assert_sigterm = |mut child: std::process::Child, label: &str| {
        use std::os::unix::process::ExitStatusExt;
        let t = Instant::now();
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if t.elapsed() > Duration::from_millis(1500) {
                let _ = child.kill();
                panic!("{label} did not terminate external retry holder within 1.5s");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(status.signal(), Some(15), "{label} must stop holder via SIGTERM, got {status:?}");
    };

    // 1. session.rs:1443 record_stop (`aca stop`) sends SIGTERM to external retry holder.
    let s2 = sb.aca(&["new", "claude", &proj, "-t", "stopper"]);
    let (h_stop, s2_lock) = spawn_locked_holder(&s2);
    sb.aca(&["stop", &s2]);
    assert_sigterm(h_stop, "aca stop");
    let f2 = std::fs::OpenOptions::new().read(true).write(true).open(&s2_lock).unwrap();
    assert!(f2.try_lock().is_ok(), "retry lock must be free after stop");
    drop(f2);

    // 2. session.rs:1048 prepare_start (`aca start`) sends SIGTERM to external retry holder
    //    (restore idle status on stopped session so holder stays asleep until prepare_start kills it).
    let run_s2_path = sb.home.join(format!("state/run/{s2}.json"));
    let mut run_s2: Value = serde_json::from_str(&std::fs::read_to_string(&run_s2_path).unwrap()).unwrap();
    run_s2["status"] = serde_json::json!("idle");
    run_s2["idle_stopped"] = serde_json::json!(0);
    write(&run_s2_path, &run_s2.to_string());
    let (h_start, _) = spawn_locked_holder(&s2);
    sb.aca(&["start", &s2]);
    assert_sigterm(h_start, "aca start (prepare_start)");

    // 3. session.rs:2292 remove_resolved (`aca rm`) sends SIGTERM to external retry holder & removes lock.
    let (h_rm, _) = spawn_locked_holder(&s2);
    sb.aca(&["rm", &s2]);
    assert_sigterm(h_rm, "aca rm (remove_resolved)");
    assert!(!s2_lock.exists(), "rm must remove retry lock");

    // 4. session.rs:2357 release (`aca release`) sends SIGTERM to external retry holder & removes lock/notices/pending/cap.
    let notice_dir = sb.home.join(format!("state/inbox/notices/{s}"));
    std::fs::create_dir_all(&notice_dir).unwrap();
    std::fs::write(notice_dir.join("snap.txt"), "snap").unwrap();
    std::fs::write(sb.home.join(format!("state/inbox/notices/.pending-{s}.json")), "{}").unwrap();
    let cap_dir = sb.home.join("state/peer-caps");
    std::fs::create_dir_all(&cap_dir).unwrap();
    std::fs::write(cap_dir.join(format!("{s}.cap")), "{}").unwrap();
    let (h_rel, _) = spawn_locked_holder(&s);
    sb.aca(&["release", &s]);
    assert_sigterm(h_rel, "aca release");
    assert!(!retry_dir.join(format!("{s}.lock")).exists(), "release must remove retry lock");
    assert!(!notice_dir.exists(), "release must remove notices dir");
    assert!(!sb.home.join(format!("state/inbox/notices/.pending-{s}.json")).exists(), "release must remove pending notice");
    assert!(!cap_dir.join(format!("{s}.cap")).exists(), "release must revoke cap");
}

#[test]
fn idle_drain_and_notify_fulltext_work_under_symlinked_aca_home_and_state() {
    let Some(sb) = Sandbox::new("symhome") else { return };
    let base = sb.home.clone();
    for (label, use_state_link) in [("sym-aca-home", false), ("sym-state-dir", true)] {
        let real_home = base.join(format!("{label}-real"));
        let sym_home = if use_state_link {
            std::fs::create_dir_all(&real_home).unwrap();
            let real_state = base.join(format!("{label}-real-state"));
            std::fs::create_dir_all(&real_state).unwrap();
            std::os::unix::fs::symlink(&real_state, real_home.join("state")).unwrap();
            real_home.clone()
        } else {
            std::fs::create_dir_all(&real_home).unwrap();
            let link = base.join(format!("{label}-link"));
            std::os::unix::fs::symlink(&real_home, &link).unwrap();
            link
        };
        std::fs::create_dir_all(sym_home.join("config")).unwrap();
        let fake_cc = sym_home.join("fake_cc.sh");
        write(
            &fake_cc,
            &format!(
                "#!/bin/sh\nstty raw -echo\nprintf '❯ \\r\\n'\nppid=$$\n(\n  \
                 mf='{h}/cc-mode-'\"$ACA_SESSION_ID\"\n  \
                 while [ -d '{h}' ] && kill -0 \"$ppid\" 2>/dev/null; do\n    \
                   if [ -f \"$mf\" ]; then\n      \
                     m=$(cat \"$mf\"); rm -f \"$mf\"\n      \
                     if [ \"$m\" = draft ]; then printf '\\033[2J\\033[H❯ UNSENT-DRAFT\\r\\n'; else printf '\\033[2J\\033[H❯ \\r\\n'; fi\n    \
                   fi\n    sleep 0.02\n  done\n) &\nexec /bin/cat > '{h}/cc-typed-'\"$ACA_SESSION_ID\"\n",
                h = sym_home.display()
            ),
        );
        write(
            &sym_home.join("config/config.toml"),
            &format!("[tools.claude]\ncmd = [\"/bin/sh\", \"{}\"]\n", fake_cc.display()),
        );
        let proj = sym_home.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let sock = format!("{}-{label}", sb.socket);
        let run = |args: &[&str], stdin_body: Option<&str>| {
            let mut c = sb.command(env!("CARGO_BIN_EXE_aca"));
            c.args(args).env("ACA_HOME", &sym_home).env("ACA_TMUX_SOCKET", &sock);
            if let Some(body) = stdin_body {
                let mut child = c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
                use std::io::Write;
                child.stdin.as_mut().unwrap().write_all(body.as_bytes()).unwrap();
                child.wait_with_output().unwrap()
            } else {
                c.output().unwrap()
            }
        };
        let aca = |args: &[&str]| {
            let o = run(args, None);
            assert!(o.status.success(), "{label} aca {args:?}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };

        let parent = aca(&["new", "claude", proj.to_str().unwrap(), "-t", "p"]);
        let worker = aca(&["new", "claude", proj.to_str().unwrap(), "-t", "w", "--parent", &parent, "--notify", "all"]);
        let p_pane = aca(&["show", &parent, "--json"]);
        let p_pane = serde_json::from_str::<Value>(&p_pane).unwrap()["pane"].as_str().unwrap().to_string();
        let typed = sym_home.join(format!("cc-typed-{parent}"));
        assert!(sb.until(|| typed.exists()));

        // Verify F10 >9,000-char snapshot works under symlinked ACA_HOME / state.
        let long_reply = "Z".repeat(9_200);
        let hook_json = serde_json::json!({"hook_event_name":"Stop","session_id":"sym-c1","last_assistant_message":long_reply}).to_string();
        let mut hc = sb.command(env!("CARGO_BIN_EXE_aca"));
        hc.args(["hook", "claude"])
            .env("ACA_HOME", &sym_home)
            .env("ACA_TMUX_SOCKET", &sock)
            .env("ACA_SESSION_ID", &worker)
            .env("TMUX_PANE", "")
            .stdin(std::process::Stdio::piped());
        let mut hchild = hc.spawn().unwrap();
        use std::io::Write;
        hchild.stdin.as_mut().unwrap().write_all(hook_json.as_bytes()).unwrap();
        assert!(hchild.wait().unwrap().success());
        assert!(sb.until(|| {
            let o = run(&["inbox", &parent, "--json"], None);
            serde_json::from_slice::<Value>(&o.stdout).ok().and_then(|v| v.as_array().cloned()).is_some_and(|a| !a.is_empty())
        }));
        let ib: Value = serde_json::from_slice(&run(&["inbox", &parent, "--json"], None).stdout).unwrap();
        let mid = ib[0]["id"].as_str().unwrap();
        let snap = sym_home.join(format!("state/inbox/notices/{parent}/{mid}.txt"));
        assert!(snap.is_file(), "{label}: snapshot missing at {}", snap.display());
        assert_eq!(std::fs::read_to_string(&snap).unwrap(), long_reply);

        // Verify single-locked retry drain works under symlinked ACA_HOME / state.
        write(&sym_home.join(format!("cc-mode-{parent}")), "draft");
        assert!(sb.until(|| {
            let out = std::process::Command::new("tmux").args(["-u", "-L", &sock, "capture-pane", "-p", "-t", &p_pane]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).contains("UNSENT-DRAFT")
        }));
        aca(&["msg", &parent, "SYM-HOLD-1"]);
        assert!(sb.until(|| sym_home.join(format!("state/inbox/retry/{parent}.lock")).is_file()), "{label}: retry lock missing");
        write(&sym_home.join(format!("cc-mode-{parent}")), "clean");
        assert!(
            sb.until(|| std::fs::read_to_string(&typed).unwrap_or_default().contains("SYM-HOLD-1")),
            "{label}: retry chain failed to drain under symlink"
        );
        aca(&["rm", &worker, &parent]);
        let _ = std::process::Command::new("tmux").args(["-u", "-L", &sock, "kill-server"]).output();
    }
}

#[test]
fn idle_drain_in_chain_router_shift_wake_does_not_self_deadlock() {
    let Some(sb) = Sandbox::new("idleshift") else { return };
    let router = shift_fixture(&sb);
    std::fs::remove_file(sb.home.join("manual-submit")).unwrap();
    add_config(&sb, "[router]\nidle = \"1s\"\n");
    sb.aca(&["msg", &router, "FIRST-SHIFT"]);
    let first_conv = sb.json(&["show", &router, "--json"])["conv"].as_str().unwrap().to_owned();
    let _ = shift_prompt(&sb, &first_conv);
    assert!(sb.until(|| sb.event_names().iter().any(|n| n == "turn.done")));
    // Wait out the 2s background `inbox deliver --after 2` scheduled by router.py's `inbox watch` on startup
    // so our `--attempt 1` test process is the sole caller of `wake_shift`.
    std::thread::sleep(std::time::Duration::from_millis(2500));
    let old_gen = sb.run_json(&router)["run_gen"].as_u64().unwrap_or(0);

    // Expire the live router shift in-place (status stays "done", pane stays alive) and seed a pending wake letter.
    let run_path = sb.home.join(format!("state/run/{router}.json"));
    let mut run_json: Value = serde_json::from_str(&std::fs::read_to_string(&run_path).unwrap()).unwrap();
    let past = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .saturating_sub(3600);
    run_json["status"] = serde_json::json!("done");
    run_json["started"] = serde_json::json!(past);
    run_json["turn"] = serde_json::json!(past);
    run_json["done"] = serde_json::json!(past);
    run_json["ts"] = serde_json::json!(past);
    run_json["active"] = serde_json::json!(past);
    write(&run_path, &run_json.to_string());
    let db = rusqlite::Connection::open(sb.home.join("data/aca.db")).unwrap();
    db.execute("UPDATE sessions SET created_at = ?1 WHERE id = ?2", rusqlite::params![past as i64, &router]).unwrap();
    drop(db);
    let pending_line = serde_json::json!({
        "id": "mwake1",
        "ts": past,
        "from": "you",
        "who": "",
        "to": router,
        "kind": "msg",
        "what": "",
        "wake": true,
        "text": "WAKE-SHIFT-MSG",
        "at": 0,
        "via": ""
    });
    write(&sb.home.join(format!("state/inbox/{router}.jsonl")), &format!("{pending_line}\n"));

    // Run `inbox deliver <router> --attempt 1 --expect-gen <old_gen>` directly as the retry chain holder.
    // This traverses deliver_inner -> wake_shift -> prepare_start -> stop_retry_chain (self-reentry guard).
    let deliver = sb.run(&["inbox", "deliver", &router, "--after", "1", "--attempt", "1", "--expect-gen", &old_gen.to_string()]);
    assert!(
        deliver.status.success(),
        "status={:?}\nstdout={}\nstderr={}\nafter={}",
        deliver.status,
        String::from_utf8_lossy(&deliver.stdout),
        String::from_utf8_lossy(&deliver.stderr),
        sb.run_json(&router)
    );
    let after = sb.run_json(&router);
    let new_gen = after["run_gen"].as_u64().unwrap_or(0);
    assert!(new_gen > old_gen, "expected router shift wake to advance run_gen ({old_gen} -> {new_gen})");
    let mount_path = sb.home.join(format!("state/mounts/{router}.json"));
    if mount_path.is_file() {
        let mount: Value = serde_json::from_str(&std::fs::read_to_string(&mount_path).unwrap()).unwrap();
        assert_eq!(mount["committed"]["run_gen"].as_u64(), Some(new_gen), "mount committed run_gen mismatch: {mount}");
        assert!(mount["pending"].is_null(), "mount pending must be null after shift wake: {mount}");
    }
    let lock_path = sb.home.join(format!("state/inbox/retry/{router}.lock"));
    let f = std::fs::OpenOptions::new().read(true).write(true).open(&lock_path).unwrap();
    assert!(f.try_lock().is_ok(), "retry lock must be free after in-chain router shift wake");
    drop(f);
    sb.aca(&["rm", &router]);
    assert!(!lock_path.exists());
}

fn wait_for(timeout_secs: u64, mut ok: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        let done = ok();
        let now = std::time::Instant::now();
        if done && now <= deadline {
            return true;
        }
        if now >= deadline {
            return false;
        }
        let sleep_for = std::time::Duration::from_millis(100).min(deadline.saturating_duration_since(now));
        if !sleep_for.is_zero() {
            std::thread::sleep(sleep_for);
        }
    }
}

fn retry_lock_held(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

fn retry_lock_free(path: &Path) -> bool {
    if !path.exists() {
        return true;
    }
    let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    f.try_lock().is_ok()
}

fn diag_phase_count(sb: &Sandbox, id: &str, channel: &str, phase: &str) -> usize {
    let path = sb.home.join(format!("state/inbox/{id}.diag.jsonl"));
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["channel"].as_str() == Some(channel) && v["phase"].as_str() == Some(phase))
        .count()
}

#[cfg(target_os = "linux")]
fn proc_has_fd_pointing_to(pid: u32, target: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let target_canon = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let target_meta = std::fs::metadata(target).ok();
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(link) = std::fs::read_link(&p)
            && (link == target_canon || link == target)
        {
            return true;
        }
        if let (Some(tm), Ok(fm)) = (&target_meta, std::fs::metadata(&p))
            && fm.dev() == tm.dev()
            && fm.ino() == tm.ino()
        {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn find_stop_deliver_pid(id: &str, exclude_pid: u32, target_lock: &Path) -> Option<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return None;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == exclude_pid {
            continue;
        }
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let parts: Vec<&[u8]> = raw.split(|b| *b == 0).filter(|s| !s.is_empty()).collect();
        let is_deliver = parts.windows(3).any(|w| w[0] == b"inbox" && w[1] == b"deliver" && w[2] == id.as_bytes());
        let is_retry_attempt = parts.iter().any(|p| *p == b"--attempt");
        if is_deliver && !is_retry_attempt && proc_has_fd_pointing_to(pid, target_lock) {
            return Some(pid);
        }
    }
    None
}

fn read_retry_lock_pid(path: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let pid = v["pid"].as_u64()?;
    (pid > 1).then_some(pid as u32)
}

fn wait_both_exit_zero_and_lock_free(
    stop: &mut std::process::Child,
    retry: &mut std::process::Child,
    retry_lock: &Path,
    timeout_secs: u64,
    label: &str,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let mut stop_code = None;
    let mut retry_code = None;
    loop {
        if stop_code.is_none()
            && let Some(status) = stop.try_wait().unwrap()
        {
            stop_code = Some(status.code());
        }
        if retry_code.is_none()
            && let Some(status) = retry.try_wait().unwrap()
        {
            retry_code = Some(status.code());
        }
        let lock_free = retry_lock_free(retry_lock);
        let now = std::time::Instant::now();
        if now <= deadline
            && let (Some(sc), Some(rc)) = (stop_code, retry_code)
            && lock_free
        {
            assert_eq!(sc, Some(0), "{label}: stop child expected rc=0, got {sc:?}");
            assert_eq!(rc, Some(0), "{label}: retry child expected rc=0, got {rc:?}");
            return;
        }
        if now >= deadline {
            if stop_code.is_none() {
                let _ = stop.kill();
                let _ = stop.wait();
            }
            if retry_code.is_none() {
                let _ = retry.kill();
                let _ = retry.wait();
            }
            panic!(
                "{label}: did not finish within shared {timeout_secs}s deadline (stop={stop_code:?}, retry={retry_code:?}, lock_free={lock_free})"
            );
        }
        let sleep_for = std::time::Duration::from_millis(100).min(deadline.saturating_duration_since(now));
        if !sleep_for.is_zero() {
            std::thread::sleep(sleep_for);
        }
    }
}

#[test]
fn busy_fallback_e2e_type_and_codex_queue_recover_without_stop_hook() {
    let Some(sb) = Sandbox::new("busy-fallback-recover") else { return };
    sb.screen_tools();

    // 1. Delivery::Type while busy_running (r.status == "running")
    let cl_run = sb.aca(&["new", "scr", &sb.proj()]);
    let pane_run = sb.pane(&cl_run);
    sb.set_screen(&cl_run, &pane_run, "RUNBUSY\n✻ Pondering… (3s · ↓ 1k tokens)");
    sb.hook(&cl_run, &pane_run, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c-run","prompt":"work"}"#);
    assert_eq!(sb.run_json(&cl_run)["status"], "running");
    let out_run = sb.aca(&["msg", &cl_run, "FALLBACK-TYPE-RUNNING"]);
    assert!(out_run.contains("正在运行") || out_run.contains("running"), "{out_run}");
    let lock_run = sb.home.join(format!("state/inbox/retry/{cl_run}.lock"));
    assert!(sb.until(|| retry_lock_held(&lock_run)), "retry lock must be held for busy_running scr");

    // 2. Delivery::Type while busy_asking (r.status == "waiting")
    let cl_ask = sb.aca(&["new", "scr", &sb.proj()]);
    let pane_ask = sb.pane(&cl_ask);
    sb.set_screen(
        &cl_ask,
        &pane_ask,
        " ☐ Pick option\nChoose A or B?\n❯ 1. A\n  2. B\nEnter to select · ↑/↓ to navigate · Esc to cancel",
    );
    sb.hook(
        &cl_ask,
        &pane_ask,
        r#"{"hook_event_name":"PreToolUse","session_id":"c-ask","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"Choose A or B?","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]}]}}"#,
    );
    assert_eq!(sb.run_json(&cl_ask)["status"], "waiting");
    let out_ask = sb.aca(&["msg", &cl_ask, "FALLBACK-TYPE-ASKING"]);
    assert!(out_ask.contains("等待确认") || out_ask.contains("confirmation"), "{out_ask}");
    let lock_ask = sb.home.join(format!("state/inbox/retry/{cl_ask}.lock"));
    assert!(sb.until(|| retry_lock_held(&lock_ask)), "retry lock must be held for busy_asking scr");

    // 3. Codex Delivery::Queue while busy_running (r.status == "running", bound to th-1)
    let cx = sb.aca(&["new", "fcx", &sb.proj()]);
    let pane_cx = sb.pane(&cx);
    sb.hook_as("codex", &cx, &pane_cx, r#"{"hook_event_name":"SessionStart","session_id":"th-1","source":"startup"}"#);
    sb.hook_as("codex", &cx, &pane_cx, r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":"work"}"#);
    sb.set_screen(&cx, &pane_cx, "• Working (5s • esc to interrupt)");
    assert_eq!(sb.run_json(&cx)["status"], "running");
    let out_cx = sb.aca(&["msg", &cx, "FALLBACK-CODEX-QUEUE"]);
    assert!(out_cx.contains("正在运行") || out_cx.contains("running"), "{out_cx}");
    let lock_cx = sb.home.join(format!("state/inbox/retry/{cx}.lock"));
    assert!(sb.until(|| retry_lock_held(&lock_cx)), "retry lock must be held for busy_running fcx");

    // Switch all three panes to idle WITHOUT sending any Stop hook; wait up to 25s across the 3s/5s quiet grace + backoff.
    sb.set_screen(&cl_run, &pane_run, "READYRUN\n❯ ");
    sb.set_screen(&cl_ask, &pane_ask, "READYASK\n❯ ");
    sb.set_screen(&cx, &pane_cx, "READYCX\n› ");

    assert!(
        wait_for(25, || sb.tmux(&["capture-pane", "-p", "-t", &pane_run]).contains("FALLBACK-TYPE-RUNNING")),
        "busy_running scr did not recover without Stop hook: {}",
        sb.tmux(&["capture-pane", "-p", "-t", &pane_run])
    );
    assert!(
        wait_for(25, || sb.tmux(&["capture-pane", "-p", "-t", &pane_ask]).contains("FALLBACK-TYPE-ASKING")),
        "busy_asking scr did not recover without Stop hook: {}",
        sb.tmux(&["capture-pane", "-p", "-t", &pane_ask])
    );
    assert!(
        wait_for(25, || sb.queued().contains("FALLBACK-CODEX-QUEUE")),
        "busy_running fcx did not recover without Stop hook: {}",
        sb.queued()
    );

    assert!(wait_for(15, || retry_lock_free(&lock_run)), "lock_run must be released");
    assert!(wait_for(15, || retry_lock_free(&lock_ask)), "lock_ask must be released");
    assert!(wait_for(15, || retry_lock_free(&lock_cx)), "lock_cx must be released");

    assert_eq!(sb.tmux(&["capture-pane", "-p", "-t", &pane_run]).matches("FALLBACK-TYPE-RUNNING").count(), 1);
    assert_eq!(diag_phase_count(&sb, &cl_run, "type", "typed"), 1);
    assert_eq!(sb.tmux(&["capture-pane", "-p", "-t", &pane_ask]).matches("FALLBACK-TYPE-ASKING").count(), 1);
    assert_eq!(diag_phase_count(&sb, &cl_ask, "type", "typed"), 1);
    assert_eq!(sb.queued().matches("FALLBACK-CODEX-QUEUE").count(), 1);
    assert_eq!(diag_phase_count(&sb, &cx, "queue", "queued"), 1);
}

#[test]
fn busy_fallback_e2e_concurrent_stop_and_retry_chain_deliver_once_without_deadlock() {
    let Some(sb) = Sandbox::new("busy-fallback-race") else { return };
    sb.screen_tools();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();

    // 1. Direct lock-contention race on Delivery::Type (scr)
    let ty = sb.aca(&["new", "scr", &sb.proj()]);
    let ty_pane = sb.pane(&ty);
    sb.hook(&ty, &ty_pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c-race-ty","prompt":"work"}"#);
    let ty_run_path = sb.run_path(&ty);
    let mut ty_run: Value = serde_json::from_str(&std::fs::read_to_string(&ty_run_path).unwrap()).unwrap();
    ty_run["turn"] = serde_json::json!(now.saturating_sub(60));
    ty_run["ts"] = serde_json::json!(now.saturating_sub(60));
    write(&ty_run_path, &ty_run.to_string());
    let ty_gen = ty_run["run_gen"].as_u64().unwrap_or(0);
    sb.set_screen(&ty, &ty_pane, "RACETYPEIDLE\n❯ ");
    let ty_msg = serde_json::json!({
        "id": "mrace1",
        "ts": now.saturating_sub(10),
        "from": "you",
        "who": "you",
        "to": ty,
        "kind": "msg",
        "what": "",
        "wake": true,
        "text": "CONCURRENT-TYPE-ONCE",
        "at": 0,
        "via": ""
    });
    write(&sb.home.join(format!("state/inbox/{ty}.jsonl")), &format!("{ty_msg}\n"));

    let ty_mail_lock_path = sb.home.join(format!("state/inbox/{ty}.lock"));
    std::fs::create_dir_all(ty_mail_lock_path.parent().unwrap()).unwrap();
    let ty_mail_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&ty_mail_lock_path)
        .unwrap();
    ty_mail_lock.lock().unwrap();

    let mut ty_stop = sb
        .cmd()
        .args(["inbox", "deliver", &ty, "--after", "0"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut ty_retry = sb
        .cmd()
        .args(["inbox", "deliver", &ty, "--after", "1", "--attempt", "1", "--expect-gen", &ty_gen.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ty_retry_lock = sb.home.join(format!("state/inbox/retry/{ty}.lock"));
    let t_ty = std::time::Instant::now();
    assert!(
        wait_for(10, || {
            let time_ok = t_ty.elapsed() >= std::time::Duration::from_millis(1500);
            let locks_ok = retry_lock_held(&ty_retry_lock);
            #[cfg(target_os = "linux")]
            let fd_ok = proc_has_fd_pointing_to(ty_stop.id(), &ty_mail_lock_path)
                && proc_has_fd_pointing_to(ty_retry.id(), &ty_mail_lock_path);
            #[cfg(not(target_os = "linux"))]
            let fd_ok = true;
            time_ok && locks_ok && fd_ok
        }),
        "type race children did not both block on mailbox flock"
    );
    assert!(retry_lock_held(&ty_retry_lock), "type retry lock must stay held before unlock");
    assert!(ty_stop.try_wait().unwrap().is_none(), "type stop child must still block on _mail lock");
    assert!(ty_retry.try_wait().unwrap().is_none(), "type retry child must still block on _mail lock");
    assert!(!sb.tmux(&["capture-pane", "-p", "-t", &ty_pane]).contains("CONCURRENT-TYPE-ONCE"));
    assert_eq!(diag_phase_count(&sb, &ty, "type", "typed"), 0);

    drop(ty_mail_lock);
    wait_both_exit_zero_and_lock_free(&mut ty_stop, &mut ty_retry, &ty_retry_lock, 25, "type race");
    assert_eq!(sb.tmux(&["capture-pane", "-p", "-t", &ty_pane]).matches("CONCURRENT-TYPE-ONCE").count(), 1);
    assert_eq!(diag_phase_count(&sb, &ty, "type", "typed"), 1);

    // 2. Direct lock-contention race on Codex Delivery::Queue (fcx + slow-queue)
    write(&sb.home.join("slow-queue"), "1");
    let qx = sb.aca(&["new", "fcx", &sb.proj()]);
    let qx_pane = sb.pane(&qx);
    sb.hook_as("codex", &qx, &qx_pane, r#"{"hook_event_name":"SessionStart","session_id":"th-1","source":"startup"}"#);
    sb.hook_as("codex", &qx, &qx_pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"th-1","prompt":"work"}"#);
    let qx_run_path = sb.run_path(&qx);
    let mut qx_run: Value = serde_json::from_str(&std::fs::read_to_string(&qx_run_path).unwrap()).unwrap();
    qx_run["turn"] = serde_json::json!(now.saturating_sub(60));
    qx_run["ts"] = serde_json::json!(now.saturating_sub(60));
    write(&qx_run_path, &qx_run.to_string());
    let qx_gen = qx_run["run_gen"].as_u64().unwrap_or(0);
    sb.set_screen(&qx, &qx_pane, "RACEQUEUEIDLE\n› ");
    let qx_msg = serde_json::json!({
        "id": "mrace2",
        "ts": now.saturating_sub(10),
        "from": "you",
        "who": "you",
        "to": qx,
        "kind": "msg",
        "what": "",
        "wake": true,
        "text": "CONCURRENT-QUEUE-ONCE",
        "at": 0,
        "via": "",
        "target_thread": "th-1"
    });
    write(&sb.home.join(format!("state/inbox/{qx}.jsonl")), &format!("{qx_msg}\n"));

    let qx_mail_lock_path = sb.home.join(format!("state/inbox/{qx}.lock"));
    let qx_mail_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&qx_mail_lock_path)
        .unwrap();
    qx_mail_lock.lock().unwrap();

    let mut qx_stop = sb
        .cmd()
        .args(["inbox", "deliver", &qx, "--after", "0"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut qx_retry = sb
        .cmd()
        .args(["inbox", "deliver", &qx, "--after", "1", "--attempt", "1", "--expect-gen", &qx_gen.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let qx_retry_lock = sb.home.join(format!("state/inbox/retry/{qx}.lock"));
    let t_qx = std::time::Instant::now();
    assert!(
        wait_for(10, || {
            let time_ok = t_qx.elapsed() >= std::time::Duration::from_millis(1500);
            let locks_ok = retry_lock_held(&qx_retry_lock);
            #[cfg(target_os = "linux")]
            let fd_ok = proc_has_fd_pointing_to(qx_stop.id(), &qx_mail_lock_path)
                && proc_has_fd_pointing_to(qx_retry.id(), &qx_mail_lock_path);
            #[cfg(not(target_os = "linux"))]
            let fd_ok = true;
            time_ok && locks_ok && fd_ok
        }),
        "queue race children did not both block on mailbox flock"
    );
    assert!(retry_lock_held(&qx_retry_lock), "queue retry lock must stay held before unlock");
    assert!(qx_stop.try_wait().unwrap().is_none(), "queue stop child must still block on _mail lock");
    assert!(qx_retry.try_wait().unwrap().is_none(), "queue retry child must still block on _mail lock");
    assert!(!sb.queued().contains("CONCURRENT-QUEUE-ONCE"));
    assert_eq!(diag_phase_count(&sb, &qx, "queue", "queued"), 0);

    drop(qx_mail_lock);
    // Single shared 25s deadline from unlocking _mail so a retry chain that sees Held on attempt==0 after Stop promotes can cleanly finish its 10s second beat.
    wait_both_exit_zero_and_lock_free(&mut qx_stop, &mut qx_retry, &qx_retry_lock, 25, "queue race");
    assert_eq!(sb.queued().matches("CONCURRENT-QUEUE-ONCE").count(), 1);
    assert_eq!(diag_phase_count(&sb, &qx, "queue", "queued"), 1);

    // 3. Real Stop hook colliding with a live background fallback retry chain
    let live = sb.aca(&["new", "scr", &sb.proj()]);
    let live_pane = sb.pane(&live);
    sb.set_screen(&live, &live_pane, "LIVERACEBUSY\n✻ Pondering… (3s · ↓ 1k tokens)");
    sb.hook(&live, &live_pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c-live-race","prompt":"work"}"#);
    sb.aca(&["msg", &live, "CONCURRENT-REAL-STOP-LIVE-CHAIN"]);
    let live_retry_lock = sb.home.join(format!("state/inbox/retry/{live}.lock"));
    let mut live_retry_pid = None;
    assert!(
        sb.until(|| {
            if retry_lock_held(&live_retry_lock)
                && let Some(pid) = read_retry_lock_pid(&live_retry_lock)
            {
                live_retry_pid = Some(pid);
                return true;
            }
            false
        }),
        "live fallback chain must hold retry lock and write valid pid"
    );
    let live_retry_pid = live_retry_pid.unwrap();

    let live_mail_lock_path = sb.home.join(format!("state/inbox/{live}.lock"));
    let live_mail_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&live_mail_lock_path)
        .unwrap();
    live_mail_lock.lock().unwrap();
    let t_live = std::time::Instant::now();

    sb.set_screen(&live, &live_pane, "LIVERACEIDLE\n❯ ");
    sb.hook(&live, &live_pane, r#"{"hook_event_name":"Stop","session_id":"c-live-race","last_assistant_message":"done"}"#);

    assert!(
        wait_for(12, || {
            let time_ok = t_live.elapsed() >= std::time::Duration::from_secs(6);
            let retry_ok = retry_lock_held(&live_retry_lock);
            #[cfg(target_os = "linux")]
            let fd_ok = proc_has_fd_pointing_to(live_retry_pid, &live_mail_lock_path)
                && find_stop_deliver_pid(&live, live_retry_pid, &live_mail_lock_path).is_some();
            #[cfg(not(target_os = "linux"))]
            let fd_ok = true;
            time_ok && retry_ok && fd_ok
        }),
        "real Stop and live fallback chain did not both reach mailbox flock"
    );
    assert!(retry_lock_held(&live_retry_lock), "live retry lock must still be held before unlock");
    assert!(!sb.tmux(&["capture-pane", "-p", "-t", &live_pane]).contains("CONCURRENT-REAL-STOP-LIVE-CHAIN"));
    assert_eq!(diag_phase_count(&sb, &live, "type", "typed"), 0);

    drop(live_mail_lock);
    assert!(
        wait_for(25, || {
            sb.tmux(&["capture-pane", "-p", "-t", &live_pane]).contains("CONCURRENT-REAL-STOP-LIVE-CHAIN")
                && retry_lock_free(&live_retry_lock)
        }),
        "real Stop + live fallback chain did not settle cleanly"
    );
    assert_eq!(sb.tmux(&["capture-pane", "-p", "-t", &live_pane]).matches("CONCURRENT-REAL-STOP-LIVE-CHAIN").count(), 1);
    assert_eq!(diag_phase_count(&sb, &live, "type", "typed"), 1);
    assert!(retry_lock_free(&live_retry_lock));
}

#[test]
fn busy_fallback_e2e_claude_bell_guard_and_compaction_exclusion() {
    let Some(sb) = Sandbox::new("busy-fallback-guards") else { return };
    sb.screen_tools();

    // 1. Connected-bell Claude while busy uses the doorbell and must NOT create retry/<w>.lock
    let w = bell_worker(&sb);
    sb.aca(&["start", &w]);
    let w_pane = sb.pane(&w);
    assert!(sb.wait_screen(&w_pane, "ready").contains("ready"));
    assert!(sb.aca(&["msg", &w, "FIRST-USER-TURN"]).contains("已按回车,收件未确认"));
    assert!(sb.until(|| session_events(&sb, &w, "turn.started").iter().any(|e| e["prompt"] == "FIRST-USER-TURN")));

    let second = sb.aca(&["msg", &w, "BUSY-USER-BELL"]);
    assert!(second.contains("已按门铃"), "{second}");
    assert!(sb.until(|| session_events(&sb, &w, "turn.started").len() == 2));
    assert_eq!(delivery_methods(&sb, &w), ["bell"]);
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert!(
        !sb.home.join(format!("state/inbox/retry/{w}.lock")).exists(),
        "connected-bell Claude must not arm background retry lock on busy_running"
    );

    // 2. held_for_compaction (--after-turn) stays excluded from busy fallback chain and lets /compact go first
    let cid = sb.aca(&["new", "scr", &sb.proj()]);
    let cpane = sb.pane(&cid);
    sb.set_screen(&cid, &cpane, "COMPACTBUSY\n✻ Pondering… (3s · ↓ 1k tokens)");
    sb.hook(&cid, &cpane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c-cmp","prompt":"work"}"#);
    assert_eq!(sb.aca(&["compact", &cid, "--after-turn"]), "这一轮结束后压缩");

    let held_msg = sb.aca(&["msg", &cid, "MAIL-AFTER-COMPACT"]);
    assert!(
        held_msg.contains("这一轮结束后要压缩上下文") || held_msg.contains("compacts its context once this turn ends"),
        "expected HELD_AFTER_TURN message, got: {held_msg}"
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        !sb.home.join(format!("state/inbox/retry/{cid}.lock")).exists(),
        "held_for_compaction must not spawn background retry lock while busy"
    );

    sb.set_screen(&cid, &cpane, "COMPACTIDLE\n❯ ");
    sb.hook(&cid, &cpane, r#"{"hook_event_name":"Stop","session_id":"c-cmp","last_assistant_message":"done"}"#);
    assert!(
        sb.until(|| sb.tmux(&["capture-pane", "-p", "-t", &cpane]).contains("/compact")),
        "expected /compact after Stop: {}",
        sb.tmux(&["capture-pane", "-p", "-t", &cpane])
    );
    assert!(
        !sb.tmux(&["capture-pane", "-p", "-t", &cpane]).contains("MAIL-AFTER-COMPACT"),
        "mail must stay held until PostCompact"
    );

    sb.hook(&cid, &cpane, r#"{"hook_event_name":"PreCompact","session_id":"c-cmp"}"#);
    sb.hook(&cid, &cpane, r#"{"hook_event_name":"PostCompact","session_id":"c-cmp"}"#);
    assert!(
        wait_for(15, || sb.tmux(&["capture-pane", "-p", "-t", &cpane]).contains("MAIL-AFTER-COMPACT")),
        "mail did not deliver after PostCompact: {}",
        sb.tmux(&["capture-pane", "-p", "-t", &cpane])
    );
    let final_screen = sb.tmux(&["capture-pane", "-p", "-t", &cpane]);
    let compact_pos = final_screen.find("/compact").unwrap();
    let mail_pos = final_screen.find("MAIL-AFTER-COMPACT").unwrap();
    assert!(compact_pos < mail_pos, "/compact must precede mail on pane: {final_screen}");
}

#[test]
fn busy_fallback_e2e_inbox_shows_ttl_expired_warning_until_delivered() {
    let Some(sb) = Sandbox::new("busy-fallback-ttl-warn") else { return };
    sb.screen_tools();
    let id = sb.aca(&["new", "scr", &sb.proj()]);
    let pane = sb.pane(&id);
    sb.set_screen(&id, &pane, "TTLBUSY\n✻ Pondering… (3s · ↓ 1k tokens)");
    sb.hook(&id, &pane, r#"{"hook_event_name":"UserPromptSubmit","session_id":"c-ttl","prompt":"work"}"#);

    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let expired_secs = now.saturating_sub(100);
    let run_path = sb.run_path(&id);
    let mut run_json: Value = serde_json::from_str(&std::fs::read_to_string(&run_path).unwrap()).unwrap();
    run_json["started"] = serde_json::json!(expired_secs.saturating_sub(30));
    run_json["status"] = serde_json::json!("running");
    run_json["idle_stopped"] = serde_json::json!(0);
    write(&run_path, &run_json.to_string());

    let msg = serde_json::json!({
        "id": "mttl1",
        "ts": expired_secs.saturating_sub(10),
        "from": "you",
        "who": "you",
        "to": id,
        "kind": "msg",
        "what": "",
        "wake": true,
        "text": "STALE-TTL-PENDING",
        "at": 0,
        "via": ""
    });
    write(&sb.home.join(format!("state/inbox/{id}.jsonl")), &format!("{msg}\n"));
    let diag = serde_json::json!({
        "ts": expired_secs * 1000 + 250,
        "msg_id": "__session__",
        "attempt_id": "rttl9",
        "channel": "retry",
        "phase": "retry_ttl_expired",
        "outcome": "held",
        "effect": "none",
        "error_class": "retry_ttl_expired"
    });
    write(&sb.home.join(format!("state/inbox/{id}.diag.jsonl")), &format!("{diag}\n"));

    let run_lang = |lang: &str, args: &[&str]| -> String {
        let out = sb.cmd().env("ACA_LANG", lang).args(args).output().unwrap();
        assert!(out.status.success(), "lang={lang} args={args:?} stderr={}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let sum_zh = run_lang("zh", &["inbox"]);
    assert!(sum_zh.contains("[保底重试曾逾30m停止]"), "{sum_zh}");
    let sum_en = run_lang("en", &["inbox"]);
    assert!(sum_en.contains("[fallback retry expired after 30m]"), "{sum_en}");

    let one_zh = run_lang("zh", &["inbox", &id]);
    assert!(
        one_zh.contains(&format!(
            "⚠ 曾有后台保底重试达 30 分钟上限停止,仍有未送达消息待处理(用 aca inbox {id} --diag 查看诊断)"
        )),
        "{one_zh}"
    );
    let one_en = run_lang("en", &["inbox", &id]);
    assert!(
        one_en.contains(&format!(
            "! a background fallback retry stopped at the 30m limit with undelivered mail still pending (run: aca inbox {id} --diag)"
        )),
        "{one_en}"
    );

    let json_raw = run_lang("en", &["inbox", &id, "--json"]);
    let parsed: Value = serde_json::from_str(&json_raw).expect("inbox --json must remain a pure JSON array");
    assert_eq!(parsed.as_array().map(Vec::len), Some(1), "{json_raw}");
    assert!(!json_raw.contains("30m limit"), "{json_raw}");

    // Deliver the pending message via Stop hook -> warning must vanish automatically
    sb.set_screen(&id, &pane, "TTLIDLE\n❯ ");
    sb.hook(&id, &pane, r#"{"hook_event_name":"Stop","session_id":"c-ttl","last_assistant_message":"done"}"#);
    assert!(
        wait_for(15, || sb.tmux(&["capture-pane", "-p", "-t", &pane]).contains("STALE-TTL-PENDING")),
        "pending mail did not deliver after Stop: {}",
        sb.tmux(&["capture-pane", "-p", "-t", &pane])
    );
    assert!(
        wait_for(10, || sb.json(&["inbox", &id, "--json"])[0]["stage"] != "pending"),
        "{}",
        sb.json(&["inbox", &id, "--json"])
    );

    let after_sum_en = run_lang("en", &["inbox"]);
    assert!(!after_sum_en.contains("[fallback retry expired after 30m]"), "{after_sum_en}");
    let after_one_zh = run_lang("zh", &["inbox", &id]);
    assert!(!after_one_zh.contains("30 分钟上限停止"), "{after_one_zh}");
    let after_one_en = run_lang("en", &["inbox", &id]);
    assert!(!after_one_en.contains("30m limit"), "{after_one_en}");
}
