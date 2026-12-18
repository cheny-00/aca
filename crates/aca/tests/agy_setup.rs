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
