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
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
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
