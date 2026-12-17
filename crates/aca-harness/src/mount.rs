//! File contents for mounted plugins and skills. Callers choose the paths and publish the files.

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillDialect {
    Codex,
    Pi,
    Omp,
    Agy,
    /// A target without a reliable manual invocation flag.
    AutoOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManualOnly;

/// Claude slash command to SKILL.md. Codex historically lists every command, regardless of the auto setting.
pub fn command_as_skill(name: &str, text: &str, dialect: SkillDialect, allow_auto: bool) -> Result<String, ManualOnly> {
    let normalized;
    let text = if dialect != SkillDialect::Codex && text.contains("\r\n") {
        normalized = text.replace("\r\n", "\n");
        &normalized
    } else {
        text
    };
    let text = if dialect == SkillDialect::Codex { text } else { text.trim_start_matches('\u{feff}') };
    let (front, body) = text.strip_prefix("---\n").and_then(|r| r.split_once("\n---\n")).unwrap_or(("", text));
    let mut desc = "";
    let mut manual = false;
    for (key, value) in front.lines().filter_map(|l| l.split_once(':')) {
        if key.trim() == "description" {
            desc = value.trim();
        }
        if key.trim().trim_matches(['\'', '"']) == "disable-model-invocation" {
            manual |= !value.split_whitespace().next().is_some_and(|v| v.eq_ignore_ascii_case("false"));
        }
    }
    let desc = if desc.is_empty() { format!("/{name}") } else { desc.to_string() };
    let flag = match (dialect, manual && !allow_auto) {
        (SkillDialect::Codex, _) | (_, false) => "",
        (SkillDialect::AutoOnly, true) => return Err(ManualOnly),
        (SkillDialect::Pi | SkillDialect::Omp | SkillDialect::Agy, true) => "disable-model-invocation: true\n",
    };
    let body = body.replace("$ARGUMENTS", "(what the user asked for when invoking this skill)");
    Ok(format!("---\nname: {name}\ndescription: {desc}\n{flag}---\n{}", body.trim_start_matches('\n')))
}

/// Both .claude-plugin/plugin.json and .codex-plugin/plugin.json accept this minimal manifest.
pub fn plugin_json(name: &str, version: &str, description: &str) -> String {
    serde_json::to_string_pretty(&json!({ "name": name, "version": version, "description": description })).unwrap()
}

/// A stdio .mcp.json. Only names of inherited variables belong in the file.
pub fn mcp_json(name: &str, command: &str, args: &[String], env_vars: &[&str]) -> String {
    let mut server = json!({ "type": "stdio", "command": command, "args": args });
    if !env_vars.is_empty() {
        server["env_vars"] = json!(env_vars);
    }
    serde_json::to_string_pretty(&json!({ "mcpServers": { name: server } })).unwrap()
}

/// agy-skills.json lists directories to scan one level deep. The user's skills.json inherits this file.
pub fn agy_skills_json(dirs: &[&str]) -> String {
    let entries: Vec<Value> = dirs.iter().map(|dir| json!({ "path": dir })).collect();
    serde_json::to_string_pretty(&json!({ "entries": entries })).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use SkillDialect::*;

    #[test]
    fn manual_only_commands_stay_manual_unless_explicitly_enabled() {
        let src = "---\ndescription: Run x\ndisable-model-invocation: true\n---\n\n$ARGUMENTS\n";
        let codex = "---\nname: x\ndescription: Run x\n---\n(what the user asked for when invoking this skill)\n";
        assert_eq!(command_as_skill("x", src, Codex, false).unwrap(), codex);
        for target in [Pi, Omp, Agy] {
            let restricted = codex.replace("Run x\n", "Run x\ndisable-model-invocation: true\n");
            assert_eq!(command_as_skill("x", src, target, false).unwrap(), restricted);
            assert_eq!(command_as_skill("x", &src.replace('\n', "\r\n"), target, false).unwrap(), restricted);
            assert_eq!(command_as_skill("x", src, target, true).unwrap(), codex);
            assert_eq!(command_as_skill("x", &src.replace("true", "false"), target, false).unwrap(), codex);
        }
        assert_eq!(command_as_skill("x", src, AutoOnly, false), Err(ManualOnly));
        assert_eq!(command_as_skill("x", src, AutoOnly, true).unwrap(), codex);
    }

    #[test]
    fn manifests_use_the_native_object_shapes() {
        let parse = |s: String| serde_json::from_str::<Value>(&s).unwrap();
        assert_eq!(parse(plugin_json("p", "1", "go")), json!({"name":"p","version":"1","description":"go"}));
        assert_eq!(
            parse(mcp_json("p", "aca", &["tools".into()], &[])),
            json!({"mcpServers":{"p":{"type":"stdio","command":"aca","args":["tools"]}}})
        );
        assert_eq!(parse(agy_skills_json(&["/a b", "/c"])), json!({"entries":[{"path":"/a b"},{"path":"/c"}]}));
        assert_eq!(parse(agy_skills_json(&[])), json!({"entries":[]}));
    }
}
