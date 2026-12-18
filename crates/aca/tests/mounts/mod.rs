//! Exercise the registry and the gateway control socket under an isolated ACA_HOME.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixListener;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Sandbox, write};

mod benchmark;
mod direct;
mod dynamic;
mod gc;
mod static_cli;

#[test]
fn stopped_gateway_servers_reach_the_cli_status_bar_and_plugins_page_and_partial_writes_notify() {
    let Some(outer) = Sandbox::new("gateway-ui") else { return };
    // Keep the socket below the Unix path limit even with a deep TMPDIR.
    let home = std::path::Path::new("/tmp").join(format!("aca-gw-{}", aca_core::paths::uuid4()));
    fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
    let sb = Sandbox { home, socket: format!("aca-e2e-{}-gateway-alerts", std::process::id()) };
    fs::create_dir(sb.home.join("config")).unwrap();
    sb.aca(&["plugin", "install", "aca.gateway"]);
    let dir = sb.home.join("commands");
    write(
        &dir.join("aca-plugin.toml"),
        "id='t.allow'\nname='T'\nversion='1'\n[[commands]]\nid='ping'\ntitle='Ping'\nexpose=['agent?']\ncommand=['echo']\n",
    );
    sb.aca(&["plugin", "link", &dir.to_string_lossy()]);
    let dir = sb.home.join("state/gateway");
    fs::create_dir_all(&dir).unwrap();
    let listener = UnixListener::bind(dir.join("gw.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let server = scope.spawn(move || {
            let mut calls = vec![];
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_millis(5)) {
                let Ok((mut stream, _)) = listener.accept() else { continue };
                stream.set_nonblocking(false).unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let cmd: Value = serde_json::from_str(&line).unwrap();
                if cmd["cmd"] != "status" {
                    calls.push(cmd);
                }
                let reply = json!({"servers":[{"name":"web","stopped":true,"error":"probe-stopped"},{"name":"retry","stopped":false}]});
                writeln!(stream, "{reply}").unwrap();
            }
            calls
        });
        let out = sb.run(&["plugin", "allow", "t.allow", "ping", "unknown"]);
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("unknown"));
        assert!(sb.aca(&["plugin", "allow", "t.allow"]).contains("✓ ping"));
        let listing = sb.aca(&["plugin", "ls"]);
        assert!(listing.contains("probe-stopped") && !listing.contains("restart retry"), "{listing}");
        let stamp = sb.home.join("state/gc.stamp");
        fs::remove_file(&stamp).unwrap();
        assert!(sb.aca(&["tmux-status"]).contains("⚠ gateway"));
        assert!(!stamp.exists());

        let pane = outer.tmux(&[
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-x",
            "168",
            "-y",
            "40",
            "-P",
            "-F",
            "#{pane_id}",
            "/usr/bin/env",
            "-i",
            &format!("HOME={}", sb.home.display()),
            &format!("ACA_HOME={}", sb.home.display()),
            &format!("ACA_TMUX_SOCKET={}", sb.socket),
            &format!("PATH={}", sb.path()),
            "TERM=xterm-256color",
            "LANG=en_US.UTF-8",
            "SHELL=/bin/sh",
            "ACA_LANG=zh",
            env!("CARGO_BIN_EXE_aca"),
            "ui",
        ]);
        let screen = || outer.tmux(&["capture-pane", "-p", "-t", &pane]);
        assert!(outer.until(|| screen().contains("插件出错")), "{}", screen());
        assert!(outer.until(|| stamp.exists()));
        std::thread::sleep(Duration::from_secs(1));
        outer.tmux(&["send-keys", "-t", &pane, "P"]);
        let screen = outer.wait_screen(&pane, "probe-stopped");
        assert!(screen.contains("probe-stopped"), "{screen}");
        // Wait for the UI to finish saving state before removing its home.
        outer.tmux(&["send-keys", "-t", &pane, "C-c"]);
        assert!(outer.until(|| outer.tmux(&["list-panes", "-a"]).is_empty()));
        drop(tx);
        let calls = server.join().unwrap();
        assert_eq!(calls, [json!({"aca":"ctl","cmd":"restart","server":"tools"}), json!({"aca":"ctl","cmd":"changed"})]);
    });
}
