//! `aca hook-context`: emits a `SessionStart` `additionalContext` JSON payload tailored to the active backend
//! (Tern vs tmux/Rex) from `[context]` in `config.toml` and any opted-in built-in presets.

use std::io::Read;

use serde_json::{Value, json};

use crate::backend::{self, Kind};
use crate::runtime::SourceGen;
use crate::{agent, config, runtime};

const MERMAID_TERN: &str = "[aca environment: Tern terminal]\n\
You are running inside a Tern terminal tab, which natively renders full graphical Mermaid diagrams (.mmd / .md) in side-by-side preview panes.\n\
- For complex Mermaid diagrams (wide layouts, classDef/style, class/ER/gantt/mindmap, or anything beyond simple flowchart/sequence/state), write the diagram to a temporary .mmd or .md file (e.g. under /tmp/) and open it beside this pane with `tern open --split right <path>` instead of relying on the terminal text renderer.\n\
- When drawing a diagram inline in terminal output, use only minimal basic `flowchart`, `sequenceDiagram`, or `stateDiagram` syntax (or a concise ASCII diagram) to avoid terminal renderer errors.";

const MERMAID_PLAIN: &str = "[aca environment: terminal (non-Tern)]\n\
You are NOT running in a Tern terminal (do not call `tern open`).\n\
- Terminal inline Mermaid renderers only support a small subset of basic `flowchart`, `sequenceDiagram`, and `stateDiagram` syntax and fail on styling, unsupported diagram types, or wide/large diagrams.\n\
- Prefer concise ASCII/Unicode box diagrams, or stick to minimal basic Mermaid syntax without `classDef`/`style` so diagrams render cleanly in the terminal.";

fn preset_text(name: &str, kind: Kind) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "mermaid" => Some(match kind {
            Kind::Tern => MERMAID_TERN,
            Kind::Tmux | Kind::Rex => MERMAID_PLAIN,
        }),
        _ => None,
    }
}

/// Resolves the `SessionStart` `additionalContext` text for `(kind, tool, tool_kind)`.
pub(crate) fn resolve(ctx: &config::Context, kind: Kind, tool: &str, tool_kind: &str) -> Option<String> {
    if !ctx.enabled {
        return None;
    }
    if !ctx.tools.is_empty()
        && !ctx.tools.iter().any(|t| {
            let t = t.trim();
            !t.is_empty() && (t.eq_ignore_ascii_case(tool) || (!tool_kind.is_empty() && t.eq_ignore_ascii_case(tool_kind)))
        })
    {
        return None;
    }

    let explicit = match kind {
        Kind::Tern => ctx.tern.as_deref(),
        Kind::Tmux => ctx.tmux.as_deref().or(ctx.default.as_deref()),
        Kind::Rex => ctx.rex.as_deref().or(ctx.default.as_deref()),
    };

    let mut parts: Vec<&str> = Vec::new();
    match explicit {
        Some(text) => {
            if !text.trim().is_empty() {
                parts.push(text.trim());
            }
        }
        None => {
            for p in &ctx.presets {
                if let Some(text) = preset_text(p, kind) {
                    parts.push(text);
                }
            }
        }
    }
    if !ctx.extra.trim().is_empty() {
        parts.push(ctx.extra.trim());
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn payload(cfg: &config::Config, input: &str, kind: Kind, tool: &str) -> Option<String> {
    let v: Value = serde_json::from_str(input).ok()?;
    if v["hook_event_name"].as_str() != Some("SessionStart") {
        return None;
    }
    let tool_kind = agent::resolve(cfg, tool).map(|(a, _)| a.name().to_string()).unwrap_or_default();
    let text = resolve(&cfg.context, kind, tool, &tool_kind)?;
    Some(json!({ "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": text } }).to_string())
}

fn active_kind(id: &str) -> Kind {
    std::env::var("ACA_BACKEND")
        .ok()
        .as_deref()
        .and_then(Kind::parse)
        .or_else(|| runtime::try_load(id).ok().and_then(|r| r.backend).and_then(|b| Kind::parse(&b.kind)))
        .unwrap_or_else(backend::current_kind)
}

/// CLI entrypoint for `aca hook-context`. Always exits 0; writes one JSON line only on `SessionStart` when configured.
pub fn cmd() -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let Some(id) = std::env::var("ACA_SESSION_ID").ok().filter(|s| !s.is_empty()) else { return 0 };
    if SourceGen::from_env_for(&id) == SourceGen::Invalid || std::env::var_os("CLAUDE_JOB_DIR").is_some() {
        return 0;
    }
    let kind = active_kind(&id);
    let tool = std::env::var("ACA_TOOL").unwrap_or_default();
    let cfg = config::load();
    if let Some(out) = payload(&cfg, &input, kind, &tool) {
        println!("{out}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_injects_nothing_and_mermaid_preset_adapts_by_backend() {
        let empty = config::parse("");
        let start = r#"{"hook_event_name":"SessionStart","source":"startup"}"#;
        assert!(payload(&empty, start, Kind::Tern, "codex").is_none());
        assert!(payload(&empty, start, Kind::Tmux, "codex").is_none());

        let with_preset = config::parse("[context]\npresets = [\"mermaid\"]\n");
        assert!(payload(&with_preset, r#"{"hook_event_name":"PermissionRequest"}"#, Kind::Tern, "codex").is_none());

        let tern_out: Value = serde_json::from_str(&payload(&with_preset, start, Kind::Tern, "codex").unwrap()).unwrap();
        assert_eq!(tern_out["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert!(tern_out["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("tern open --split right"));

        let tmux_out: Value = serde_json::from_str(&payload(&with_preset, start, Kind::Tmux, "claude").unwrap()).unwrap();
        assert_eq!(tmux_out["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert!(tmux_out["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("do not call `tern open`"));
    }

    #[test]
    fn per_backend_overrides_suppress_presets_and_honor_tools_and_enabled() {
        let custom = config::parse(
            r#"
            [context]
            tools = ["codex"]
            presets = ["mermaid"]
            tern = "Use tern open"
            tmux = ""
            extra = "Always brief"
            "#,
        )
        .context;
        assert_eq!(resolve(&custom, Kind::Tern, "codex", "codex").as_deref(), Some("Use tern open\nAlways brief"));
        // Empty string explicitly suppresses preset on tmux while still allowing `extra`.
        assert_eq!(resolve(&custom, Kind::Tmux, "codex", "codex").as_deref(), Some("Always brief"));
        // Unspecified backend (`rex`) falls back to preset + extra.
        let rex = resolve(&custom, Kind::Rex, "codex", "codex").unwrap();
        assert!(rex.contains("non-Tern") && rex.ends_with("Always brief"), "{rex}");
        // Non-matching tool is skipped.
        assert_eq!(resolve(&custom, Kind::Tern, "claude", "claude"), None);

        let off = config::parse("[context]\nenabled = false\npresets = [\"mermaid\"]\n").context;
        assert_eq!(resolve(&off, Kind::Tern, "codex", "codex"), None);
    }
}
