//! `M` edits a group's default bindings or shows a session's launch receipt and current selection.
//! Only the explicit native subpage can edit Claude's project file. Account-wide settings are read-only.
//!
//! `.mcp.json` is created here in the project dir: when the repo has none, attaching also writes it into the local
//! `.git/info/exclude` (this machine only, not committed), so `git add -A` doesn't pull it into a commit; once everything is
//! detached, a `.mcp.json` left with only an empty table is deleted.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use aca_core::mount::{self, Catalog, ResolveCtx, ResolvedSkill, Route};
use aca_core::paths::Res;
use aca_core::runtime::{self, MountReceipt, MountState};
use aca_core::store::{GroupMounts, Store};
use aca_core::{gateway, t, tr};
use aca_records::agent::Agent;

use crate::data::Session;
use crate::ops::{Job, Outcome, Target};
use crate::overlay::{Flow, Fx, Overlay, kit};
use crate::theme;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    GroupMcp,
    GroupSkill,
    Plugin,
    Status(&'static str),
    /// Under the gateway and visible to this session: space turns it off / on for this session only
    Gateway,
    /// In the catalog (`[mcps.*]`): space attaches / detaches (writes .mcp.json)
    Project,
    /// In .mcp.json but not in the catalog: listed only
    Extra,
    /// In the account dir (Claude's .claude.json / Codex's config.toml): listed only
    Global,
}

impl Kind {
    fn editable(self) -> bool {
        matches!(self, Self::GroupMcp | Self::GroupSkill | Self::Project | Self::Gateway)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub name: String,
    pub desc: String,
    pub kind: Kind,
    /// Attached now
    pub on: bool,
    /// What's wanted after space presses; applying touches only the ones that differ from on
    pub want: bool,
}

impl Row {
    fn new(name: &str, kind: Kind, desc: impl Into<String>, on: bool) -> Self {
        Self { name: name.into(), kind, desc: desc.into(), on, want: on }
    }
}

/// The rows: editable ones first (in catalog order), then extra ones in .mcp.json, global ones last.
/// One already global gets no 「项目」 (project) row: attaching it in both places starts the same one twice
pub fn rows(agent: Agent, catalog: &[(String, String)], project: &[String], global: &[String]) -> Vec<Row> {
    let desc = |n: &str| catalog.iter().find(|(c, _)| c == n).map(|(_, d)| d.clone()).unwrap_or_default();
    let row = |name: &str, kind, on| Row::new(name, kind, desc(name), on);
    let mut out = vec![];
    if agent == Agent::Claude {
        for (n, _) in catalog.iter().filter(|(n, _)| !global.contains(n)) {
            out.push(row(n, Kind::Project, project.contains(n)));
        }
        for p in project.iter().filter(|p| !global.contains(p) && !catalog.iter().any(|(c, _)| c == *p)) {
            out.push(row(p, Kind::Extra, true));
        }
    }
    out.extend(global.iter().map(|g| row(g, Kind::Global, true)));
    out
}

/// The ones to attach, the ones to detach
pub fn changes(rows: &[Row]) -> (Vec<String>, Vec<String>) {
    let pick = |on: bool| rows.iter().filter(|r| r.kind == Kind::Project && r.want == on && r.on != on).map(|r| r.name.clone()).collect();
    (pick(true), pick(false))
}

pub enum Source<'a> {
    Group(&'a str),
    Session(Target, &'a Session),
}

pub type Native = Box<dyn Fn() -> Res<Vec<Row>>>;

enum Page {
    Group { group: String, before: GroupMounts },
    Session { t: Target, dir: String, status: String, native: Option<Native> },
    Native { t: Target, dir: String },
}

pub struct View {
    page: Page,
    rows: Vec<Row>,
    sel: usize,
}

impl View {
    fn new(t: Target, dir: String, rows: Vec<Row>) -> Self {
        View { page: Page::Native { t, dir }, rows, sel: 0 }
    }

    pub fn session(t: Target, dir: String, status: String, rows: Vec<Row>, native: Option<Native>) -> Self {
        View { page: Page::Session { t, dir, status, native }, rows, sel: 0 }
    }

    pub fn group(group: &str, before: GroupMounts, catalog: &Catalog) -> Self {
        let mut rows = vec![];
        let scope = |global| if global { t!("全局 · 勾选本组", "global · bind here") } else { t!("本组", "group") };
        for (name, m) in &catalog.mcps {
            rows.push(Row::new(name, Kind::GroupMcp, scope(m.global == Some(true)), before.mcps.contains(name)));
        }
        for (name, skill) in &catalog.skills {
            rows.push(Row::new(name, Kind::GroupSkill, scope(skill.global), before.skills.contains(name)));
        }
        for e in catalog.entries.iter().filter(|e| e.enabled) {
            let mut offers = vec![];
            if e.mcp.is_some() {
                offers.push("MCP");
            }
            if e.skill_exports.is_some() {
                offers.push("Skills");
            } else if !e.agents.is_empty() {
                offers.push(t!("插件目录", "plugin directory"));
            }
            if !aca_core::plugin::offer::agent_tools(e, catalog.wants.get(&e.id)).is_empty() {
                offers.push(t!("工具", "tools"));
            }
            if !offers.is_empty() {
                rows.push(Row::new(&e.id, Kind::Plugin, offers.join(" / "), true));
            }
        }
        View { page: Page::Group { group: group.into(), before }, rows, sel: 0 }
    }

    fn keys(&self) -> Vec<crate::sheet::Key> {
        use crate::sheet::{key, more};
        let mut keys = vec![];
        if self.editable() {
            keys.push(key(t!("空格", "space"), t!("切换", "toggle")));
            keys.push(key("⏎", t!("应用", "apply")));
        }
        if matches!(self.page, Page::Session { native: Some(_), .. }) {
            keys.push(more("n", t!("原生项目配置", "Native project config")));
        } else if matches!(self.page, Page::Group { .. }) {
            keys.push(more("P", t!("管理插件", "manage plugins")));
        }
        keys.push(more("↑↓", t!("选择", "select")));
        keys.push(more("Esc", if self.editable() { t!("不保存", "don't save") } else { t!("关闭", "close") }));
        keys
    }

    fn editable(&self) -> bool {
        self.rows.iter().any(|r| r.kind.editable())
    }

    fn job(&self) -> Option<Job> {
        let changed = self.rows.iter().filter(|r| r.want != r.on);
        match &self.page {
            Page::Group { group, before } => {
                // Preserve bindings not in this catalog, including entries temporarily unavailable.
                let mut after = before.clone();
                for r in changed {
                    let names = match r.kind {
                        Kind::GroupMcp => &mut after.mcps,
                        Kind::GroupSkill => &mut after.skills,
                        _ => continue,
                    };
                    if r.want {
                        names.insert(r.name.clone());
                    } else {
                        names.remove(&r.name);
                    }
                }
                (&after != before).then(|| Job::GroupMounts { group: group.clone(), before: before.clone(), after })
            }
            Page::Session { t, .. } => {
                let mut jobs: Vec<_> = changed
                    .filter(|r| r.kind == Kind::Gateway)
                    .map(|r| Job::SessionMcpOff { session: t.id.clone(), server: r.name.clone(), off: !r.want })
                    .collect();
                match jobs.len() {
                    0 | 1 => jobs.pop(),
                    _ => Some(Job::Many(jobs)),
                }
            }
            Page::Native { t, dir } => {
                let (on, off) = changes(&self.rows);
                (!on.is_empty() || !off.is_empty()).then(|| Job::Mcp { t: t.clone(), dir: dir.clone(), on, off })
            }
        }
    }
}

impl Overlay for View {
    fn width(&self) -> u16 {
        76
    }

    fn fill(&self) -> bool {
        true
    }

    fn fill_rows(&self) -> Option<u16> {
        Some(self.rows.len().min(44) as u16 + 5)
    }

    fn lines(&self, w: usize) -> Vec<Line<'static>> {
        self.lines_in(w, self.rows.len() + 5)
    }

    fn lines_in(&self, w: usize, h: usize) -> Vec<Line<'static>> {
        let edit = self.editable();
        let mounts = t!("挂载（MCP / Skills）", "Mounts (MCP / Skills)");
        let (title, hint) = match &self.page {
            Page::Group { group, .. } => {
                (format!("{mounts} · {group}"), t!("勾选本组绑定 · 插件由 P 管理", "Check to bind here · P manages plugins"))
            }
            Page::Session { t, status, .. } => (format!("{mounts} · {}", t.title), status.as_str()),
            Page::Native { t, .. } => (format!("MCP · {}", t.title), t!("原生项目配置", "Native project config")),
        };
        let mut out = vec![
            kit::modal_title(&title, theme::accent(), kit::esc_hint(if edit { t!("取消", "cancel") } else { t!("关闭", "close") }), w),
            Line::styled(hint.to_string(), kit::dim()),
        ];
        if matches!(self.page, Page::Session { native: Some(_), .. }) {
            out.push(Line::styled(t!("n  原生项目配置 ›", "n  Native project config ›"), theme::accent()));
        }
        if self.rows.is_empty() {
            out.push(Line::styled(t!("暂无挂载项", "no mounts"), kit::dim()));
        }
        let count = h.saturating_sub(out.len() + usize::from(edit)).max(1);
        let start = self.sel.saturating_sub(count / 2).min(self.rows.len().saturating_sub(count));
        let name_w = self.rows.iter().map(|r| r.name.width()).max().unwrap_or(0).min(26).min(w.saturating_sub(14));
        for (i, r) in self.rows.iter().enumerate().skip(start).take(count) {
            let mark = if !r.kind.editable() {
                " · "
            } else if r.want {
                "[✓]"
            } else {
                "[ ]"
            };
            let tag = match r.kind {
                Kind::GroupMcp => "MCP",
                Kind::GroupSkill => "Skill",
                Kind::Plugin => t!("插件 · P", "plugin · P"),
                Kind::Status(label) => label,
                Kind::Gateway => "gateway",
                Kind::Project | Kind::Extra => t!("项目", "project"),
                Kind::Global => t!("全局", "global"),
            };
            let name_st = if r.want != r.on { theme::accent() } else { Style::new() }.add_modifier(Modifier::BOLD);
            let desc = kit::clip(&r.desc, w.saturating_sub(8 + name_w + tag.width())).trim_end().to_string();
            let line = Line::from(vec![
                Span::styled(mark, if r.kind.editable() { Style::new() } else { kit::dim() }),
                Span::raw(" "),
                Span::styled(kit::clip(&r.name, name_w), name_st),
                Span::raw("  "),
                Span::styled(tag, kit::dim()),
                Span::raw("  "),
                Span::styled(desc, kit::dim()),
            ]);
            out.push(kit::picked(line, w, i == self.sel));
        }
        if edit {
            let keys = self.keys();
            let keys: Vec<_> = crate::sheet::foot(&keys).into_iter().filter(|(k, _)| *k != "⏎").collect();
            out.push(crate::kit::keys_line_help(&keys, vec![kit::button(t!("⏎ 应用", "⏎ apply"), theme::pal().accent)], w));
        }
        out
    }

    fn sheet(&self) -> Option<Vec<crate::sheet::Key>> {
        Some(self.keys())
    }

    fn on_key(&mut self, k: KeyEvent, fx: &mut Fx) -> Flow {
        let n = self.rows.len();
        match k.code {
            KeyCode::Down | KeyCode::Char('j') if n > 0 => self.sel = (self.sel + 1) % n,
            KeyCode::Up | KeyCode::Char('k') if n > 0 => self.sel = (self.sel + n - 1) % n,
            KeyCode::Char(' ') => match self.rows.get_mut(self.sel) {
                Some(r) if r.kind.editable() => r.want = !r.want,
                Some(_) => fx.say(t!("此项只读", "this one is read-only")),
                None => {}
            },
            KeyCode::Char('P') if matches!(self.page, Page::Group { .. }) => {
                if self.rows.iter().any(|r| r.want != r.on) {
                    fx.say(t!("请先应用或取消分组修改", "apply or cancel group changes first"));
                } else {
                    fx.key = Some(k);
                    return Flow::Close;
                }
            }
            KeyCode::Char('n') => {
                if let Page::Session { t, dir, native: Some(load), .. } = &self.page {
                    if self.rows.iter().any(|r| r.want != r.on) {
                        fx.say(t!("请先应用或取消会话修改", "apply or cancel session changes first"));
                    } else {
                        match load() {
                            Ok(rows) => {
                                fx.open = Some(Box::new(Self::new(t.clone(), dir.clone(), rows)));
                                return Flow::Close;
                            }
                            Err(e) => fx.say(e),
                        }
                    }
                }
            }
            KeyCode::Enter => {
                fx.job = self.job();
                if fx.job.is_none() {
                    fx.say(if matches!(self.page, Page::Native { .. }) {
                        t!("MCP 未修改", "MCPs unchanged")
                    } else {
                        t!("挂载未修改", "mounts unchanged")
                    });
                }
                return Flow::Close;
            }
            KeyCode::Esc | KeyCode::Char('q' | 'M') => return Flow::Close,
            _ => {}
        }
        Flow::Stay
    }
}

fn recorded(rows: &mut Vec<Row>, receipt: &MountReceipt) {
    let mut add = |name: &str, kind, desc: &str| rows.push(Row::new(name, Kind::Status(kind), desc, true));
    for name in &receipt.direct_mcps {
        add(name, t!("直连 MCP", "direct MCP"), t!("已挂载", "mounted"));
    }
    for name in &receipt.plugins {
        add(name, t!("插件", "plugin"), t!("已挂载", "mounted"));
    }
    for a in &receipt.artifacts {
        add(&a.source_id, t!("挂载文件", "artifact"), &a.kind);
    }
    if receipt.has_relay {
        add(mount::RELAY_SERVER, "gateway", t!("已挂载中继", "relay mounted"));
    }
    for note in &receipt.notes {
        add(t!("备注", "note"), "", note);
    }
}

fn session_status(state: MountState, pending: bool, hint: gateway::Refresh, id: &str) -> String {
    let mut status = if pending {
        t!("启动待确认 · 上次挂载", "launch pending · last confirmed mounts").to_string()
    } else {
        state.label().to_string()
    };
    if hint.restart_reason.is_some() {
        status = format!("{} · aca restart {id} · {status}", hint.label());
    } else if hint != gateway::Refresh::FRESH {
        status = format!("{} · {status}", hint.label());
    }
    status
}

fn gateway_desc(live: Option<&gateway::Status>, name: &str, id: &str, root: Option<&Path>, desc: &str) -> String {
    let instance = live.and_then(|s| {
        s.servers.iter().find(|v| {
            v.name == name
                && match v.scope {
                    aca_core::config::Scope::Session => v.session == id,
                    aca_core::config::Scope::Project => root.is_some() && v.project_root.as_deref() == root,
                    aca_core::config::Scope::Shared => true,
                }
        })
    });
    match instance {
        Some(v) => format!("{} · {desc}", v.label()),
        None => desc.to_string(),
    }
}

pub fn load(source: Source<'_>) -> Res<View> {
    let store = Store::open_scoped()?;
    let (t, s) = match source {
        Source::Group(group) => {
            let before = store.group_mounts(group)?;
            return Ok(View::group(group, before, &Catalog::load()?));
        }
        Source::Session(t, s) => (t, s),
    };
    let registered = store.get(&t.id)?;
    let role = store.router_role(&t.id)?;
    let mut catalog = Catalog::load()?;
    if role.is_none() && !registered.group.is_empty() {
        catalog.group_mounts = store.group_mounts(&registered.group)?;
    }
    let root = aca_core::worktree::worktree_root(Path::new(&registered.dir)).ok();
    let ctx = ResolveCtx {
        kind: aca_records::agent::builtin(s.agent).map_or("", |a| a.name()),
        tool: &registered.tool,
        account: &registered.account,
        role,
        project_root: root.as_deref(),
    };
    let plan = mount::resolve(&catalog, &ctx);
    let live = gateway::status().ok();
    let hints = gateway::session_refresh_hints(live.as_ref());
    let record = runtime::load_mount_record(&t.id)?;
    let pending = record.as_ref().is_some_and(|r| r.pending.is_some());
    let receipt = record.as_ref().and_then(|r| r.committed.as_ref()).map(|c| &c.receipt);
    let state = receipt.map_or_else(|| runtime::mount_state(&t.id), |r| r.state);
    let status = session_status(state, pending, hints.get(&t.id).copied().unwrap_or(gateway::Refresh::FRESH), &t.id);
    let mut rows = vec![];
    let mut served = vec![];
    if plan.gateway_enabled && s.agent != Agent::Agy && state != MountState::Sandbox {
        let off = gateway::session_off_list(&t.id)?;
        let mut gateway = |name: String, desc| {
            let desc = gateway_desc(live.as_ref(), &name, &t.id, root.as_deref(), desc);
            rows.push(Row::new(&name, Kind::Gateway, desc, !off.contains(&name)));
            served.push(name);
        };
        for m in plan.mcps.iter().filter(|m| m.route == Route::Gateway) {
            gateway(m.transport_name(), if m.plugin { t!("来自插件", "from a plugin") } else { t!("会话开关", "session switch") });
        }
        if !plan.tools.is_empty() {
            gateway("tools".into(), t!("插件工具", "plugin tools"));
        }
    }
    if let Some(receipt) = receipt {
        recorded(&mut rows, receipt);
    }
    // Selection may differ from what actually reached this launch.
    let selected = t!("当前配置", "configured");
    if s.agent != Agent::Agy {
        for m in plan.mcps.iter().filter(|m| m.route == Route::Direct) {
            if !receipt.is_some_and(|r| r.direct_mcps.contains(&m.id)) {
                rows.push(Row::new(&m.id, Kind::Status(t!("直连 MCP", "direct MCP")), selected, false));
            }
        }
    }
    for skill in plan.skills {
        let name = match skill {
            ResolvedSkill::User { name, .. } => name,
            ResolvedSkill::Plugin { entry, .. } => &entry.id,
        };
        rows.push(Row::new(name, Kind::Status("Skill"), selected, false));
    }
    for problem in &catalog.diagnostics {
        rows.push(Row::new(t!("诊断", "diagnostic"), Kind::Status(""), problem, false));
    }
    let native = matches!(s.agent, Agent::Claude | Agent::Codex).then(|| {
        let (agent, home, dir) = (s.agent, home_of(s), s.dir.clone());
        let names: Vec<_> = catalog.mcps.into_keys().filter(|name| !served.contains(&aca_core::plugin::safe(name))).collect();
        Box::new(move || native_rows(agent, &dir, &home, &names)) as Native
    });
    Ok(View::session(t, s.dir.clone(), status, rows, native))
}

/// The typed catalog omits cwd and headers. Only the native editor reads these original transport fields.
fn native_config() -> Res<toml::Table> {
    match std::fs::read_to_string(crate::config::path()) {
        Ok(text) => text.parse().map_err(|_| tr!("config.toml 格式有误", "invalid config.toml")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(e) => Err(tr!("无法读取 config.toml：{e}", "can't read config.toml: {e}")),
    }
}

fn native_rows(agent: Agent, dir: &str, home: &str, names: &[String]) -> Res<Vec<Row>> {
    let (project, global) = match agent {
        Agent::Claude => {
            let cfg = if home.is_empty() { PathBuf::from(env_home()).join(".claude.json") } else { Path::new(home).join(".claude.json") };
            (json_servers(&Path::new(dir).join(".mcp.json")), json_servers(&cfg))
        }
        Agent::Codex => {
            let h = if home.is_empty() { format!("{}/.codex", env_home()) } else { home.into() };
            (vec![], toml_servers(&Path::new(&h).join("config.toml")))
        }
        _ => return Ok(vec![]),
    };
    let cat = catalog_of(&native_config()?, names);
    Ok(rows(agent, &cat, &project, &global))
}

fn env_home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

fn expand(d: &str) -> String {
    match d.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", env_home()),
        None => d.to_string(),
    }
}

/// Only used by the native project editor, where transport descriptions are available.
fn catalog_of(t: &toml::Table, names: &[String]) -> Vec<(String, String)> {
    names
        .iter()
        .filter_map(|name| {
            let m = t.get("mcps")?.get(name)?;
            Some((name.clone(), m.get("description").and_then(|d| d.as_str()).unwrap_or("").to_string()))
        })
        .collect()
}

/// Export only native fields for this transport. Mount policy stays in config.toml.
fn entry_of(t: &toml::Table, name: &str) -> Option<serde_json::Value> {
    let def = t.get("mcps")?.get(name)?.as_table()?;
    let fields: &[&str] = if def.contains_key("url") { &["type", "url", "headers"] } else { &["type", "command", "args", "env", "cwd"] };
    let native: toml::Table = def.iter().filter(|(k, _)| fields.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    serde_json::to_value(native).ok()
}

/// `.mcp.json` after attaching on and detaching off (other keys and other MCPs left as they are). A name not in the catalog
/// goes in Err
fn applied(text: &str, cat: &toml::Table, on: &[String], off: &[String]) -> Result<String, String> {
    let mut doc: serde_json::Value = if text.trim().is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(text).map_err(|e| tr!("无法解析 .mcp.json:{e}", "can't parse .mcp.json: {e}"))?
    };
    let root = doc.as_object_mut().ok_or(t!(".mcp.json 不是 JSON 对象", ".mcp.json isn't an object"))?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or(t!(".mcp.json 的 mcpServers 不是 JSON 对象", "mcpServers in .mcp.json isn't an object"))?;
    for n in on {
        let e = entry_of(cat, n).ok_or_else(|| tr!("config.toml 的 [mcps] 中没有 {n}", "no {n} under [mcps] in config.toml"))?;
        servers.insert(n.clone(), e);
    }
    for n in off {
        servers.remove(n);
    }
    let mut out = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    out.push('\n');
    Ok(out)
}

/// ⏎ pressed in `M`: edit `.mcp.json` under dir, then tidy up (see `tidy`)
pub fn apply(dir: &str, on: &[String], off: &[String]) -> Outcome {
    let path = Path::new(dir).join(".mcp.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Outcome::Failed(tr!("无法读取 .mcp.json：{e}", "can't read .mcp.json: {e}")),
    };
    let new = match native_config().and_then(|cat| applied(&text, &cat, on, off)) {
        Ok(t) => t,
        Err(e) => return Outcome::Failed(tr!("MCP 未修改:{e}", "MCPs unchanged: {e}")),
    };
    if let Err(e) = aca_core::paths::write_atomic(&path, &new) {
        return Outcome::Failed(tr!("MCP 未修改:无法写入 {}:{e}", "MCPs unchanged: can't write {}: {e}", path.display()));
    }
    tidy(dir, !on.is_empty());
    let mut parts = vec![];
    if !on.is_empty() {
        parts.push(tr!("已挂载 {}", "attached {}", on.join(t!("、", ", "))));
    }
    if !off.is_empty() {
        parts.push(tr!("已卸载 {}", "detached {}", off.join(t!("、", ", "))));
    }
    parts.push(t!("重启后生效", "takes effect after a restart").into());
    Outcome::Done(parts.join(" · "))
}

/// The mcpServers names in a JSON file (.mcp.json / .claude.json), empty if unreadable
fn json_servers(p: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(p) else { return vec![] };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return vec![] };
    let mut names: Vec<String> = v.get("mcpServers").and_then(|m| m.as_object()).map(|o| o.keys().cloned().collect()).unwrap_or_default();
    names.sort();
    names
}

/// The names of `[mcp_servers.<name>]` in Codex's config.toml
fn toml_servers(p: &Path) -> Vec<String> {
    let t: toml::Table = std::fs::read_to_string(p).ok().and_then(|t| t.parse().ok()).unwrap_or_default();
    let mut names: Vec<String> = t.get("mcp_servers").and_then(|m| m.as_table()).map(|m| m.keys().cloned().collect()).unwrap_or_default();
    names.sort();
    names
}

/// The config dir the session actually uses. Running: CLAUDE_CONFIG_DIR / CODEX_HOME in the agent process (the same as the
/// `t` temporary terminal gets); stopped: the registered account's `home`. Can't tell = empty (each family's default dir)
pub(crate) fn home_of(s: &Session) -> String {
    let key = if s.agent == Agent::Codex { "CODEX_HOME" } else { "CLAUDE_CONFIG_DIR" };
    if !s.pane.is_empty()
        && let Some((_, d)) = crate::data::account_env(Some(s), s.pid, s.agent).into_iter().find(|(k, _)| k == key)
    {
        return expand(&d).trim_end_matches('/').to_string();
    }
    home_from_config(&aca_core::config::load(), &s.tool, &s.account)
}

fn home_from_config(cfg: &aca_core::config::Config, tool: &str, account: &str) -> String {
    let Ok((agent, _)) = aca_core::agent::resolve(cfg, tool) else { return String::new() };
    aca_core::agent::account(cfg, &*agent, account).map(|a| a.home).unwrap_or_default()
}

/// Inside the sandbox `dir` is mounted into, if any (see aca_core::sandbox)
fn git(dir: &str, args: &[&str]) -> Option<String> {
    let o = aca_core::sandbox::git(Path::new(dir), args, &[("GIT_OPTIONAL_LOCKS", "0")]).stderr(Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim_end_matches('\n').to_string())
}

/// The repo has this file (under version control): leave it alone, and don't write it into exclude
fn tracked(dir: &str, file: &str) -> bool {
    git(dir, &["ls-files", "--error-unmatch", "--", file]).is_some()
}

/// Tidy the project dir after attaching / detaching: if something was attached, write .mcp.json into the local exclude;
/// delete it if only an empty table is left; also delete an empty lock file (`.mcp.json.lock`, left by other tools)
pub fn tidy(dir: &str, attached: bool) {
    let json = Path::new(dir).join(".mcp.json");
    if attached {
        exclude(dir);
    }
    let empty = std::fs::read_to_string(&json).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).is_some_and(|v| {
        v.as_object().is_some_and(|o| o.len() == 1 && o.get("mcpServers").and_then(|m| m.as_object()).is_some_and(|m| m.is_empty()))
    });
    if empty && !tracked(dir, ".mcp.json") {
        let _ = std::fs::remove_file(&json);
    }
    let lock = Path::new(dir).join(".mcp.json.lock");
    if std::fs::metadata(&lock).is_ok_and(|m| m.is_file() && m.len() == 0) && !tracked(dir, ".mcp.json.lock") {
        let _ = std::fs::remove_file(&lock);
    }
}

/// Write .mcp.json (and the lock file) into this repo's local .git/info/exclude. Ones already ignored (global gitignore, the
/// repo's .gitignore) aren't written; the full path from the repo root is written, so a session registered in a subdirectory
/// only ignores that spot
fn exclude(dir: &str) {
    if tracked(dir, ".mcp.json") {
        return;
    }
    // check-ignore -q: exit code 0 when ignored
    let files: Vec<&str> =
        [".mcp.json", ".mcp.json.lock"].into_iter().filter(|f| git(dir, &["check-ignore", "-q", "--", f]).is_none()).collect();
    if files.is_empty() {
        return;
    }
    let (Some(path), Some(prefix)) = (git(dir, &["rev-parse", "--git-path", "info/exclude"]), git(dir, &["rev-parse", "--show-prefix"]))
    else {
        return;
    };
    let path = if Path::new(&path).is_absolute() { PathBuf::from(path) } else { Path::new(dir).join(path) };
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let add = exclude_lines(&text, &prefix, &files);
    if add.is_empty() {
        return;
    }
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let mut out = text;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&add);
    let _ = std::fs::write(&path, out);
}

/// The lines exclude still lacks (existing ones aren't written again)
fn exclude_lines(text: &str, prefix: &str, files: &[&str]) -> String {
    let want: Vec<String> = files.iter().map(|f| format!("/{prefix}{f}")).collect();
    let missing: Vec<&String> = want.iter().filter(|w| !text.lines().any(|l| l.trim() == w.as_str())).collect();
    if missing.is_empty() {
        return String::new();
    }
    let mut s = String::from("# aca: local MCP config\n");
    for m in missing {
        s.push_str(m);
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cat() -> Vec<(String, String)> {
        vec![("alpha".into(), "A".into()), ("beta".into(), "B".into()), ("gamma".into(), String::new())]
    }

    fn names(rows: &[Row]) -> Vec<(String, Kind, bool)> {
        rows.iter().map(|r| (r.name.clone(), r.kind, r.on)).collect()
    }

    #[test]
    fn claude_rows_toggle_the_catalog_and_only_list_the_rest() {
        let r = rows(Agent::Claude, &cat(), &["beta".into(), "own".into()], &["gamma".into(), "zeta".into()]);
        assert_eq!(
            names(&r),
            [
                ("alpha".into(), Kind::Project, false),
                ("beta".into(), Kind::Project, true),
                ("own".into(), Kind::Extra, true),
                // One already global gets no 「项目」 (project) row
                ("gamma".into(), Kind::Global, true),
                ("zeta".into(), Kind::Global, true),
            ]
        );
        assert_eq!(r[1].desc, "B");
    }

    #[test]
    fn question_mark_lists_space_and_apply_only_when_a_row_can_be_switched() {
        aca_core::i18n::with(aca_core::i18n::Lang::Zh, || {
            let t = Target { name: "c".into(), title: "c".into(), profile: "default".into(), id: "c".into() };
            let what = |v: &View| v.sheet().unwrap().iter().map(|k| k.key.to_string()).collect::<Vec<_>>();
            let v = View::new(t.clone(), "/p".into(), rows(Agent::Claude, &cat(), &[], &[]));
            assert_eq!(what(&v), ["空格", "⏎", "↑↓", "Esc"]);
            // Codex: every row read-only, no bar; ? has only moving and closing
            let v = View::new(t, "/p".into(), rows(Agent::Codex, &cat(), &[], &["alpha".into()]));
            assert_eq!(what(&v), ["↑↓", "Esc"]);
            assert!(v.sheet().unwrap()[1].what.contains("关闭"));
        });
    }

    #[test]
    fn codex_rows_are_all_read_only() {
        let r = rows(Agent::Codex, &cat(), &["beta".into()], &["alpha".into()]);
        assert_eq!(names(&r), [("alpha".into(), Kind::Global, true)]);
    }

    #[test]
    fn gateway_session_refresh_and_project_state() {
        aca_core::i18n::with(aca_core::i18n::Lang::Zh, || {
            for (state, expected) in
                [("fresh", "已挂载"), ("waiting_refresh", "等待工具刷新"), ("restart_required", "需重启会话 · aca restart x")]
            {
                let c = gateway::ClientView { session: "x".into(), refresh_state: state.into(), ..Default::default() };
                assert!(session_status(MountState::Committed, false, c.refresh(), "x").starts_with(expected));
            }
            let live: gateway::Status = serde_json::from_value(serde_json::json!({"clients":[],"servers":[
                {"name":"docs","scope":"project","project_root":"/b","process_state":"failed"},
                {"name":"docs","scope":"project","project_root":"/a","lazy":true,"schema_state":"valid"}
            ]}))
            .unwrap();
            let desc = |root| gateway_desc(Some(&live), "docs", "x", Some(Path::new(root)), "");
            assert!(desc("/a").contains("已缓存 · 尚未启动"));
            assert!(desc("/b").contains("已崩溃"));
            assert!(desc("/c").is_empty());
        });
    }

    #[test]
    fn gateway_edits_queue_only_changed_switches() {
        let t = Target { name: "c".into(), title: "c".into(), profile: "default".into(), id: "c".into() };
        let row = |name: &str, on, want| Row { name: name.into(), desc: String::new(), kind: Kind::Gateway, on, want };
        let mut view = View::session(t, "/unused".into(), String::new(), vec![row("a", true, false), row("b", false, false)], None);
        let mut fx = Fx::default();
        view.on_key(KeyEvent::from(KeyCode::Enter), &mut fx);
        assert_eq!(fx.job, Some(Job::SessionMcpOff { session: "c".into(), server: "a".into(), off: true }));
    }

    #[test]
    fn only_flipped_project_rows_are_applied() {
        let mut r = rows(Agent::Claude, &cat(), &["beta".into()], &["gamma".into()]);
        assert_eq!(changes(&r), (vec![], vec![]));
        r[0].want = true; // alpha attached
        r[1].want = false; // beta detached
        r[2].want = false; // a global one can't change; flipping it doesn't count
        assert_eq!(changes(&r), (vec!["alpha".to_string()], vec!["beta".to_string()]));
    }

    #[test]
    fn stopped_sessions_find_their_home_in_the_account() {
        let cfg = aca_core::config::parse(
            "[accounts.claude]\nteam = \"/acct/team/\"\n[accounts.codex]\ncx = { home = \"/homes/cx\", args = [\"-p\", \"x\"] }\n",
        );
        assert_eq!(home_from_config(&cfg, "claude", "team"), "/acct/team");
        assert_eq!(home_from_config(&cfg, "codex", "cx"), "/homes/cx");
        // An account given directly as a dir
        assert_eq!(home_from_config(&cfg, "claude", "/h/.x"), "/h/.x");
        // No account, an unknown account, opened as shell: each family's default
        assert_eq!(home_from_config(&cfg, "claude", ""), "");
        assert_eq!(home_from_config(&cfg, "claude", "nope"), "");
        assert_eq!(home_from_config(&cfg, "", ""), "");
    }

    #[test]
    fn attaching_writes_the_catalog_entry_and_keeps_everything_else() {
        let cat: toml::Table =
            "[mcps.web]\ncommand = \"npx\"\nargs = [\"-y\", \"web-mcp\"]\ndescription = \"搜网页\"\nenv = { KEY = \"k\" }\n\
                                [mcps.docs]\ntype = \"http\"\nurl = \"https://x/mcp\"\n"
                .parse()
                .unwrap();
        let v = |t: &str| serde_json::from_str::<serde_json::Value>(t).unwrap();
        // No file yet: created
        let got = applied("", &cat, &["web".into()], &[]).unwrap();
        assert_eq!(v(&got), serde_json::json!({"mcpServers": {"web": {"command": "npx", "args": ["-y", "web-mcp"], "env": {"KEY": "k"}}}}));
        assert!(got.ends_with("}\n"));
        // Hand-written MCPs and other keys stay; detached ones are removed
        let had = r#"{"other": 1, "mcpServers": {"own": {"command": "x"}, "web": {"command": "old"}}}"#;
        let got = applied(had, &cat, &["docs".into()], &["web".into()]).unwrap();
        assert_eq!(
            v(&got),
            serde_json::json!({"other": 1, "mcpServers": {"own": {"command": "x"}, "docs": {"type": "http", "url": "https://x/mcp"}}})
        );
        // Not in the catalog, or a broken file: nothing touched, and it says why
        assert!(applied(had, &cat, &["nope".into()], &[]).unwrap_err().contains("nope"));
        assert!(applied("{", &cat, &[], &["web".into()]).unwrap_err().contains("无法解析"));
        assert!(applied("[]", &cat, &[], &[]).unwrap_err().contains("不是 JSON 对象"));
    }

    #[test]
    fn native_entries_export_only_fields_for_the_selected_transport() {
        let cat: toml::Table = r#"
            [mcps.cli]
            type = "stdio"
            command = "x"
            args = ["a"]
            env = { A = "b" }
            cwd = "/p"
            headers = { nope = "x" }
            via = "gateway"
            agents = ["claude"]
            idle_minutes = 4
            global = true
            [mcps.web]
            type = "sse"
            url = "https://example.org"
            headers = { Key = "v" }
            command = "ignore"
            env = { A = "ignore" }
            scope = "project"
            lazy = true
            extra = 1
        "#
        .parse()
        .unwrap();
        assert_eq!(
            entry_of(&cat, "cli").unwrap(),
            serde_json::json!({"type":"stdio","command":"x","args":["a"],"env":{"A":"b"},"cwd":"/p"})
        );
        assert_eq!(entry_of(&cat, "web").unwrap(), serde_json::json!({"type":"sse","url":"https://example.org","headers":{"Key":"v"}}));
    }

    #[test]
    fn catalog_reads_mcps_with_descriptions() {
        let text = "[mcps.zed]\ncommand = \"x\"\n[mcps.abc]\ncommand = \"y\"\ndescription = \"hi\"\n";
        let names: Vec<_> = aca_core::config::parse(text).mcps.into_keys().collect();
        let t = text.parse().unwrap();
        assert_eq!(catalog_of(&t, &names), [("abc".to_string(), "hi".to_string()), ("zed".to_string(), String::new())]);
        assert_eq!(catalog_of(&t, &names[..1]), [("abc".to_string(), "hi".to_string())]);
    }

    #[test]
    fn exclude_adds_only_missing_lines_anchored_at_the_repo_root() {
        let both = [".mcp.json", ".mcp.json.lock"];
        let add = exclude_lines("*.log\n", "sub/dir/", &both);
        assert_eq!(add, "# aca: local MCP config\n/sub/dir/.mcp.json\n/sub/dir/.mcp.json.lock\n");
        assert_eq!(exclude_lines("/.mcp.json\n /.mcp.json.lock \n", "", &both), "");
        assert_eq!(exclude_lines("/.mcp.json\n", "", &both), "# aca: local MCP config\n/.mcp.json.lock\n");
        assert_eq!(exclude_lines("", "", &[".mcp.json.lock"]), "# aca: local MCP config\n/.mcp.json.lock\n");
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aca-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tidy_removes_an_emptied_config_and_the_lock_but_keeps_real_ones() {
        let d = scratch("tidy");
        let s = d.to_str().unwrap();
        std::fs::write(d.join(".mcp.json"), "{\n  \"mcpServers\": {}\n}\n").unwrap();
        std::fs::write(d.join(".mcp.json.lock"), "").unwrap();
        tidy(s, false);
        assert!(!d.join(".mcp.json").exists() && !d.join(".mcp.json.lock").exists());
        // Still attached / with other keys: not deleted
        std::fs::write(d.join(".mcp.json"), r#"{"mcpServers":{"a":{}}}"#).unwrap();
        tidy(s, false);
        assert!(d.join(".mcp.json").exists());
        std::fs::write(d.join(".mcp.json"), r#"{"mcpServers":{},"other":1}"#).unwrap();
        tidy(s, false);
        assert!(d.join(".mcp.json").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tidy_writes_the_local_exclude_in_a_repo_and_leaves_tracked_files_alone() {
        let d = scratch("git");
        let s = d.to_str().unwrap();
        if git(s, &["init", "-q"]).is_none() {
            return; // no git, no test
        }
        // Unaffected by this machine's global gitignore
        git(s, &["config", "core.excludesFile", "/dev/null"]).unwrap();
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let sub = d.join("sub");
        std::fs::write(sub.join(".mcp.json"), r#"{"mcpServers":{"a":{}}}"#).unwrap();
        tidy(sub.to_str().unwrap(), true);
        let ex = std::fs::read_to_string(d.join(".git/info/exclude")).unwrap();
        assert!(ex.contains("/sub/.mcp.json\n") && ex.contains("/sub/.mcp.json.lock\n"), "{ex}");
        assert_eq!(git(s, &["status", "--porcelain"]).unwrap(), "");
        // Attaching again doesn't write it twice
        tidy(sub.to_str().unwrap(), true);
        assert_eq!(std::fs::read_to_string(d.join(".git/info/exclude")).unwrap(), ex);
        // Already in the repo: not deleted even when emptied
        std::fs::write(d.join(".mcp.json"), "{\"mcpServers\":{}}").unwrap();
        git(s, &["add", ".mcp.json"]).unwrap();
        tidy(s, false);
        assert!(d.join(".mcp.json").exists());
        // Already ignored by the repo's .gitignore: not written into exclude
        let d2 = scratch("ignored");
        let s2 = d2.to_str().unwrap();
        git(s2, &["init", "-q"]).unwrap();
        git(s2, &["config", "core.excludesFile", "/dev/null"]).unwrap();
        std::fs::write(d2.join(".gitignore"), ".mcp.json\n").unwrap();
        std::fs::write(d2.join(".mcp.json"), r#"{"mcpServers":{"a":{}}}"#).unwrap();
        tidy(s2, true);
        let ex = std::fs::read_to_string(d2.join(".git/info/exclude")).unwrap();
        assert!(!ex.contains("/.mcp.json\n") && ex.contains("/.mcp.json.lock\n"), "{ex}");
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&d2);
    }
}
