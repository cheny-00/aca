//! Gateway instances, plugin servers and unserved user MCPs on the plugins page.

use std::collections::HashMap;

use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::json;
use unicode_width::UnicodeWidthStr;

use aca_core::config::Scope;
use aca_core::gateway::{self, InstanceView, ProcessState, Selector, Status};
use aca_core::mount::Catalog;
use aca_core::{t, tr};

use crate::ops::Job;
use crate::overlay::{Flow, Fx, Overlay, kit};
use crate::plugins::Act;
use crate::theme;

const SHOWN: usize = 12;

/// One server
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Srv {
    pub name: String,
    /// What it is: from a plugin / plugin tools for agents / the `[mcps.*]` description
    pub what: String,
    /// From `[mcps.*]`: can be served / unserved
    pub catalog: bool,
    /// Under the gateway
    pub served: bool,
    pub instance: InstanceView,
    /// Calls in the last day, how many sessions use it
    pub calls: usize,
    pub users: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    /// On (`aca.gateway` installed and enabled): newly started agents mount MCPs through it
    pub on: bool,
    /// Running: (how many connected, seconds up); None = not running
    pub running: Option<(usize, u64)>,
    pub rows: Vec<Srv>,
    pub banner: String,
}

pub fn load() -> Info {
    let owner = aca_core::store::Store::open_scoped().is_ok_and(|s| s.is_owner());
    let status = owner.then(|| gateway::status().ok()).flatten();
    let usage = if owner { gateway::usage() } else { HashMap::new() };
    let catalog = Catalog::load().unwrap_or_default();
    let mut info = build(&catalog, gateway::catalog_specs(&catalog), status.as_ref(), &usage);
    info.banner = banner(gateway::session_refresh_hints(status.as_ref()));
    info
}

pub(crate) fn banner(hints: impl IntoIterator<Item = (String, gateway::Refresh)>) -> String {
    hints
        .into_iter()
        .filter(|(_, hint)| *hint != gateway::Refresh::FRESH)
        .map(|(id, hint)| {
            let label = hint.label();
            if hint.restart_reason.is_some() && !id.is_empty() { format!("{label} · aca restart {id}") } else { format!("{label} {id}") }
        })
        .collect::<Vec<_>>()
        .join("  ")
}

fn build(catalog: &Catalog, specs: Vec<gateway::Spec>, status: Option<&Status>, usage: &HashMap<String, (usize, Vec<String>)>) -> Info {
    let mut live = status.map(|s| s.servers.clone()).unwrap_or_default();
    live.sort_by(|a, b| (&a.name, &a.session, &a.project_root).cmp(&(&b.name, &b.session, &b.project_root)));
    let mut rows = vec![];
    let mut add = |instance: InstanceView, served: bool, plugin: bool| {
        let (calls, users) = usage.get(&instance.name).map(|(n, who)| (*n, who.len())).unwrap_or_default();
        let user = catalog.mcps.iter().find(|(name, _)| !plugin && aca_core::plugin::safe(name) == instance.name);
        let (name, what) = match user {
            Some((name, m)) => (name.clone(), m.description.clone()),
            None if instance.name == "tools" => (instance.name.clone(), t!("插件提供给 agent 的工具", "plugin tools for agents").into()),
            None => (instance.name.clone(), t!("来自插件", "from a plugin").into()),
        };
        rows.push(Srv { name, what, catalog: user.is_some(), served, instance, calls, users });
    };
    for s in &specs {
        let mut instances = live.iter().filter(|v| v.name == s.name).peekable();
        if instances.peek().is_none() {
            add(
                InstanceView { name: s.name.clone(), scope: s.scope, lazy: s.lazy, ..Default::default() },
                true,
                s.plugin.is_some() || s.tools,
            );
        }
        for v in instances {
            add(v.clone(), true, s.plugin.is_some() || s.tools);
        }
    }
    // Group-only instances need not appear in the global inventory.
    for v in live.iter().filter(|v| !specs.iter().any(|s| s.name == v.name)) {
        add(v.clone(), true, false);
    }
    for (name, m) in &catalog.mcps {
        let name = aca_core::plugin::safe(name);
        if !specs.iter().any(|s| s.name == name) && !live.iter().any(|v| v.name == name) {
            add(InstanceView { name, scope: m.scope.unwrap_or_default(), lazy: m.lazy, ..Default::default() }, false, false);
        }
    }
    Info { on: catalog.gateway_enabled, running: status.map(|s| (s.clients.len(), s.up)), rows, ..Default::default() }
}

pub struct Page {
    load: fn() -> Info,
    info: Info,
    sel: usize,
}

impl Page {
    pub fn new(load: fn() -> Info) -> Page {
        let info = load();
        Page { load, info, sel: 0 }
    }

    fn cur(&self) -> Option<&Srv> {
        self.info.rows.get(self.sel)
    }

    fn control(&self, c: char) -> Option<(&'static str, Selector)> {
        if c == 'R' {
            return Some(("restart", Selector { all: true, ..Default::default() }));
        }
        let v = &self.cur()?.instance;
        if v.instance_id.is_empty() {
            return None;
        }
        Some((if c == 's' { "stop" } else { "restart" }, Selector { instance_id: v.instance_id.clone(), ..Default::default() }))
    }

    fn row(&self, r: &Srv, w: usize) -> Line<'static> {
        // In the gateway or not is what space switches: [✓] / [ ]; a served one that crashed or hasn't started says so instead
        let (mark, st) = match (r.served, r.instance.process_state) {
            (false, _) => ("[ ]", kit::dim()),
            (true, ProcessState::Ready) => ("[✓]", theme::accent()),
            (true, ProcessState::Failed) => (" ✕ ", theme::warn()),
            (true, _) => (" ◌ ", Style::new()),
        };
        let mut facts = vec![];
        if !r.served {
            facts.push(t!("未加入", "not served").to_string());
        } else {
            facts.push(r.instance.label());
            if r.instance.process_state == ProcessState::Ready {
                facts.push(tr!("{} 个工具", "{} tools", r.instance.tools));
            }
            if r.calls > 0 && w >= 100 {
                facts.push(tr!("每天 {} 次 · {} 个会话", "{} calls/day · {} sessions", r.calls, r.users));
            }
        }
        if r.instance.scope == Scope::Session && w >= 100 {
            facts.push(t!("每个会话独立", "per session").to_string());
        }
        let right = facts.join(" · ");
        let room = w.saturating_sub(right.width() + 8);
        let id = r.instance.instance_id.chars().take(8).collect::<String>();
        let name = format!("{}  {}  {id}", r.name, r.instance.scope_label(true));
        let name_st = if r.served { Style::new().add_modifier(Modifier::BOLD) } else { kit::dim() };
        kit::spread(
            vec![
                Span::raw(" "),
                Span::styled(mark, st),
                Span::raw(" "),
                Span::styled(kit::clip(&name, room).trim_end().to_string(), name_st),
            ],
            vec![Span::styled(right, kit::dim())],
            w,
        )
    }
}

impl Page {
    /// Its keys, for the bottom bar and `?`
    fn keys(&self) -> Vec<crate::sheet::Key> {
        use crate::sheet::{key, more};
        vec![
            key("o", if self.info.on { t!("关闭", "turn off") } else { t!("开启", "turn on") }),
            key(t!("空格", "space"), t!("加入/移出", "serve/unserve")),
            key("r R", t!("重启/全部", "restart/all")),
            key("l", t!("日志", "log")),
            key("s S", t!("停止实例/网关", "stop instance/gateway")),
            more("↑↓", t!("选择", "select")),
            more("Esc", t!("返回插件页", "back to the plugins page")),
        ]
    }
}

impl Overlay for Page {
    fn width(&self) -> u16 {
        80
    }

    fn lines(&self, w: usize) -> Vec<Line<'static>> {
        let wrap =
            |text: &str, st: Style| crate::kit::wrap_width(text, w).into_iter().map(move |l| Line::styled(l, st)).collect::<Vec<_>>();
        // While off, new agents bypass it and mount MCPs themselves; not running means idle, it starts itself when the first
        // agent connects — none of this goes on screen
        let head = match (self.info.on, self.info.running) {
            (false, Some((n, _))) => tr!("已关闭 · 仍有 {n} 个连接", "off · {n} still connected"),
            (false, None) => t!("已关闭", "off").to_string(),
            (true, Some((n, _))) => tr!("已开启 · 运行中 · {n} 个连接", "on · running · {n} connections"),
            (true, None) => t!("已开启 · 空闲", "on · idle").to_string(),
        };
        let head_st = if self.info.on { kit::dim() } else { theme::warn() };
        let mut out = vec![
            kit::modal_title("MCP Gateway", theme::accent(), kit::esc_hint(t!("返回", "back")), w),
            Line::styled(format!(" {head}"), head_st),
            Line::raw(""),
        ];
        if !self.info.banner.is_empty() {
            out.extend(wrap(&self.info.banner, theme::warn()));
        }
        if self.info.rows.is_empty() {
            out.extend(wrap(
                t!("暂无 MCP · 在 config.toml 中添加 [mcps.<名字>]", "No MCPs yet · add [mcps.<name>] to config.toml"),
                kit::dim(),
            ));
        }
        let n = self.info.rows.len();
        let from = self.sel.saturating_sub(SHOWN / 2).min(n.saturating_sub(SHOWN));
        for (i, r) in self.info.rows.iter().enumerate().skip(from).take(SHOWN) {
            out.push(kit::picked(self.row(r, w), w, i == self.sel));
        }
        out.push(Line::raw(""));
        if let Some(r) = self.cur() {
            if r.calls > 0 && w < 100 {
                out.extend(wrap(&tr!("每天 {} 次 · {} 个会话", "{} calls/day · {} sessions", r.calls, r.users), kit::dim()));
            }
            if !r.what.is_empty() {
                out.extend(wrap(&r.what, kit::dim()));
            }
            if !r.instance.instance_id.is_empty() {
                out.extend(wrap(&format!("{}  {}", r.instance.scope_label(false), r.instance.instance_id), kit::dim()));
            }
            if !r.instance.error.is_empty() {
                out.extend(wrap(&r.instance.error, theme::warn()));
            }
        }
        out.push(Line::raw(""));
        out.push(crate::kit::keys_line_help(&crate::sheet::foot(&self.keys()), vec![], w));
        out
    }

    fn sheet(&self) -> Option<Vec<crate::sheet::Key>> {
        Some(self.keys())
    }

    fn on_key(&mut self, k: KeyEvent, fx: &mut Fx) -> Flow {
        let n = self.info.rows.len();
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => return Flow::Close,
            KeyCode::Down | KeyCode::Char('j') if n > 0 => self.sel = (self.sel + 1) % n,
            KeyCode::Up | KeyCode::Char('k') if n > 0 => self.sel = (self.sel + n - 1) % n,
            KeyCode::Char(' ') => match self.cur().cloned() {
                Some(r) if r.catalog => {
                    match gateway::set_served(&r.name, !r.served) {
                        Ok(()) if r.served => fx.say(tr!("已将 {} 移出 gateway", "took {} out of the gateway", r.name)),
                        Ok(()) => fx.say(tr!("已将 {} 加入 gateway", "{} is served through the gateway now", r.name)),
                        Err(e) => fx.say(e),
                    }
                    self.reload();
                }
                Some(_) => fx.say(t!("来自插件的项随插件开关", "a plugin's own goes on and off with the plugin")),
                None => {}
            },
            KeyCode::Char(c @ ('r' | 'R' | 's')) => {
                if let Some((cmd, selector)) = self.control(c) {
                    match gateway::status().and_then(|s| selector.control(cmd, &s)) {
                        Ok(v) if c == 's' => fx.say(tr!("已停止 {} 个", "stopped {}", v["stopped"])),
                        Ok(v) => fx.say(tr!("已重启 {} 个", "restarted {}", v["restarted"])),
                        Err(e) => fx.say(e),
                    }
                    self.reload();
                } else {
                    fx.say(t!("尚无实例", "no instance yet"));
                }
            }
            KeyCode::Char('l' | 'z') => {
                if !aca_core::store::Store::open_scoped().is_ok_and(|s| s.is_owner()) {
                    fx.say(t!("只有所有者可以查看 gateway 日志", "only the owner can view gateway logs"));
                } else if let Some(r) = self.cur() {
                    let log = r.instance.log_path();
                    if log.exists() {
                        fx.external = Some(crate::view::External::View { path: log.to_string_lossy().into_owned(), line: 1, temp: false });
                    } else {
                        fx.say(tr!("{} 暂无日志", "{} has no log yet", r.name));
                    }
                }
            }
            // On / off = enable / disable this plugin: in the background (like space on the plugins page), this page reloads
            // when done
            KeyCode::Char('o') => fx.job = Some(Job::Plugins(Act::Enable(gateway::PLUGIN.into(), !self.info.on))),
            KeyCode::Char('S') => {
                match gateway::ctl(json!({ "cmd": "stop" })) {
                    Ok(_) => fx.say(t!("已停止 gateway 进程", "stopped the gateway process")),
                    Err(e) => fx.say(e),
                }
                self.reload();
            }
            _ => {}
        }
        Flow::Stay
    }

    fn reload(&mut self) {
        let was = self.cur().map(|r| (r.name.clone(), r.instance.instance_id.clone()));
        self.info = (self.load)();
        let same = was.and_then(|(n, id)| self.info.rows.iter().position(|r| r.name == n && r.instance.instance_id == id));
        self.sel = same.unwrap_or(self.sel).min(self.info.rows.len().saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aca_core::i18n::{self, Lang};

    fn spec(name: &str, plugin: Option<&str>, tools: bool, per_session: bool) -> gateway::Spec {
        gateway::Spec {
            provider_id: name.into(),
            lazy: false,
            idle_minutes: None,
            name: name.into(),
            command: "x".into(),
            args: vec![],
            env: vec![],
            scope: if per_session { aca_core::config::Scope::Session } else { aca_core::config::Scope::Shared },
            plugin: plugin.map(String::from),
            tools,
        }
    }

    fn info_what(p: &Page, i: usize) -> &str {
        &p.info.rows[i].what
    }

    #[test]
    fn every_server_under_the_gateway_and_the_catalog_ones_left_out_are_listed() {
        i18n::with(Lang::Zh, || {
            let catalog = vec![
                spec("aca-delegate", Some("aca.delegate"), false, false),
                spec("tools", None, true, false),
                spec("web", None, false, true),
            ];
            let mut config = Catalog { gateway_enabled: true, ..Default::default() };
            for (name, description, scope) in [("web", "网页搜索", Scope::Session), ("github", "GitHub", Scope::Shared)] {
                config.mcps.insert(
                    name.into(),
                    aca_core::config::Mcp { description: description.into(), scope: Some(scope), ..Default::default() },
                );
            }
            let status: Status = serde_json::from_value(json!({ "clients": [{}, {}], "up": 70, "servers": [
                { "name": "web", "session": "a", "scope":"session", "instance_id":"first", "process_state": "ready", "tools": 3, "error": "" },
                { "name": "web", "session": "b", "scope":"session", "instance_id":"second", "process_state": "stopped", "tools": 0, "error": "" },
                { "name": "aca-delegate", "session": "", "process_state": "failed", "tools": 0, "error": "exit 1 (×5)" },
            ]})).unwrap();
            let usage = HashMap::from([("web".to_string(), (7, vec!["a".to_string(), "b".to_string()]))]);
            let info = build(&config, catalog, Some(&status), &usage);
            assert_eq!(info.running, Some((2, 70)));
            let names: Vec<&str> = info.rows.iter().map(|r| r.name.as_str()).collect();
            assert_eq!(names, ["aca-delegate", "tools", "web", "web", "github"]);
            let web = &info.rows[2];
            assert!(
                web.served
                    && web.catalog
                    && web.instance.scope == Scope::Session
                    && web.instance.process_state == ProcessState::Ready
                    && web.instance.tools == 3
                    && web.calls == 7
                    && web.users == 2
            );
            assert!(
                info.rows[0].instance.process_state == ProcessState::Failed
                    && info.rows[0].instance.error.contains("×5")
                    && !info.rows[0].catalog
            );
            assert!(info.rows[3].served && info.rows[3].catalog && info.rows[3].instance.session == "b");
            assert!(!info.rows[4].served && info.rows[4].catalog);
            let p = Page { load: Info::default, info, sel: 2 };
            let t: String = p.lines(100).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>() + "\n").collect();
            assert!(
                t.contains("已开启 · 运行中 · 2 个连接\n")
                    && t.contains("[✓] web")
                    && t.contains("运行中 · 3 个工具 · 每天 7 次 · 2 个会话 · 每个会话独立"),
                "{t}"
            );
            // What space does is in the key bar, not repeated in the body
            assert!(t.contains(" ✕  aca-delegate") && t.contains("[ ] github") && t.contains("未加入") && !t.contains("空格:"), "{t}");
            // A plugin's own doesn't show the plugin id; the server of plugin tools for agents is called just that
            assert_eq!((info_what(&p, 0), info_what(&p, 1)), ("来自插件", "插件提供给 agent 的工具"));
        });
    }

    #[test]
    fn instances_have_independent_controls_logs_and_refresh_warnings() {
        crate::test_home();
        i18n::with(Lang::Zh, || {
            let status: Status = serde_json::from_value(json!({"servers":[
                {"name":"docs","instance_id":"one","scope":"project","project_root":"/work/a","lazy":true,"schema_state":"valid"},
                {"name":"docs","instance_id":"two","scope":"project","project_root":"/work/b","process_state":"ready","attached_conns":3}
            ],"clients":[
                {"session":"a","refresh_state":"waiting_refresh"},
                {"session":"b","refresh_state":"restart_required"}
            ]}))
            .unwrap();
            let mut info = build(&Catalog::default(), vec![], Some(&status), &HashMap::new());
            info.banner = banner(status.clients.iter().map(|c| (c.session.clone(), c.refresh())));
            let mut p = Page { load: Info::default, info, sel: 0 };
            let text = p.lines(100).iter().map(ToString::to_string).collect::<String>();
            for expected in ["已缓存 · 尚未启动", "共享中 · 3 连接", "project:a", "project:b", "等待工具刷新", "需重启会话 · aca restart b"]
            {
                assert!(text.contains(expected), "{text}");
            }
            let (cmd, one) = p.control('r').unwrap();
            assert_eq!((cmd, one.instance_id.as_str()), ("restart", "one"));
            let first = p.cur().unwrap().instance.log_path();
            p.sel = 1;
            let (cmd, two) = p.control('s').unwrap();
            assert_eq!((cmd, two.instance_id.as_str()), ("stop", "two"));
            assert!(p.control('R').unwrap().1.all);
            let second = p.cur().unwrap().instance.log_path();
            assert_ne!(first, second);
            std::fs::create_dir_all(second.parent().unwrap()).unwrap();
            std::fs::write(&second, "selected instance").unwrap();
            let mut fx = Fx::default();
            p.on_key(KeyEvent::from(KeyCode::Char('l')), &mut fx);
            assert!(matches!(fx.external, Some(crate::view::External::View { path, temp: false, .. }) if path == second.to_string_lossy()));
            std::fs::remove_file(second).unwrap();
        });
    }

    #[test]
    fn o_switches_the_gateway_on_and_off_and_the_top_line_says_which() {
        i18n::with(Lang::Zh, || {
            let text = |p: &Page| -> String {
                p.lines(100).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>() + "\n").collect()
            };
            let mut p = Page { load: Info::default, info: Info { on: true, ..Info::default() }, sel: 0 };
            assert!(text(&p).contains("已开启 · 空闲\n") && text(&p).contains("o 关闭"), "{}", text(&p));
            let mut fx = Fx::default();
            p.on_key(KeyEvent::from(KeyCode::Char('o')), &mut fx);
            assert_eq!(fx.job, Some(Job::Plugins(Act::Enable("aca.gateway".into(), false))));
            // Off with connections left: says how many are still connected
            p.info = Info { on: false, running: Some((2, 5)), ..Default::default() };
            assert!(text(&p).contains("已关闭 · 仍有 2 个连接\n") && text(&p).contains("o 开"), "{}", text(&p));
            p.info = Info { on: false, running: None, ..Default::default() };
            assert!(text(&p).contains(" 已关闭\n"), "{}", text(&p));
            let mut fx = Fx::default();
            p.on_key(KeyEvent::from(KeyCode::Char('o')), &mut fx);
            assert_eq!(fx.job, Some(Job::Plugins(Act::Enable("aca.gateway".into(), true))));
        });
    }
}
