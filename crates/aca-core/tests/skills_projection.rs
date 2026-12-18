//! Exercise real launch rendering against isolated config, state, and a fake tmux server.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use aca_core::agent::{self, How};
use aca_core::config::{self, Skill};
use aca_core::mount::{self, Catalog, ResolveCtx, agy};
use aca_core::plugin::{self, Entry};
use aca_core::runtime::{self, ArtifactRef, MountReceipt, PendingMount};
use aca_core::store::{Session, Store};
use aca_core::{launch, paths, session};

fn put(file: &Path, text: &str) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

fn argv(kind: &str) -> Vec<String> {
    let s = Session { id: "abcd1234".into(), dir: paths::home().display().to_string(), tool: kind.into(), ..Default::default() };
    let args = launch::launch(&config::load(), &s, &How::Fresh, None).unwrap().argv;
    args[args.iter().position(|s| s == "/bin/true").unwrap()..].to_vec()
}

#[test]
fn skills_projection() {
    if std::env::var_os("ACA_PROJECTION_FIXTURE").is_none() {
        let root = std::env::temp_dir().join(format!("aca projection {}", paths::short_id()));
        let tmux = root.join("tmux");
        put(
            &tmux,
            r#"#!/bin/sh
for arg do
    case "$arg" in
        list-panes) if test -f "$HOME/pane"; then cat "$HOME/pane"; fi; exit 0 ;;
        new-session|respawn-pane) echo %1; exit 0 ;;
        display-message) echo '123:456'; exit 0 ;;
    esac
done
"#,
        );
        fs::set_permissions(&tmux, fs::Permissions::from_mode(0o700)).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "skills_projection", "--test-threads=1"])
            .env_clear()
            .env("ACA_PROJECTION_FIXTURE", "1")
            .env("TMPDIR", std::env::temp_dir())
            .env("HOME", &root)
            .env("ACA_HOME", root.join("aca"))
            .env("ACA_BACKEND", "tmux")
            .env("ACA_TMUX_SOCKET", "projection")
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .status()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(status.success());
        return;
    }
    let home = paths::home();
    assert!(home.join("tmux").is_file() && paths::data_dir() == home.join("aca/data"));
    let src = home.join("my skill");
    put(&src.join("SKILL.md"), "---\nname: demo\ndescription: test\n---\nfirst");
    for file in ["scripts/run", "resources/icon", "references/readme"] {
        put(&src.join(file), file);
    }
    symlink(&src, home.join("my alias")).unwrap();
    let config = paths::config_dir().join("config.toml");
    let text = r#"
[tools.claude]
cmd = ["/bin/true"]
[tools.codex]
cmd = ["/bin/true"]
[tools.pi]
cmd = ["/bin/true"]
[tools.omp]
cmd = ["/bin/true"]
[tools.agy]
cmd = ["/bin/true"]
[skills.demo]
global = true
path = "~/my alias"
"#;
    put(&config, text);
    let store = Store::open().unwrap();
    let mut panes = String::new();
    for kind in ["claude", "codex"] {
        let s = session::create(
            &store,
            &config::load(),
            session::New { tool: kind.into(), dir: home.display().to_string(), by_you: true, ..Default::default() },
        )
        .unwrap();
        panes.push_str(&format!("{}\t1\t$1\tfixture\t%1\t123\t{kind}\t0\t0\t0\t0\t0\t0\t/tmp\t0\t1\tfixture\t\tfixture\n", s.id));
        let receipt = runtime::load_mount_record(&s.id).unwrap().unwrap().committed.unwrap().receipt;
        assert_eq!(receipt.plugins, ["user-demo"]);
        let artifact = &receipt.artifacts[0];
        assert_eq!(artifact.hash.len(), 64);
        let root = paths::data_dir().join(format!("{kind}-plugins/user-demo"));
        let dir = root.join(format!("v-{}", artifact.hash));
        assert_eq!(artifact.path, dir);
        assert!(dir.join(format!(".{kind}-plugin/plugin.json")).is_file());
        for file in ["scripts/run", "resources/icon", "references/readme"] {
            assert_eq!(fs::read_to_string(dir.join("skills/demo").join(file)).unwrap(), file);
        }
        let args = argv(kind);
        if kind == "claude" {
            assert!(args.windows(2).any(|w| w[0] == "--plugin-dir" && Path::new(&w[1]) == dir));
            assert!(!args.iter().any(|a| a == "--add-dir"));
            assert!(mount::owns_path(&dir));
        } else {
            assert!(args.windows(2).any(|w| w == ["-c", "plugins.user-demo@aca.enabled=true"]));
            assert!(root.symlink_metadata().unwrap().is_dir());
            assert_eq!(fs::read_link(root.join("local")).unwrap(), Path::new(dir.file_name().unwrap()));
            for account in [".codex", ".codex-work"] {
                let account = home.join(account);
                mount::codex_link(&account).unwrap();
                assert_eq!(fs::read_link(account.join("plugins/cache/aca")).unwrap(), mount::codex_root());
            }
        }
    }
    put(&home.join("pane"), &panes);
    assert!(mount::stale().is_empty());
    put(&src.join("scripts/run"), "scripts/new");
    assert_eq!(mount::stale().len(), 2);
    put(&src.join("scripts/run"), "scripts/run");
    put(&config, &text.replace("global = true", "global = false"));
    assert_eq!(mount::stale().len(), 2);
    put(&config, text);
    assert!(mount::stale().is_empty());

    let entry = plugin_fixture(&home);
    put(&paths::config_dir().join("plugins.json"), &serde_json::to_string(&[&entry]).unwrap());
    for kind in ["pi", "omp"] {
        let mut args = argv(kind);
        assert!(!args.iter().any(|a| a == "--plugin-dir"));
        let dirs: Vec<_> = if kind == "pi" {
            args.windows(2).filter(|w| w[0] == "--skill").map(|w| PathBuf::from(&w[1])).collect()
        } else {
            args.iter().filter_map(|a| a.strip_prefix("--skill=").map(PathBuf::from)).collect()
        };
        assert_eq!(dirs.len(), 2);
        assert!(dirs.iter().all(|dir| dir.starts_with(paths::data_dir().join("skill-links")) && mount::owns_path(dir)));
        let cmd = fs::read_to_string(dirs[0].join("delegate/SKILL.md")).unwrap();
        assert!(cmd.contains("disable-model-invocation: true") && !cmd.contains("$ARGUMENTS"));
        assert!(dirs[0].join("spec/SKILL.md").is_file() && dirs[1].join("demo/scripts/run").is_file());
        let manual = vec!["--skill".to_string(), src.display().to_string(), format!("--skill={}", home.join("my alias").display())];
        args.extend(manual.clone());
        args.extend(["--skill".into(), dirs[1].display().to_string(), format!("--skill={}", dirs[0].display())]);
        args.extend(["--", "opening words", "--skill", "/never", "--session-id", "spurious"].map(String::from));
        let live = agent::builtin(kind).unwrap().live(1, None, &args, &|path| mount::owns_path(Path::new(path)));
        assert_eq!(live.args.unwrap(), manual);
        assert!(live.conv.is_empty());
    }
    agy_lifecycle(entry, &src, text);
    concurrent_launch_rebuild_and_sweep(&home);
}

fn plugin_fixture(home: &Path) -> Entry {
    let root = home.join("plugin");
    put(
        &root.join(plugin::MANIFEST),
        r#"
id = "aca.delegate"
name = "delegate"
version = "1"
[agent]
dir = "claude"
[agent.skills]
for = ["agy", "pi", "omp"]
[agent.skills.items]
agy = ["delegate", "spec"]
"#,
    );
    for cmd in ["delegate", "spec"] {
        put(&root.join(format!("claude/commands/{cmd}.md")), "---\ndisable-model-invocation: true\n---\n$ARGUMENTS\n");
    }
    let (m, _) = plugin::read_manifest(&root).unwrap();
    Entry {
        enabled: true,
        schema: plugin::SCHEMA,
        id: m.id,
        path: root.display().to_string(),
        skill_exports: m.agent.skills,
        ..Default::default()
    }
}

fn agy_lifecycle(mut entry: Entry, src: &Path, text: &str) {
    let config = paths::config_dir().join("config.toml");
    let registry = paths::config_dir().join("plugins.json");
    let decl = paths::config_dir().join("plugins.toml");
    let bridge = paths::state_dir().join("setup/agy-skills.json");
    let index = paths::data_dir().join("agy-skills.json");
    let target = paths::home().join(".gemini/config/skills.json");
    let empty = aca_harness::mount::agy_skills_json(&[]);
    let read = || fs::read_to_string(&index).unwrap();
    let save = |entries: &[Entry]| put(&registry, &serde_json::to_string(entries).unwrap());
    agy::sync_agy_global_if_bridged().unwrap();
    assert!(!index.exists() && !target.exists());
    let mut catalog = Catalog::load().unwrap();
    let dirs = agy::sync_agy_global(&catalog).unwrap();
    assert_eq!(dirs.len(), 2);
    assert!(dirs.iter().all(|d| d.starts_with(paths::data_dir().join("agy-plugins")) && d.ends_with("skills")));
    assert!(
        dirs.iter().any(|d| fs::read_to_string(d.join("delegate/SKILL.md")).is_ok_and(|s| s.contains("disable-model-invocation: true")))
    );
    assert!(dirs.iter().all(|d| !d.join("spec").exists()));
    assert_eq!(fs::metadata(&index).unwrap().permissions().mode() & 0o777, 0o600);
    let first = read();
    mount::gc_sweep(&[], Duration::ZERO).unwrap();
    assert!(dirs.iter().all(|dir| dir.is_dir()));
    for scope in ["claude", "agy:work", "agy:*"] {
        let agents = vec![scope.to_string()];
        catalog.skills.get_mut("demo").unwrap().agents = agents.clone();
        catalog.wants.entry(entry.id.clone()).or_default().agents = agents;
        assert!(agy::sync_agy_global(&catalog).unwrap().is_empty());
        assert_eq!(read(), empty);
    }
    catalog.skills.get_mut("demo").unwrap().global = false;
    catalog.group_mounts.skills.insert("demo".into());
    catalog.skills.get_mut("demo").unwrap().agents.clear();
    catalog.wants.get_mut(&entry.id).unwrap().agents = vec!["agy".into()];
    catalog.entries[0].role = "router".into();
    assert!(agy::sync_agy_global(&catalog).unwrap().is_empty());
    catalog.entries[0].role.clear();
    assert_eq!(agy::sync_agy_global(&catalog).unwrap().len(), 1);

    put(&bridge, &serde_json::json!({"state":"committed","target_path":target,"aca_index_path":index}).to_string());
    put(&target, "leave this alone");
    agy::sync_agy_global_if_bridged().unwrap();
    assert_eq!(read(), first);
    for (file, invalid) in [(&config, "["), (&config, "[skills.demo]\npath = 42"), (&registry, "{"), (&decl, "[")] {
        let previous = fs::read_to_string(file).ok();
        put(file, invalid);
        assert!(agy::sync_agy_global_if_bridged().is_err());
        assert_eq!(read(), first);
        put(file, previous.as_deref().unwrap_or(""));
    }
    let manifest = Path::new(&entry.path).join(plugin::MANIFEST);
    let original = fs::read_to_string(&manifest).unwrap();
    put(&manifest, "broken");
    assert!(agy::sync_agy_global_if_bridged().is_err());
    assert_eq!(read(), first);
    put(&manifest, &original);
    put(&src.join("scripts/run"), "changed");
    argv("agy");
    assert_ne!(read(), first);
    put(&config, &text.replace("global = true", "global = false"));
    put(&decl, "[plugins.\"aca.delegate\"]\nagents = ['agy:work']");
    agy::on_plugin_changed();
    assert_eq!(read(), empty);
    put(&decl, "");
    agy::on_plugin_changed();
    assert_ne!(read(), empty);
    entry.enabled = false;
    save(std::slice::from_ref(&entry));
    agy::on_plugin_changed();
    assert_eq!(read(), empty);
    entry.enabled = true;
    save(&[entry]);
    agy::on_plugin_changed();
    assert_ne!(read(), empty);
    save(&[]);
    agy::on_plugin_changed();
    assert_eq!(read(), empty);
    fs::remove_file(bridge).unwrap();
    put(&config, text);
    agy::on_plugin_changed();
    assert_eq!(read(), empty);
    assert_eq!(fs::read_to_string(target).unwrap(), "leave this alone");
}

fn concurrent_launch_rebuild_and_sweep(home: &Path) {
    let account = home.join(".codex-work");
    let src = home.join("other");
    put(&src.join("SKILL.md"), "other");
    let mut catalog = Catalog::default();
    catalog.skills.insert("demo".into(), Skill { global: true, path: src.display().to_string(), ..Default::default() });
    let ctx = ResolveCtx { kind: "codex", tool: "codex", ..Default::default() };
    let local = mount::codex_root().join("user-demo/local");
    let rebuild = || {
        let plan = mount::resolve(&catalog, &ctx);
        assert_eq!(mount::materialize(&plan, Some(&account)).codex_plugins, ["user-demo"]);
    };
    rebuild();
    let pending = local.parent().unwrap().join(fs::read_link(&local).unwrap());
    runtime::update_mount_record("pending", |record| {
        let artifacts = vec![ArtifactRef { path: pending.clone(), ..Default::default() }];
        let receipt = MountReceipt { version: 1, artifacts, ..Default::default() };
        record.pending = Some(PendingMount { receipt, ..Default::default() });
        Ok(())
    })
    .unwrap();
    let launch = || {
        assert!(argv("codex").iter().any(|a| a == "plugins.user-demo@aca.enabled=true"));
    };
    launch();
    let live = local.parent().unwrap().join(fs::read_link(&local).unwrap());
    let tmp = local.parent().unwrap().join(".build-abandoned");
    fs::create_dir(&tmp).unwrap();
    mount::gc_sweep(std::slice::from_ref(&live), Duration::from_secs(3600)).unwrap();
    assert!(tmp.is_dir());
    let start = std::sync::Barrier::new(3);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            for _ in 0..12 {
                launch();
            }
        });
        scope.spawn(|| {
            start.wait();
            for n in 0..12 {
                put(&src.join("SKILL.md"), &format!("other-{n}"));
                rebuild();
            }
        });
        start.wait();
        for _ in 0..24 {
            mount::gc_sweep(std::slice::from_ref(&live), Duration::ZERO).unwrap();
            assert!(live.is_dir() && pending.is_dir() && !tmp.exists());
            let body = fs::read_to_string(local.join("skills/demo/SKILL.md")).unwrap();
            assert!(body.starts_with("other") || body.ends_with("first"));
        }
    });
    launch();
    runtime::remove_mount_record("pending").unwrap();
    mount::gc_sweep(&[], Duration::ZERO).unwrap();
    assert!(!pending.exists() && live.is_dir());
    assert!(local.is_symlink() && local.parent().unwrap().symlink_metadata().unwrap().is_dir());
}
