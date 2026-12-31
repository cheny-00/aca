//! The public setup switch must leave both the user's bytes and the last good index recoverable.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn agy_setup_is_opt_in_idempotent_and_reversible() {
    let home = std::env::temp_dir().join(format!("aca agy {}", aca_core::paths::short_id()));
    let aca = home.join("aca");
    let target = home.join(".gemini/config/skills.json");
    let config = aca.join("config/config.toml");
    let index = aca.join("data/agy-skills.json");
    let record = aca.join("state/setup/agy-skills.json");
    for dir in [target.parent().unwrap(), config.parent().unwrap(), &home.join("my skill")] {
        fs::create_dir_all(dir).unwrap();
    }
    let original = b"{\r\n  \"inherits\": [ {\"path\":\"/keep\"} ], \"precision\":1.00\r\n}\r\n";
    fs::write(&target, original).unwrap();
    fs::write(home.join("my skill/SKILL.md"), "---\nname: demo\ndescription: test\n---\ngo").unwrap();
    fs::write(&config, "[skills.demo]\npath = '~/my skill'\nglobal = true\n").unwrap();
    let setup = |action: &str| {
        Command::new(env!("CARGO_BIN_EXE_aca"))
            .env_clear()
            .env("HOME", &home)
            .env("ACA_HOME", &aca)
            .env("PATH", "/usr/bin:/bin")
            .args(["setup", "--agy-skills", action])
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(!setup("typo"));
    assert_eq!(fs::read(&target).unwrap(), original.as_slice());
    assert!(!index.exists() && !record.exists());
    assert!(setup("on"));
    let enabled = fs::read(&target).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&enabled).unwrap();
    assert_eq!(json["inherits"], serde_json::json!([{"path": "/keep"}, {"path": index}]));
    let saved = fs::read(&record).unwrap();
    let published = fs::read(&index).unwrap();
    assert_eq!(fs::metadata(&index).unwrap().permissions().mode() & 0o777, 0o600);
    let listing: serde_json::Value = serde_json::from_slice(&published).unwrap();
    let dir = std::path::Path::new(listing["entries"][0]["path"].as_str().unwrap());
    assert!(dir.join("demo/SKILL.md").is_file());
    assert!(setup("on"));
    assert_eq!(fs::read(&target).unwrap(), enabled);
    assert_eq!(fs::read(&record).unwrap(), saved);
    fs::write(&config, "[").unwrap();
    assert!(!setup("on"));
    assert_eq!(fs::read(&index).unwrap(), published);
    assert_eq!(fs::read(&target).unwrap(), enabled);
    assert!(setup("off"));
    assert_eq!(fs::read(&target).unwrap(), original.as_slice());
    assert!(!record.exists());
    fs::write(&config, "").unwrap();
    assert!(setup("on"));
    let empty: serde_json::Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    assert_eq!(empty, serde_json::json!({"entries": []}));
    let edited = String::from_utf8(fs::read(&target).unwrap()).unwrap().replace("1.00", "2.00");
    fs::write(&target, edited).unwrap();
    assert!(setup("off"));
    assert_eq!(fs::read_to_string(&target).unwrap(), std::str::from_utf8(original).unwrap().replace("1.00", "2.00"));
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn agy_setup_and_peer_settings_preserve_user_config_and_stay_orthogonal() {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("tmux missing, skipping");
        return;
    }
    let root = std::env::temp_dir().join(format!("aca agy peer {}", aca_core::paths::short_id()));
    let aca = root.join("aca");
    let user_home = root.join("home");
    let proj = root.join("proj");
    let tmux_tmp = root.join("tmux-tmp");
    let cap_dir = root.join("cap");
    let socket = format!("aca-agy-peer-{}", aca_core::paths::short_id());
    for d in [
        aca.join("config"),
        user_home.join(".gemini/config"),
        user_home.join(".gemini/antigravity-cli"),
        proj.clone(),
        tmux_tmp.clone(),
        cap_dir.clone(),
        root.join("my skill"),
    ] {
        fs::create_dir_all(d).unwrap();
    }
    let skills_json = user_home.join(".gemini/config/skills.json");
    let agy_settings = user_home.join(".gemini/antigravity-cli/settings.json");
    let orig_skills = br#"{"inherits":[{"path":"/keep"}]}"#;
    let orig_settings = r#"{"permissions":{"allow":["command(echo)"]}}"#;
    fs::write(&skills_json, orig_skills).unwrap();
    fs::write(&agy_settings, orig_settings).unwrap();
    fs::write(root.join("my skill/SKILL.md"), "---\nname: demo\ndescription: test\n---\ngo").unwrap();

    let fake_agy = root.join("fake-agy.sh");
    fs::write(
        &fake_agy,
        format!(
            "#!/bin/sh\nmkdir -p \"{0}/$ACA_SESSION_ID\"\nprintf '%s\\n' \"$@\" > \"{0}/$ACA_SESSION_ID/argv\"\nexec sleep 600\n",
            cap_dir.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        aca.join("config/config.toml"),
        format!(
            "[skills.demo]\npath = '{}'\nglobal = true\n[tools.agy]\nkind = 'agy'\ncmd = ['/bin/sh', '{}']\n",
            root.join("my skill").display(),
            fake_agy.display()
        ),
    )
    .unwrap();

    let run = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_aca"));
        c.env_clear()
            .env("HOME", &user_home)
            .env("ACA_HOME", &aca)
            .env("ACA_TMUX_SOCKET", &socket)
            .env("TMUX_TMPDIR", &tmux_tmp)
            .env("ACA_LANG", "en")
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .args(args);
        let o = c.output().unwrap();
        assert!(
            o.status.success(),
            "aca {args:?} failed: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let read_argv = |sid: &str| -> Vec<String> {
        let p = cap_dir.join(sid).join("argv");
        for _ in 0..80 {
            if p.is_file() {
                return fs::read_to_string(&p).unwrap().lines().map(String::from).collect();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("missing captured argv for {sid}");
    };
    let flag_val = |argv: &[String], flag: &str| -> Option<String> {
        argv.windows(2).find_map(|w| (w[0] == flag).then(|| w[1].clone()))
    };

    // Enable global agy skills bridge first.
    run(&["setup", "--agy-skills", "on"]);
    let skills_after_on = fs::read(&skills_json).unwrap();
    let index_path = aca.join("data/agy-skills.json");
    assert!(index_path.is_file());

    // Without aca.peer: soft_hook_cmd + live allow merge + notices read_file, no --add-dir, no peer rules.
    let sid_off = run(&["new", "agy", &proj.to_string_lossy(), "-t", "agy-off"]);
    let argv_off = read_argv(&sid_off);
    assert!(!argv_off.iter().any(|a| a == "--add-dir"));
    let set_off: serde_json::Value = serde_json::from_str(&flag_val(&argv_off, "--settings").unwrap()).unwrap();
    let title_cmd = set_off["title"]["command"].as_str().unwrap();
    assert!(title_cmd.contains("|| exit 0; exec ") && title_cmd.contains("hook-title agy"));
    let allow_off = set_off["permissions"]["allow"].as_array().unwrap();
    assert!(allow_off.iter().any(|v| v == "command(echo)"));
    assert!(allow_off.iter().any(|v| v.as_str().is_some_and(|x| x.contains(&format!("notices/{sid_off}")))));
    assert!(!allow_off.iter().any(|v| v.as_str().is_some_and(|x| x.contains("aca-peer_aca_peer"))));
    assert_eq!(fs::read_to_string(&agy_settings).unwrap(), orig_settings);

    // Install aca.peer: adds --add-dir cache/peer-agy, 4 mcp rules, cap read_file, deny command(aca).
    run(&["plugin", "install", "aca.peer"]);
    let sid_on = run(&["new", "agy", &proj.to_string_lossy(), "-t", "agy-on"]);
    let argv_on = read_argv(&sid_on);
    let peer_cache = aca.join("cache/peer-agy");
    assert_eq!(flag_val(&argv_on, "--add-dir").as_deref(), Some(peer_cache.to_str().unwrap()));
    assert!(peer_cache.join(".agents/plugins/aca-peer/plugin.json").is_file());
    assert!(peer_cache.join(".agents/plugins/aca-peer/mcp_config.json").is_file());
    let set_on: serde_json::Value = serde_json::from_str(&flag_val(&argv_on, "--settings").unwrap()).unwrap();
    let allow_on = set_on["permissions"]["allow"].as_array().unwrap();
    for tool in ["peer_submit", "peer_read", "peer_ack", "peer_reply"] {
        assert!(allow_on.iter().any(|v| v.as_str() == Some(&format!("mcp(aca-peer_aca_peer/{tool})"))));
    }
    assert!(allow_on.iter().any(|v| v.as_str().is_some_and(|x| x.contains(&format!("{sid_on}.cap")))));
    assert!(set_on["permissions"]["deny"].as_array().unwrap().iter().any(|v| v == "command(aca)"));
    assert_eq!(fs::read_to_string(&agy_settings).unwrap(), orig_settings);

    // Toggling agy-skills off/on leaves cache/peer-agy untouched; removing aca.peer leaves skills bridge untouched.
    run(&["setup", "--agy-skills", "off"]);
    assert_eq!(fs::read(&skills_json).unwrap(), orig_skills);
    assert!(peer_cache.is_dir());
    run(&["setup", "--agy-skills", "on"]);
    assert_eq!(fs::read(&skills_json).unwrap(), skills_after_on);
    run(&["plugin", "remove", "aca.peer"]);
    assert!(!peer_cache.exists());
    assert!(index_path.is_file());
    assert_eq!(fs::read(&skills_json).unwrap(), skills_after_on);

    let _ = Command::new("tmux")
        .env_clear()
        .env("TMUX_TMPDIR", &tmux_tmp)
        .args(["-u", "-L", &socket, "kill-server"])
        .output();
    let _ = fs::remove_dir_all(&root);
}
