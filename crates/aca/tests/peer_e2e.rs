//! End-to-end integration tests for the `aca.peer` optional plugin, physically isolated
//! `aca-peer` binary (CLI + stdio MCP), real Linux `bwrap` dual-DB sandboxing, F10 fulltext
//! notification snapshots, and single-lock capped retry draining.
//!
//! Uses only minimal synthetic English fixtures and isolated temp homes/tmux servers.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};

const G2_KEYS: [&str; 10] = [
    "schema_version",
    "ok",
    "request_id",
    "origin_kind",
    "sender_session_id",
    "sender_role",
    "state",
    "round",
    "digest",
    "error_code",
];

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

fn scrub(c: &mut Command) -> &mut Command {
    for (k, _) in std::env::vars() {
        if k.starts_with("AGENTDECK_")
            || k.starts_with("CLAUDE")
            || k.starts_with("ACA_")
            || k.starts_with("TERN_")
            || matches!(k.as_str(), "TMUX" | "TMUX_PANE" | "TMUX_TMPDIR")
        {
            c.env_remove(k);
        }
    }
    c.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("ACA_LANG", "en")
}

fn write_exec(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let tmp = path.with_extension(format!("tmp-{}-{}", std::process::id(), path.file_name().unwrap_or_default().to_string_lossy()));
    {
        let mut f = fs::File::create(&tmp).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        f.sync_all().unwrap();
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(&tmp, path).unwrap();
}

fn copy_exec_safe(src: &Path, dst: &Path) {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let tmp = dst.with_extension(format!("tmp-{}", std::process::id()));
    {
        let bytes = fs::read(src).unwrap();
        let mut f = fs::File::create(&tmp).unwrap();
        f.write_all(&bytes).unwrap();
        f.sync_all().unwrap();
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(&tmp, dst).unwrap();
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let mut c = Command::new("git");
    let out = scrub(&mut c)
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=tester", "-c", "user.email=tester@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct PeerSandbox {
    root: PathBuf,
    home: PathBuf,
    user_home: PathBuf,
    proj: PathBuf,
    tmux_tmp: PathBuf,
    socket: String,
    aca_bin: PathBuf,
    peer_bin: PathBuf,
}

impl PeerSandbox {
    fn new(name: &str) -> Option<Self> {
        if Command::new("tmux").arg("-V").output().is_err() {
            eprintln!("tmux missing, skipping");
            return None;
        }
        let root = std::env::temp_dir().join(format!("aca-peer-e2e-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("aca");
        let user_home = root.join("user-home");
        let proj = root.join("proj");
        let tmux_tmp = root.join("tmux-tmp");
        let captures = root.join("captures");
        for d in [
            home.join("config"),
            user_home.join(".gemini/antigravity-cli"),
            user_home.join(".codex"),
            proj.clone(),
            tmux_tmp.clone(),
            captures.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let fake_script = root.join("fake-agent.sh");
        write_exec(
            &fake_script,
            &format!(
                "#!/bin/sh\n\
                 cap=\"{}/$ACA_SESSION_ID\"\n\
                 mkdir -p \"$cap\"\n\
                 printf '%s\\n' \"$@\" > \"$cap/argv\"\n\
                 env | sort > \"$cap/env\"\n\
                 if [ -n \"${{FAKE_SCREEN_FILE:-}}\" ]; then\n\
                   last=''\n\
                   while :; do\n\
                     now=$(cat \"$FAKE_SCREEN_FILE\" 2>/dev/null || true)\n\
                     if [ \"$now\" != \"$last\" ]; then printf '\\033[H\\033[2J%s\\n' \"$now\"; last=$now; fi\n\
                     sleep 0.1\n\
                   done\n\
                 fi\n\
                 echo ready\n\
                 exec sleep 600\n",
                captures.display()
            ),
        );
        let mut cfg = String::new();
        for (name, kind) in [
            ("claude", "claude"),
            ("codex", "codex"),
            ("agy", "agy"),
            ("pi", "pi"),
            ("omp", "omp"),
            ("opencode", "opencode"),
        ] {
            cfg.push_str(&format!(
                "[tools.{name}]\nkind = \"{kind}\"\ncmd = [\"/bin/sh\", \"{}\"]\n",
                fake_script.display()
            ));
            if kind == "codex" {
                cfg.push_str(&format!(
                    "[tools.{name}.env]\nCODEX_HOME = \"{}\"\n",
                    user_home.join(".codex").display()
                ));
            }
        }
        fs::write(home.join("config/config.toml"), cfg).unwrap();
        let socket = format!("aca-peer-e2e-{}-{name}", std::process::id());
        Some(Self {
            root,
            home,
            user_home,
            proj,
            tmux_tmp,
            socket,
            aca_bin: PathBuf::from(env!("CARGO_BIN_EXE_aca")),
            peer_bin: PathBuf::from(env!("CARGO_BIN_EXE_aca-peer")),
        })
    }

    fn cmd_for(&self, bin: &Path) -> Command {
        let mut c = Command::new(bin);
        scrub(&mut c)
            .env("HOME", &self.user_home)
            .env("ACA_HOME", &self.home)
            .env("ACA_TMUX_SOCKET", &self.socket)
            .env("TMUX_TMPDIR", &self.tmux_tmp)
            .env("LANG", "C.UTF-8")
            .env("PATH", "/usr/local/bin:/usr/bin:/bin");
        c
    }

    fn aca_run(&self, args: &[&str]) -> Output {
        self.cmd_for(&self.aca_bin).args(args).output().unwrap()
    }

    fn aca(&self, args: &[&str]) -> String {
        let out = self.aca_run(args);
        assert!(
            out.status.success(),
            "aca {args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn cap_dir(&self, sid: &str) -> PathBuf {
        self.root.join("captures").join(sid)
    }

    fn wait_capture(&self, sid: &str) -> (Vec<String>, Vec<String>) {
        let argv_path = self.cap_dir(sid).join("argv");
        let env_path = self.cap_dir(sid).join("env");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if argv_path.is_file() && env_path.is_file() {
                let argv = fs::read_to_string(&argv_path)
                    .unwrap_or_default()
                    .lines()
                    .map(String::from)
                    .collect();
                let env = fs::read_to_string(&env_path)
                    .unwrap_or_default()
                    .lines()
                    .map(String::from)
                    .collect();
                return (argv, env);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for capture of session {sid}");
    }

    fn env_val(&self, sid: &str, key: &str) -> String {
        let (_, env) = self.wait_capture(sid);
        let prefix = format!("{key}=");
        env.into_iter()
            .find_map(|line| line.strip_prefix(&prefix).map(String::from))
            .unwrap_or_else(|| panic!("missing env {key} in session {sid}"))
    }

    fn peer_cli(&self, sid: &str, run_gen: &str, tok: &str, args: &[&str]) -> (i32, String, String) {
        let out = self
            .cmd_for(&self.peer_bin)
            .env("ACA_SESSION_ID", sid)
            .env("ACA_RUN_GEN", run_gen)
            .env("ACA_INSTANCE_TOKEN", tok)
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }

    fn peer_cli_json(&self, sid: &str, run_gen: &str, tok: &str, args: &[&str]) -> (i32, Value) {
        let (rc, stdout, stderr) = self.peer_cli(sid, run_gen, tok, args);
        let val: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!("invalid JSON from aca-peer {args:?} (rc={rc}): {e}\nstdout={stdout}\nstderr={stderr}")
        });
        assert_g2_fields(&val);
        (rc, val)
    }

    fn peer_mcp_call(&self, sid: &str, run_gen: &str, tok: &str, reqs: &[Value]) -> Vec<Value> {
        let mut child = self
            .cmd_for(&self.peer_bin)
            .arg("mcp")
            .env("ACA_SESSION_ID", sid)
            .env("ACA_RUN_GEN", run_gen)
            .env("ACA_INSTANCE_TOKEN", tok)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut out = Vec::new();
        for req in reqs {
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
            let mut line = String::new();
            let n = stdout.read_line(&mut line).unwrap();
            assert!(n > 0, "unexpected EOF from aca-peer mcp");
            out.push(serde_json::from_str(&line).unwrap());
        }
        drop(stdin);
        let status = child.wait().unwrap();
        assert!(status.success(), "aca-peer mcp exited with {status:?}");
        out
    }

    fn new_session(&self, tool: &str, title: &str) -> String {
        self.aca(&["new", tool, &self.proj.to_string_lossy(), "-t", title])
    }

    fn cap_file(&self, sid: &str) -> PathBuf {
        self.home.join("state/peer-caps").join(format!("{sid}.cap"))
    }

    fn agy_cache_dir(&self) -> PathBuf {
        self.home.join("cache/peer-agy")
    }

    fn flag_val(argv: &[String], flag: &str) -> Option<String> {
        argv.windows(2).find_map(|w| (w[0] == flag).then(|| w[1].clone()))
    }
}

impl Drop for PeerSandbox {
    fn drop(&mut self) {
        let mut c = Command::new("tmux");
        let _ = scrub(&mut c)
            .env("TMUX_TMPDIR", &self.tmux_tmp)
            .args(["-u", "-L", &self.socket, "kill-server"])
            .output();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn assert_g2_fields(val: &Value) {
    for key in G2_KEYS {
        assert!(val.get(key).is_some(), "missing G2 key '{key}' in {val}");
    }
    assert_eq!(val["origin_kind"], "peer_agent", "origin_kind must always project peer_agent");
    assert_eq!(val["schema_version"], 1);
}

#[test]
fn peer_e2e_plugin_lifecycle_disabled_excluded_gateway_coexistence_and_sweep() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    let Some(sb) = PeerSandbox::new("lifecycle") else { return };

    // Record initial ~/.gemini settings to prove zero global pollution.
    let gemini_settings = sb.user_home.join(".gemini/antigravity-cli/settings.json");
    let orig_gemini = r#"{"permissions":{"allow":["command(echo)"]}}"#;
    fs::write(&gemini_settings, orig_gemini).unwrap();

    // 1. Plugin NOT installed: zero peer MCP, rules, .cap, state/peer writable_roots, and bind refused.
    let mut off_sids = Vec::new();
    for tool in ["claude", "codex", "agy", "pi", "omp", "opencode"] {
        let sid = sb.new_session(tool, &format!("off-{tool}"));
        let (argv, _) = sb.wait_capture(&sid);
        assert!(!sb.cap_file(&sid).exists(), "{tool} must not get .cap when aca.peer is absent");
        if tool == "claude" {
            assert!(PeerSandbox::flag_val(&argv, "--mcp-config").is_none());
            let sf = PeerSandbox::flag_val(&argv, "--settings").unwrap();
            let sjson: Value = serde_json::from_str(&fs::read_to_string(sf).unwrap()).unwrap();
            let allow = sjson["permissions"]["allow"].as_array().unwrap();
            assert!(!allow.iter().any(|v| v.as_str().is_some_and(|x| x.contains("aca_peer"))));
        }
        if tool == "agy" {
            assert!(!argv.iter().any(|a| a == "--add-dir"));
            let raw = PeerSandbox::flag_val(&argv, "--settings").unwrap();
            let sjson: Value = serde_json::from_str(&raw).unwrap();
            let allow = sjson["permissions"]["allow"].as_array().unwrap();
            assert!(!allow.iter().any(|v| v.as_str().is_some_and(|x| x.contains("aca-peer_aca_peer"))));
        }
        if tool == "codex" {
            let joined = argv.join(" ");
            assert!(!joined.contains("state/peer"), "codex must not get state/peer when aca.peer is absent: {joined}");
        }
        off_sids.push(sid);
    }
    let bind_off = sb.aca_run(&["plugin", "peer", "bind", &off_sids[0], &off_sids[1]]);
    assert!(!bind_off.status.success(), "bind must fail when aca.peer is not installed");
    for sid in off_sids {
        let _ = sb.aca_run(&["stop", &sid]);
    }

    // 2. Install aca.peer + aca.gateway (with a dummy direct/gateway MCP server).
    let cfg_path = sb.home.join("config/config.toml");
    let mut cfg_text = fs::read_to_string(&cfg_path).unwrap();
    cfg_text.push_str("[mcps.demo]\ncommand = \"/bin/true\"\nglobal = true\n");
    fs::write(&cfg_path, cfg_text).unwrap();
    sb.aca(&["plugin", "install", "aca.peer"]);
    sb.aca(&["plugin", "install", "aca.gateway"]);

    // Non-PEER_AGENTS built-ins remain excluded.
    for tool in ["pi", "omp", "opencode"] {
        let sid = sb.new_session(tool, &format!("excl-{tool}"));
        sb.wait_capture(&sid);
        assert!(!sb.cap_file(&sid).exists(), "{tool} must stay excluded from aca.peer");
        let _ = sb.aca_run(&["stop", &sid]);
    }

    // Claude coexists with aca.gateway inside the same --mcp-config and injects 4 peer allow rules + notices Read.
    let c_sid = sb.new_session("claude", "on-claude");
    let (c_argv, _) = sb.wait_capture(&c_sid);
    assert!(sb.cap_file(&c_sid).exists());
    let mcp_file = PeerSandbox::flag_val(&c_argv, "--mcp-config").expect("claude --mcp-config");
    let mcp_json: Value = serde_json::from_str(&fs::read_to_string(mcp_file).unwrap()).unwrap();
    assert!(mcp_json["mcpServers"].get("aca").is_some(), "gateway relay must coexist: {mcp_json}");
    assert_eq!(mcp_json["mcpServers"]["aca_peer"]["args"], json!(["mcp"]));
    let c_set_file = PeerSandbox::flag_val(&c_argv, "--settings").unwrap();
    let c_set: Value = serde_json::from_str(&fs::read_to_string(c_set_file).unwrap()).unwrap();
    let c_allow = c_set["permissions"]["allow"].as_array().unwrap();
    assert!(c_allow.iter().any(|v| v.as_str().is_some_and(|s| s.contains(&format!("notices/{c_sid}/**")))));
    for tool in ["peer_submit", "peer_read", "peer_ack", "peer_reply"] {
        assert!(c_allow.iter().any(|v| v.as_str() == Some(&format!("mcp__aca_peer__{tool}"))));
    }

    // agy gets --add-dir cache/peer-agy, 4 explicit mcp rules, cap read_file, notices read_file, deny command(aca).
    let a_sid = sb.new_session("agy", "on-agy");
    let (a_argv, _) = sb.wait_capture(&a_sid);
    assert!(sb.cap_file(&a_sid).exists());
    let add_dir = PeerSandbox::flag_val(&a_argv, "--add-dir").expect("agy --add-dir");
    assert_eq!(PathBuf::from(&add_dir), sb.agy_cache_dir());
    assert!(sb.agy_cache_dir().join(".agents/plugins/aca-peer/plugin.json").is_file());
    assert!(sb.agy_cache_dir().join(".agents/plugins/aca-peer/mcp_config.json").is_file());
    let a_set: Value = serde_json::from_str(&PeerSandbox::flag_val(&a_argv, "--settings").unwrap()).unwrap();
    let a_allow = a_set["permissions"]["allow"].as_array().unwrap();
    assert!(a_allow.iter().any(|v| v == "command(echo)"), "live user allow must be preserved");
    assert!(a_allow.iter().any(|v| v.as_str().is_some_and(|s| s.contains(&format!("notices/{a_sid}")))));
    assert!(a_allow.iter().any(|v| v.as_str().is_some_and(|s| s.contains(&format!("{a_sid}.cap")))));
    for tool in ["peer_submit", "peer_read", "peer_ack", "peer_reply"] {
        assert!(a_allow.iter().any(|v| v.as_str() == Some(&format!("mcp(aca-peer_aca_peer/{tool})"))));
    }
    assert!(a_set["permissions"]["deny"].as_array().unwrap().iter().any(|v| v == "command(aca)"));
    assert_eq!(fs::read_to_string(&gemini_settings).unwrap(), orig_gemini);

    // Codex gets state/peer + state/inbox writable_roots and never data/peer-caps/hooks/run.
    let x_sid = sb.new_session("codex", "on-codex");
    let (x_argv, _) = sb.wait_capture(&x_sid);
    assert!(sb.cap_file(&x_sid).exists());
    let x_joined = x_argv.join(" ");
    assert!(x_joined.contains("state/peer"), "codex writable_roots must include state/peer: {x_joined}");
    assert!(x_joined.contains("state/inbox"), "codex writable_roots must include state/inbox: {x_joined}");
    assert!(!x_joined.contains("state/peer-caps"));
    assert!(!x_joined.contains("/data\""));
    assert!(!x_joined.contains("state/hooks"));
    assert!(!x_joined.contains("state/run"));

    // 3. remove sweeps cache/peer-agy/.
    assert!(sb.agy_cache_dir().is_dir());
    sb.aca(&["plugin", "remove", "aca.peer"]);
    assert!(!sb.agy_cache_dir().exists(), "plugin remove must sweep cache/peer-agy");

    // 4. link -> recreate cache/peer-agy -> unlink sweeps cache/peer-agy/.
    let linked = sb.root.join("linked-peer");
    fs::create_dir_all(&linked).unwrap();
    fs::write(linked.join("aca-plugin.toml"), include_str!("../../../plugins/peer/aca-plugin.toml")).unwrap();
    write_exec(&linked.join("peer.sh"), include_str!("../../../plugins/peer/peer.sh"));
    sb.aca(&["plugin", "link", &linked.to_string_lossy()]);
    fs::create_dir_all(sb.agy_cache_dir().join("sub")).unwrap();
    fs::write(sb.agy_cache_dir().join("sub/file"), "x").unwrap();
    sb.aca(&["plugin", "unlink", "aca.peer"]);
    assert!(!sb.agy_cache_dir().exists(), "plugin unlink must sweep cache/peer-agy");
}

#[test]
fn peer_e2e_bind_without_restart_four_verbs_owner_gate_agents_scope_and_disable() {
    let Some(sb) = PeerSandbox::new("four-verbs") else { return };
    sb.aca(&["plugin", "install", "aca.peer"]);

    // Launch A (claude) and B (codex) BEFORE binding.
    let sid_a = sb.new_session("claude", "peer-a");
    let sid_b = sb.new_session("codex", "peer-b");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");
    let gen_b = sb.env_val(&sid_b, "ACA_RUN_GEN");
    let tok_b = sb.env_val(&sid_b, "ACA_INSTANCE_TOKEN");

    let req_body = "Review this patch.\n";
    let rep_body = "Patch looks clean.\n";
    fs::create_dir_all(sb.proj.join("reviews/r1")).unwrap();
    fs::write(sb.proj.join("reviews/r1/req.md"), req_body).unwrap();
    fs::write(sb.proj.join("reviews/r1/rep.md"), rep_body).unwrap();
    let req_dig = sha256_hex(req_body.as_bytes());
    let rep_dig = sha256_hex(rep_body.as_bytes());

    // Unbound session fails with NOT_PAIRED.
    let (rc, v) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "reviews/r1/req.md", &req_dig, "--json"]);
    assert_eq!(rc, 1);
    assert_eq!(v["error_code"], "NOT_PAIRED");

    // Non-owner session calling host peer CLI / run / view must be rejected by store.is_owner().
    for bad in [
        vec!["plugin", "peer", "bind", &sid_a, &sid_b],
        vec!["plugin", "peer", "reset", &sid_a],
        vec!["plugin", "peer", "list"],
        vec!["plugin", "run", "aca.peer.list"],
        vec!["plugin", "view", "aca.peer.pairs"],
    ] {
        let out = sb
            .cmd_for(&sb.aca_bin)
            .env("ACA_SESSION_ID", &sid_a)
            .args(&bad)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "non-owner must be blocked for {bad:?}, got stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // Owner binds A <-> B WITHOUT restarting either session.
    let bound = sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);
    assert!(bound.contains(&sid_a) && bound.contains(&sid_b), "unexpected bind output: {bound}");
    let list_out = sb.aca(&["plugin", "run", "aca.peer.list"]);
    assert!(list_out.contains(&sid_a));
    let view_out = sb.aca(&["plugin", "view", "aca.peer.pairs"]);
    assert!(view_out.contains(&sid_a));

    // Owner TUI menu wrapper path (ACA_INVOKED_BY=menu) works even while highlighting a session row.
    let peer_sh = sb.home.join("data/first-party/peer/peer.sh");
    let menu_out = sb
        .cmd_for(Path::new("/bin/sh"))
        .env("ACA_INVOKED_BY", "menu")
        .env("ACA_SESSION_ID", &sid_a)
        .env("ACA_BIN", &sb.aca_bin)
        .arg(&peer_sh)
        .arg("rows")
        .output()
        .unwrap();
    assert!(menu_out.status.success(), "menu peer.sh rows failed: {}", String::from_utf8_lossy(&menu_out.stderr));
    let menu_json: Value = serde_json::from_slice(&menu_out.stdout).unwrap();
    assert_eq!(menu_json["rows"].as_array().unwrap().len(), 1);

    // Immediate 4-verb loop without restart: A via stdio MCP, B via CLI.
    let mcp_replies = sb.peer_mcp_call(
        &sid_a,
        &gen_a,
        &tok_a,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"peer_submit","arguments":{"artifact_ref":"reviews/r1/req.md","digest":req_dig}}
            }),
        ],
    );
    let tools = mcp_replies[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4);
    let sub_text = mcp_replies[2]["result"]["content"][0]["text"].as_str().unwrap();
    let sub: Value = serde_json::from_str(sub_text).unwrap();
    assert_g2_fields(&sub);
    assert_eq!(sub["ok"], true);
    assert_eq!(sub["state"], "SUBMITTED");
    let rid = sub["request_id"].as_str().unwrap().to_string();

    let (rc, rd) = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["read", &rid, "--json"]);
    assert_eq!(rc, 0);
    assert_eq!(rd["state"], "SUBMITTED");
    assert_eq!(rd["content"], req_body);

    let (rc, ak) = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["ack", &rid, &req_dig, "--json"]);
    assert_eq!(rc, 0);
    assert_eq!(ak["state"], "ACKED");

    let (rc, rep) = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["reply", &rid, "reviews/r1/rep.md", &rep_dig, "--json"]);
    assert_eq!(rc, 0);
    assert_eq!(rep["state"], "REPLIED");
    assert_eq!(rep["reply_content"], rep_body);

    // Narrowing plugins.toml `agents` immediately rejects excluded session and marks it stale.
    let plugins_toml = sb.home.join("config/plugins.toml");
    fs::write(&plugins_toml, "[plugins.\"aca.peer\"]\nagents = [\"codex\"]\n").unwrap();
    let (rc, ex) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "reviews/r1/req.md", &req_dig, "--json"]);
    assert_eq!(rc, 1);
    assert_eq!(ex["error_code"], "PLUGIN_DISABLED");
    let ls_stale = sb.aca(&["plugin", "ls"]);
    assert!(ls_stale.contains("peer-a"), "expected peer-a marked stale: {ls_stale}");

    // Restoring agents and disabling plugin fails closed immediately; list/reset still work.
    let _ = fs::remove_file(&plugins_toml);
    sb.aca(&["plugin", "disable", "aca.peer"]);
    for (sid, run_gen, tok) in [(&sid_a, &gen_a, &tok_a), (&sid_b, &gen_b, &tok_b)] {
        let (rc, d) = sb.peer_cli_json(sid, run_gen, tok, &["submit", "reviews/r1/req.md", &req_dig, "--json"]);
        assert_eq!(rc, 1);
        assert_eq!(d["error_code"], "PLUGIN_DISABLED");
    }
    let ls_disabled = sb.aca(&["plugin", "ls"]);
    assert!(ls_disabled.contains("peer-a") && ls_disabled.contains("peer-b"), "expected both stale: {ls_disabled}");
    assert!(sb.aca(&["plugin", "peer", "list"]).contains(&sid_a));
    assert!(sb.aca(&["plugin", "peer", "reset", &sid_a]).contains(&sid_a));
}

#[test]
fn peer_e2e_revoke_cap_five_paths_missing_bin_version_mismatch_and_unknown_cmd() {
    let Some(sb) = PeerSandbox::new("revoke-and-bin") else { return };
    sb.aca(&["plugin", "install", "aca.peer"]);

    let req_body = "cap check\n";
    fs::write(sb.proj.join("cap.md"), req_body).unwrap();
    let req_dig = sha256_hex(req_body.as_bytes());

    // Helper: capture identity and assert old .cap is revoked (STALE_GEN).
    let spawn_and_id = |title: &str| {
        let sid = sb.new_session("claude", title);
        let run_gen = sb.env_val(&sid, "ACA_RUN_GEN");
        let tok = sb.env_val(&sid, "ACA_INSTANCE_TOKEN");
        assert!(sb.cap_file(&sid).exists());
        (sid, run_gen, tok)
    };
    let assert_revoked = |sid: &str, run_gen: &str, tok: &str, label: &str| {
        assert!(!sb.cap_file(sid).exists(), ".cap must be deleted after {label}");
        let (rc, v) = sb.peer_cli_json(sid, run_gen, tok, &["submit", "cap.md", &req_dig, "--json"]);
        assert_eq!(rc, 1, "{label}");
        assert_eq!(v["error_code"], "STALE_GEN", "{label}: {v}");
    };

    // 1. stop
    let (s1, g1, t1) = spawn_and_id("rev-stop");
    sb.aca(&["stop", &s1]);
    assert_revoked(&s1, &g1, &t1, "stop");

    // 2. archive
    let (s2, g2, t2) = spawn_and_id("rev-archive");
    sb.aca(&["archive", &s2]);
    assert_revoked(&s2, &g2, &t2, "archive");

    // 3. history
    let (s3, g3, t3) = spawn_and_id("rev-history");
    sb.aca(&["history", "add", &s3]);
    assert_revoked(&s3, &g3, &t3, "history add");

    // 4. rm (also clears pair_bindings)
    let (s4, g4, t4) = spawn_and_id("rev-rm");
    let (s4b, _, _) = spawn_and_id("rev-rm-b");
    sb.aca(&["plugin", "peer", "bind", &s4, &s4b]);
    sb.aca(&["rm", &s4]);
    assert_revoked(&s4, &g4, &t4, "rm");
    assert!(!sb.aca(&["plugin", "peer", "list"]).contains(&s4));
    let _ = sb.aca_run(&["stop", &s4b]);

    // 5. release
    let (s5, g5, t5) = spawn_and_id("rev-release");
    sb.aca(&["release", &s5]);
    assert_revoked(&s5, &g5, &t5, "release");

    // Generation bump & cross-session token mixing rejected.
    let (sa, ga, ta) = spawn_and_id("gen-a");
    let (_sb2, _gb2, tb2) = spawn_and_id("gen-b");
    let (_, cross) = sb.peer_cli_json(&sa, &ga, &tb2, &["submit", "cap.md", &req_dig, "--json"]);
    assert_eq!(cross["error_code"], "STALE_GEN");
    let _ = fs::remove_dir_all(sb.cap_dir(&sa));
    sb.aca(&["restart", &sa]);
    let ga2 = sb.env_val(&sa, "ACA_RUN_GEN");
    assert_ne!(ga, ga2);
    let (_, old_gen) = sb.peer_cli_json(&sa, &ga, &ta, &["submit", "cap.md", &req_dig, "--json"]);
    assert_eq!(old_gen["error_code"], "STALE_GEN");

    // Unknown control-plane verbs against a real live session return rc=2 + UNKNOWN_COMMAND and leave session intact.
    for verb in ["new", "stop", "rm", "msg", "send", "answer", "restart", "kill"] {
        let (rc, _out, err) = sb.peer_cli(&sa, &ga2, &ta, &[verb, &sa]);
        assert_eq!(rc, 2, "expected rc=2 for aca-peer {verb}");
        assert!(err.contains("UNKNOWN_COMMAND"), "expected UNKNOWN_COMMAND for {verb}: {err}");
    }
    let show_sa = sb.aca(&["show", &sa]);
    assert!(show_sa.contains(&sa), "session must remain intact after rejected control verbs");

    // Tampered .cap aca_version -> VERSION_MISMATCH.
    let bad_cap = json!({ "sid": sa, "run_gen": ga2.parse::<u64>().unwrap(), "token": ta, "aca_version": "0.0.0-old", "kind": "claude" });
    fs::write(sb.cap_file(&sa), bad_cap.to_string()).unwrap();
    fs::set_permissions(sb.cap_file(&sa), fs::Permissions::from_mode(0o600)).unwrap();
    let (rc, vm) = sb.peer_cli_json(&sa, &ga2, &ta, &["submit", "cap.md", &req_dig, "--json"]);
    assert_eq!(rc, 1);
    assert_eq!(vm["error_code"], "VERSION_MISMATCH");

    // Separate sandbox with ONLY `aca` binary (no sibling `aca-peer`).
    let Some(sb_miss) = PeerSandbox::new("missing-bin") else { return };
    let bin_only = sb_miss.root.join("bin-only");
    fs::create_dir_all(&bin_only).unwrap();
    let solo_aca = bin_only.join("aca");
    fs::copy(&sb_miss.aca_bin, &solo_aca).unwrap();
    fs::set_permissions(&solo_aca, fs::Permissions::from_mode(0o755)).unwrap();

    let run_solo = |args: &[&str]| {
        let out = sb_miss.cmd_for(&solo_aca).args(args).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    assert!(run_solo(&["plugin", "install", "aca.peer"]).0);
    let mut started = Vec::new();
    for tool in ["claude", "codex", "agy"] {
        let (ok, out, err) = run_solo(&["new", tool, &sb_miss.proj.to_string_lossy(), "-t", &format!("solo-{tool}")]);
        assert!(ok, "solo aca new {tool} must not block: {err}");
        let sid = out.trim().to_string();
        sb_miss.wait_capture(&sid);
        let (_, m_out, _) = run_solo(&["show", &sid, "--mounts", "--json"]);
        let m_json: Value = serde_json::from_str(&m_out).unwrap();
        let notes = m_json["receipt"]["notes"].as_array().unwrap();
        assert!(notes.iter().any(|n| n == "aca.peer:missing-bin"), "{tool} receipt notes: {notes:?}");
        started.push(sid);
    }
    let (_, ls_before, _) = run_solo(&["plugin", "ls"]);
    assert!(!ls_before.contains("solo-claude") && !ls_before.contains("solo-codex") && !ls_before.contains("solo-agy"),
        "missing aca-peer must not mark sessions stale: {ls_before}");

    let (bind_ok, _, _) = run_solo(&["plugin", "peer", "bind", &started[0], &started[1]]);
    assert!(!bind_ok, "bind must fail when sibling aca-peer is missing");

    // Wrong version sibling aca-peer -> VERSION_MISMATCH on bind.
    let sibling_peer = bin_only.join("aca-peer");
    write_exec(&sibling_peer, "#!/bin/sh\necho 'aca-peer 0.0.0-mismatch'\n");
    let (bind_vm, out_vm, err_vm) = run_solo(&["plugin", "peer", "bind", &started[0], &started[1]]);
    assert!(!bind_vm);
    assert!(format!("{out_vm}{err_vm}").contains("VERSION_MISMATCH"), "expected VERSION_MISMATCH: {out_vm}{err_vm}");

    // Installing real matching sibling aca-peer now flips all 3 sessions to stale.
    fs::copy(&sb_miss.peer_bin, &sibling_peer).unwrap();
    fs::set_permissions(&sibling_peer, fs::Permissions::from_mode(0o755)).unwrap();
    let (_, ls_after, _) = run_solo(&["plugin", "ls"]);
    assert!(
        ls_after.contains("solo-claude") && ls_after.contains("solo-codex") && ls_after.contains("solo-agy"),
        "adding sibling aca-peer must mark all 3 sessions stale: {ls_after}"
    );
}

#[test]
fn peer_e2e_origin_kind_concurrent_reply_intent_and_openat_escapes() {
    let Some(sb) = PeerSandbox::new("security") else { return };
    sb.aca(&["plugin", "install", "aca.peer"]);

    let sid_a = sb.new_session("claude", "sec-a");
    let sid_b = sb.new_session("codex", "sec-b");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");
    let gen_b = sb.env_val(&sid_b, "ACA_RUN_GEN");
    let tok_b = sb.env_val(&sid_b, "ACA_INSTANCE_TOKEN");
    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);

    let ws = &sb.proj;
    fs::create_dir_all(ws.join("r")).unwrap();
    let req_body = "security payload\n";
    let rep_body = "security reply\n";
    fs::write(ws.join("r/req.md"), req_body).unwrap();
    fs::write(ws.join("r/rep.md"), rep_body).unwrap();
    let req_dig = sha256_hex(req_body.as_bytes());
    let rep_dig = sha256_hex(rep_body.as_bytes());

    // Submit -> CLI read locks recipient port -> MCP read gets PORT_MISMATCH.
    let (rc, sub) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "r/req.md", &req_dig, "--json"]);
    assert_eq!(rc, 0);
    let rid = sub["request_id"].as_str().unwrap().to_string();

    // Direct SQLite CHECK constraint forbids inserting origin_kind='human'.
    let peer_db = Connection::open(sb.home.join("state/peer/peer.db")).unwrap();
    let bad_insert = peer_db.execute(
        "insert into peer_requests(backend_ns,sender_sid,origin_dir,request_id,recipient_sid,pair_a,pair_b,round,origin_kind,state,artifact_ref,digest,content,sender_role,sender_port,created_at,updated_at)
         values('tmux','x','/tmp','fake01','y','a','b',1,'human','SUBMITTED','r/req.md',?1,'x','session','cli',0,0)",
        [&req_dig],
    );
    assert!(bad_insert.is_err(), "CHECK constraint must reject origin_kind='human'");

    let (rc, _) = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["read", &rid, "--json"]);
    assert_eq!(rc, 0);
    let mcp_pm = sb.peer_mcp_call(
        &sid_b,
        &gen_b,
        &tok_b,
        &[json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"peer_read","arguments":{"request_id":rid}}})],
    );
    let pm_val: Value = serde_json::from_str(mcp_pm[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(pm_val["error_code"], "PORT_MISMATCH");

    // Ack then race CLI vs MCP reply simultaneously on reply_intent primary key.
    let (rc, _) = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["ack", &rid, &req_dig, "--json"]);
    assert_eq!(rc, 0);

    let barrier = Arc::new(Barrier::new(2));
    let bin = sb.peer_bin.clone();
    let home = sb.home.clone();
    let uhome = sb.user_home.clone();
    let sock = sb.socket.clone();
    let ttmp = sb.tmux_tmp.clone();
    let run_reply_cli = {
        let (bar, bin, home, uhome, sock, ttmp, sid_b, gen_b, tok_b, rid, rep_dig) = (
            barrier.clone(), bin.clone(), home.clone(), uhome.clone(), sock.clone(), ttmp.clone(),
            sid_b.clone(), gen_b.clone(), tok_b.clone(), rid.clone(), rep_dig.clone(),
        );
        std::thread::spawn(move || {
            bar.wait();
            let mut c = Command::new(bin);
            scrub(&mut c)
                .env("HOME", uhome)
                .env("ACA_HOME", home)
                .env("ACA_TMUX_SOCKET", sock)
                .env("TMUX_TMPDIR", ttmp)
                .env("ACA_SESSION_ID", sid_b)
                .env("ACA_RUN_GEN", gen_b)
                .env("ACA_INSTANCE_TOKEN", tok_b)
                .args(["reply", &rid, "r/rep.md", &rep_dig, "--json"]);
            let out = c.output().unwrap();
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        })
    };
    let run_reply_mcp = {
        let (bar, bin, home, uhome, sock, ttmp, sid_b, gen_b, tok_b, rid, rep_dig) = (
            barrier, bin, home, uhome, sock, ttmp, sid_b.clone(), gen_b.clone(), tok_b.clone(), rid.clone(), rep_dig.clone(),
        );
        std::thread::spawn(move || {
            let mut c = Command::new(bin);
            scrub(&mut c)
                .arg("mcp")
                .env("HOME", uhome)
                .env("ACA_HOME", home)
                .env("ACA_TMUX_SOCKET", sock)
                .env("TMUX_TMPDIR", ttmp)
                .env("ACA_SESSION_ID", sid_b)
                .env("ACA_RUN_GEN", gen_b)
                .env("ACA_INSTANCE_TOKEN", tok_b)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            let mut child = c.spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            bar.wait();
            let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"peer_reply","arguments":{"request_id":rid,"artifact_ref":"r/rep.md","digest":rep_dig}}});
            writeln!(stdin, "{msg}").unwrap();
            stdin.flush().unwrap();
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            drop(stdin);
            let _ = child.wait();
            let rpc: Value = serde_json::from_str(&line).unwrap();
            serde_json::from_str::<Value>(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
        })
    };
    let r1 = run_reply_cli.join().unwrap();
    let r2 = run_reply_mcp.join().unwrap();
    let oks = usize::from(r1["ok"] == true) + usize::from(r2["ok"] == true);
    assert_eq!(oks, 1, "exactly one reply winner expected: r1={r1}, r2={r2}");
    let intent_count: i64 = peer_db.query_row("select count(*) from reply_intent", [], |r| r.get(0)).unwrap();
    assert_eq!(intent_count, 1);

    // Concurrent CLI-vs-CLI race on a second ticket.
    let (rc, sub2) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "r/req.md", &req_dig, "--json"]);
    assert_eq!(rc, 0);
    let rid2 = sub2["request_id"].as_str().unwrap().to_string();
    let (rc, _) = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["ack", &rid2, &req_dig, "--json"]);
    assert_eq!(rc, 0);
    let b2 = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let (bar, bin, home, uhome, sock, ttmp, sid_b, gen_b, tok_b, rid2, rep_dig) = (
            b2.clone(), sb.peer_bin.clone(), sb.home.clone(), sb.user_home.clone(), sb.socket.clone(),
            sb.tmux_tmp.clone(), sid_b.clone(), gen_b.clone(), tok_b.clone(), rid2.clone(), rep_dig.clone(),
        );
        handles.push(std::thread::spawn(move || {
            bar.wait();
            let mut c = Command::new(bin);
            scrub(&mut c)
                .env("HOME", uhome)
                .env("ACA_HOME", home)
                .env("ACA_TMUX_SOCKET", sock)
                .env("TMUX_TMPDIR", ttmp)
                .env("ACA_SESSION_ID", sid_b)
                .env("ACA_RUN_GEN", gen_b)
                .env("ACA_INSTANCE_TOKEN", tok_b)
                .args(["reply", &rid2, "r/rep.md", &rep_dig, "--json"]);
            serde_json::from_slice::<Value>(&c.output().unwrap().stdout).unwrap()
        }));
    }
    let outcomes: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(outcomes.iter().filter(|v| v["ok"] == true).count(), 1, "outcomes={outcomes:?}");

    // Test DIGEST_MISMATCH before creating a hard link to r/req.md (which raises st_nlink to 2).
    let (_, dm) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "r/req.md", "0000000000000000000000000000000000000000000000000000000000000000", "--json"]);
    assert_eq!(dm["error_code"], "DIGEST_MISMATCH", "expected DIGEST_MISMATCH: {dm}");

    // openat(O_NOFOLLOW) escape, hardlink, FIFO, traversal, NUL, and oversize checks via real binary.
    let outside = sb.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.md"), req_body).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("dirlink")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.md"), ws.join("filelink.md")).unwrap();
    fs::hard_link(ws.join("r/req.md"), ws.join("r/hardlink.md")).unwrap();
    fs::write(ws.join("r/nul.txt"), b"a\0b").unwrap();
    let nul_dig = sha256_hex(b"a\0b");
    let big = vec![b'x'; 256 * 1024 + 1];
    fs::write(ws.join("r/big.txt"), &big).unwrap();
    let big_dig = sha256_hex(&big);
    let fifo = ws.join("r/pipe.fifo");
    assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());

    for (rel, dig, want_code) in [
        ("dirlink/secret.md", req_dig.as_str(), "INVALID_POINTER"),
        ("filelink.md", req_dig.as_str(), "INVALID_POINTER"),
        ("r/hardlink.md", req_dig.as_str(), "INVALID_POINTER"),
        ("../outside/secret.md", req_dig.as_str(), "INVALID_POINTER"),
        ("r/nul.txt", nul_dig.as_str(), "INVALID_POINTER"),
        ("r/big.txt", big_dig.as_str(), "INVALID_POINTER"),
    ] {
        let (_, v) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", rel, dig, "--json"]);
        assert_eq!(v["error_code"], want_code, "expected {want_code} for {rel}: {v}");
    }
    let t0 = Instant::now();
    let (_, fifo_v) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "r/pipe.fifo", &req_dig, "--json"]);
    assert_eq!(fifo_v["error_code"], "INVALID_POINTER");
    assert!(t0.elapsed() < Duration::from_secs(1), "FIFO blocked: {:?}", t0.elapsed());
}

#[cfg(target_os = "linux")]
#[test]
fn peer_e2e_sandbox_dual_db_permissions() {
    let Some(sb) = PeerSandbox::new("bwrap") else { return };
    sb.aca(&["plugin", "install", "aca.peer"]);

    let sid_a = sb.new_session("claude", "bw-a");
    let sid_b = sb.new_session("codex", "bw-b");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");
    let gen_b = sb.env_val(&sid_b, "ACA_RUN_GEN");
    let tok_b = sb.env_val(&sid_b, "ACA_INSTANCE_TOKEN");
    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);

    let req_body = "sandbox request\n";
    let rep_body = "sandbox reply\n";
    fs::write(sb.proj.join("bw-req.md"), req_body).unwrap();
    fs::write(sb.proj.join("bw-rep.md"), rep_body).unwrap();
    let req_dig = sha256_hex(req_body.as_bytes());
    let rep_dig = sha256_hex(rep_body.as_bytes());

    let peer_dir = sb.home.join("state/peer");
    let inbox_dir = sb.home.join("state/inbox");
    let bw_tmp = sb.root.join("bwrap-tmp");
    fs::create_dir_all(&peer_dir).unwrap();
    fs::create_dir_all(&inbox_dir).unwrap();
    fs::create_dir_all(&bw_tmp).unwrap();

    // Verify real bwrap enforces EROFS on data/aca.db and state/peer-caps while aca-peer succeeds.
    let probe_script = r#"import os, sqlite3, sys
aca = sys.argv[1]
sid = sys.argv[2]
try:
    c = sqlite3.connect(os.path.join(aca, 'data/aca.db'), timeout=1)
    c.execute('update pair_bindings set max_rounds = 99')
    c.commit()
    sys.exit('data/aca.db must be read-only inside bwrap')
except sqlite3.OperationalError:
    pass
cap = os.path.join(aca, 'state/peer-caps', sid + '.cap')
assert open(cap).read()
try:
    open(cap, 'w').write('x')
    sys.exit('cap file must be read-only inside bwrap')
except OSError:
    pass
print('BWRAP_RO_OK')
"#;
    let ro_out = Command::new("bwrap")
        .args([
            "--ro-bind", "/", "/",
            "--bind", peer_dir.to_str().unwrap(), peer_dir.to_str().unwrap(),
            "--bind", inbox_dir.to_str().unwrap(), inbox_dir.to_str().unwrap(),
            "--bind", sb.proj.to_str().unwrap(), sb.proj.to_str().unwrap(),
            "--bind", bw_tmp.to_str().unwrap(), bw_tmp.to_str().unwrap(),
            "--dev", "/dev",
            "--proc", "/proc",
            "--unshare-pid",
            "--die-with-parent",
            "--",
            "python3", "-c", probe_script,
            sb.home.to_str().unwrap(), &sid_a,
        ])
        .output()
        .expect("bwrap must be installed and runnable on Linux");
    assert!(
        ro_out.status.success(),
        "bwrap read-only probe failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ro_out.stdout),
        String::from_utf8_lossy(&ro_out.stderr)
    );
    assert!(String::from_utf8_lossy(&ro_out.stdout).contains("BWRAP_RO_OK"));

    let run_in_bwrap = |sid: &str, run_gen: &str, tok: &str, args: &[&str]| -> Value {
        let mut c = Command::new("bwrap");
        scrub(&mut c)
            .env("HOME", &sb.user_home)
            .env("ACA_HOME", &sb.home)
            .env("TMPDIR", &bw_tmp)
            .env("ACA_TMUX_SOCKET", &sb.socket)
            .env("TMUX_TMPDIR", &sb.tmux_tmp)
            .env("ACA_SESSION_ID", sid)
            .env("ACA_RUN_GEN", run_gen)
            .env("ACA_INSTANCE_TOKEN", tok)
            .args([
                "--ro-bind", "/", "/",
                "--bind", peer_dir.to_str().unwrap(), peer_dir.to_str().unwrap(),
                "--bind", inbox_dir.to_str().unwrap(), inbox_dir.to_str().unwrap(),
                "--bind", sb.proj.to_str().unwrap(), sb.proj.to_str().unwrap(),
                "--bind", bw_tmp.to_str().unwrap(), bw_tmp.to_str().unwrap(),
                "--dev", "/dev",
                "--proc", "/proc",
                "--unshare-pid",
                "--die-with-parent",
                "--",
                sb.peer_bin.to_str().unwrap(),
            ])
            .args(args);
        let out = c.output().unwrap();
        assert!(
            out.status.success(),
            "bwrap aca-peer {args:?} failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_g2_fields(&v);
        v
    };

    let sub = run_in_bwrap(&sid_a, &gen_a, &tok_a, &["submit", "bw-req.md", &req_dig, "--json"]);
    assert_eq!(sub["state"], "SUBMITTED");
    let rid = sub["request_id"].as_str().unwrap().to_string();
    let rd = run_in_bwrap(&sid_b, &gen_b, &tok_b, &["read", &rid, "--json"]);
    assert_eq!(rd["content"], req_body);
    let ak = run_in_bwrap(&sid_b, &gen_b, &tok_b, &["ack", &rid, &req_dig, "--json"]);
    assert_eq!(ak["state"], "ACKED");
    let rep = run_in_bwrap(&sid_b, &gen_b, &tok_b, &["reply", &rid, "bw-rep.md", &rep_dig, "--json"]);
    assert_eq!(rep["state"], "REPLIED");
    assert_eq!(rep["reply_content"], rep_body);
}

#[cfg(target_os = "macos")]
#[test]
fn peer_e2e_sandbox_dual_db_permissions() {
    let Some(sb) = PeerSandbox::new("macos-dual-db") else { return };
    sb.aca(&["plugin", "install", "aca.peer"]);
    let sid_a = sb.new_session("claude", "mc-a");
    let sid_b = sb.new_session("codex", "mc-b");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");
    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);
    fs::write(sb.proj.join("mc.md"), "ok\n").unwrap();
    let dig = sha256_hex(b"ok\n");
    let (rc, v) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "mc.md", &dig, "--json"]);
    assert_eq!(rc, 0);
    assert_eq!(v["state"], "SUBMITTED");
}

#[test]
fn peer_e2e_f10_fulltext_and_idle_drain_integration() {
    let Some(sb) = PeerSandbox::new("f10-drain") else { return };
    git_in(&sb.proj, &["init", "-b", "main"]);
    fs::write(sb.proj.join("README.md"), "seed\n").unwrap();
    git_in(&sb.proj, &["add", "README.md"]);
    git_in(&sb.proj, &["commit", "-m", "seed"]);

    sb.aca(&["plugin", "install", "aca.peer"]);
    let parent = sb.new_session("claude", "parent");
    let p_gen = sb.env_val(&parent, "ACA_RUN_GEN");
    let worker = sb.aca(&[
        "new", "claude", &sb.proj.to_string_lossy(), "-t", "worker", "--notify", "done",
    ]);
    let w_gen = sb.env_val(&worker, "ACA_RUN_GEN");
    // Reparent worker under parent via hook/child env: spawn directly with parent's ACA_SESSION_ID.
    let child_out = sb
        .cmd_for(&sb.aca_bin)
        .env("ACA_SESSION_ID", &parent)
        .env("ACA_RUN_GEN", &p_gen)
        .args(["new", "claude", &sb.proj.to_string_lossy(), "-t", "child", "--notify", "done"])
        .output()
        .unwrap();
    assert!(child_out.status.success());
    let child = String::from_utf8_lossy(&child_out.stdout).trim().to_string();
    let c_gen = sb.env_val(&child, "ACA_RUN_GEN");
    sb.aca(&["plugin", "peer", "bind", &parent, &child]);

    // F10: >8,500-char turn.done writes host-controlled 0600 snapshot under state/inbox/notices/<parent>/ and leaves git clean.
    let long_reply = "A".repeat(8600);
    let stop_payload = json!({"hook_event_name":"Stop","session_id":"c1","last_assistant_message":long_reply}).to_string();
    let mut hook = sb
        .cmd_for(&sb.aca_bin)
        .env("ACA_SESSION_ID", &child)
        .env("ACA_RUN_GEN", &c_gen)
        .args(["hook", "claude"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin.take().unwrap().write_all(stop_payload.as_bytes()).unwrap();
    assert!(hook.wait().unwrap().success());

    let notice_dir = sb.home.join("state/inbox/notices").join(&parent);
    let snaps: Vec<PathBuf> = fs::read_dir(&notice_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "txt"))
        .collect();
    assert_eq!(snaps.len(), 1, "expected 1 F10 snapshot under {notice_dir:?}");
    assert_eq!(fs::metadata(&snaps[0]).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&snaps[0]).unwrap(), long_reply);
    assert_eq!(git_in(&sb.proj, &["status", "--porcelain"]), "");

    // Verify cleanup via aca release removes .cap, pair_bindings, real retry lock, notices/<id>/, and .pending-<id>.json.
    // Do NOT overwrite retry/<parent>.lock with empty bytes: the hook above may already have spawned a real retry chain.
    let lock_path = sb.home.join("state/inbox/retry").join(format!("{parent}.lock"));
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !lock_path.exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(lock_path.exists(), "expected real idle retry chain lock at {lock_path:?}");
    fs::write(sb.home.join("state/inbox/notices").join(format!(".pending-{parent}.json")), "{}").unwrap();
    sb.aca(&["release", &parent]);
    assert!(!sb.cap_file(&parent).exists());
    assert!(
        !lock_path.exists(),
        "lock file still exists after release: {:?}",
        fs::read_to_string(&lock_path)
    );
    assert!(!sb.home.join("state/inbox/notices").join(format!(".pending-{parent}.json")).exists());
    assert!(!notice_dir.exists());

    // Keep unused worker clean.
    let _ = w_gen;
    let _ = sb.aca_run(&["rm", &worker, &child]);
}

fn install_idle_claude_script(sb: &PeerSandbox) {
    let script = sb.root.join("idle-claude.sh");
    write_exec(
        &script,
        &format!(
            "#!/bin/sh\n\
             cap=\"{}/$ACA_SESSION_ID\"\n\
             mkdir -p \"$cap\"\n\
             printf '%s\\n' \"$@\" > \"$cap/argv\"\n\
             env | sort > \"$cap/env\"\n\
             stty -echo 2>/dev/null || true\n\
             printf '● ready\\n\\n────────────────\\n❯ \\n────────────────\\n'\n\
             while IFS= read -r line; do\n\
               printf '%s\\n' \"$line\" >> \"$cap/received\"\n\
               printf '\\033[H\\033[2J● ready\\n\\n────────────────\\n❯ \\n────────────────\\n'\n\
             done\n",
            sb.root.join("captures").display()
        ),
    );
    let cfg_path = sb.home.join("config/config.toml");
    let cfg = fs::read_to_string(&cfg_path).unwrap();
    let old_cmd = format!("cmd = [\"/bin/sh\", \"{}\"]", sb.root.join("fake-agent.sh").display());
    let new_cmd = format!("cmd = [\"/bin/sh\", \"{}\"]", script.display());
    assert!(cfg.contains(&old_cmd), "expected fake-agent cmd in config.toml");
    let updated = cfg.replacen(&old_cmd, &new_cmd, 1);
    fs::write(&cfg_path, updated).unwrap();
}

fn wait_received_line(sb: &PeerSandbox, sid: &str, timeout: Duration) -> String {
    let path = sb.cap_dir(sid).join("received");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(&path) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "timed out waiting for peer bell line in {} (inbox={:?}, diag={:?})",
        path.display(),
        fs::read_to_string(sb.home.join("state/inbox").join(format!("{sid}.jsonl"))),
        fs::read_to_string(sb.home.join("state/inbox").join(format!("{sid}.diag.jsonl")))
    );
}

fn wait_pane_contains(sb: &PeerSandbox, sid: &str, needle: &str, timeout: Duration) {
    let pane = sb.env_val(sid, "TMUX_PANE");
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    while Instant::now() < deadline {
        let mut c = Command::new("tmux");
        let out = scrub(&mut c)
            .env("TMUX_TMPDIR", &sb.tmux_tmp)
            .env("LANG", "C.UTF-8")
            .args(["-u", "-L", &sb.socket, "capture-pane", "-p", "-t", &pane])
            .output()
            .unwrap();
        last = String::from_utf8_lossy(&out.stdout).to_string();
        if out.status.success() && last.contains(needle) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for pane {sid} ({pane}) to render '{needle}', last screen:\n{last}");
}

fn feed_claude_hook(sb: &PeerSandbox, sid: &str, run_gen: &str, payload: &Value) {
    let pane = sb.env_val(sid, "TMUX_PANE");
    let mut hook = sb
        .cmd_for(&sb.aca_bin)
        .env("ACA_SESSION_ID", sid)
        .env("ACA_RUN_GEN", run_gen)
        .env("TMUX_PANE", &pane)
        .args(["hook", "claude"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    assert!(hook.wait().unwrap().success());
}

fn diag_events_for_session(sb: &PeerSandbox, sid: &str) -> Vec<Value> {
    let raw = sb.aca(&["inbox", sid, "--diag", "--json"]);
    let rows: Vec<Value> = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid diag json: {e}\n{raw}"));
    rows.into_iter()
        .filter(|r| r["message_id"] == "__session__")
        .flat_map(|r| r["events"].as_array().cloned().unwrap_or_default())
        .collect()
}

#[test]
fn peer_wake_basic_idle_roundtrip_a_to_b_to_a_zero_aca_send() {
    let Some(sb) = PeerSandbox::new("wake-basic-rt") else { return };
    install_idle_claude_script(&sb);
    sb.aca(&["plugin", "install", "aca.peer"]);

    let sid_a = sb.new_session("claude", "exec-a");
    let sid_b = sb.new_session("claude", "rev-b");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");
    let gen_b = sb.env_val(&sid_b, "ACA_RUN_GEN");
    let tok_b = sb.env_val(&sid_b, "ACA_INSTANCE_TOKEN");

    // Put both sessions into idle state with visible prompt box; never call `aca send`/`aca msg`.
    feed_claude_hook(&sb, &sid_a, &gen_a, &json!({"hook_event_name":"SessionStart","session_id":"conv-a"}));
    feed_claude_hook(&sb, &sid_b, &gen_b, &json!({"hook_event_name":"SessionStart","session_id":"conv-b"}));
    wait_pane_contains(&sb, &sid_a, "❯", Duration::from_secs(5));
    wait_pane_contains(&sb, &sid_b, "❯", Duration::from_secs(5));

    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);

    let req_body = "proposal artifact\n";
    let rep_body = "verdict pass\n";
    fs::write(sb.proj.join("req.md"), req_body).unwrap();
    fs::write(sb.proj.join("rep.md"), rep_body).unwrap();
    let req_dig = sha256_hex(req_body.as_bytes());
    let rep_dig = sha256_hex(rep_body.as_bytes());

    // A submits -> B automatically receives exact canonical SUBMITTED doorbell via tmux paste.
    let (rc_sub, sub) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "req.md", &req_dig, "--json"]);
    assert_eq!(rc_sub, 0);
    assert_eq!(sub["ok"], true);
    assert_eq!(sub["state"], "SUBMITTED");
    let rid = sub["request_id"].as_str().unwrap().to_string();

    let got_b = wait_received_line(&sb, &sid_b, Duration::from_secs(8));
    let expected_b =
        format!("[aca.peer] origin_kind=peer_agent request_id={rid} round=1 state=SUBMITTED action=peer_read");
    assert_eq!(got_b, expected_b);

    // B reads, acks, and replies -> A automatically receives exact canonical REPLIED doorbell.
    let (rc_rd, rd) = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["read", &rid, "--json"]);
    assert_eq!(rc_rd, 0);
    assert_eq!(rd["content"], req_body);
    let (rc_ak, ak) = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["ack", &rid, &req_dig, "--json"]);
    assert_eq!(rc_ak, 0);
    assert_eq!(ak["state"], "ACKED");
    let (rc_rep, rep) = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["reply", &rid, "rep.md", &rep_dig, "--json"]);
    assert_eq!(rc_rep, 0);
    assert_eq!(rep["ok"], true);
    assert_eq!(rep["state"], "REPLIED");

    let got_a = wait_received_line(&sb, &sid_a, Duration::from_secs(8));
    let expected_a =
        format!("[aca.peer] origin_kind=peer_agent request_id={rid} round=1 state=REPLIED action=peer_read");
    assert_eq!(got_a, expected_a);
}

#[test]
fn peer_wake_basic_missing_bin_and_hung_sibling_preserve_g2_and_record_diag() {
    let Some(sb) = PeerSandbox::new("wake-basic-deg") else { return };
    sb.aca(&["plugin", "install", "aca.peer"]);

    let sid_a = sb.new_session("claude", "deg-a");
    let sid_b = sb.new_session("claude", "deg-b");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");
    let gen_b = sb.env_val(&sid_b, "ACA_RUN_GEN");
    let tok_b = sb.env_val(&sid_b, "ACA_INSTANCE_TOKEN");
    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);

    let req1 = "deg req 1\n";
    let rep1 = "deg rep 1\n";
    let req2 = "deg req 2\n";
    fs::write(sb.proj.join("d1.md"), req1).unwrap();
    fs::write(sb.proj.join("r1.md"), rep1).unwrap();
    fs::write(sb.proj.join("d2.md"), req2).unwrap();
    let dig1 = sha256_hex(req1.as_bytes());
    let dig_r1 = sha256_hex(rep1.as_bytes());
    let dig2 = sha256_hex(req2.as_bytes());

    // 1) Missing sibling `aca` binary (even with ACA_BIN pointing to real `aca` -> must NOT read ACA_BIN).
    let solo_dir = sb.root.join("solo-bin");
    let solo_peer = solo_dir.join("aca-peer");
    copy_exec_safe(&sb.peer_bin, &solo_peer);

    let events_before = fs::read_to_string(sb.home.join("state/events.jsonl")).unwrap_or_default().lines().count();
    let out_miss = sb
        .cmd_for(&solo_peer)
        .env("ACA_BIN", &sb.aca_bin)
        .env("ACA_SESSION_ID", &sid_a)
        .env("ACA_RUN_GEN", &gen_a)
        .env("ACA_INSTANCE_TOKEN", &tok_a)
        .args(["submit", "d1.md", &dig1, "--json"])
        .output()
        .unwrap();
    assert_eq!(out_miss.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&out_miss.stderr));
    let v_miss: Value = serde_json::from_slice(&out_miss.stdout).unwrap();
    assert_g2_fields(&v_miss);
    assert_eq!(v_miss["ok"], true);
    assert_eq!(v_miss["state"], "SUBMITTED");
    assert!(String::from_utf8_lossy(&out_miss.stderr).contains("wake_missing_bin"));
    let rid1 = v_miss["request_id"].as_str().unwrap().to_string();

    let diags_miss = diag_events_for_session(&sb, &sid_a);
    assert!(
        diags_miss.iter().any(|e| {
            e["channel"] == "peer"
                && e["phase"] == "wake"
                && e["outcome"] == "failed"
                && e["effect"] == "none"
                && e["error_class"] == "wake_missing_bin"
        }),
        "expected wake_missing_bin diag, got: {diags_miss:?}"
    );
    // Diagnostic write must not emit any plugin events.
    let events_after = fs::read_to_string(sb.home.join("state/events.jsonl")).unwrap_or_default().lines().count();
    assert_eq!(events_before, events_after, "wake failure diag must not emit events");

    // 2) Failed submit/reply paths must NEVER spawn the sibling binary.
    let spy_dir = sb.root.join("spy-bin");
    let spy_peer = spy_dir.join("aca-peer");
    let spy_flag = sb.root.join("spy-spawned.flag");
    copy_exec_safe(&sb.peer_bin, &spy_peer);
    write_exec(&spy_dir.join("aca"), &format!("#!/bin/sh\necho spawned > \"{}\"\n", spy_flag.display()));

    let fail_sub = sb
        .cmd_for(&spy_peer)
        .env("ACA_SESSION_ID", &sid_a)
        .env("ACA_RUN_GEN", &gen_a)
        .env("ACA_INSTANCE_TOKEN", &tok_a)
        .args(["submit", "d2.md", &"0".repeat(64), "--json"])
        .output()
        .unwrap();
    assert_ne!(fail_sub.status.code(), Some(0));
    let fail_rep = sb
        .cmd_for(&spy_peer)
        .env("ACA_SESSION_ID", &sid_b)
        .env("ACA_RUN_GEN", &gen_b)
        .env("ACA_INSTANCE_TOKEN", &tok_b)
        .args(["reply", &rid1, "r1.md", &dig_r1, "--json"])
        .output()
        .unwrap();
    assert_ne!(fail_rep.status.code(), Some(0));
    assert!(!spy_flag.exists(), "failed submit/reply must never spawn sibling aca");

    // Finish round 1 cleanly via solo_peer (ack + reply) so round 2 can submit.
    let _ = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["ack", &rid1, &dig1, "--json"]);
    let _ = sb
        .cmd_for(&solo_peer)
        .env("ACA_SESSION_ID", &sid_b)
        .env("ACA_RUN_GEN", &gen_b)
        .env("ACA_INSTANCE_TOKEN", &tok_b)
        .args(["reply", &rid1, "r1.md", &dig_r1, "--json"])
        .output()
        .unwrap();

    // 3) Hung sibling `aca` binary: respects 5s timeout bound, preserves env except 5 stripped keys,
    //    returns rc=0 + full G2 JSON, and records `wake_timeout` with `effect="unknown"`.
    let hang_dir = sb.root.join("hang-bin");
    let hang_peer = hang_dir.join("aca-peer");
    let hang_env = sb.root.join("hang-env.txt");
    let hang_argv = sb.root.join("hang-argv.txt");
    copy_exec_safe(&sb.peer_bin, &hang_peer);
    write_exec(
        &hang_dir.join("aca"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nenv | sort > \"{}\"\nexec sleep 12\n",
            hang_argv.display(),
            hang_env.display()
        ),
    );

    let t0 = Instant::now();
    let out_hang = sb
        .cmd_for(&hang_peer)
        .env("ACA_SESSION_ID", &sid_a)
        .env("ACA_RUN_GEN", &gen_a)
        .env("ACA_INSTANCE_TOKEN", &tok_a)
        .env("ACA_ATTEMPT_ID", "att-strip")
        .env("ACA_ROUTER_SHIFT", "shift-strip")
        .env("SANDBOX_RUNTIME", "keep-me")
        .args(["submit", "d2.md", &dig2, "--json"])
        .output()
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(out_hang.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&out_hang.stderr));
    assert!(
        elapsed >= Duration::from_millis(4500) && elapsed < Duration::from_secs(9),
        "expected bounded ~5s timeout, got {elapsed:?}"
    );
    let v_hang: Value = serde_json::from_slice(&out_hang.stdout).unwrap();
    assert_g2_fields(&v_hang);
    assert_eq!(v_hang["ok"], true);
    assert_eq!(v_hang["state"], "SUBMITTED");
    assert!(String::from_utf8_lossy(&out_hang.stderr).contains("wake_timeout"));

    // Verify child argv and inherited/stripped environment.
    let argv_txt = fs::read_to_string(&hang_argv).unwrap();
    let argv_lines: Vec<&str> = argv_txt.lines().collect();
    assert_eq!(argv_lines, vec!["inbox", "peer-wake", v_hang["request_id"].as_str().unwrap()]);
    let env_txt = fs::read_to_string(&hang_env).unwrap();
    for stripped in ["ACA_SESSION_ID=", "ACA_INSTANCE_TOKEN=", "ACA_ATTEMPT_ID=", "ACA_RUN_GEN=", "ACA_ROUTER_SHIFT="] {
        assert!(!env_txt.contains(stripped), "env key must be stripped: {stripped}\n{env_txt}");
    }
    for kept in ["ACA_HOME=", "HOME=", "PATH=", "SANDBOX_RUNTIME=keep-me"] {
        assert!(env_txt.contains(kept), "env key must be preserved: {kept}\n{env_txt}");
    }

    let diags_hang = diag_events_for_session(&sb, &sid_a);
    assert!(
        diags_hang.iter().any(|e| {
            e["channel"] == "peer"
                && e["phase"] == "wake"
                && e["outcome"] == "failed"
                && e["effect"] == "unknown"
                && e["error_class"] == "wake_timeout"
        }),
        "expected wake_timeout diag, got: {diags_hang:?}"
    );
}

#[test]
fn peer_wake_basic_mcp_stdout_stays_valid_jsonrpc_on_wake_success_and_failure() {
    let Some(sb) = PeerSandbox::new("wake-basic-mcp") else { return };
    install_idle_claude_script(&sb);
    sb.aca(&["plugin", "install", "aca.peer"]);

    let sid_a = sb.new_session("claude", "mcp-a");
    let sid_b = sb.new_session("claude", "mcp-b");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");
    let gen_b = sb.env_val(&sid_b, "ACA_RUN_GEN");
    let tok_b = sb.env_val(&sid_b, "ACA_INSTANCE_TOKEN");

    feed_claude_hook(&sb, &sid_a, &gen_a, &json!({"hook_event_name":"SessionStart","session_id":"mc-a"}));
    feed_claude_hook(&sb, &sid_b, &gen_b, &json!({"hook_event_name":"SessionStart","session_id":"mc-b"}));
    wait_pane_contains(&sb, &sid_a, "❯", Duration::from_secs(5));
    wait_pane_contains(&sb, &sid_b, "❯", Duration::from_secs(5));
    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);

    let req_body = "mcp proposal\n";
    let rep_body = "mcp verdict\n";
    let req2_body = "mcp degraded\n";
    fs::write(sb.proj.join("m1.md"), req_body).unwrap();
    fs::write(sb.proj.join("r1.md"), rep_body).unwrap();
    fs::write(sb.proj.join("m2.md"), req2_body).unwrap();
    let dig1 = sha256_hex(req_body.as_bytes());
    let dig_r1 = sha256_hex(rep_body.as_bytes());
    let dig2 = sha256_hex(req2_body.as_bytes());

    let run_mcp_raw = |bin: &Path, sid: &str, run_gen: &str, tok: &str, reqs: &[Value]| -> (Vec<Value>, String) {
        let mut child = sb
            .cmd_for(bin)
            .arg("mcp")
            .env("ACA_SESSION_ID", sid)
            .env("ACA_RUN_GEN", run_gen)
            .env("ACA_INSTANCE_TOKEN", tok)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            for req in reqs {
                writeln!(stdin, "{req}").unwrap();
            }
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "mcp failed: {}", String::from_utf8_lossy(&out.stderr));
        let stdout_text = String::from_utf8(out.stdout).unwrap();
        let parsed: Vec<Value> = stdout_text
            .lines()
            .map(|line| {
                let v: Value = serde_json::from_str(line)
                    .unwrap_or_else(|e| panic!("non-JSON-RPC stdout line: {e}\nline={line:?}"));
                assert_eq!(v["jsonrpc"], "2.0");
                v
            })
            .collect();
        (parsed, String::from_utf8_lossy(&out.stderr).to_string())
    };

    // 1) MCP submit -> auto-wakes B, every stdout line is valid JSON-RPC 2.0.
    let (res_a, _) = run_mcp_raw(
        &sb.peer_bin,
        &sid_a,
        &gen_a,
        &tok_a,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"peer_submit","arguments":{"artifact_ref":"m1.md","digest":dig1}}}),
        ],
    );
    assert_eq!(res_a.len(), 2);
    let sub_payload: Value = serde_json::from_str(res_a[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_g2_fields(&sub_payload);
    assert_eq!(sub_payload["state"], "SUBMITTED");
    let rid = sub_payload["request_id"].as_str().unwrap().to_string();

    let got_b = wait_received_line(&sb, &sid_b, Duration::from_secs(8));
    assert_eq!(
        got_b,
        format!("[aca.peer] origin_kind=peer_agent request_id={rid} round=1 state=SUBMITTED action=peer_read")
    );

    // 2) MCP ack + reply -> auto-wakes A, every stdout line is valid JSON-RPC 2.0.
    let (res_b, _) = run_mcp_raw(
        &sb.peer_bin,
        &sid_b,
        &gen_b,
        &tok_b,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"peer_ack","arguments":{"request_id":rid,"digest":dig1}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"peer_reply","arguments":{"request_id":rid,"artifact_ref":"r1.md","digest":dig_r1}}}),
        ],
    );
    assert_eq!(res_b.len(), 2);
    let rep_payload: Value = serde_json::from_str(res_b[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_g2_fields(&rep_payload);
    assert_eq!(rep_payload["state"], "REPLIED");

    let got_a = wait_received_line(&sb, &sid_a, Duration::from_secs(8));
    assert_eq!(
        got_a,
        format!("[aca.peer] origin_kind=peer_agent request_id={rid} round=1 state=REPLIED action=peer_read")
    );

    // 3) MCP with missing sibling `aca` still produces clean JSON-RPC stdout and records diag.
    let solo_dir = sb.root.join("solo-mcp-bin");
    let solo_peer = solo_dir.join("aca-peer");
    copy_exec_safe(&sb.peer_bin, &solo_peer);

    let (res_deg, stderr_deg) = run_mcp_raw(
        &solo_peer,
        &sid_a,
        &gen_a,
        &tok_a,
        &[json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"peer_submit","arguments":{"artifact_ref":"m2.md","digest":dig2}}})],
    );
    assert_eq!(res_deg.len(), 1);
    let deg_payload: Value = serde_json::from_str(res_deg[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_g2_fields(&deg_payload);
    assert_eq!(deg_payload["ok"], true);
    assert!(stderr_deg.contains("wake_missing_bin"));
    let diags = diag_events_for_session(&sb, &sid_a);
    assert!(diags.iter().any(|e| e["error_class"] == "wake_missing_bin"));
}

#[test]
fn peer_wake_basic_help_mentions_auto_delivery_and_hides_internal_subcommand() {
    let Some(sb) = PeerSandbox::new("wake-basic-help") else { return };

    let en = sb.cmd_for(&sb.peer_bin).env("ACA_LANG", "en").arg("--help").output().unwrap();
    assert!(en.status.success());
    let en_out = String::from_utf8_lossy(&en.stdout);
    assert!(
        en_out.contains("End your turn") && en_out.contains("automatically"),
        "expected auto-delivery hint in English --help, got:\n{en_out}"
    );

    let zh = sb.cmd_for(&sb.peer_bin).env("ACA_LANG", "zh").arg("--help").output().unwrap();
    assert!(zh.status.success());
    let zh_out = String::from_utf8_lossy(&zh.stdout);
    assert!(
        zh_out.contains("结束本轮") && zh_out.contains("自动送达"),
        "expected auto-delivery hint in Chinese --help, got:\n{zh_out}"
    );

    // Internal `peer-wake` subcommand must never appear in `aca --help` or `aca inbox --help`.
    for args in [&["--help"][..], &["inbox", "--help"][..]] {
        let out = sb.aca_run(args);
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!text.contains("peer-wake"), "peer-wake must stay hidden from help: {text}");
    }
}

#[test]
fn peer_wake_basic_cli_survives_broken_stderr_pipe_with_missing_bin() {
    let Some(sb) = PeerSandbox::new("wake-basic-epipe-cli") else { return };
    sb.aca(&["plugin", "install", "aca.peer"]);

    let sid_a = sb.new_session("claude", "epipe-cli-a");
    let sid_b = sb.new_session("claude", "epipe-cli-b");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");
    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);

    let body = "cli broken stderr payload\n";
    fs::write(sb.proj.join("epipe-cli.md"), body).unwrap();
    let dig = sha256_hex(body.as_bytes());

    let solo_dir = sb.root.join("solo-epipe-cli");
    let solo_peer = solo_dir.join("aca-peer");
    copy_exec_safe(&sb.peer_bin, &solo_peer);

    // Close the read end of stderr BEFORE exec so any write to stderr triggers EPIPE immediately.
    let (stderr_rx, stderr_tx) = std::io::pipe().unwrap();
    drop(stderr_rx);

    let out = sb
        .cmd_for(&solo_peer)
        .env("ACA_SESSION_ID", &sid_a)
        .env("ACA_RUN_GEN", &gen_a)
        .env("ACA_INSTANCE_TOKEN", &tok_a)
        .args(["submit", "epipe-cli.md", &dig, "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_tx))
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "CLI submit must not panic on broken stderr pipe; status={:?}, stdout={}",
        out.status,
        String::from_utf8_lossy(&out.stdout)
    );
    let val: Value = serde_json::from_slice(&out.stdout).expect("stdout must contain full G2 JSON");
    assert_g2_fields(&val);
    assert_eq!(val["ok"], true);
    assert_eq!(val["state"], "SUBMITTED");

    let diags = diag_events_for_session(&sb, &sid_a);
    assert!(
        diags.iter().any(|e| {
            e["channel"] == "peer"
                && e["phase"] == "wake"
                && e["outcome"] == "failed"
                && e["effect"] == "none"
                && e["error_class"] == "wake_missing_bin"
        }),
        "expected wake_missing_bin diag even with broken stderr, got: {diags:?}"
    );
}

#[test]
fn peer_wake_basic_mcp_survives_broken_stderr_pipe_with_missing_bin() {
    let Some(sb) = PeerSandbox::new("wake-basic-epipe-mcp") else { return };
    sb.aca(&["plugin", "install", "aca.peer"]);

    let sid_a = sb.new_session("claude", "epipe-mcp-a");
    let sid_b = sb.new_session("claude", "epipe-mcp-b");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");
    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);

    let body = "mcp broken stderr payload\n";
    fs::write(sb.proj.join("epipe-mcp.md"), body).unwrap();
    let dig = sha256_hex(body.as_bytes());

    let solo_dir = sb.root.join("solo-epipe-mcp");
    let solo_peer = solo_dir.join("aca-peer");
    copy_exec_safe(&sb.peer_bin, &solo_peer);

    // Close the read end of stderr BEFORE spawning MCP server so wake failure hits EPIPE.
    let (stderr_rx, stderr_tx) = std::io::pipe().unwrap();
    drop(stderr_rx);

    let mut child = sb
        .cmd_for(&solo_peer)
        .arg("mcp")
        .env("ACA_SESSION_ID", &sid_a)
        .env("ACA_RUN_GEN", &gen_a)
        .env("ACA_INSTANCE_TOKEN", &tok_a)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_tx))
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut rpc = |req: Value| -> Value {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "MCP server terminated unexpectedly after broken stderr pipe");
        let v: Value = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("non-JSON-RPC line from MCP server: {e}\nline={line:?}"));
        assert_eq!(v["jsonrpc"], "2.0");
        v
    };

    let init = rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    assert!(init["result"].is_object());

    // Submit with missing sibling `aca` and broken stderr -> must succeed with full G2 ten fields.
    let sub_resp = rpc(json!({
        "jsonrpc":"2.0",
        "id":2,
        "method":"tools/call",
        "params":{"name":"peer_submit","arguments":{"artifact_ref":"epipe-mcp.md","digest":dig}}
    }));
    let sub_payload: Value =
        serde_json::from_str(sub_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_g2_fields(&sub_payload);
    assert_eq!(sub_payload["ok"], true);
    assert_eq!(sub_payload["state"], "SUBMITTED");
    let rid = sub_payload["request_id"].as_str().unwrap().to_string();

    // MCP server must remain alive and serve subsequent requests cleanly on the same connection.
    let list_resp = rpc(json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}));
    assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 4);

    let read_resp = rpc(json!({
        "jsonrpc":"2.0",
        "id":4,
        "method":"tools/call",
        "params":{"name":"peer_read","arguments":{"request_id":rid}}
    }));
    let read_payload: Value =
        serde_json::from_str(read_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_g2_fields(&read_payload);
    assert_eq!(read_payload["ok"], true);
    assert_eq!(read_payload["content"], body);

    drop(stdin);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0), "MCP server must exit 0 cleanly, got {status:?}");

    let diags = diag_events_for_session(&sb, &sid_a);
    assert!(
        diags.iter().any(|e| {
            e["channel"] == "peer"
                && e["phase"] == "wake"
                && e["outcome"] == "failed"
                && e["effect"] == "none"
                && e["error_class"] == "wake_missing_bin"
        }),
        "expected wake_missing_bin diag from MCP server, got: {diags:?}"
    );
}

fn replace_tool_cmd(sb: &PeerSandbox, tool_name: &str, script_path: &Path) {
    let cfg_path = sb.home.join("config/config.toml");
    let cfg = fs::read_to_string(&cfg_path).unwrap();
    let header = format!("[tools.{tool_name}]\n");
    let start = cfg.find(&header).unwrap_or_else(|| panic!("missing {header} in config.toml"));
    let old_cmd = format!("cmd = [\"/bin/sh\", \"{}\"]", sb.root.join("fake-agent.sh").display());
    let new_cmd = format!("cmd = [\"/bin/sh\", \"{}\"]", script_path.display());
    let rest = &cfg[start..];
    let rel = rest.find(&old_cmd).unwrap_or_else(|| panic!("missing cmd line for {tool_name}"));
    let abs = start + rel;
    let mut updated = String::with_capacity(cfg.len() + new_cmd.len());
    updated.push_str(&cfg[..abs]);
    updated.push_str(&new_cmd);
    updated.push_str(&cfg[abs + old_cmd.len()..]);
    fs::write(&cfg_path, updated).unwrap();
}

fn install_recording_agents(sb: &PeerSandbox) {
    let captures = sb.root.join("captures");
    let modes = sb.root.join("modes");
    let queued = sb.root.join("codex-queued");
    fs::create_dir_all(&modes).unwrap();
    fs::create_dir_all(&queued).unwrap();

    // Claude fake agent: supports switching `draft` / `clear` screen via mode file and records pasted lines.
    let cc_script = sb.root.join("rec-claude.sh");
    write_exec(
        &cc_script,
        &format!(
            "#!/bin/sh\n\
             cap=\"{cap}/$ACA_SESSION_ID\"\n\
             mkdir -p \"$cap\"\n\
             printf '%s\\n' \"$@\" > \"$cap/argv\"\n\
             env | sort > \"$cap/env\"\n\
             stty raw -echo 2>/dev/null || true\n\
             printf '● ready\\r\\n\\r\\n────────────────\\r\\n❯ \\r\\n────────────────\\r\\n'\n\
             ppid=$$\n\
             (\n\
               mf=\"{modes}/$ACA_SESSION_ID\"\n\
               while [ -d \"{root}\" ] && kill -0 \"$ppid\" 2>/dev/null; do\n\
                 if [ -f \"$mf\" ]; then\n\
                   m=$(cat \"$mf\")\n\
                   rm -f \"$mf\"\n\
                   if [ \"$m\" = draft ]; then\n\
                     printf '\\033[2J\\033[H● ready\\r\\n\\r\\n────────────────\\r\\n❯ UNSENT-DRAFT\\r\\n────────────────\\r\\n'\n\
                   else\n\
                     printf '\\033[2J\\033[H● ready\\r\\n\\r\\n────────────────\\r\\n❯ \\r\\n────────────────\\r\\n'\n\
                   fi\n\
                 fi\n\
                 sleep 0.02\n\
               done\n\
             ) &\n\
             exec /bin/cat > \"$cap/received\"\n",
            cap = captures.display(),
            modes = modes.display(),
            root = sb.root.display()
        ),
    );

    // agy fake agent: supports `draft` / `clear` composer screen and records pasted lines.
    let agy_script = sb.root.join("rec-agy.sh");
    write_exec(
        &agy_script,
        &format!(
            "#!/bin/sh\n\
             cap=\"{cap}/$ACA_SESSION_ID\"\n\
             mkdir -p \"$cap\"\n\
             printf '%s\\n' \"$@\" > \"$cap/argv\"\n\
             env | sort > \"$cap/env\"\n\
             stty raw -echo 2>/dev/null || true\n\
             printf 'ready\\r\\n> \\r\\n? for shortcuts\\r\\n'\n\
             ppid=$$\n\
             (\n\
               mf=\"{modes}/$ACA_SESSION_ID\"\n\
               while [ -d \"{root}\" ] && kill -0 \"$ppid\" 2>/dev/null; do\n\
                 if [ -f \"$mf\" ]; then\n\
                   m=$(cat \"$mf\")\n\
                   rm -f \"$mf\"\n\
                   if [ \"$m\" = draft ]; then\n\
                     printf '\\033[2J\\033[Hready\\r\\n> UNSENT-DRAFT\\r\\n? for shortcuts\\r\\n'\n\
                   else\n\
                     printf '\\033[2J\\033[Hready\\r\\n> \\r\\n? for shortcuts\\r\\n'\n\
                   fi\n\
                 fi\n\
                 sleep 0.02\n\
               done\n\
             ) &\n\
             exec /bin/cat > \"$cap/received\"\n",
            cap = captures.display(),
            modes = modes.display(),
            root = sb.root.display()
        ),
    );

    // Codex fake agent: handles `codex [-c ...] queue --thread <thr> --message <msg>` by storing exact raw message bytes.
    let cx_script = sb.root.join("rec-codex.sh");
    write_exec(
        &cx_script,
        &format!(
            "#!/bin/sh\n\
             is_queue=0\n\
             thr=''\n\
             msg=''\n\
             while [ $# -gt 0 ]; do\n\
               case \"$1\" in\n\
                 queue) is_queue=1; shift ;;\n\
                 --thread) thr=\"$2\"; shift 2 ;;\n\
                 --message) msg=\"$2\"; shift 2 ;;\n\
                 *) shift ;;\n\
               esac\n\
             done\n\
             if [ \"$is_queue\" = 1 ]; then\n\
               printf '%s' \"$msg\" > \"{queued}/$thr.msg.tmp\"\n\
               mv \"{queued}/$thr.msg.tmp\" \"{queued}/$thr.msg\"\n\
               exit 0\n\
             fi\n\
             cap=\"{cap}/$ACA_SESSION_ID\"\n\
             mkdir -p \"$cap\"\n\
             printf '%s\\n' \"$@\" > \"$cap/argv\"\n\
             env | sort > \"$cap/env\"\n\
             stty raw -echo 2>/dev/null || true\n\
             printf '› \\r\\n'\n\
             exec /bin/cat >/dev/null\n",
            cap = captures.display(),
            queued = queued.display()
        ),
    );

    replace_tool_cmd(sb, "claude", &cc_script);
    replace_tool_cmd(sb, "agy", &agy_script);
    replace_tool_cmd(sb, "codex", &cx_script);
}

fn capture_pane_text(sb: &PeerSandbox, sid: &str) -> String {
    let pane = sb.env_val(sid, "TMUX_PANE");
    let mut c = Command::new("tmux");
    let out = scrub(&mut c)
        .env("TMUX_TMPDIR", &sb.tmux_tmp)
        .env("LANG", "C.UTF-8")
        .args(["-u", "-L", &sb.socket, "capture-pane", "-p", "-t", &pane])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn set_agent_mode(sb: &PeerSandbox, sid: &str, mode: &str) {
    let path = sb.root.join("modes").join(sid);
    fs::write(&path, mode).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let screen = capture_pane_text(sb, sid);
        let ok = if mode == "draft" {
            screen.contains("UNSENT-DRAFT")
        } else {
            !screen.contains("UNSENT-DRAFT")
        };
        if ok {
            return;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("timed out waiting for session {sid} mode={mode}; screen:\n{}", capture_pane_text(sb, sid));
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    pred()
}

fn feed_hook_as(sb: &PeerSandbox, tool: &str, sid: &str, run_gen: &str, payload: &Value) {
    let pane = sb.env_val(sid, "TMUX_PANE");
    let mut hook = sb
        .cmd_for(&sb.aca_bin)
        .env("ACA_SESSION_ID", sid)
        .env("ACA_RUN_GEN", run_gen)
        .env("TMUX_PANE", &pane)
        .args(["hook", tool])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    assert!(hook.wait().unwrap().success());
}

fn run_session_cmd_with_stdin(sb: &PeerSandbox, sid: &str, run_gen: &str, args: &[&str], stdin_body: &str) -> Output {
    let pane = sb.env_val(sid, "TMUX_PANE");
    let mut child = sb
        .cmd_for(&sb.aca_bin)
        .env("ACA_SESSION_ID", sid)
        .env("ACA_RUN_GEN", run_gen)
        .env("TMUX_PANE", &pane)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin_body.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn normalize_received(raw: &str) -> String {
    raw.replace('\r', "\n")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn peer_wake_retry_agy_draft_clear_backoff() {
    let Some(sb) = PeerSandbox::new("wake-retry-agy") else { return };
    install_recording_agents(&sb);
    sb.aca(&["plugin", "install", "aca.peer"]);

    let sid_a = sb.new_session("claude", "exec-a");
    let sid_b = sb.new_session("agy", "rev-agy");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");

    wait_pane_contains(&sb, &sid_a, "❯", Duration::from_secs(5));
    wait_pane_contains(&sb, &sid_b, "? for shortcuts", Duration::from_secs(5));
    assert!(wait_until(Duration::from_secs(5), || sb.cap_dir(&sid_b).join("received").exists()));

    // Put agy into draft state so initial delivery is held behind the single-lock backoff chain.
    set_agent_mode(&sb, &sid_b, "draft");
    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);

    let req_body = "agy retry proposal\n";
    fs::write(sb.proj.join("agy-req.md"), req_body).unwrap();
    let req_dig = sha256_hex(req_body.as_bytes());
    let (rc, sub) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "agy-req.md", &req_dig, "--json"]);
    assert_eq!(rc, 0);
    let rid = sub["request_id"].as_str().unwrap().to_string();

    // Wait until the single-lock retry chain is actively holding `retry/<sid_b>.lock` and 0 bytes pasted.
    let retry_lock = sb.home.join("state/inbox/retry").join(format!("{sid_b}.lock"));
    assert!(
        wait_until(Duration::from_secs(5), || retry_lock.exists()),
        "expected single-lock retry chain for agy draft hold"
    );
    assert_eq!(normalize_received(&fs::read_to_string(sb.cap_dir(&sid_b).join("received")).unwrap_or_default()), "");

    // Clear the draft -> backoff retry chain must automatically deliver the exact canonical doorbell.
    set_agent_mode(&sb, &sid_b, "clear");
    let expected =
        format!("[aca.peer] origin_kind=peer_agent request_id={rid} round=1 state=SUBMITTED action=peer_read");
    assert!(
        wait_until(Duration::from_secs(12), || {
            let raw = fs::read_to_string(sb.cap_dir(&sid_b).join("received")).unwrap_or_default();
            normalize_received(&raw) == expected
        }),
        "agy did not receive doorbell after draft cleared; received={:?}, diag={:?}",
        fs::read_to_string(sb.cap_dir(&sid_b).join("received")),
        fs::read_to_string(sb.home.join("state/inbox").join(format!("{sid_b}.diag.jsonl")))
    );
}

#[test]
fn peer_wake_retry_claude_bell_fallback_to_paste() {
    let Some(sb) = PeerSandbox::new("wake-retry-bell") else { return };
    install_recording_agents(&sb);
    sb.aca(&["plugin", "install", "aca.peer"]);

    let sid_a = sb.new_session("claude", "bell-a");
    let sid_b = sb.new_session("claude", "bell-b");
    let gen_a = sb.env_val(&sid_a, "ACA_RUN_GEN");
    let tok_a = sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN");
    let gen_b = sb.env_val(&sid_b, "ACA_RUN_GEN");

    wait_pane_contains(&sb, &sid_a, "❯", Duration::from_secs(5));
    wait_pane_contains(&sb, &sid_b, "❯", Duration::from_secs(5));
    assert!(wait_until(Duration::from_secs(5), || sb.cap_dir(&sid_b).join("received").exists()));

    // Register Claude doorbell watch (`r.bell = true`) on B, but never fetch `.bell` (unanswered doorbell).
    let start_json = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{sid_b}","source":"startup"}}"#);
    let watch_out = run_session_cmd_with_stdin(&sb, &sid_b, &gen_b, &["inbox", "watch"], &start_json);
    assert!(watch_out.status.success(), "watch failed: {}", String::from_utf8_lossy(&watch_out.stderr));
    let bell_path = sb.home.join("state/inbox").join(format!("{sid_b}.bell"));
    let bell_before = fs::read(&bell_path).unwrap();

    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);
    let req_body = "claude bell fallback proposal\n";
    fs::write(sb.proj.join("bell-req.md"), req_body).unwrap();
    let req_dig = sha256_hex(req_body.as_bytes());
    let (rc, sub) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "bell-req.md", &req_dig, "--json"]);
    assert_eq!(rc, 0);
    let rid = sub["request_id"].as_str().unwrap().to_string();

    // Bell rings promptly first while pane stays empty.
    assert!(
        wait_until(Duration::from_secs(5), || fs::read(&bell_path).ok().as_deref() != Some(bell_before.as_slice())),
        "expected .bell file to be rung first"
    );
    assert_eq!(normalize_received(&fs::read_to_string(sb.cap_dir(&sid_b).join("received")).unwrap_or_default()), "");

    // After BELL_CHECK_SECS (10s) with nobody fetching `.bell`, aca falls back to pasting the canonical doorbell.
    let expected =
        format!("[aca.peer] origin_kind=peer_agent request_id={rid} round=1 state=SUBMITTED action=peer_read");
    assert!(
        wait_until(Duration::from_secs(18), || {
            let raw = fs::read_to_string(sb.cap_dir(&sid_b).join("received")).unwrap_or_default();
            normalize_received(&raw) == expected
        }),
        "Claude did not fall back to paste after 10s unanswered bell; received={:?}, diag={:?}",
        fs::read_to_string(sb.cap_dir(&sid_b).join("received")),
        fs::read_to_string(sb.home.join("state/inbox").join(format!("{sid_b}.diag.jsonl")))
    );
    let diag_txt = fs::read_to_string(sb.home.join("state/inbox").join(format!("{sid_b}.diag.jsonl"))).unwrap_or_default();
    assert!(diag_txt.contains("bell_unanswered"), "expected bell_unanswered diag, got:\n{diag_txt}");
}

#[test]
fn peer_wake_sandbox_ro_eperm_kick_and_claude_bell() {
    let Some(sb) = PeerSandbox::new("wake-sandbox-ro") else { return };
    install_recording_agents(&sb);
    sb.aca(&["plugin", "install", "aca.peer"]);

    // Three pairs: (codex -> claude bell), (codex -> codex queue), (codex -> agy type).
    let s_cc = sb.new_session("codex", "sb-from-cc");
    let t_cc = sb.new_session("claude", "sb-to-cc");
    let s_cx = sb.new_session("codex", "sb-from-cx");
    let t_cx = sb.new_session("codex", "sb-to-cx");
    let s_ag = sb.new_session("codex", "sb-from-agy");
    let t_ag = sb.new_session("agy", "sb-to-agy");

    let (g_scc, k_scc) = (sb.env_val(&s_cc, "ACA_RUN_GEN"), sb.env_val(&s_cc, "ACA_INSTANCE_TOKEN"));
    let (g_scx, k_scx) = (sb.env_val(&s_cx, "ACA_RUN_GEN"), sb.env_val(&s_cx, "ACA_INSTANCE_TOKEN"));
    let (g_sag, k_sag) = (sb.env_val(&s_ag, "ACA_RUN_GEN"), sb.env_val(&s_ag, "ACA_INSTANCE_TOKEN"));
    let g_tcc = sb.env_val(&t_cc, "ACA_RUN_GEN");
    let g_tcx = sb.env_val(&t_cx, "ACA_RUN_GEN");

    wait_pane_contains(&sb, &t_cc, "❯", Duration::from_secs(5));
    wait_pane_contains(&sb, &t_ag, "? for shortcuts", Duration::from_secs(5));
    wait_pane_contains(&sb, &t_cx, "›", Duration::from_secs(5));
    assert!(wait_until(Duration::from_secs(5), || sb.cap_dir(&t_ag).join("received").exists()));

    // Register SessionStart hooks for codex senders/target and Claude doorbell watcher for t_cc.
    feed_hook_as(&sb, "codex", &s_cc, &g_scc, &json!({"hook_event_name":"SessionStart","session_id":"thr-scc","source":"startup"}));
    feed_hook_as(&sb, "codex", &s_cx, &g_scx, &json!({"hook_event_name":"SessionStart","session_id":"thr-scx","source":"startup"}));
    feed_hook_as(&sb, "codex", &s_ag, &g_sag, &json!({"hook_event_name":"SessionStart","session_id":"thr-sag","source":"startup"}));
    feed_hook_as(&sb, "codex", &t_cx, &g_tcx, &json!({"hook_event_name":"SessionStart","session_id":"thr-tcx","source":"startup"}));
    let cc_start = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{t_cc}","source":"startup"}}"#);
    assert!(run_session_cmd_with_stdin(&sb, &t_cc, &g_tcc, &["inbox", "watch"], &cc_start).status.success());
    let bell_path = sb.home.join("state/inbox").join(format!("{t_cc}.bell"));
    let bell_before = fs::read(&bell_path).unwrap();

    sb.aca(&["plugin", "peer", "bind", &s_cc, &t_cc]);
    sb.aca(&["plugin", "peer", "bind", &s_cx, &t_cx]);
    sb.aca(&["plugin", "peer", "bind", &s_ag, &t_ag]);

    let body = "sandbox wakeup payload\n";
    fs::write(sb.proj.join("sb-cc.md"), body).unwrap();
    fs::write(sb.proj.join("sb-cx.md"), body).unwrap();
    fs::write(sb.proj.join("sb-ag.md"), body).unwrap();
    let dig = sha256_hex(body.as_bytes());

    // Fake EPERM tmux wrapper guarantees genuine blind-backend state (plain bwrap still reaches host tmux).
    let eperm_dir = sb.root.join("eperm-tmux");
    write_exec(
        &eperm_dir.join("tmux"),
        "#!/bin/sh\necho 'error connecting to /tmp/tmux/sock (Operation not permitted)' >&2\nexit 1\n",
    );
    let eperm_path = format!("{}:/usr/local/bin:/usr/bin:/bin", eperm_dir.display());
    let peer_dir = sb.home.join("state/peer");
    let inbox_dir = sb.home.join("state/inbox");
    let bw_tmp = sb.root.join("bw-tmp");
    fs::create_dir_all(&peer_dir).unwrap();
    fs::create_dir_all(&inbox_dir).unwrap();
    fs::create_dir_all(&bw_tmp).unwrap();

    let run_blind_submit = |sid: &str, run_gen: &str, tok: &str, file: &str| -> Value {
        #[cfg(target_os = "linux")]
        {
            let mut c = Command::new("bwrap");
            scrub(&mut c)
                .env("HOME", &sb.user_home)
                .env("ACA_HOME", &sb.home)
                .env("TMPDIR", &bw_tmp)
                .env("ACA_TMUX_SOCKET", &sb.socket)
                .env("TMUX_TMPDIR", &sb.tmux_tmp)
                .env("PATH", &eperm_path)
                .env("LANG", "C.UTF-8")
                .env("SANDBOX_RUNTIME", "1")
                .env("ACA_SESSION_ID", sid)
                .env("ACA_RUN_GEN", run_gen)
                .env("ACA_INSTANCE_TOKEN", tok)
                .args([
                    "--ro-bind", "/", "/",
                    "--bind", peer_dir.to_str().unwrap(), peer_dir.to_str().unwrap(),
                    "--bind", inbox_dir.to_str().unwrap(), inbox_dir.to_str().unwrap(),
                    "--bind", sb.proj.to_str().unwrap(), sb.proj.to_str().unwrap(),
                    "--bind", bw_tmp.to_str().unwrap(), bw_tmp.to_str().unwrap(),
                    "--dev", "/dev",
                    "--proc", "/proc",
                    "--unshare-pid",
                    "--die-with-parent",
                    "--",
                    sb.peer_bin.to_str().unwrap(),
                    "submit",
                    file,
                    &dig,
                    "--json",
                ]);
            let out = c.output().expect("bwrap must be runnable on Linux");
            assert!(
                out.status.success(),
                "bwrap blind submit failed:\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_g2_fields(&v);
            v
        }
        #[cfg(not(target_os = "linux"))]
        {
            let data_dir = sb.home.join("data");
            let db_path = data_dir.join("aca.db");
            let _ = fs::set_permissions(&db_path, fs::Permissions::from_mode(0o444));
            let _ = fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o555));
            let out = sb
                .cmd_for(&sb.peer_bin)
                .env("PATH", &eperm_path)
                .env("SANDBOX_RUNTIME", "1")
                .env("ACA_SESSION_ID", sid)
                .env("ACA_RUN_GEN", run_gen)
                .env("ACA_INSTANCE_TOKEN", tok)
                .args(["submit", file, &dig, "--json"])
                .output()
                .unwrap();
            let _ = fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o755));
            let _ = fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644));
            assert!(out.status.success(), "ro blind submit failed: {}", String::from_utf8_lossy(&out.stderr));
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_g2_fields(&v);
            v
        }
    };

    // (a) Claude target in blind read-only sandbox rings `.bell` immediately without needing host Stop hook.
    let sub_cc = run_blind_submit(&s_cc, &g_scc, &k_scc, "sb-cc.md");
    let rid_cc = sub_cc["request_id"].as_str().unwrap().to_string();
    assert_ne!(fs::read(&bell_path).unwrap(), bell_before, "Claude target must have .bell rung immediately under blind sandbox");
    let take_out = run_session_cmd_with_stdin(&sb, &t_cc, &g_tcc, &["inbox", "take"], "{}");
    assert_eq!(take_out.status.code(), Some(2));
    let expected_cc =
        format!("[aca.peer] origin_kind=peer_agent request_id={rid_cc} round=1 state=SUBMITTED action=peer_read");
    assert_eq!(String::from_utf8_lossy(&take_out.stderr).trim(), expected_cc);

    // (b) Codex target in blind read-only sandbox drops kick file -> host Stop hook flushes into Codex queue.
    let sub_cx = run_blind_submit(&s_cx, &g_scx, &k_scx, "sb-cx.md");
    let rid_cx = sub_cx["request_id"].as_str().unwrap().to_string();
    let kick_cx = sb.home.join("state/inbox/kick").join(format!("{t_cx}.json"));
    assert!(kick_cx.is_file(), "expected kick file for Codex target at {}", kick_cx.display());
    let queued_file = sb.root.join("codex-queued/thr-tcx.msg");
    assert!(!queued_file.exists(), "Codex queue must not have run inside EPERM blind sandbox");

    // (c) agy target in blind read-only sandbox drops kick file -> host Stop hook flushes into agy pane.
    let sub_ag = run_blind_submit(&s_ag, &g_sag, &k_sag, "sb-ag.md");
    let rid_ag = sub_ag["request_id"].as_str().unwrap().to_string();
    let kick_ag = sb.home.join("state/inbox/kick").join(format!("{t_ag}.json"));
    assert!(kick_ag.is_file(), "expected kick file for agy target at {}", kick_ag.display());
    assert_eq!(normalize_received(&fs::read_to_string(sb.cap_dir(&t_ag).join("received")).unwrap_or_default()), "");

    // Host Stop hook from Codex sender flushes pending kicks and delivers both Codex and agy bells.
    feed_hook_as(&sb, "codex", &s_cx, &g_scx, &json!({"hook_event_name":"Stop","session_id":"thr-scx","last_assistant_message":"done"}));

    assert!(
        wait_until(Duration::from_secs(8), || queued_file.is_file()),
        "host Stop hook did not flush Codex peer doorbell; diag={:?}",
        fs::read_to_string(sb.home.join("state/inbox").join(format!("{t_cx}.diag.jsonl")))
    );
    let raw_cx_wire = fs::read_to_string(&queued_file).unwrap();
    assert!(raw_cx_wire.is_ascii() && !raw_cx_wire.contains('\n') && !raw_cx_wire.contains('\r'), "Codex wire must be single-line ASCII: {raw_cx_wire:?}");
    let expected_cx =
        format!("[aca.peer] origin_kind=peer_agent request_id={rid_cx} round=1 state=SUBMITTED action=peer_read");
    let tail = raw_cx_wire
        .strip_prefix(&format!("{expected_cx} [aca queue "))
        .unwrap_or_else(|| panic!("Codex wire did not match canonical literal + space + queue receipt: {raw_cx_wire:?}"));
    assert!(tail.ends_with(']'), "unexpected Codex queue receipt tail: {raw_cx_wire:?}");

    // Confirm Codex receipt matching marks the peer bell `got`.
    feed_hook_as(&sb, "codex", &t_cx, &g_tcx, &json!({"hook_event_name":"UserPromptSubmit","session_id":"thr-tcx","prompt":raw_cx_wire}));
    let cx_inbox: Value = serde_json::from_str(&sb.aca(&["inbox", &t_cx, "--json"])).unwrap();
    assert!(
        cx_inbox.as_array().unwrap().iter().any(|m| m["kind"] == "peer" && m["stage"] == "got"),
        "expected Codex peer bell to be marked got via receipt match: {cx_inbox}"
    );

    let expected_ag =
        format!("[aca.peer] origin_kind=peer_agent request_id={rid_ag} round=1 state=SUBMITTED action=peer_read");
    assert!(
        wait_until(Duration::from_secs(8), || {
            let raw = fs::read_to_string(sb.cap_dir(&t_ag).join("received")).unwrap_or_default();
            normalize_received(&raw) == expected_ag
        }),
        "host Stop hook did not deliver agy peer doorbell; received={:?}, diag={:?}",
        fs::read_to_string(sb.cap_dir(&t_ag).join("received")),
        fs::read_to_string(sb.home.join("state/inbox").join(format!("{t_ag}.diag.jsonl")))
    );
}

#[test]
fn peer_wake_acl_cross_group_reset_cage_and_late_unbind() {
    let Some(sb) = PeerSandbox::new("wake-acl") else { return };
    install_recording_agents(&sb);
    // Append closed cage sandbox (`delegate = false`) definition before launching sessions.
    let cfg_path = sb.home.join("config/config.toml");
    let mut cfg = fs::read_to_string(&cfg_path).unwrap();
    cfg.push_str("\n[sandbox.box1]\nssh = \"user@box1\"\ndelegate = false\n\n[accounts.claude]\ncaged = { sandbox = \"box1\" }\n");
    fs::write(&cfg_path, cfg).unwrap();

    sb.aca(&["plugin", "install", "aca.peer"]);

    // (a) share <-> private bidirectional peer wake succeeds while ordinary `aca msg` share -> private stays blocked.
    let sid_sh = sb.aca(&["new", "claude", &sb.proj.to_string_lossy(), "-g", "g-share", "-t", "sh-peer"]);
    let sid_pr = sb.aca(&["new", "claude", &sb.proj.to_string_lossy(), "-g", "g-priv", "-t", "pr-peer"]);
    sb.aca(&["group", "visibility", "g-priv", "private"]);
    let (gen_sh, tok_sh) = (sb.env_val(&sid_sh, "ACA_RUN_GEN"), sb.env_val(&sid_sh, "ACA_INSTANCE_TOKEN"));
    let (gen_pr, tok_pr) = (sb.env_val(&sid_pr, "ACA_RUN_GEN"), sb.env_val(&sid_pr, "ACA_INSTANCE_TOKEN"));
    wait_pane_contains(&sb, &sid_sh, "❯", Duration::from_secs(5));
    wait_pane_contains(&sb, &sid_pr, "❯", Duration::from_secs(5));
    assert!(wait_until(Duration::from_secs(5), || sb.cap_dir(&sid_sh).join("received").exists() && sb.cap_dir(&sid_pr).join("received").exists()));
    sb.aca(&["plugin", "peer", "bind", &sid_sh, &sid_pr]);

    // Ordinary cross-group `aca msg` from share -> private remains denied.
    let blocked_msg = sb
        .cmd_for(&sb.aca_bin)
        .env("ACA_SESSION_ID", &sid_sh)
        .env("ACA_RUN_GEN", &gen_sh)
        .args(["msg", &sid_pr, "blocked ordinary mail"])
        .output()
        .unwrap();
    assert!(!blocked_msg.status.success(), "ordinary share -> private msg must remain blocked");

    let req_body = "cross group req\n";
    let rep_body = "cross group rep\n";
    fs::write(sb.proj.join("cg-req.md"), req_body).unwrap();
    fs::write(sb.proj.join("cg-rep.md"), rep_body).unwrap();
    let req_dig = sha256_hex(req_body.as_bytes());
    let rep_dig = sha256_hex(rep_body.as_bytes());

    let (rc1, sub1) = sb.peer_cli_json(&sid_sh, &gen_sh, &tok_sh, &["submit", "cg-req.md", &req_dig, "--json"]);
    assert_eq!(rc1, 0);
    let rid1 = sub1["request_id"].as_str().unwrap().to_string();
    let exp_sub = format!("[aca.peer] origin_kind=peer_agent request_id={rid1} round=1 state=SUBMITTED action=peer_read");
    assert!(wait_until(Duration::from_secs(8), || {
        normalize_received(&fs::read_to_string(sb.cap_dir(&sid_pr).join("received")).unwrap_or_default()) == exp_sub
    }));

    let (rc_ak, _) = sb.peer_cli_json(&sid_pr, &gen_pr, &tok_pr, &["ack", &rid1, &req_dig, "--json"]);
    assert_eq!(rc_ak, 0);
    let (rc_rp, _) = sb.peer_cli_json(&sid_pr, &gen_pr, &tok_pr, &["reply", &rid1, "cg-rep.md", &rep_dig, "--json"]);
    assert_eq!(rc_rp, 0);
    let exp_rep = format!("[aca.peer] origin_kind=peer_agent request_id={rid1} round=1 state=REPLIED action=peer_read");
    assert!(wait_until(Duration::from_secs(8), || {
        normalize_received(&fs::read_to_string(sb.cap_dir(&sid_sh).join("received")).unwrap_or_default()) == exp_rep
    }));

    // (b) After `reset`, new submit fails NOT_PAIRED and replaying old REPLIED ticket after rebind gets exit 12.
    sb.aca(&["plugin", "peer", "reset", &sid_sh]);
    let (rc_unp, v_unp) = sb.peer_cli_json(&sid_sh, &gen_sh, &tok_sh, &["submit", "cg-req.md", &req_dig, "--json"]);
    assert_ne!(rc_unp, 0);
    assert_eq!(v_unp["error_code"], "NOT_PAIRED");
    sb.aca(&["plugin", "peer", "bind", &sid_sh, &sid_pr]);
    let stale_wake = sb.aca_run(&["inbox", "peer-wake", &rid1]);
    assert_eq!(stale_wake.status.code(), Some(12));

    // (c) Closed cage (`delegate = false`) is never bypassed: submit returns rc=0 G2 JSON, target inbox stays empty,
    //     and caller diag records `wake_cage_closed`.
    let sid_ca = sb.new_session("claude", "cage-from");
    let sid_cb = sb.new_session("claude", "cage-to");
    let (gen_ca, tok_ca) = (sb.env_val(&sid_ca, "ACA_RUN_GEN"), sb.env_val(&sid_ca, "ACA_INSTANCE_TOKEN"));
    {
        let conn = Connection::open(sb.home.join("data/aca.db")).unwrap();
        conn.execute("update sessions set account = 'caged' where id = ?1", [&sid_cb]).unwrap();
    }
    sb.aca(&["plugin", "peer", "bind", &sid_ca, &sid_cb]);
    let (rc_cg, v_cg) = sb.peer_cli_json(&sid_ca, &gen_ca, &tok_ca, &["submit", "cg-req.md", &req_dig, "--json"]);
    assert_eq!(rc_cg, 0);
    assert_eq!(v_cg["ok"], true);
    assert!(!sb.home.join("state/inbox").join(format!("{sid_cb}.jsonl")).exists(), "closed cage target must receive zero inbox writes");
    let cage_diags = diag_events_for_session(&sb, &sid_ca);
    assert!(
        cage_diags.iter().any(|e| e["channel"] == "peer" && e["phase"] == "wake" && e["error_class"] == "wake_cage_closed"),
        "expected wake_cage_closed diag, got: {cage_diags:?}"
    );

    // (d) Live pane unbind after enqueue (while draft holds initial paste) -> clearing draft yields zero paste.
    let sid_ua = sb.aca(&["new", "claude", &sb.proj.to_string_lossy(), "-g", "g-share", "-t", "late-a"]);
    let sid_ub = sb.aca(&["new", "claude", &sb.proj.to_string_lossy(), "-g", "g-priv", "-t", "late-b"]);
    let (gen_ua, tok_ua) = (sb.env_val(&sid_ua, "ACA_RUN_GEN"), sb.env_val(&sid_ua, "ACA_INSTANCE_TOKEN"));
    wait_pane_contains(&sb, &sid_ub, "❯", Duration::from_secs(5));
    assert!(wait_until(Duration::from_secs(5), || sb.cap_dir(&sid_ub).join("received").exists()));
    set_agent_mode(&sb, &sid_ub, "draft");
    sb.aca(&["plugin", "peer", "bind", &sid_ua, &sid_ub]);
    let (rc_lu, _) = sb.peer_cli_json(&sid_ua, &gen_ua, &tok_ua, &["submit", "cg-req.md", &req_dig, "--json"]);
    assert_eq!(rc_lu, 0);
    assert!(wait_until(Duration::from_secs(5), || sb.home.join("state/inbox").join(format!("{sid_ub}.jsonl")).exists()));
    assert_eq!(normalize_received(&fs::read_to_string(sb.cap_dir(&sid_ub).join("received")).unwrap_or_default()), "");

    sb.aca(&["plugin", "peer", "reset", &sid_ua]);
    set_agent_mode(&sb, &sid_ub, "clear");
    let _ = sb.aca_run(&["inbox", "deliver", &sid_ub]);
    assert_eq!(
        normalize_received(&fs::read_to_string(sb.cap_dir(&sid_ub).join("received")).unwrap_or_default()),
        "",
        "unbound stale peer bell must never be pasted onto live pane"
    );
}

#[test]
fn peer_wake_failures_brake_bypass_and_plugin_aca_bin() {
    let Some(sb) = PeerSandbox::new("wake-other") else { return };
    install_recording_agents(&sb);
    sb.aca(&["plugin", "install", "aca.peer"]);

    // Link a minimal event plugin subscribed to `message.sent` to verify `ACA_BIN` basename == `aca`.
    let plug_dir = sb.root.join("sent-probe-plugin");
    let plug_log = sb.root.join("sent-probe.log");
    fs::create_dir_all(&plug_dir).unwrap();
    fs::write(
        plug_dir.join("aca-plugin.toml"),
        "id = \"test.sentprobe\"\nname = \"SentProbe\"\nversion = \"0.1.0\"\napi = 1\ndescription = \"probe\"\n\n[[events]]\non = \"message.sent\"\ncommand = [\"sh\", \"hook.sh\"]\n",
    )
    .unwrap();
    write_exec(
        &plug_dir.join("hook.sh"),
        &format!(
            "#!/bin/sh\nprintf '%s\\t%s\\n' \"$(basename \"$ACA_BIN\")\" \"$ACA_PLUGIN_EVENT_JSON\" >> \"{}\"\n",
            plug_log.display()
        ),
    );
    sb.aca(&["plugin", "link", &plug_dir.to_string_lossy()]);

    let sid_a = sb.new_session("claude", "oth-a");
    let sid_b = sb.new_session("claude", "oth-b");
    let (gen_a, tok_a) = (sb.env_val(&sid_a, "ACA_RUN_GEN"), sb.env_val(&sid_a, "ACA_INSTANCE_TOKEN"));
    let (gen_b, tok_b) = (sb.env_val(&sid_b, "ACA_RUN_GEN"), sb.env_val(&sid_b, "ACA_INSTANCE_TOKEN"));
    wait_pane_contains(&sb, &sid_a, "❯", Duration::from_secs(5));
    wait_pane_contains(&sb, &sid_b, "❯", Duration::from_secs(5));
    assert!(wait_until(Duration::from_secs(5), || sb.cap_dir(&sid_b).join("received").exists()));
    sb.aca(&["plugin", "peer", "bind", &sid_a, &sid_b]);

    let req_body = "other checks req\n";
    let rep_body = "other checks rep\n";
    fs::write(sb.proj.join("oth-req.md"), req_body).unwrap();
    fs::write(sb.proj.join("oth-rep.md"), rep_body).unwrap();
    let req_dig = sha256_hex(req_body.as_bytes());
    let rep_dig = sha256_hex(rep_body.as_bytes());

    // (a) Failed submit (bad digest) writes zero inbox messages.
    let (rc_bad, v_bad) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "oth-req.md", &"0".repeat(64), "--json"]);
    assert_ne!(rc_bad, 0);
    assert_eq!(v_bad["error_code"], "DIGEST_MISMATCH");
    assert!(!sb.home.join("state/inbox").join(format!("{sid_b}.jsonl")).exists());

    // (b) Fill 20 ordinary messages (exhausting the 20-msg/10-min sender brake: 21st ordinary msg has wake=false),
    //     drain them via `inbox take`, then submit a peer ticket and verify the doorbell still wakes immediately.
    let start_b = format!(r#"{{"hook_event_name":"SessionStart","session_id":"conv-{sid_b}","source":"startup"}}"#);
    assert!(run_session_cmd_with_stdin(&sb, &sid_b, &gen_b, &["inbox", "watch"], &start_b).status.success());
    let bell_path = sb.home.join("state/inbox").join(format!("{sid_b}.bell"));

    for i in 1..=20 {
        let out = sb
            .cmd_for(&sb.aca_bin)
            .env("ACA_SESSION_ID", &sid_a)
            .env("ACA_RUN_GEN", &gen_a)
            .args(["msg", &sid_b, &format!("ordinary-{i}")])
            .output()
            .unwrap();
        assert!(out.status.success(), "ordinary msg {i} failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let out_21 = sb
        .cmd_for(&sb.aca_bin)
        .env("ACA_SESSION_ID", &sid_a)
        .env("ACA_RUN_GEN", &gen_a)
        .args(["msg", &sid_b, "ordinary-21-throttled"])
        .output()
        .unwrap();
    assert!(out_21.status.success());
    let b_before: Value = serde_json::from_str(&sb.aca(&["inbox", &sid_b, "--json"])).unwrap();
    assert!(
        b_before.as_array().unwrap().iter().any(|m| m["text"] == "ordinary-21-throttled" && m["wake"] == false),
        "21st ordinary message should be throttled: {b_before}"
    );
    let take_ord = run_session_cmd_with_stdin(&sb, &sid_b, &gen_b, &["inbox", "take"], "{}");
    assert_eq!(take_ord.status.code(), Some(2));
    let bell_before = fs::read(&bell_path).unwrap();

    // Now submit a peer ticket past the 20-message brake: doorbell must still have wake=true and ring `.bell`.
    let (rc_ok, sub_ok) = sb.peer_cli_json(&sid_a, &gen_a, &tok_a, &["submit", "oth-req.md", &req_dig, "--json"]);
    assert_eq!(rc_ok, 0);
    let rid = sub_ok["request_id"].as_str().unwrap().to_string();
    let expected =
        format!("[aca.peer] origin_kind=peer_agent request_id={rid} round=1 state=SUBMITTED action=peer_read");
    assert!(
        wait_until(Duration::from_secs(8), || fs::read(&bell_path).ok().as_deref() != Some(bell_before.as_slice())),
        "peer doorbell was blocked by 20-msg brake; inbox={:?}",
        sb.aca(&["inbox", &sid_b, "--json"])
    );
    let take_bell = run_session_cmd_with_stdin(&sb, &sid_b, &gen_b, &["inbox", "take"], "{}");
    assert_eq!(take_bell.status.code(), Some(2));
    assert_eq!(String::from_utf8_lossy(&take_bell.stderr).trim(), expected);

    // Failed reply without ack writes zero inbox messages to A.
    let (rc_noack, v_noack) = sb.peer_cli_json(&sid_b, &gen_b, &tok_b, &["reply", &rid, "oth-rep.md", &rep_dig, "--json"]);
    assert_ne!(rc_noack, 0);
    assert_eq!(v_noack["error_code"], "ACK_REQUIRED");
    assert!(!sb.home.join("state/inbox").join(format!("{sid_a}.jsonl")).exists());

    // (c) Verify the `message.sent` plugin received `ACA_BIN` basename == `aca` for the `kind = "peer"` event.
    assert!(
        wait_until(Duration::from_secs(5), || {
            fs::read_to_string(&plug_log).unwrap_or_default().lines().any(|line| {
                let mut parts = line.splitn(2, '\t');
                let bin = parts.next().unwrap_or("");
                let ev_json = parts.next().unwrap_or("");
                bin == "aca" && ev_json.contains("\"kind\":\"peer\"")
            })
        }),
        "expected message.sent plugin hook with ACA_BIN basename 'aca' and kind='peer', got:\n{}",
        fs::read_to_string(&plug_log).unwrap_or_default()
    );
}
