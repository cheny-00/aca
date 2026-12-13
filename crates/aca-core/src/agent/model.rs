use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{account, codex, home, resolve, tail_path};
use crate::config::Config;
use crate::runtime;
use crate::store::Store;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    /// Empty when only the effort is specified.
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOption {
    pub slug: String,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
}

pub fn supports_models(agent: &str) -> bool {
    matches!(agent, "claude" | "codex")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Model,
    Effort,
}

fn model_flag<'a>(agent: &str, args: &'a [String]) -> Option<(Field, &'a str, usize)> {
    let (flag, inline) = args.first()?.split_once('=').map_or((args[0].as_str(), None), |(k, v)| (k, Some(v)));
    let field = match (agent, flag) {
        ("claude" | "codex", "--model") | ("codex", "-m") => Field::Model,
        ("claude", "--effort") | ("codex", "-c" | "--config") => Field::Effort,
        _ => return None,
    };
    let (mut value, n) = match inline {
        Some(v) => (v, 1),
        None => (args.get(1)?.as_str(), 2),
    };
    if n == 2 && value.starts_with('-') {
        return None;
    }
    if agent == "codex" && field == Field::Effort {
        let (key, v) = value.split_once('=')?;
        if key.trim() != "model_reasoning_effort" {
            return None;
        }
        let v = v.trim();
        value = ['"', '\''].into_iter().find_map(|q| v.strip_prefix(q)?.strip_suffix(q)).unwrap_or(v);
    }
    (!value.is_empty()).then_some((field, value, n))
}

fn entries<'a>(agent: &'a str, mut args: &'a [String]) -> impl Iterator<Item = (&'a [String], Option<(Field, &'a str)>)> {
    std::iter::from_fn(move || {
        let first = args.first()?;
        let (n, field) = if first == "--" {
            (args.len(), None)
        } else {
            model_flag(agent, args).map_or((1, None), |(field, value, n)| (n, Some((field, value))))
        };
        let (entry, rest) = args.split_at(n);
        args = rest;
        Some((entry, field))
    })
}

fn choice(model: Option<&str>, effort: Option<&str>) -> Option<ModelChoice> {
    let model = model.filter(|s| !s.is_empty());
    let effort = effort.filter(|s| !s.is_empty());
    (model.is_some() || effort.is_some()).then(|| ModelChoice { model: model.unwrap_or_default().into(), effort: effort.map(String::from) })
}

pub fn split_model_args(agent: &str, args: &[String]) -> (Option<ModelChoice>, Vec<String>) {
    let (mut model, mut effort) = (None, None);
    let mut other = Vec::new();
    for (entry, field) in entries(agent, args) {
        match field {
            Some((Field::Model, v)) => model = Some(v),
            Some((Field::Effort, v)) => effort = Some(v),
            None => other.extend_from_slice(entry),
        }
    }
    (choice(model, effort), other)
}

pub fn with_model_args(agent: &str, other: &[String], choice: Option<&ModelChoice>) -> Vec<String> {
    let Some(c) = choice.filter(|_| supports_models(agent)) else { return other.to_vec() };
    let boundary = other.iter().position(|arg| arg == "--").unwrap_or(other.len());
    let mut args = other[..boundary].to_vec();
    if !c.model.is_empty() {
        args.extend([if agent == "codex" { "-m" } else { "--model" }.into(), c.model.clone()]);
    }
    if let Some(effort) = &c.effort {
        if agent == "codex" {
            args.extend(["-c".into(), format!("model_reasoning_effort={effort}")]);
        } else {
            args.extend(["--effort".into(), effort.clone()]);
        }
    }
    args.extend_from_slice(&other[boundary..]);
    args
}

/// Keep the last flag for each field, in place, across the launch argument layers.
pub(super) fn launch_args(agent: &str, base: &[String], session: &[String]) -> Vec<String> {
    let items: Vec<_> = entries(agent, base).chain(entries(agent, session)).collect();
    let last = |field| items.iter().rposition(|(_, f)| f.is_some_and(|(k, _)| k == field));
    let (model, effort) = (last(Field::Model), last(Field::Effort));
    let haiku = agent == "claude" && model.and_then(|i| items[i].1).is_some_and(|(_, name)| claude_short_model(name) == "haiku");
    items
        .into_iter()
        .enumerate()
        .filter(|(i, (_, field))| match field {
            Some((Field::Model, _)) => Some(*i) == model,
            Some((Field::Effort, _)) => Some(*i) == effort && !haiku,
            None => true,
        })
        .flat_map(|(_, (args, _))| args.iter().cloned())
        .collect()
}

pub fn merge_models(base: Option<&ModelChoice>, next: Option<&ModelChoice>) -> Option<ModelChoice> {
    choice(
        next.filter(|c| !c.model.is_empty()).or(base).map(|c| c.model.as_str()),
        next.and_then(|c| c.effort.as_deref()).or_else(|| base.and_then(|c| c.effort.as_deref())),
    )
}

pub fn claude_models() -> Vec<ModelOption> {
    ["fable", "opus", "sonnet", "haiku"]
        .into_iter()
        .map(|slug| ModelOption {
            slug: slug.into(),
            efforts: if slug == "haiku" { vec![] } else { ["low", "medium", "high", "xhigh", "max"].map(String::from).to_vec() },
            default_effort: (slug != "haiku").then(|| "high".into()),
        })
        .collect()
}

pub fn codex_models(homes: &[PathBuf]) -> Vec<ModelOption> {
    let newest = homes
        .iter()
        .map(|d| d.join("models_cache.json"))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .max_by_key(|(time, _)| *time);
    let cache: Value =
        newest.and_then(|(_, p)| std::fs::read(p).ok()).and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    let mut models: Vec<_> = cache["models"].as_array().into_iter().flatten().filter(|v| v["visibility"] == "list").collect();
    models.sort_by_key(|v| v["priority"].as_i64().unwrap_or(i64::MAX));
    models
        .into_iter()
        .filter_map(|v| {
            let slug = v["slug"].as_str()?.to_string();
            let efforts = v["supported_reasoning_levels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e.as_str().or_else(|| e["effort"].as_str()))
                .map(String::from)
                .collect();
            Some(ModelOption { slug, efforts, default_effort: v["default_reasoning_level"].as_str().map(String::from) })
        })
        .collect()
}

pub fn model_options(cfg: &Config, agent: &str) -> Vec<ModelOption> {
    match agent {
        "claude" => claude_models(),
        "codex" => {
            let mut homes = vec![crate::paths::home().join(".codex")];
            if let Some(accounts) = cfg.accounts.get("codex") {
                homes.extend(accounts.keys().filter_map(|name| home(cfg, "codex", name).ok().flatten()));
            }
            codex_models(&homes)
        }
        _ => vec![],
    }
}

pub fn account_default_model(agent: &str, home: &Path, args: &[String]) -> Option<ModelChoice> {
    match agent {
        "codex" => {
            let d = codex::defaults(home, args);
            choice(d.model.as_deref(), d.effort.as_deref())
        }
        "claude" => {
            let settings: Value = serde_json::from_slice(&std::fs::read(home.join("settings.json")).ok()?).ok()?;
            choice(settings["model"].as_str(), settings["effortLevel"].as_str())
        }
        _ => None,
    }
}

pub fn effective_model(
    agent: &str,
    own: Option<&ModelChoice>,
    group: Option<&ModelChoice>,
    account: Option<&ModelChoice>,
) -> Option<ModelChoice> {
    let common = merge_models(own, group);
    let mut effective = merge_models(common.as_ref(), account)?;
    if agent == "claude" && claude_short_model(&effective.model) == "haiku" {
        effective.effort = None;
    }
    Some(effective)
}

pub fn default_model(cfg: &Config, tool: &str, name: &str) -> Option<ModelChoice> {
    let (agent, def) = resolve(cfg, tool).ok()?;
    let kind = agent.name();
    if !supports_models(kind) {
        return None;
    }
    let a = account(cfg, &*agent, name).ok()?;
    let args: Vec<_> = def.args.iter().chain(&a.args).cloned().collect();
    let own = home(cfg, tool, name).ok().flatten().and_then(|h| account_default_model(kind, &h, &args));
    let group = split_model_args(kind, &def.args).0;
    let account = split_model_args(kind, &a.args).0;
    effective_model(kind, own.as_ref(), group.as_ref(), account.as_ref())
}

pub fn claude_short_model(model: &str) -> &str {
    let model = model.strip_prefix("claude-").unwrap_or(model);
    let model = model
        .rsplit_once('-')
        .filter(|(_, suffix)| suffix.len() == 8 && suffix.bytes().all(|c| c.is_ascii_digit()))
        .map_or(model, |(short, _)| short);
    ["opus", "sonnet", "haiku", "fable"].into_iter().find(|family| model.starts_with(family)).unwrap_or(model)
}

fn differs(kind: &str, last: &ModelChoice, default: &ModelChoice) -> bool {
    if kind == "claude" {
        return !default.model.is_empty() && claude_short_model(&last.model) != claude_short_model(&default.model);
    }
    (!default.model.is_empty() && last.model != default.model)
        || last.effort.as_ref().zip(default.effort.as_ref()).is_some_and(|(a, b)| a != b)
}

pub fn session_model(cfg: &Config, id: &str, router: bool, stopped: bool) -> Option<(ModelChoice, bool)> {
    let s = Store::open().ok()?.get(id).ok()?;
    let (agent, _) = resolve(cfg, &s.tool).ok()?;
    let kind = agent.name();
    let mut last = agent.last_model(&runtime::load(id))?;
    let different = !stopped && {
        let default =
            if router && kind == "claude" { choice(Some(cfg.router.model()), None) } else { default_model(cfg, &s.tool, &s.account) };
        default.is_some_and(|d| differs(kind, &last, &d))
    };
    if kind == "claude" {
        last.model = claude_short_model(&last.model).into();
    }
    Some((last, different))
}

pub(super) fn transcript_model(path: &Path, tag: &str, read: impl Fn(&Value) -> Option<ModelChoice>) -> Option<ModelChoice> {
    let parse = |line: &str| {
        if !line.contains(tag) {
            return None;
        }
        let v: Value = serde_json::from_str(line).ok()?;
        (v["type"] == tag).then(|| read(&v)).flatten()
    };
    const WINDOW: u64 = 512 * 1024;
    let text = tail_path(path, WINDOW)?;
    if let Some(model) = text.lines().rev().find_map(parse) {
        return Some(model);
    }
    let f = std::fs::File::open(path).ok()?;
    if f.metadata().ok()?.len() <= WINDOW {
        return None;
    }
    std::io::BufReader::new(f).lines().map_while(Result::ok).filter_map(|line| parse(&line)).last()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{How, builtin};
    use crate::config::Tool;
    use crate::runtime::Run;
    use crate::store::Session;
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    fn picked(model: &str, effort: Option<&str>) -> Option<ModelChoice> {
        choice(Some(model), effort)
    }

    fn temp() -> PathBuf {
        let root = std::env::temp_dir().join(format!("aca-model-{}", crate::paths::uuid4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn extracts_both_spellings_and_retains_unrelated_or_incomplete_flags() {
        let args = strings(&["--model", "opus", "--effort=medium", "--effort", "max", "--model=sonnet", "--strict", "--model"]);
        let (model, rest) = split_model_args("claude", &args);
        assert_eq!(model, picked("sonnet", Some("max")));
        assert_eq!(rest, ["--strict", "--model"]);
        assert_eq!(with_model_args("claude", &["--strict".into()], model.as_ref()), ["--strict", "--model", "sonnet", "--effort", "max"]);
        let args = strings(&[
            "-m",
            "first",
            "--model",
            "second",
            "--model=third",
            "-c",
            "unrelated=true",
            "-c",
            "model_reasoning_effort=low",
            "--config",
            "model_reasoning_effort='high'",
            "--config=model_reasoning_effort=\"xhigh\"",
        ]);
        let (model, rest) = split_model_args("codex", &args);
        assert_eq!(model, picked("third", Some("xhigh")));
        assert_eq!(rest, ["-c", "unrelated=true"]);
        assert_eq!(
            with_model_args("codex", &rest, model.as_ref()),
            ["-c", "unrelated=true", "-m", "third", "-c", "model_reasoning_effort=xhigh"]
        );
        let args = strings(&["-c", "model_reasoning_effort='high'", "--", "-m", "literal"]);
        let (only, rest) = split_model_args("codex", &args);
        assert_eq!(only, picked("", Some("high")));
        assert_eq!(rest, ["--", "-m", "literal"]);
        assert_eq!(with_model_args("codex", &rest, only.as_ref()), ["-c", "model_reasoning_effort=high", "--", "-m", "literal"]);
        assert_eq!(split_model_args("agy", &args), (None, args));
    }

    #[test]
    fn startup_keeps_unreplaced_fields_and_unrelated_argument_order() {
        for (agent, model, effort, high) in
            [("claude", "--model", "--effort", "high"), ("codex", "-m", "-c", "model_reasoning_effort=high")]
        {
            let tool = Tool { bare: true, args: strings(&["--first", model, "old", "--second", effort, high]), ..Default::default() };
            let run = |args: &[&str]| {
                let s = Session { args: strings(args), ..Default::default() };
                builtin(agent).unwrap().argv(&tool, &s, &How::Fresh, "/aca").unwrap()
            };
            assert_eq!(run(&[model, "new"]), [agent, "--first", "--second", effort, high, model, "new"]);
            assert_eq!(run(&[effort, high]), [agent, "--first", model, "old", "--second", effort, high]);
            assert_eq!(run(&["--third"]), [agent, "--first", model, "old", "--second", effort, high, "--third"]);
            assert_eq!(run(&[model, "new", effort, high]), [agent, "--first", "--second", model, "new", effort, high]);
            if agent == "claude" {
                assert_eq!(run(&[model, "haiku"]), [agent, "--first", "--second", model, "haiku"]);
            }
        }
    }

    #[test]
    fn catalog_uses_the_newest_file_and_sorts_visible_models_stably() {
        let root = temp();
        let older = root.join("older");
        fs::create_dir(&older).unwrap();
        let old_cache = older.join("models_cache.json");
        fs::write(&old_cache, r#"{"models":[{"slug":"stale","visibility":"list"}]}"#).unwrap();
        fs::File::open(old_cache).unwrap().set_modified(SystemTime::now() - Duration::from_secs(300)).unwrap();
        fs::write(root.join("models_cache.json"), r#"{"models":[
          {"slug":"last","visibility":"list","priority":9},
          {"slug":"first","visibility":"list","priority":1,"default_reasoning_level":"high","supported_reasoning_levels":[{"effort":"low"},"high"]},
          {"slug":"second","visibility":"list","priority":1},
          {"slug":"hidden","visibility":"hide","priority":0}
        ]}"#).unwrap();
        let models = codex_models(&[root.clone(), older]);
        assert_eq!(models.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(), ["first", "second", "last"]);
        assert_eq!(models[0].efforts, ["low", "high"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("high"));
        assert!(codex_models(&[root.join("missing")]).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_account_settings_and_combines_partial_overrides() {
        let root = temp();
        fs::write(root.join("config.toml"), "model='top'\nmodel_reasoning_effort='medium'\nprofile='work'\n[profiles.work]\nmodel='work'\n[profiles.alt]\nmodel_reasoning_effort='high'").unwrap();
        let read = |args: &[&str]| account_default_model("codex", &root, &strings(args));
        assert_eq!(read(&[]), picked("work", Some("medium")));
        assert_eq!(read(&["-p", "alt"]), picked("top", Some("high")));
        assert_eq!(read(&["--profile", "missing"]), picked("top", Some("medium")));
        fs::write(root.join("settings.json"), r#"{"model":"opus","effortLevel":"max"}"#).unwrap();
        let own = account_default_model("claude", &root, &[]);
        assert_eq!(own, picked("opus", Some("max")));
        let (group, custom) = (picked("sonnet", None), picked("", Some("low")));
        assert_eq!(effective_model("claude", own.as_ref(), group.as_ref(), custom.as_ref()), picked("sonnet", Some("low")));
        assert_eq!(effective_model("claude", own.as_ref(), picked("haiku", None).as_ref(), None), picked("haiku", None));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn transcript_reads_latest_turn_with_codex_effort_and_skips_claude_sidechains() {
        let root = temp();
        let path = root.join("turns.jsonl");
        let r = Run { transcript: path.to_string_lossy().into_owned(), ..Default::default() };
        let cx = builtin("codex").unwrap();
        let cc = builtin("claude").unwrap();
        assert_eq!(cx.last_model(&r), None);
        let direct = r#"{"type":"turn_context","payload":{"model":"sol","effort":"xhigh","collaboration_mode":{"settings":{"reasoning_effort":"low"}}}}"#;
        let fallback = r#"{"type":"turn_context","payload":{"model":"astra","effort":"","collaboration_mode":{"settings":{"reasoning_effort":"medium"}}}}"#;
        fs::write(&path, format!("{direct}\n{}\n", "x".repeat(600_000))).unwrap();
        assert_eq!(cx.last_model(&r), picked("sol", Some("xhigh")));
        fs::write(&path, format!("{direct}\n{fallback}\n")).unwrap();
        assert_eq!(cx.last_model(&r), picked("astra", Some("medium")));
        fs::write(
            &path,
            r#"{"type":"assistant","message":{"model":"claude-sonnet-4-6"}}
{"type": "assistant","message":{"model":"claude-opus-4-6"}}
{"type":"assistant","isSidechain":true,"message":{"model":"haiku"}}
{"type":"assistant","message":{"model":"<synthetic>"}}
"#,
        )
        .unwrap();
        assert_eq!(cc.last_model(&r), picked("claude-opus-4-6", None));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn claude_compares_families_and_codex_compares_observed_effort() {
        for (raw, short) in [
            ("claude-opus-4-6-20261021", "opus"),
            ("claude-fable-5", "fable"),
            ("sonnet-4-6", "sonnet"),
            ("claude-haiku-4-5", "haiku"),
            ("claude-custom-12345678", "custom"),
            ("claude-custom-1234567", "custom-1234567"),
        ] {
            assert_eq!(claude_short_model(raw), short);
            assert!(!differs("claude", &picked(raw, None).unwrap(), &picked(short, Some("high")).unwrap()));
        }
        assert!(differs("claude", &picked("sonnet", None).unwrap(), &picked("opus", None).unwrap()));
        assert!(!differs("codex", &picked("sol", None).unwrap(), &picked("sol", Some("high")).unwrap()));
        assert!(differs("codex", &picked("sol", Some("low")).unwrap(), &picked("sol", Some("high")).unwrap()));
    }
}
