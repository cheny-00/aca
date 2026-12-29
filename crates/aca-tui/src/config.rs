//! The interface's own sections of ~/.config/aca/config.toml, all optional, e.g.
//!
//! ```toml
//! [new_group]
//! default_path = "~/workspace"
//!
//! [scratch]
//! dir = "~/scratch"            # where sessions that belong to no project start (unset: there is no such place)
//!
//! [ime]
//! auto = false                 # don't auto-switch to English on desktop (on by default)
//!
//! [ui]
//! menu = ["work", "team"]      # order of the n menu (see tools.rs)
//! hide = ["official"]
//! ```
//!
//! Accounts (`[accounts.*]`) and tools (`[tools.*]`) are in this file too; those two sections are read by aca-core's config.rs.
//! Read fresh on each use, so edits need no restart. The `^S` settings page edits this same file (`set`, touching only that line).

use std::path::{Path, PathBuf};

use toml::Value;

use aca_core::config::edit;
use aca_core::t;

pub use aca_core::config::new_group_dir;
#[cfg(test)]
use aca_core::config::new_group_dir_in;

/// ~/.config/aca/config.toml (`ACA_HOME` moves it, for tests)
pub fn path() -> PathBuf {
    aca_core::paths::config_dir().join("config.toml")
}

fn read() -> String {
    edit::read_strict(&path()).unwrap_or_default()
}

/// Where sessions that belong to no project start (`[scratch] dir`), as an absolute path; empty = not set: there's no such
/// place, and new sessions start where they always did
pub use aca_core::config::scratch_dir;
#[cfg(test)]
use aca_core::config::scratch_dir_in;

/// On the desktop aca switches the input method itself (`[ime] auto`, unset = switch; the ACA_IME env var overrides it, see
/// ime.rs)
pub fn ime_auto() -> bool {
    ime_auto_in(&read())
}

fn ime_auto_in(text: &str) -> bool {
    let t = text.parse::<toml::Table>().ok();
    t.as_ref().and_then(|t| t.get("ime")?.get("auto")?.as_bool()).unwrap_or(true)
}

/// The line (counted from 1) of the `[section]` heading in this text (a comment after it is fine); None = it isn't there.
/// Delegates to the lexical scanner in `aca_core::config::edit` so multiline strings and quoted headers are handled safely.
pub fn section_line(text: &str, section: &str) -> Option<usize> {
    let path = edit::parse_section_path(section)?;
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    edit::section_line(text, &refs)
}

fn table_has_path(t: &toml::Table, path: &[String]) -> bool {
    let Some((first, rest)) = path.split_first() else { return false };
    let mut cur = match t.get(first.as_str()) {
        Some(v) => v,
        None => return false,
    };
    for part in rest {
        match cur.as_table().and_then(|tbl| tbl.get(part.as_str())) {
            Some(v) => cur = v,
            None => return false,
        }
    }
    true
}

/// Where to open the config at `[section]`: (the new text to write first, if it has to change; the line). At its heading
/// when there is one; written another way (`ui.lang = …`, `ui = { … }`, `[ui.x]`), at that line via the lexical scanner
/// (never landing inside multiline strings or comments), unchanged; missing, the heading is added at the end (after a blank
/// line). A file that doesn't read as TOML (or wouldn't after adding) is left alone and opened at the top
pub fn open_at(text: &str, section: &str) -> (Option<String>, usize) {
    if let Some(n) = section_line(text, section) {
        return (None, n);
    }
    let Ok(t) = text.parse::<toml::Table>() else { return (None, 1) };
    let Some(path) = edit::parse_section_path(section) else { return (None, 1) };
    if table_has_path(&t, &path) {
        let refs: Vec<&str> = path.iter().map(String::as_str).collect();
        let n = edit::open_at_line(text, &refs).unwrap_or(1);
        return (None, n);
    }
    let gap = match () {
        _ if text.is_empty() || text.ends_with("\n\n") => "",
        _ if text.ends_with('\n') => "\n",
        _ => "\n\n",
    };
    let all = format!("{text}{gap}[{section}]\n");
    if all.parse::<toml::Table>().is_err() {
        return (None, 1);
    }
    let n = all.lines().count();
    (Some(all), n)
}

/// Prepares `config.toml` before handing it to `$EDITOR`: creates it atomically (`0600`) with `template` only if missing,
/// preserves valid symlinks by writing atomically to their resolved targets, refuses dangling symlinks / directories /
/// non-`NotFound` read errors instead of overwriting, and appends any missing section heading atomically.
pub(crate) fn prepare_external_config(p: &Path, template: &str, section: Option<&str>) -> Result<Option<usize>, String> {
    if edit::resolve_existing_file(p).map_err(|e| e.to_string())?.is_none() {
        edit::write_config(p, template).map_err(|e| e.to_string())?;
    }
    match section {
        None => Ok(None),
        Some(s) => {
            let text = edit::read_strict(p).map_err(|e| e.to_string())?;
            let (new, line) = open_at(&text, s);
            if let Some(all) = new {
                edit::write_config(p, &all).map_err(|e| e.to_string())?;
            }
            Ok(Some(line))
        }
    }
}

/// The list of strings at `[section] key` (`[ui] menu = ["a", "b"]`); unset / not of this shape = empty
pub fn list(section: &str, key: &str) -> Vec<String> {
    list_in(&read(), section, key)
}

pub(crate) fn list_in(text: &str, section: &str, key: &str) -> Vec<String> {
    let t = text.parse::<toml::Table>().ok();
    let v = t.as_ref().and_then(|t| t.get(section)?.get(key)?.as_array());
    v.into_iter().flatten().filter_map(|x| x.as_str()).map(String::from).collect()
}

/// Items managed here that are written wrong (treated as unset), for the settings page to list. A file that doesn't parse at
/// all (or `[theme]`) is reported by theme / `sync_failed`, not repeated here
pub fn problems() -> Vec<String> {
    problems_in(&read())
}

fn problems_in(text: &str) -> Vec<String> {
    aca_core::config::validate_sections(text)
}

/// Set one item at a structured `section` path in `file`, failing closed on non-`NotFound` read errors or unsupported syntax.
pub fn set_path_in(file: &Path, section: &[&str], key: &str, value: Value) -> Result<(), String> {
    edit::edit_file(file, |text| edit::set_value(text, section, key, &value)).map(|_| ()).map_err(|e| e.to_string())
}

/// Remove one item at a structured `section` path in `file` so it falls back to its default.
pub fn unset_path_in(file: &Path, section: &[&str], key: &str) -> Result<(), String> {
    edit::edit_file(file, |text| edit::unset_value(text, section, key)).map(|_| ()).map_err(|e| e.to_string())
}

/// Set one item at a structured `section` path in `config.toml`.
pub fn set_path(section: &[&str], key: &str, value: Value) -> Result<(), String> {
    set_path_in(&path(), section, key, value)
}

/// Remove one item at a structured `section` path in `config.toml`.
pub fn unset_path(section: &[&str], key: &str) -> Result<(), String> {
    unset_path_in(&path(), section, key)
}

/// Set one item: `[section] key = value`, leaving other content and comments as they are (see `with_value`). Err is one
/// sentence for the bottom bar (what wasn't saved mostly wasn't applied either: language, input method and launch args only
/// switch once saved, so no "using it for now")
pub fn set(section: &str, key: &str, value: Value) -> Result<(), String> {
    let segs = edit::parse_section_path(section)
        .ok_or_else(|| t!("config.toml 格式有误,未保存", "config.toml is malformed; not saved").to_string())?;
    let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    set_path(&refs, key, value)
}

/// Remove one item: `[section] key`, restoring its default while leaving other content and comments intact.
pub fn unset(section: &str, key: &str) -> Result<(), String> {
    let segs = edit::parse_section_path(section)
        .ok_or_else(|| t!("config.toml 格式有误,未保存", "config.toml is malformed; not saved").to_string())?;
    let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    unset_path(&refs, key)
}

/// Atomically remove multiple `(section, key)` items from `file` in a single read-validate-write
/// pass. If any target fails (e.g. unsupported multiline or inline table), the file stays unchanged.
pub fn unset_many_in(file: &Path, targets: &[(&str, &str)]) -> Result<(), String> {
    edit::edit_file(file, |text| {
        let mut cur = text.to_string();
        for &(section, key) in targets {
            let segs = edit::parse_section_path(section).ok_or_else(|| {
                edit::EditError::Malformed(
                    t!("config.toml 格式有误,未保存", "config.toml is malformed; not saved").to_string(),
                )
            })?;
            let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
            cur = edit::unset_value(&cur, &refs, key)?;
        }
        Ok(cur)
    })
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// Atomically remove multiple `(section, key)` items from `config.toml`.
pub fn unset_many(targets: &[(&str, &str)]) -> Result<(), String> {
    unset_many_in(&path(), targets)
}

/// Set key under `[section]` to value: replace the line if there is one (indent and trailing `#` comment kept); if the
/// section is there but the line isn't, add it under the header; if neither, append a section at the end.
/// section may be nested (`conductor.discord` or `tools."a.b"`).
/// If the original doesn't parse, or reading back after the change doesn't match (an unusual style, e.g. dotted
/// `section.key = …`), return None and leave it alone
pub fn with_value(text: &str, section: &str, key: &str, value: &Value) -> Option<String> {
    let segs = edit::parse_section_path(section)?;
    let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    edit::set_value(text, &refs, key, value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_group_dir_defaults_to_workspace_or_home_without_one() {
        assert_eq!(new_group_dir_in("", true), "~/workspace");
        assert_eq!(new_group_dir_in("", false), "~");
        assert_eq!(new_group_dir_in("[new_group]\ndefault_path = \" ~/code \"\n", false), "~/code");
        assert_eq!(new_group_dir_in("[new_group]\ndefault_path = \"\"", true), "~/workspace");
        assert_eq!(new_group_dir_in("[new_group\nbroken", true), "~/workspace");
        assert_eq!(new_group_dir_in("default_path = \"/top-level/ignored\"", false), "~");
    }

    #[test]
    fn there_is_no_scratch_directory_unless_one_is_set() {
        assert_eq!(scratch_dir_in(""), "");
        assert_eq!(scratch_dir_in("[scratch]\ndir = \"\"\n"), "");
        assert_eq!(scratch_dir_in("[scratch\nbroken"), "");
        // An absolute path, whatever way it's written
        assert_eq!(scratch_dir_in("[scratch]\ndir = \" /srv/asks/ \"\n"), "/srv/asks");
        assert!(scratch_dir_in("[scratch]\ndir = \"~/asks\"\n").ends_with("/asks"));
        // Written wrong: none, and listed on the settings page
        assert_eq!(scratch_dir_in("[scratch]\ndir = 1\n"), "");
        assert_eq!(problems_in("[scratch]\ndir = 1\n"), ["config.toml [scratch] dir:应写成 \"目录\""]);
    }

    #[test]
    fn ime_is_on_unless_turned_off() {
        assert!(ime_auto_in(""));
        assert!(!ime_auto_in("[ime]\nauto = false\n"));
        assert!(ime_auto_in("[ime]\nauto = \"no\"\n"));
        assert!(ime_auto_in("[ime\nbroken"));
        assert_eq!(problems_in("[ime]\nauto = \"no\"\n[new_group]\ndefault_path = 1\n").len(), 2);
        assert!(problems_in("[ime]\nauto = false\n[new_group]\ndefault_path = \"~/x\"\n").is_empty());
        // [login] written wrong: that section counts as unset, the settings page says so
        let bad = problems_in("[login]\nremote = \"maybe\"\n");
        assert!(bad.len() == 1 && bad[0].starts_with("config.toml [login] 已忽略:") && bad[0].contains("maybe"), "{bad:?}");
        assert!(problems_in("[login]\nremote = \"yes\"\nbrowsers = [\"Firefox\"]\n").is_empty());
        // [idle] written wrong: nothing auto-stops, the settings page says so
        let bad = problems_in("[idle]\nstop_after = \"三小时\"\n");
        assert!(bad.len() == 1 && bad[0].starts_with("config.toml [idle] 已忽略,不会自动停止:") && bad[0].contains("三小时"), "{bad:?}");
        assert!(problems_in("[idle]\nstop_after = \"3h\"\n").is_empty());
    }

    #[test]
    fn a_list_setting_is_read_as_strings() {
        let cfg = "[ui]\nmenu = [\"sub\", \"firm\", 3]\nhide = \"x\"\n";
        assert_eq!(list_in(cfg, "ui", "menu"), ["sub", "firm"]);
        assert!(list_in(cfg, "ui", "hide").is_empty());
        assert!(list_in("", "ui", "menu").is_empty());
    }

    #[test]
    fn a_section_heading_is_found_by_its_line() {
        let cfg = "# [ui] in a comment\n[tools.x]\nui = 1\n  [ui]  # the menu\nmenu = []\n";
        assert_eq!(section_line(cfg, "ui"), Some(4));
        assert_eq!(section_line(cfg, "tools.x"), Some(2));
        assert_eq!(section_line(cfg, "idle"), None);
    }

    #[test]
    fn opening_at_a_section_adds_its_heading_only_when_that_keeps_the_file_whole() {
        // There: its line, nothing written
        assert_eq!(open_at("[tools.x]\nkind = \"claude\"\n\n[ui]\nmenu = []\n", "ui"), (None, 4));
        // Missing: added at the end after one blank line, whatever the file ended with
        assert_eq!(open_at("[a]\nx = 1\n", "ui"), (Some("[a]\nx = 1\n\n[ui]\n".into()), 4));
        assert_eq!(open_at("[a]\nx = 1", "ui"), (Some("[a]\nx = 1\n\n[ui]\n".into()), 4));
        assert_eq!(open_at("[a]\nx = 1\n\n", "ui"), (Some("[a]\nx = 1\n\n[ui]\n".into()), 4));
        assert_eq!(open_at("", "ui"), (Some("[ui]\n".into()), 1));
        // Written another way: a second [ui] would break the file, so its own line, unchanged
        assert_eq!(open_at("ui.lang = \"zh\"\n[a]\nx = 1\n", "ui"), (None, 1));
        assert_eq!(open_at("[a]\nx = 1\n[ui.extra]\ny = 2\n", "ui"), (None, 3));
        assert_eq!(open_at("x = 1\nui = { lang = \"zh\" }\n", "ui"), (None, 2));
        // Not TOML: left alone, at the top
        assert_eq!(open_at("[a\nx = \n", "ui"), (None, 1));
    }

    #[test]
    fn setting_one_value_leaves_the_rest_alone() {
        let v = Value::Boolean(false);
        assert_eq!(with_value("", "ime", "auto", &v).unwrap(), "[ime]\nauto = false\n");
        let cfg = "# 我的设置\n[new_group]\ndefault_path = \"~/code\"  # 注释\n\n[accounts.claude]\nwork = \"~/.claude-work\"\n";
        assert_eq!(with_value(cfg, "ime", "auto", &v).unwrap(), format!("{cfg}\n[ime]\nauto = false\n"));
        let out = with_value(cfg, "new_group", "default_path", &Value::String("~/work".into())).unwrap();
        assert_eq!(out, cfg.replace("\"~/code\"", "\"~/work\""));
        // Section present, key missing: added under the header
        let out = with_value("[ime] # 输入法\n\n[x]\nauto = 1\n", "ime", "auto", &v).unwrap();
        assert_eq!(out, "[ime] # 输入法\nauto = false\n\n[x]\nauto = 1\n");
        // Nested sections, written indented: indent kept, same-named keys in other sections untouched
        let deck = "[conductor]\n  heartbeat_interval = 0\n  [conductor.discord]\n    listen_mode = \"all\"\n    user_id = 1\n[other]\nlisten_mode = \"x\"\n";
        let out = with_value(deck, "conductor.discord", "listen_mode", &Value::String("mentions".into())).unwrap();
        assert_eq!(out, deck.replace("    listen_mode = \"all\"", "    listen_mode = \"mentions\""));
        let out = with_value(deck, "conductor", "heartbeat_interval", &Value::Integer(15)).unwrap();
        assert_eq!(out, deck.replace("  heartbeat_interval = 0", "  heartbeat_interval = 15"));
        let out = with_value(deck, "conductor.discord", "ignore_replies_to_others", &v).unwrap();
        assert_eq!(out, deck.replace("  [conductor.discord]\n", "  [conductor.discord]\n    ignore_replies_to_others = false\n"));
        // Dotted style can't be edited (reading back gives a duplicate definition), left alone
        assert!(with_value("ime.auto = true\n", "ime", "auto", &v).is_none());
        assert!(with_value("[ime\nbroken", "ime", "auto", &v).is_none());
    }

    #[test]
    fn config_safe_io_rejects_non_not_found_read_errors_without_overwriting() {
        let dir = std::env::temp_dir().join(format!("aca-tui-cfg-{}", aca_core::paths::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Directory path: read fails with EISDIR and must not be touched.
        let as_dir = dir.join("config.toml");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert!(set_path_in(&as_dir, &["ui"], "lang", Value::String("en".into())).is_err());
        assert!(unset_path_in(&as_dir, &["ui"], "lang").is_err());
        assert!(as_dir.is_dir());
        // Invalid UTF-8 bytes: read fails with InvalidData and original bytes remain untouched.
        let bad_bytes = dir.join("bad.toml");
        let raw = [0xffu8, 0xfe, 0x00, 0x61];
        std::fs::write(&bad_bytes, raw).unwrap();
        assert!(set_path_in(&bad_bytes, &["ui"], "lang", Value::String("en".into())).is_err());
        assert!(unset_path_in(&bad_bytes, &["ui"], "lang").is_err());
        assert_eq!(std::fs::read(&bad_bytes).unwrap(), raw);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_safe_io_set_and_unset_preserve_comments_permissions_and_guide_unsupported() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aca-tui-cfg-{}", aca_core::paths::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        set_path_in(&file, &["idle"], "stop_after", Value::String("3h".into())).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::write(&file, "[idle]\nstop_after = \"3h\" # keep\nhistory_after = \"5d\"\n").unwrap();
        set_path_in(&file, &["idle"], "stop_after", Value::String("1h".into())).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[idle]\nstop_after = \"1h\" # keep\nhistory_after = \"5d\"\n");
        unset_path_in(&file, &["idle"], "stop_after").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[idle]\nhistory_after = \"5d\"\n");
        // Multiline syntax fails closed and points user to `e`.
        let ml = "[context]\nextra = \"\"\"\nline1\n\"\"\"\n";
        std::fs::write(&file, ml).unwrap();
        let err = set_path_in(&file, &["context"], "extra", Value::String("x".into())).unwrap_err();
        assert!(err.contains(" e "), "{err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), ml);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_safe_io_open_at_skips_multiline_fake_headers_and_implicit_parent_strings() {
        // Explicit section target must skip fake `[ui]` inside multiline strings.
        let cfg = "[context]\nextra = \"\"\"\n[ui]\n\"\"\"\n[ui]\nlang = \"en\"\n";
        assert_eq!(open_at(cfg, "ui"), (None, 5));
        // Implicit parent fallback (no explicit `[tools]`, only `[tools.codex]`) must skip fake `[tools.fake]`
        // inside `"""..."""` and `'''...'''` and `#` comments.
        let implicit = "[context]\nextra = \"\"\"\n[tools.fake]\ntools.fake = 1\n\"\"\"\nraw = '''\n[tools.\"fake.sub\"]\n'''\n# [tools.comment]\n[tools.codex]\nhook_trust = \"bypass\"\n";
        assert_eq!(open_at(implicit, "tools"), (None, 10));
        // TOML 1.1 escaped quoted headers match actual TOML parser keys.
        assert_eq!(open_at("# hi\n[\"\\x74ools\".\"a.b\"]\n", "tools"), (None, 2));
        assert_eq!(section_line("# hi\n[\"\\x75i\"]\n", "ui"), Some(2));
        assert_eq!(open_at("# hi\n[\"\\x75i\"]\n", "ui"), (None, 2));
    }

    #[test]
    fn config_safe_io_problems_in_covers_extra_sections_without_duplicating_theme() {
        let cfg = "[theme]\nname = 1\n[backend]\nkind = \"unknown\"\n[keys]\nnext = \"M-k\"\nref = \"M-k\"\n[inbox]\nnotify = [\"bogus\"]\n[router]\ntool = \"shell\"\n[tools.ccx]\ncontext_window = 0\n[skills.bad]\npath = \"\"\n";
        let probs = problems_in(cfg);
        assert!(!probs.iter().any(|p| p.contains("[theme]")), "{probs:?}");
        for needle in ["[backend]", "[keys]", "[inbox]", "[router] tool", "context_window", "[skills.bad]"] {
            assert!(probs.iter().any(|p| p.contains(needle)), "missing {needle} in {probs:?}");
        }
        // Combined with `config::problem_in` (as `load_settings` merges `config_bad()` + `sync_failed`),
        // strict type errors in `[keys]` or `[inbox]` appear exactly once.
        for bad in ["[keys]\nnext = 4\n", "[inbox]\nnotify = 1\n"] {
            let mut merged = problems_in(bad);
            merged.extend(aca_core::config::problem_in(bad));
            assert_eq!(merged.len(), 1, "{bad}: {merged:?}");
        }
    }

    #[test]
    fn config_safe_io_external_config_prep_refuses_bad_read_and_creates_private() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("aca-tui-ext-{}", aca_core::paths::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        let line = prepare_external_config(&file, "# tmpl\n", Some("ui")).unwrap();
        assert_eq!(line, Some(3));
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "# tmpl\n\n[ui]\n");
        // Valid symlink stays intact and updates target preserving permissions.
        let target = dir.join("actual.toml");
        std::fs::write(&target, "[ime]\nauto = true\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.join("link.toml");
        symlink(&target, &link).unwrap();
        assert_eq!(prepare_external_config(&link, "# tmpl\n", Some("ui")).unwrap(), Some(4));
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "[ime]\nauto = true\n\n[ui]\n");
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o640);
        // Dangling symlink fails closed for both None and Some(section), keeping link intact.
        let missing = dir.join("missing.toml");
        let dangling = dir.join("dangling.toml");
        symlink(&missing, &dangling).unwrap();
        assert!(prepare_external_config(&dangling, "# tmpl\n", None).is_err());
        assert!(prepare_external_config(&dangling, "# tmpl\n", Some("ui")).is_err());
        assert!(std::fs::symlink_metadata(&dangling).unwrap().file_type().is_symlink());
        assert!(!missing.exists());
        // Unreadable / non-UTF-8 file fails closed and is never overwritten.
        let bad = dir.join("bad.toml");
        let raw = [0xffu8, 0xfe];
        std::fs::write(&bad, raw).unwrap();
        assert!(prepare_external_config(&bad, "# tmpl\n", Some("ui")).is_err());
        assert_eq!(std::fs::read(&bad).unwrap(), raw);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
