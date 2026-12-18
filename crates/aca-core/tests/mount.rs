//! Process isolation keeps the read-only fixture separate from all other ACA homes.

use std::fs;

use aca_core::mount::{self, Catalog, ResolveCtx, Route};
use aca_core::{paths, plugin};
use serde_json::json;

#[test]
fn read_only_catalog_and_mcp_resolution_leave_registry_skills_and_caches_untouched() {
    let home = std::env::temp_dir().join(format!("aca-mount-ro-{}", paths::short_id()));
    fs::create_dir(&home).unwrap();
    paths::keep_in(home.clone());
    let cfg = paths::config_dir();
    let registry = cfg.join("plugins.json");
    assert!(plugin::read_registry_ro().unwrap().is_empty());
    assert!(!cfg.exists());
    fs::create_dir_all(&registry).unwrap();
    assert!(plugin::read_registry_ro().is_err());
    fs::remove_dir(&registry).unwrap();
    fs::write(&registry, "[").unwrap();
    assert!(Catalog::load().is_err());

    // Both an outdated entry and a new user manifest would trigger writes through registry().
    let source = home.join("source");
    fs::create_dir(&source).unwrap();
    fs::create_dir(cfg.join("user")).unwrap();
    fs::write(source.join("aca-plugin.toml"), "id='x'\nname='X'\nversion='1'\n").unwrap();
    fs::write(cfg.join("user/aca-plugin.toml"), "name='User'\n").unwrap();
    fs::create_dir(cfg.join("plugins.toml")).unwrap();
    fs::write(&registry, "[]").unwrap();
    assert!(Catalog::load().is_err());
    fs::remove_dir(cfg.join("plugins.toml")).unwrap();
    let original = json!([
        {"id":"x","path":source,"enabled":true,"agents":{"codex":source},"mcp":{},
         "skill_exports":{"for":["agy"],"items":{"agy":["demo"]}}},
        {"id":"project","enabled":true,"mcp":{"scope":"project"}},
        {"id":"lazy","enabled":true,"mcp_ext":{"lazy":true},"mcp":{"via":"direct"}},
        {"id":"aca.gateway","enabled":false},
        {"id":"cached","enabled":true,"mcp_ext":{"lazy":true},"mcp":{"via":"auto"}}
    ]);
    fs::write(&registry, original.to_string()).unwrap();
    fs::write(cfg.join("plugins.toml"), "[plugins.'aca.gateway']\nenabled=true\nsettings={servers=['web','missing']}\n").unwrap();
    fs::write(cfg.join("config.toml"), "[mcps.web]\ncommand='echo'\n").unwrap();
    let ctx = ResolveCtx { kind: "codex", tool: "codex", ..Default::default() };
    let snapshot = Catalog::load().unwrap();
    assert!(!snapshot.gateway_enabled);
    assert_eq!(fs::read_to_string(&registry).unwrap(), original.to_string());
    let mut enabled = original.clone();
    enabled[3]["enabled"] = json!(true);
    fs::write(&registry, enabled.to_string()).unwrap();
    let current = Catalog::load().unwrap();
    assert!(current.gateway_enabled);
    let direct = mount::resolve_mcps(&snapshot, &ctx);
    assert_eq!(direct.len(), 1);
    assert_eq!((direct[0].id.as_str(), direct[0].route), ("x", Route::Direct));
    assert_eq!(mount::resolve(&snapshot, &ctx).mcps, direct);
    let mcps = mount::resolve_mcps(&current, &ctx);
    assert_eq!(mcps.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["x", "project", "cached", "web"]);
    assert!(mcps.iter().all(|m| m.route == Route::Gateway));
    let only_web = ResolveCtx { kind: "pi", tool: "pi", ..ctx };
    let mut legacy = current;
    legacy.entries.retain(|e| e.id == "aca.gateway");
    assert!(mount::resolve(&legacy, &only_web).needs_relay());
    assert_eq!(fs::read_to_string(&registry).unwrap(), enabled.to_string());
    assert_eq!(fs::read_dir(&source).unwrap().count(), 1);
    assert!(!paths::data_dir().exists() && !paths::state_dir().exists());
    assert!(!home.join(".gemini").exists());
    fs::remove_dir_all(home).unwrap();
}
