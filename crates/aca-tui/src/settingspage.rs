//! Responsive two-column visual settings page (`^S` / `,`).
//!
//! Reuses the `plugins.rs` split-pane layout (`SPLIT_W=76`, `DIVIDER`, `flat`, `pad`, `scroll`)
//! and `plugtune::Detail` inline editing paradigm:
//! - Left column: 8 fixed categories plus a conditional `⚠ Problems` entry when diagnostics exist.
//! - Right column: structured controls covering all 13 fixed `config.toml` sections, high-frequency
//!   tool switches (`claude.mod`, `codex.hook_trust`), integrated `with_setting` feature rows
//!   (`TrustRow`, `ModRow`, `Channels`, custom rows), and 5 dynamic map summaries with subpage
//!   jumps (`a` / `P` / `M`) and section-targeted `$EDITOR` jumps (`e`).
//! - Narrow screens (`< SPLIT_W`): stack categories above items when focusing the left pane, or
//!   show items full width when focusing the right pane.

use std::cell::Cell;
use std::collections::BTreeSet;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use aca_core::config::{self, Config, Remote};
use aca_core::i18n::{Lang, Tr};
use aca_core::{t, tr};
use aca_records::agent::Agent;
use aca_records::words;

use crate::kit::{clip, dim, esc_hint, key_style, keys_line, keys_line_help, modal_title, spread, wrap_width};
use crate::overlay::kit::picked;
use crate::plugins::{DIVIDER, SPLIT_W, flat, pad, scroll};
use crate::theme;

/// Data-driven UI language choices (keeps `Lang` enum untouched for future locale additions).
pub const LANG_CHOICES: &[&str] = &["zh", "en"];
const BACKEND_CHOICES: &[&str] = &["auto", "tmux", "rex", "tern"];
const EFFORT_CHOICES: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const REMOTE_CHOICES: &[&str] = &["auto", "yes", "no"];
const INBOX_EVENTS: &[&str] = &["done", "failed", "exited", "waiting", "all"];

const INPUT_MAX: usize = 512;
const HINT_MAX: usize = 4;
const LEAST_ROWS: usize = 22;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Cat,
    Item,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cat {
    Appearance,
    Env,
    Automation,
    Router,
    Keys,
    LoginContext,
    ToolsChannels,
    Catalogs,
    Problems,
}

impl Cat {
    pub fn name(self) -> &'static str {
        match self {
            Cat::Appearance => t!("外观与界面", "Appearance & UI"),
            Cat::Env => t!("目录与环境", "Directories & Backend"),
            Cat::Automation => t!("自动化与闲置", "Automation & Idle"),
            Cat::Router => t!("Router 排班", "Router Shifts"),
            Cat::Keys => t!("快捷键", "Hotkeys"),
            Cat::LoginContext => t!("登录与上下文", "Login & Context"),
            Cat::ToolsChannels => t!("常用工具与渠道", "Tools & Channels"),
            Cat::Catalogs => t!("账号・插件・目录", "Accounts & Catalogs"),
            Cat::Problems => t!("错误项", "Problems"),
        }
    }
}

/// Snapshot of a feature-injected row (`App::with_setting`).
#[derive(Clone, Debug)]
pub struct ExtraRow {
    pub index: usize,
    pub key: char,
    pub name: &'static str,
    pub value: Vec<Span<'static>>,
    pub mark: &'static str,
}

/// Identifies a single row inside a category.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Theme,
    Lang,
    Ime,
    UiMenuHide,
    GroupDir,
    ScratchDir,
    BackendKind,
    TrustFolder,
    IdleStopAfter,
    IdleHistoryAfter,
    InboxNotify(usize),
    RouterTool,
    RouterModel,
    RouterEffort,
    RouterIdle,
    RouterCompactAt,
    KeysNext,
    KeysRef,
    LoginRemote,
    LoginBrowsers,
    ContextEnabled,
    ContextPresets,
    ContextTools,
    ContextTern,
    ContextTmux,
    ContextRex,
    ContextDefault,
    ContextExtra,
    ClaudeMod,
    CodexHookTrust,
    ProgramStatus,
    Extra(usize),
    AccountsMap,
    PluginsPage,
    SkillsMap,
    McpsMap,
    ToolsMap,
    SandboxMap,
    EditConfig,
}

#[derive(Clone, Debug)]
pub struct InlineEdit {
    pub item: Item,
    pub text: String,
    pub err: Option<String>,
}

/// High-level action requested by the settings page for `App` to execute.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    None,
    Close,
    OpenSheet,
    OpenThemes,
    OpenAccounts,
    OpenPlugins,
    OpenMounts,
    OpenPromptGroupDir(String),
    OpenPromptScratchDir(String),
    OpenEditor(Option<&'static str>),
    RunExtra(usize),
    SetLang(Lang),
    SetIme(bool),
    SetValue {
        section: &'static str,
        key: &'static str,
        value: toml::Value,
        flash: Option<String>,
        keys_changed: bool,
    },
    UnsetValues {
        targets: Vec<(&'static str, &'static str)>,
        flash: Option<String>,
        keys_changed: bool,
        refresh_list: bool,
    },
    Flash(String),
}

/// Parsed snapshot of `config.toml` values displayed by the settings page.
///
/// Each section is parsed independently from the raw `toml::Table` so a type error in one section
/// (e.g. `[trust] folder = 1`) never resets unrelated healthy sections to defaults.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub cfg: Config,
    pub file_malformed: bool,
    pub file_io_err: Option<String>,
    pub bad_sections: BTreeSet<&'static str>,
    pub backend_kind: Option<String>,
    pub ui_menu: Vec<String>,
    pub ui_hide: Vec<String>,
    pub raw_keys_next: Option<String>,
    pub raw_keys_ref: Option<String>,
    pub raw_context_extra_multiline: bool,
    pub context_presets_set: bool,
    pub context_tools_set: bool,
    pub skills_count: usize,
    pub mcps_count: usize,
    pub tools_count: usize,
    pub sandbox_count: usize,
}

fn parse_section<T: serde::de::DeserializeOwned + Default>(
    table: &toml::Table,
    name: &'static str,
    bad: &mut BTreeSet<&'static str>,
) -> T {
    let Some(val) = table.get(name) else {
        return T::default();
    };
    match val.clone().try_into::<T>() {
        Ok(parsed) => parsed,
        Err(_) => {
            bad.insert(name);
            T::default()
        }
    }
}

fn can_edit_csv_list(items: &[String]) -> bool {
    items.iter().all(|s| !s.is_empty() && !s.contains(',') && s.trim() == s.as_str())
}

/// Mirrors `modrow::ModRow::not_carried` using the reliable per-section `[tools.claude]` snapshot
/// so Claude mod compatibility notices remain accurate even when another section fails `config::load()`.
fn claude_mod_not_carried(tool: Option<&config::Tool>) -> Option<(String, String)> {
    if tool.is_some_and(|t| !t.cmd.is_empty()) {
        return Some((
            t!("已自定义命令", "custom command").into(),
            t!("已自定义命令,mod 不生效", "a custom command is set; the mod has no effect").into(),
        ));
    }
    match aca_core::agent::claude_mod::verdict() {
        Some(v) if !v.ok => {
            Some((format!("Claude {}", v.build), tr!("Claude {} 未加载 mod:{}", "Claude {} won't load the mod: {}", v.build, v.why)))
        }
        _ => None,
    }
}

impl Snapshot {
    pub fn from_read(res: Result<&str, &str>) -> Self {
        match res {
            Ok(text) => Self::from_text(text),
            Err(err) => Self { file_io_err: Some(err.to_string()), ..Self::default() },
        }
    }

    pub fn from_text(text: &str) -> Self {
        let Ok(table) = text.parse::<toml::Table>() else {
            return Self { file_malformed: true, ..Self::default() };
        };
        let mut bad_sections = BTreeSet::new();
        let mut cfg = Config {
            trust: parse_section(&table, "trust", &mut bad_sections),
            idle: parse_section(&table, "idle", &mut bad_sections),
            inbox: parse_section(&table, "inbox", &mut bad_sections),
            router: parse_section(&table, "router", &mut bad_sections),
            keys: parse_section(&table, "keys", &mut bad_sections),
            login: parse_section(&table, "login", &mut bad_sections),
            context: parse_section(&table, "context", &mut bad_sections),
            ..Config::default()
        };
        if let Some(idle_tbl) = table.get("idle").and_then(toml::Value::as_table) {
            if idle_tbl.get("stop_after").is_some_and(|v| !v.is_str()) {
                bad_sections.insert("idle.stop_after");
            }
            if idle_tbl.get("history_after").is_some_and(|v| !v.is_str())
                || (idle_tbl.get("history_after").is_none() && idle_tbl.get("remove_after").is_some_and(|v| !v.is_str()))
            {
                bad_sections.insert("idle.history_after");
            }
        }
        if let Some(r_tbl) = table.get("router").and_then(toml::Value::as_table) {
            if r_tbl.get("tool").is_some_and(|v| !v.is_str()) {
                bad_sections.insert("router.tool");
            }
            if r_tbl.get("model").is_some_and(|v| !v.is_str()) {
                bad_sections.insert("router.model");
            }
            if r_tbl.get("effort").is_some_and(|v| !v.is_str()) {
                bad_sections.insert("router.effort");
            }
            if r_tbl.get("idle").is_some_and(|v| !v.is_str()) {
                bad_sections.insert("router.idle");
            }
            if r_tbl.get("compact_at").is_some_and(|v| !v.is_integer() && !v.is_str()) {
                bad_sections.insert("router.compact_at");
            }
        }
        let backend_kind = match table.get("backend") {
            None => None,
            Some(val) => match val.as_table() {
                Some(tbl) => match tbl.get("kind") {
                    None => None,
                    Some(toml::Value::String(s)) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
                    Some(_) => {
                        bad_sections.insert("backend");
                        None
                    }
                },
                None => {
                    bad_sections.insert("backend");
                    None
                }
            },
        };
        let mut tools_count = 0usize;
        if let Some(t_val) = table.get("tools") {
            if let Some(t_tbl) = t_val.as_table() {
                tools_count = t_tbl.len();
                for (name, val) in t_tbl {
                    match val.clone().try_into::<config::Tool>() {
                        Ok(tool) => {
                            cfg.tools.insert(name.clone(), tool);
                        }
                        Err(_) => {
                            if name == "claude" {
                                bad_sections.insert("tools.claude");
                            } else if name == "codex" {
                                bad_sections.insert("tools.codex");
                            }
                        }
                    }
                }
            } else {
                bad_sections.insert("tools.claude");
                bad_sections.insert("tools.codex");
            }
        }
        let skills_count = table.get("skills").and_then(toml::Value::as_table).map_or(0, toml::Table::len);
        let mcps_count = table.get("mcps").and_then(toml::Value::as_table).map_or(0, toml::Table::len);
        let sandbox_count = table.get("sandbox").and_then(toml::Value::as_table).map_or(0, toml::Table::len);
        let context_tbl = table.get("context").and_then(toml::Value::as_table);
        let context_presets_set = context_tbl.is_some_and(|t| t.contains_key("presets"));
        let context_tools_set = context_tbl.is_some_and(|t| t.contains_key("tools"));
        let ui_menu = crate::config::list_in(text, "ui", "menu");
        let ui_hide = crate::config::list_in(text, "ui", "hide");
        let raw_keys_next = cfg.keys.next.clone();
        let raw_keys_ref = cfg.keys.refer.clone();
        let raw_context_extra_multiline = cfg.context.extra.contains('\n');
        Self {
            cfg,
            file_malformed: false,
            file_io_err: None,
            bad_sections,
            backend_kind,
            ui_menu,
            ui_hide,
            raw_keys_next,
            raw_keys_ref,
            raw_context_extra_multiline,
            context_presets_set,
            context_tools_set,
            skills_count,
            mcps_count,
            tools_count,
            sandbox_count,
        }
    }
}

/// Responsive two-column settings page state.
#[derive(Clone, Debug)]
pub struct SettingsPage {
    pub focus: Focus,
    pub cat: Cat,
    pub sel_item: usize,
    pub problem_scroll: usize,
    problem_max: Cell<usize>,
    problem_page: Cell<usize>,
    pub editing: Option<InlineEdit>,
    pub raw_toml: String,
    pub snap: Snapshot,
    pub theme: String,
    pub lang: Lang,
    pub ime: bool,
    pub group_dir: String,
    pub scratch_dir: String,
    pub bad: Vec<String>,
    pub accts: Vec<crate::accounts::Account>,
    pub extra: Vec<ExtraRow>,
}

impl SettingsPage {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        focus: Focus,
        cat: Cat,
        sel_item: usize,
        raw_toml_res: Result<String, String>,
        theme: String,
        lang: Lang,
        ime: bool,
        group_dir: String,
        scratch_dir: String,
        bad: Vec<String>,
        accts: Vec<crate::accounts::Account>,
        extra: Vec<ExtraRow>,
    ) -> Self {
        let (raw_toml, snap) = match raw_toml_res {
            Ok(text) => {
                let snap = Snapshot::from_text(&text);
                (text, snap)
            }
            Err(err) => (String::new(), Snapshot::from_read(Err(&err))),
        };
        let mut s = Self {
            focus,
            cat,
            sel_item,
            problem_scroll: 0,
            problem_max: Cell::new(0),
            problem_page: Cell::new(0),
            editing: None,
            raw_toml,
            snap,
            theme,
            lang,
            ime,
            group_dir,
            scratch_dir,
            bad,
            accts,
            extra,
        };
        s.clamp();
        s
    }

    pub fn typing(&self) -> bool {
        self.editing.is_some()
    }

    pub fn cats(&self) -> Vec<Cat> {
        let mut v = vec![
            Cat::Appearance,
            Cat::Env,
            Cat::Automation,
            Cat::Router,
            Cat::Keys,
            Cat::LoginContext,
            Cat::ToolsChannels,
            Cat::Catalogs,
        ];
        if !self.bad.is_empty() {
            v.push(Cat::Problems);
        }
        v
    }

    pub fn extra_by_key(&self, key: char) -> Option<&ExtraRow> {
        self.extra.iter().find(|r| r.key == key && !r.value.is_empty())
    }

    /// Items belonging to `cat`, in display order.
    pub fn items_of(&self, cat: Cat) -> Vec<Item> {
        match cat {
            Cat::Appearance => {
                let mut v = vec![Item::Theme, Item::Lang];
                if cfg!(target_os = "macos") {
                    v.push(Item::Ime);
                }
                v.push(Item::UiMenuHide);
                v
            }
            Cat::Env => vec![Item::GroupDir, Item::ScratchDir, Item::BackendKind],
            Cat::Automation => {
                let mut v = vec![Item::TrustFolder, Item::IdleStopAfter, Item::IdleHistoryAfter];
                v.extend((0..INBOX_EVENTS.len()).map(Item::InboxNotify));
                v
            }
            Cat::Router => vec![Item::RouterTool, Item::RouterModel, Item::RouterEffort, Item::RouterIdle, Item::RouterCompactAt],
            Cat::Keys => vec![Item::KeysNext, Item::KeysRef],
            Cat::LoginContext => vec![
                Item::LoginRemote,
                Item::LoginBrowsers,
                Item::ContextEnabled,
                Item::ContextPresets,
                Item::ContextTools,
                Item::ContextTern,
                Item::ContextTmux,
                Item::ContextRex,
                Item::ContextDefault,
                Item::ContextExtra,
            ],
            Cat::ToolsChannels => {
                let mut v = vec![Item::ClaudeMod, Item::CodexHookTrust, Item::ProgramStatus];
                for row in &self.extra {
                    // `'f'` (TrustRow) and `'m'` (ModRow) are integrated natively without duplicate rows.
                    if matches!(row.key, 'f' | 'm') || row.value.is_empty() {
                        continue;
                    }
                    v.push(Item::Extra(row.index));
                }
                v
            }
            Cat::Catalogs => vec![
                Item::AccountsMap,
                Item::PluginsPage,
                Item::SkillsMap,
                Item::McpsMap,
                Item::ToolsMap,
                Item::SandboxMap,
                Item::EditConfig,
            ],
            Cat::Problems => vec![],
        }
    }

    pub fn cur_items(&self) -> Vec<Item> {
        self.items_of(self.cat)
    }

    pub fn cur_item(&self) -> Option<Item> {
        self.cur_items().get(self.sel_item).copied()
    }

    pub fn clamp(&mut self) {
        let cats = self.cats();
        if !cats.contains(&self.cat) {
            self.cat = Cat::Appearance;
            self.sel_item = 0;
            self.problem_scroll = 0;
        }
        let items = self.cur_items();
        if items.is_empty() {
            self.sel_item = 0;
            if self.cat == Cat::Problems && self.bad.is_empty() {
                self.focus = Focus::Cat;
                self.problem_scroll = 0;
            }
        } else {
            self.sel_item = self.sel_item.min(items.len() - 1);
        }
    }

    pub fn select_item(&mut self, cat: Cat, item: Item) {
        self.cat = cat;
        self.focus = Focus::Item;
        self.sel_item = self.items_of(cat).iter().position(|&it| it == item).unwrap_or(0);
    }

    fn point_item(&mut self, cat: Cat, item: Item) {
        self.cat = cat;
        self.sel_item = self.items_of(cat).iter().position(|&it| it == item).unwrap_or(0);
    }

    /// Re-parses the in-memory `raw_toml` mirror after a successful in-page write/unset so tests
    /// using fake `config_set`/`config_unset` immediately reflect the new value without touching disk.
    pub fn mirror_set(&mut self, section: &str, key: &str, value: &toml::Value) {
        if let Some(next) = crate::config::with_value(&self.raw_toml, section, key, value) {
            self.raw_toml = next;
            self.snap = Snapshot::from_text(&self.raw_toml);
        }
    }

    pub fn mirror_unset(&mut self, section: &str, key: &str) {
        if let Some(segs) = config::edit::parse_section_path(section) {
            let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
            if let Ok(next) = config::edit::unset_value(&self.raw_toml, &refs, key) {
                self.raw_toml = next;
                self.snap = Snapshot::from_text(&self.raw_toml);
            }
        }
    }

    /// Shortcut key bound to an item, if any.
    pub fn item_key(&self, item: Item) -> Option<char> {
        match item {
            Item::Theme => Some('t'),
            Item::Lang => Some('u'),
            Item::Ime => Some('i'),
            Item::UiMenuHide => Some('n'),
            Item::GroupDir => Some('p'),
            Item::ScratchDir => Some('s'),
            Item::TrustFolder => Some('f'),
            Item::ClaudeMod => Some('m'),
            Item::AccountsMap => Some('a'),
            Item::PluginsPage => Some('P'),
            Item::SkillsMap => None,
            Item::McpsMap => Some('M'),
            Item::EditConfig => Some('e'),
            Item::Extra(idx) => self.extra.iter().find(|r| r.index == idx && !r.value.is_empty()).map(|r| r.key),
            _ => None,
        }
    }

    pub fn item_name(&self, item: Item) -> String {
        match item {
            Item::Theme => t!("主题", "theme").into(),
            Item::Lang => t!("语言", "language").into(),
            Item::Ime => t!("自动切英文", "auto English input").into(),
            Item::UiMenuHide => t!("工具菜单 (menu / hide)", "tool menu (menu / hide)").into(),
            Item::GroupDir => t!("新分组目录", "new group directory").into(),
            Item::ScratchDir => t!("随手问目录", "scratch directory").into(),
            Item::BackendKind => t!("后端 (backend.kind)", "backend (backend.kind)").into(),
            Item::TrustFolder => self.extra_by_key('f').map_or(t!("自动信任目录", "auto-trust folders"), |r| r.name).into(),
            Item::IdleStopAfter => t!("空闲停止 (stop_after)", "idle stop (stop_after)").into(),
            Item::IdleHistoryAfter => t!("移入历史 (history_after)", "history move (history_after)").into(),
            Item::InboxNotify(i) => tr!("通知事件 · {}", "inbox notify · {}", INBOX_EVENTS[i]),
            Item::RouterTool => t!("默认工具 (tool)", "default tool (tool)").into(),
            Item::RouterModel => t!("默认模型 (model)", "default model (model)").into(),
            Item::RouterEffort => t!("思考档位 (effort)", "effort level (effort)").into(),
            Item::RouterIdle => t!("换班时限 (idle)", "shift idle (idle)").into(),
            Item::RouterCompactAt => t!("压缩阈值 (compact_at)", "compact at (compact_at)").into(),
            Item::KeysNext => t!("下一个待处理 (next)", "next waiting (next)").into(),
            Item::KeysRef => t!("插入引用 (ref)", "insert reference (ref)").into(),
            Item::LoginRemote => t!("远程登录 (remote)", "remote login (remote)").into(),
            Item::LoginBrowsers => t!("浏览器列表 (browsers)", "browsers list (browsers)").into(),
            Item::ContextEnabled => t!("启用上下文 (enabled)", "enable context (enabled)").into(),
            Item::ContextPresets => t!("内置模板 (presets)", "built-in presets (presets)").into(),
            Item::ContextTools => t!("生效工具 (tools)", "target tools (tools)").into(),
            Item::ContextTern => t!("Tern 覆写 (tern)", "Tern override (tern)").into(),
            Item::ContextTmux => t!("tmux 覆写 (tmux)", "tmux override (tmux)").into(),
            Item::ContextRex => t!("Rex 覆写 (rex)", "Rex override (rex)").into(),
            Item::ContextDefault => t!("默认覆写 (default)", "default override (default)").into(),
            Item::ContextExtra => t!("追加文案 (extra)", "extra text (extra)").into(),
            Item::ClaudeMod => self.extra_by_key('m').map_or("Claude mod", |r| r.name).into(),
            Item::CodexHookTrust => t!("Codex 跳过 hook 确认", "Codex hook_trust").into(),
            Item::ProgramStatus => t!("中转状态 (program_status)", "relay status (program_status)").into(),
            Item::Extra(idx) => self.extra.iter().find(|r| r.index == idx).map_or("", |r| r.name).into(),
            Item::AccountsMap => t!("账号 [accounts.*]", "accounts [accounts.*]").into(),
            Item::PluginsPage => t!("插件 plugins.toml", "plugins (plugins.toml)").into(),
            Item::SkillsMap => t!("技能 [skills.*]", "skills [skills.*]").into(),
            Item::McpsMap => t!("MCP [mcps.*]", "MCP [mcps.*]").into(),
            Item::ToolsMap => t!("工具定义 [tools.*]", "tools [tools.*]").into(),
            Item::SandboxMap => t!("特殊环境 [sandbox.*]", "sandboxes [sandbox.*]").into(),
            Item::EditConfig => "config.toml".into(),
        }
    }

    fn item_section(item: Item) -> Option<&'static str> {
        match item {
            Item::Theme => Some("theme"),
            Item::Lang | Item::UiMenuHide => Some("ui"),
            Item::Ime => Some("ime"),
            Item::GroupDir => Some("new_group"),
            Item::ScratchDir => Some("scratch"),
            Item::BackendKind => Some("backend"),
            Item::TrustFolder => Some("trust"),
            Item::IdleStopAfter | Item::IdleHistoryAfter => Some("idle"),
            Item::InboxNotify(_) => Some("inbox"),
            Item::RouterTool | Item::RouterModel | Item::RouterEffort | Item::RouterIdle | Item::RouterCompactAt => Some("router"),
            Item::KeysNext | Item::KeysRef => Some("keys"),
            Item::LoginRemote | Item::LoginBrowsers => Some("login"),
            Item::ContextEnabled
            | Item::ContextPresets
            | Item::ContextTools
            | Item::ContextTern
            | Item::ContextTmux
            | Item::ContextRex
            | Item::ContextDefault
            | Item::ContextExtra => Some("context"),
            Item::ClaudeMod => Some("tools.claude"),
            Item::CodexHookTrust => Some("tools.codex"),
            Item::ProgramStatus | Item::ToolsMap => Some("tools"),
            Item::AccountsMap => Some("accounts"),
            Item::SkillsMap => Some("skills"),
            Item::McpsMap => Some("mcps"),
            Item::SandboxMap => Some("sandbox"),
            Item::PluginsPage | Item::EditConfig | Item::Extra(_) => None,
        }
    }

    fn item_hint(&self, item: Item) -> String {
        match item {
            Item::Theme => t!(
                "配色方案（[theme] name）。回车整屏预览；- 恢复默认 latte；ACA_THEME 优先。",
                "Color theme ([theme] name). Enter previews full screen; - resets to latte; ACA_THEME wins."
            )
            .into(),
            Item::Lang => t!(
                "界面语言（[ui] lang，可选 zh / en）。回车立即切换；- 恢复默认英文；ACA_LANG 优先。",
                "Interface language ([ui] lang: zh / en). Enter switches on the spot; - resets to English; ACA_LANG wins."
            )
            .into(),
            Item::Ime => t!(
                "macOS 回到列表时自动切换英文输入法（[ime] auto）。- 恢复默认开启；ACA_IME 优先。",
                "Auto-switch to English input on macOS when back on the list ([ime] auto). - resets to on; ACA_IME wins."
            )
            .into(),
            Item::UiMenuHide => t!(
                "控制 n 菜单的顺序与隐藏项（[ui] menu / hide）。可按 a 在账号页排序，或按回车 / e 跳至 [ui] 编辑。",
                "Controls order and hidden entries in the n menu ([ui] menu / hide). Reorder on accounts (a), or press Enter / e to edit [ui]."
            )
            .into(),
            Item::GroupDir => t!(
                "新分组的默认路径（[new_group] default_path）。回车输入（支持 Tab 补全）；- 恢复默认。",
                "Default directory for new groups ([new_group] default_path). Enter to edit (Tab completes); - resets to default."
            )
            .into(),
            Item::ScratchDir => t!(
                "随手问会话的工作目录（[scratch] dir）。回车设置；- 删除该键并停用随手问分组。",
                "Working directory for scratch sessions ([scratch] dir). Enter to set; - unsets the key to disable."
            )
            .into(),
            Item::BackendKind => t!(
                "会话后端（[backend] kind：auto / tmux / rex / tern）。修改后需按 ^L 重启界面生效；环境变量 ACA_BACKEND 优先。",
                "Session backend ([backend] kind: auto / tmux / rex / tern). Press ^L to restart after changing; ACA_BACKEND overrides it."
            )
            .into(),
            Item::TrustFolder => t!(
                "启动 Claude / Codex 时自动确认「是否信任目录」（[trust] folder）。回车开关；- 删除该键恢复默认关闭。",
                "Auto-answer \"trust this folder?\" for Claude / Codex ([trust] folder). Enter toggles; - unsets back to off."
            )
            .into(),
            Item::IdleStopAfter => t!(
                "普通会话空闲多久自动停止（[idle] stop_after，默认 3d）。支持 30m、3h、1d、1h30m 或 never；- 恢复默认 3d。",
                "Stop idle sessions after this span ([idle] stop_after, default 3d). Write 30m, 3h, 1d, 1h30m or never; - resets to 3d."
            )
            .into(),
            Item::IdleHistoryAfter => t!(
                "已停止会话多久移入历史（[idle] history_after，默认 5d；兼容旧键 remove_after）。按 - 会同时清除 history_after 与旧键 remove_after。",
                "Move stopped sessions to History after this span ([idle] history_after, default 5d; accepts legacy remove_after). - clears both history_after and legacy remove_after."
            )
            .into(),
            Item::InboxNotify(i) => tr!(
                "worker 委托通知事件（[inbox] notify）：开关「{}」。all 表示全部事件；- 删除该键恢复不通知。",
                "Worker delegation notices ([inbox] notify): toggle \"{}\". all enables every event; - unsets back to none.",
                INBOX_EVENTS[i]
            ),
            Item::RouterTool => t!(
                "默认 router 工具（[router] tool，支持 tool 或 tool:account）。解析出的工具种类仅支持 claude / codex / agy；- 恢复默认。",
                "Default router tool ([router] tool, accepts tool or tool:account). Resolved kind must be claude / codex / agy; - resets."
            )
            .into(),
            Item::RouterModel => t!(
                "router 下一班启动使用的模型（[router] model，默认 sonnet）。- 恢复默认。",
                "Model used for the next router shift ([router] model, default sonnet). - resets to default."
            )
            .into(),
            Item::RouterEffort => t!(
                "router 思考档位（[router] effort：low / medium / high / xhigh / max，默认 high）。- 恢复默认。",
                "Router reasoning effort ([router] effort: low / medium / high / xhigh / max, default high). - resets."
            )
            .into(),
            Item::RouterIdle => t!(
                "Claude router 空闲换班时限（[router] idle，默认 1h；写 never 关闭空闲停止）。- 恢复默认 1h。",
                "Idle shift limit for Claude routers ([router] idle, default 1h; never disables). - resets to 1h."
            )
            .into(),
            Item::RouterCompactAt => t!(
                "上下文达到窗口该百分比时标记「需压缩」（[router] compact_at，0–100，默认 50；0 = 不标）。- 恢复默认 50。",
                "Mark sessions for compacting at this context window percentage ([router] compact_at, 0–100, default 50; 0 = off). - resets."
            )
            .into(),
            Item::KeysNext => t!(
                "tmux 中跳往下一个待处理会话的快捷键（[keys] next，默认 C-M-n）。输入空字符串 \"\" 表示显式解绑；按 - 删除该键恢复默认。",
                "Tmux hotkey for next waiting session ([keys] next, default C-M-n). Enter empty \"\" to unbind; press - to restore default."
            )
            .into(),
            Item::KeysRef => t!(
                "插入会话引用的快捷键（[keys] ref，默认 prefix b）。输入 \"\" 解绑，- 恢复默认；若设为 C-s 会由参考模式优先拦截 ^S，仍可用主列表 , 打开本页解除。",
                "Hotkey to insert a session reference ([keys] ref, default prefix b). Empty \"\" unbinds, - restores default; if set to C-s it intercepts ^S, while , still opens settings."
            )
            .into(),
            Item::LoginRemote => t!(
                "登录是否按远程模式处理（[login] remote：auto / yes / no）。auto 依据 SSH 与图形环境判定；- 恢复默认 auto。",
                "Treat logins as remote ([login] remote: auto / yes / no). auto checks SSH and GUI; - resets to auto."
            )
            .into(),
            Item::LoginBrowsers => t!(
                "登录链接可选浏览器清单（[login] browsers，可含命令表）。未设时自动扫描本机；按回车或 e 跳至 [login] 编辑。",
                "Browsers offered for login links ([login] browsers, may contain command tables). Unset auto-detects; Enter or e jumps to [login]."
            )
            .into(),
            Item::ContextEnabled => t!(
                "按后端注入 SessionStart 上下文的总开关（[context] enabled，默认开）。- 恢复默认。",
                "Master switch for per-backend SessionStart context injection ([context] enabled, default on). - resets."
            )
            .into(),
            Item::ContextPresets => t!(
                "启用的内置上下文模板列表（[context] presets，逗号分隔，如 mermaid）。- 恢复默认空列表。",
                "Built-in context presets ([context] presets, comma-separated, e.g. mermaid). - resets to empty."
            )
            .into(),
            Item::ContextTools => t!(
                "仅对指定工具注入上下文（[context] tools，逗号分隔，空 = 全部支持工具）。- 恢复默认。",
                "Limit context injection to these tools ([context] tools, comma-separated; empty = all supported). - resets."
            )
            .into(),
            Item::ContextTern | Item::ContextTmux | Item::ContextRex | Item::ContextDefault => t!(
                "按后端覆写上下文文案（[context] tern / tmux / rex / default）。输入空字符串 \"\" 显式抑制内置模板；按 - 删除该键恢复未设置。",
                "Per-backend context override ([context] tern / tmux / rex / default). Empty \"\" suppresses presets; - unsets back to None."
            )
            .into(),
            Item::ContextExtra => t!(
                "追加到所有后端的额外上下文文案（[context] extra）。单行可直接页内编辑；多行写法将安全拒绝并提示按 e 编辑。",
                "Extra context appended across every backend ([context] extra). Single-line edits inline; multiline fails closed — press e."
            )
            .into(),
            Item::ClaudeMod => t!(
                "启动 Claude 时携带 aca mod 获取订阅额度（[tools.claude] mod，默认关；若版本不兼容会显示不生效）。- 删除该键恢复默认。",
                "Start Claude with aca's mod for quotas ([tools.claude] mod, default off; shows version warning if incompatible). - unsets."
            )
            .into(),
            Item::CodexHookTrust => t!(
                "Codex 跳过「Hooks need review」确认（[tools.codex] hook_trust = \"bypass\"）。回车开关；- 删除该键恢复默认询问。",
                "Skip Codex \"Hooks need review\" prompt ([tools.codex] hook_trust = \"bypass\"). Enter toggles; - unsets to ask once."
            )
            .into(),
            Item::ProgramStatus => t!(
                "默认仅 claude、codex、omp 经 aca 中转汇报状态；rex / tern 宿主已中继，无需额外包装；shell 从不中转。按回车或 e 跳至 [tools] 配置。",
                "Unset: only claude, codex, omp use aca's relay for state reports; rex / tern hosts relay natively; never shell. Enter or e jumps to [tools]."
            )
            .into(),
            Item::Extra(idx) => {
                if self.extra.iter().any(|r| r.index == idx && r.key == 'c') {
                    t!(
                        "一键开关所有已安装的外部渠道插件（记在 plugins.toml）。缺的设置请回列表按 P 填写。",
                        "Toggle all installed external channel plugins (saved in plugins.toml). Press P from the list to fill missing settings."
                    )
                    .into()
                } else {
                    t!("扩展功能设置项。回车或按行首快捷键执行。", "Feature setting row. Press Enter or its shortcut key.").into()
                }
            }
            Item::AccountsMap => t!(
                "管理 Claude / Codex 账号、登录状态与排序（[accounts.*]）。回车或按 a 打开账号页；按 e 跳至 [accounts]。",
                "Manage Claude / Codex accounts, logins and order ([accounts.*]). Enter or a opens accounts; e jumps to [accounts]."
            )
            .into(),
            Item::PluginsPage => t!(
                "管理插件启停、配置与热键（独立存于 plugins.toml）。回车或按 P 打开插件页。",
                "Manage plugins, settings and hotkeys (kept in plugins.toml). Enter or P opens the plugins page."
            )
            .into(),
            Item::SkillsMap => t!(
                "查看与挂载项目 Skills 目录（[skills.*]）。回车打开挂载页（或按 M）；按 e 跳至 [skills] 编辑。",
                "View and bind project Skills catalogs ([skills.*]). Enter opens mounts (or press M); e jumps to [skills]."
            )
            .into(),
            Item::McpsMap => t!(
                "查看与挂载项目 MCP 目录（[mcps.*]）。回车或按 M 打开挂载页；按 e 跳至 [mcps] 编辑。",
                "View and bind project MCP catalogs ([mcps.*]). Enter or M opens mounts; e jumps to [mcps]."
            )
            .into(),
            Item::ToolsMap => t!(
                "自定义工具变体与声明式 agent 目录（[tools.*]）。按回车或 e 在编辑器中跳至 [tools]。",
                "Custom tool variants and declared agents ([tools.*]). Enter or e jumps to [tools] in $EDITOR."
            )
            .into(),
            Item::SandboxMap => t!(
                "SSH 笼子与隔离环境目录（[sandbox.*]）。列表按 ^E 查看；按回车或 e 跳至 [sandbox] 编辑。",
                "SSH cages and sandbox environments ([sandbox.*]). Press ^E on the list to view; Enter or e jumps to [sandbox]."
            )
            .into(),
            Item::EditConfig => t!(
                "使用 $EDITOR 打开完整的 ~/.config/aca/config.toml，保存返回后自动重读并同步。",
                "Open ~/.config/aca/config.toml in $EDITOR; reloaded and synced automatically on return."
            )
            .into(),
        }
    }

    fn item_value(&self, item: Item) -> (Vec<Span<'static>>, &'static str) {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        if !matches!(item, Item::Lang | Item::Ime) && self.unreadable_reason(item).is_some() {
            return (vec![Span::styled(t!("配置有误，请按 e", "invalid, press e"), theme::warn())], "");
        }
        let forced = |on: bool, label: &'static str| {
            if on { vec![Span::styled(label, dim())] } else { vec![] }
        };
        let cfg = &self.snap.cfg;
        match item {
            Item::Theme => (
                [vec![Span::styled(self.theme.clone(), bold)], forced(theme::forced(), t!(" · 环境变量", " · env var"))].concat(),
                "›",
            ),
            Item::Lang => {
                let mut spans = Vec::new();
                for (idx, code) in LANG_CHOICES.iter().enumerate() {
                    if idx > 0 {
                        spans.push(Span::raw("  "));
                    }
                    let active = self.lang.code() == *code;
                    let st = if active { theme::accent().add_modifier(Modifier::BOLD) } else { theme::faint() };
                    spans.push(Span::styled(*code, st));
                }
                spans.extend(forced(aca_core::i18n::forced(), t!(" · 环境变量", " · env var")));
                (spans, "")
            }
            Item::Ime => (
                [
                    vec![Span::styled(if self.ime { t!("开", "on") } else { t!("关", "off") }, bold)],
                    forced(crate::ime::forced(), t!(" · 环境变量", " · env var")),
                ]
                .concat(),
                "",
            ),
            Item::UiMenuHide => {
                let text = tr!("menu {} 项 · hide {} 项", "menu {} · hide {}", self.snap.ui_menu.len(), self.snap.ui_hide.len());
                (vec![Span::styled(text, dim())], "↗")
            }
            Item::GroupDir => (vec![Span::raw(self.group_dir.clone())], "›"),
            Item::ScratchDir => {
                if self.scratch_dir.is_empty() {
                    (vec![Span::styled(t!("未设置", "unset"), dim())], "›")
                } else {
                    (vec![Span::raw(self.scratch_dir.clone())], "›")
                }
            }
            Item::BackendKind => {
                let cur = self.snap.backend_kind.as_deref().unwrap_or("auto");
                let env_set = std::env::var("ACA_BACKEND").ok().is_some_and(|v| !v.trim().is_empty());
                let mut spans = vec![Span::styled(cur.to_string(), bold)];
                if self.snap.backend_kind.is_none() {
                    spans.push(Span::styled(t!(" (默认)", " (default)"), dim()));
                }
                if env_set {
                    spans.push(Span::styled(" · ACA_BACKEND", dim()));
                }
                spans.push(Span::styled(t!(" · 需 ^L", " · needs ^L"), dim()));
                (spans, "")
            }
            Item::TrustFolder => {
                let st = if cfg.trust.folder { t!("开", "on") } else { t!("关", "off") };
                (vec![Span::styled(st, bold)], "")
            }
            Item::IdleStopAfter => {
                let spans = match cfg.idle.stop_after() {
                    Ok(Some(_)) => {
                        let shown = cfg.idle.stop_after.as_ref().and_then(toml::Value::as_str).unwrap_or("3d").trim().to_string();
                        let mut v = vec![Span::styled(shown, bold)];
                        if cfg.idle.stop_after.is_none() {
                            v.push(Span::styled(t!(" (默认)", " (default)"), dim()));
                        }
                        v
                    }
                    Ok(None) => vec![Span::styled("never", dim())],
                    Err(_) => vec![Span::styled(t!("配置无效，已停用", "invalid, disabled"), theme::warn())],
                };
                (spans, "")
            }
            Item::IdleHistoryAfter => {
                let from_legacy = cfg.idle.history_after.is_none() && cfg.idle.remove_after.is_some();
                let spans = match cfg.idle.history_after() {
                    Ok(Some(_)) => {
                        let shown = cfg
                            .idle
                            .history_after
                            .as_ref()
                            .or(cfg.idle.remove_after.as_ref())
                            .and_then(toml::Value::as_str)
                            .unwrap_or("5d")
                            .trim()
                            .to_string();
                        let mut v = vec![Span::styled(shown, bold)];
                        if from_legacy {
                            v.push(Span::styled(t!(" · 旧键 remove_after", " · legacy remove_after"), theme::warn()));
                        } else if cfg.idle.history_after.is_none() {
                            v.push(Span::styled(t!(" (默认)", " (default)"), dim()));
                        }
                        v
                    }
                    Ok(None) => {
                        let mut v = vec![Span::styled("never", dim())];
                        if from_legacy {
                            v.push(Span::styled(t!(" · 旧键 remove_after", " · legacy remove_after"), theme::warn()));
                        }
                        v
                    }
                    Err(_) => vec![Span::styled(t!("配置无效，已停用", "invalid, disabled"), theme::warn())],
                };
                (spans, "")
            }
            Item::InboxNotify(i) => {
                let ev = INBOX_EVENTS[i];
                let on = cfg.inbox.notify.iter().any(|x| x == ev);
                let (mark, st) = if on { ("[✓]", theme::accent().add_modifier(Modifier::BOLD)) } else { ("[ ]", dim()) };
                (vec![Span::styled(mark, st)], "")
            }
            Item::RouterTool => {
                let mut v = vec![Span::styled(cfg.router.tool().unwrap_or("claude").to_string(), bold)];
                if cfg.router.tool().is_none() {
                    v.push(Span::styled(t!(" (默认)", " (default)"), dim()));
                }
                (v, "")
            }
            Item::RouterModel => {
                let mut v = vec![Span::styled(cfg.router.model().to_string(), bold)];
                if cfg.router.raw_model().is_none() {
                    v.push(Span::styled(t!(" (默认)", " (default)"), dim()));
                }
                (v, "")
            }
            Item::RouterEffort => {
                let mut v = vec![Span::styled(cfg.router.effort().to_string(), bold)];
                if cfg.router.raw_effort().is_none() {
                    v.push(Span::styled(t!(" (默认)", " (default)"), dim()));
                }
                (v, "")
            }
            Item::RouterIdle => {
                let shown = match cfg.router.idle() {
                    None => "never".to_string(),
                    Some(3600) => "1h".to_string(),
                    Some(secs) => format_secs(secs),
                };
                (vec![Span::styled(shown, bold)], "")
            }
            Item::RouterCompactAt => {
                let n = cfg.router.compact_at();
                let mut v = vec![Span::styled(format!("{n}%"), bold)];
                if n == 0 {
                    v.push(Span::styled(t!(" (不提示)", " (off)"), dim()));
                }
                (v, "")
            }
            Item::KeysNext => key_value_spans(self.snap.raw_keys_next.as_deref(), config::NEXT_KEY),
            Item::KeysRef => key_value_spans(self.snap.raw_keys_ref.as_deref(), config::REF_KEY),
            Item::LoginRemote => {
                let shown = match cfg.login.remote {
                    Remote::Auto => "auto",
                    Remote::Yes => "yes",
                    Remote::No => "no",
                };
                (vec![Span::styled(shown, bold)], "")
            }
            Item::LoginBrowsers => {
                let n = cfg.login.browsers.len();
                let text = if n == 0 {
                    t!("自动扫描", "auto-detect").to_string()
                } else {
                    tr!("已配置 {n} 项", "{n} configured")
                };
                (vec![Span::styled(text, dim())], "↗")
            }
            Item::ContextEnabled => {
                let st = if cfg.context.enabled { t!("开", "on") } else { t!("关", "off") };
                (vec![Span::styled(st, bold)], "")
            }
            Item::ContextPresets => list_value_spans(&cfg.context.presets),
            Item::ContextTools => list_value_spans(&cfg.context.tools),
            Item::ContextTern => opt_str_spans(cfg.context.tern.as_deref()),
            Item::ContextTmux => opt_str_spans(cfg.context.tmux.as_deref()),
            Item::ContextRex => opt_str_spans(cfg.context.rex.as_deref()),
            Item::ContextDefault => opt_str_spans(cfg.context.default.as_deref()),
            Item::ContextExtra => {
                if self.snap.raw_context_extra_multiline {
                    (vec![Span::styled(t!("(多行，按 e 编辑)", "(multiline, press e)"), theme::warn())], "↗")
                } else if cfg.context.extra.is_empty() {
                    (vec![Span::styled(t!("未设置", "unset"), dim())], "")
                } else {
                    (vec![Span::raw(cfg.context.extra.clone())], "")
                }
            }
            Item::ClaudeMod => {
                let tool = cfg.tools.get("claude");
                let on = tool.is_some_and(|t| t.mods);
                if !on {
                    (vec![Span::styled(t!("关", "off"), bold)], "")
                } else {
                    let mut spans = vec![Span::styled(t!("开", "on"), bold)];
                    if let Some((short, _)) = claude_mod_not_carried(tool) {
                        spans.push(Span::styled(tr!(" · 不生效({short})", " · no effect ({short})"), theme::warn()));
                    }
                    (spans, "")
                }
            }
            Item::CodexHookTrust => {
                let bypass = cfg.tools.get("codex").is_some_and(|t| t.hook_trust == "bypass");
                if bypass {
                    (vec![Span::styled("bypass", bold)], "")
                } else {
                    (vec![Span::styled(t!("默认询问", "ask once"), dim())], "")
                }
            }
            Item::ProgramStatus => {
                let custom = cfg.tools.values().filter(|t| t.program_status.is_some()).count();
                let text = if custom == 0 {
                    t!("默认: claude / codex / omp", "default: claude / codex / omp").to_string()
                } else {
                    tr!("已自定义 {custom} 项 · 默认 claude/codex/omp", "{custom} custom · default claude/codex/omp")
                };
                (vec![Span::styled(text, dim())], "↗")
            }
            Item::Extra(idx) => self.extra.iter().find(|r| r.index == idx).map_or((vec![], ""), |r| (r.value.clone(), r.mark)),
            Item::AccountsMap => {
                let claude = self.accts.iter().filter(|a| a.agent == Agent::Claude).count();
                let codex = self.accts.len().saturating_sub(claude);
                (
                    vec![
                        Span::styled("Claude ", crate::kit::agent_style(Agent::Claude)),
                        Span::raw(claude.to_string()),
                        Span::styled("  Codex ", crate::kit::agent_style(Agent::Codex)),
                        Span::raw(codex.to_string()),
                    ],
                    "›",
                )
            }
            Item::PluginsPage => (vec![Span::styled(t!("打开插件页", "open plugins"), dim())], "›"),
            Item::SkillsMap => (vec![Span::styled(tr!("{} 项", "{} entries", self.snap.skills_count), dim())], "›"),
            Item::McpsMap => (vec![Span::styled(tr!("{} 项", "{} entries", self.snap.mcps_count), dim())], "›"),
            Item::ToolsMap => (vec![Span::styled(tr!("{} 项", "{} entries", self.snap.tools_count), dim())], "↗"),
            Item::SandboxMap => (vec![Span::styled(tr!("{} 项", "{} entries", self.snap.sandbox_count), dim())], "↗"),
            Item::EditConfig => (vec![Span::styled(words::tilde(&crate::config::path().to_string_lossy()), dim())], "↗"),
        }
    }

    fn initial_input(&self, item: Item) -> String {
        let cfg = &self.snap.cfg;
        match item {
            Item::IdleStopAfter => cfg.idle.stop_after.as_ref().and_then(toml::Value::as_str).unwrap_or("3d").to_string(),
            Item::IdleHistoryAfter => cfg
                .idle
                .history_after
                .as_ref()
                .or(cfg.idle.remove_after.as_ref())
                .and_then(toml::Value::as_str)
                .unwrap_or("5d")
                .to_string(),
            Item::RouterTool => cfg.router.tool().unwrap_or("claude").to_string(),
            Item::RouterModel => cfg.router.model().to_string(),
            Item::RouterIdle => match cfg.router.idle() {
                None => "never".to_string(),
                Some(3600) => "1h".to_string(),
                Some(secs) => format_secs(secs),
            },
            Item::RouterCompactAt => cfg.router.compact_at().to_string(),
            Item::KeysNext => self.snap.raw_keys_next.clone().unwrap_or_else(|| config::NEXT_KEY.into()),
            Item::KeysRef => self.snap.raw_keys_ref.clone().unwrap_or_else(|| config::REF_KEY.into()),
            Item::ContextPresets => cfg.context.presets.join(", "),
            Item::ContextTools => cfg.context.tools.join(", "),
            Item::ContextTern => cfg.context.tern.clone().unwrap_or_default(),
            Item::ContextTmux => cfg.context.tmux.clone().unwrap_or_default(),
            Item::ContextRex => cfg.context.rex.clone().unwrap_or_default(),
            Item::ContextDefault => cfg.context.default.clone().unwrap_or_default(),
            Item::ContextExtra => cfg.context.extra.clone(),
            _ => String::new(),
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) -> Action {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let super_k = k.modifiers.contains(KeyModifiers::SUPER);

        if let Some(edit) = &mut self.editing {
            match k.code {
                KeyCode::Esc => {
                    self.editing = None;
                    return Action::None;
                }
                KeyCode::Backspace => {
                    edit.text.pop();
                    edit.err = None;
                    return Action::None;
                }
                KeyCode::Char('u') if ctrl => {
                    edit.text.clear();
                    edit.err = None;
                    return Action::None;
                }
                KeyCode::Enter => {
                    let item = edit.item;
                    let text = edit.text.clone();
                    match self.validate_inline(item, &text) {
                        Ok(act) => {
                            self.editing = None;
                            return act;
                        }
                        Err(msg) => {
                            if let Some(e) = &mut self.editing {
                                e.err = Some(msg);
                            }
                            return Action::None;
                        }
                    }
                }
                KeyCode::Char(c) if !ctrl && !alt && !super_k && edit.text.chars().count() < INPUT_MAX => {
                    edit.text.push(c);
                    edit.err = None;
                }
                _ => {}
            }
            return Action::None;
        }

        if (ctrl && k.code == KeyCode::Char('s')) || (!ctrl && !alt && !super_k && k.code == KeyCode::Char(',')) {
            return Action::Close;
        }
        if !ctrl && !alt && !super_k && k.code == KeyCode::Char('?') {
            return Action::OpenSheet;
        }

        // Direct shortcut keys available from either column when not typing.
        if !ctrl
            && !alt
            && !super_k
            && let KeyCode::Char(c) = k.code
            && let Some((cat, item)) = self.find_shortcut(c)
        {
            if c == 'e' {
                if self.cat == Cat::Problems {
                    return Action::OpenEditor(None);
                }
                if self.focus == Focus::Item
                    && let Some(cur) = self.cur_item()
                    && let Some(sec) = Self::item_section(cur)
                {
                    return Action::OpenEditor(Some(sec));
                }
                return Action::OpenEditor(None);
            }
            if matches!(item, Item::Lang | Item::Ime | Item::TrustFolder | Item::ClaudeMod) {
                self.select_item(cat, item);
            } else {
                self.point_item(cat, item);
            }
            return self.activate(item);
        }

        match self.focus {
            Focus::Cat => {
                let cats = self.cats();
                let n = cats.len();
                let idx = cats.iter().position(|&c| c == self.cat).unwrap_or(0);
                match k.code {
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.cat = cats[(idx + 1) % n];
                        self.sel_item = 0;
                        self.problem_scroll = 0;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.cat = cats[(idx + n - 1) % n];
                        self.sel_item = 0;
                        self.problem_scroll = 0;
                    }
                    KeyCode::PageDown if self.cat == Cat::Problems && !self.bad.is_empty() => {
                        self.scroll_problems(self.problem_page.get().max(4) as isize);
                    }
                    KeyCode::PageUp if self.cat == Cat::Problems && !self.bad.is_empty() => {
                        self.scroll_problems(-(self.problem_page.get().max(4) as isize));
                    }
                    KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => {
                        if self.cat == Cat::Problems && !self.bad.is_empty() {
                            self.focus = Focus::Item;
                        } else if !self.cur_items().is_empty() {
                            self.focus = Focus::Item;
                            self.sel_item = self.sel_item.min(self.cur_items().len() - 1);
                        }
                    }
                    KeyCode::Esc | KeyCode::Char('q') => return Action::Close,
                    _ => {}
                }
                Action::None
            }
            Focus::Item if self.cat == Cat::Problems => {
                match k.code {
                    KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('q') | KeyCode::Tab | KeyCode::BackTab => {
                        self.focus = Focus::Cat;
                    }
                    KeyCode::Down | KeyCode::Char('j') => self.scroll_problems(1),
                    KeyCode::Up | KeyCode::Char('k') => self.scroll_problems(-1),
                    KeyCode::PageDown => self.scroll_problems(self.problem_page.get().max(4) as isize),
                    KeyCode::PageUp => self.scroll_problems(-(self.problem_page.get().max(4) as isize)),
                    KeyCode::Home | KeyCode::Char('g') => self.problem_scroll = 0,
                    KeyCode::End | KeyCode::Char('G') => {
                        let end = if self.problem_page.get() > 0 {
                            self.problem_max.get()
                        } else {
                            self.bad.len().saturating_mul(4)
                        };
                        self.problem_scroll = end;
                    }
                    _ => {}
                }
                Action::None
            }
            Focus::Item => {
                let items = self.cur_items();
                let n = items.len();
                match k.code {
                    KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('q') | KeyCode::Tab | KeyCode::BackTab => {
                        self.focus = Focus::Cat;
                        Action::None
                    }
                    KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                        self.sel_item = (self.sel_item + 1) % n;
                        Action::None
                    }
                    KeyCode::Up | KeyCode::Char('k') if n > 0 => {
                        self.sel_item = (self.sel_item + n - 1) % n;
                        Action::None
                    }
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        let Some(it) = self.cur_item() else { return Action::None };
                        self.activate(it)
                    }
                    KeyCode::Char('-') => {
                        let Some(it) = self.cur_item() else { return Action::None };
                        self.unset_item(it)
                    }
                    _ => Action::None,
                }
            }
        }
    }

    fn scroll_problems(&mut self, delta: isize) {
        let rendered = self.problem_page.get() > 0;
        let max_off = self.problem_max.get();
        let cur = if rendered { self.problem_scroll.min(max_off) } else { self.problem_scroll };
        let next = cur.saturating_add_signed(delta);
        self.problem_scroll = if rendered { next.min(max_off) } else { next };
    }

    fn unreadable_reason(&self, item: Item) -> Option<String> {
        let bad_tags: &[&str] = match item {
            Item::BackendKind => &["backend"],
            Item::TrustFolder => &["trust"],
            Item::IdleStopAfter => &["idle", "idle.stop_after"],
            Item::IdleHistoryAfter => &["idle", "idle.history_after"],
            Item::InboxNotify(_) => &["inbox"],
            Item::RouterTool => &["router", "router.tool"],
            Item::RouterModel => &["router", "router.model"],
            Item::RouterEffort => &["router", "router.effort"],
            Item::RouterIdle => &["router", "router.idle"],
            Item::RouterCompactAt => &["router", "router.compact_at"],
            Item::KeysNext | Item::KeysRef => &["keys"],
            Item::LoginRemote => &["login"],
            Item::ContextEnabled
            | Item::ContextPresets
            | Item::ContextTools
            | Item::ContextTern
            | Item::ContextTmux
            | Item::ContextRex
            | Item::ContextDefault
            | Item::ContextExtra => &["context"],
            Item::ClaudeMod => &["tools.claude"],
            Item::CodexHookTrust => &["tools.codex"],
            Item::Lang | Item::Ime => &[],
            _ => return None,
        };
        if let Some(err) = &self.snap.file_io_err {
            return Some(err.clone());
        }
        if self.snap.file_malformed {
            return Some(t!("config.toml 语法有误，无法可靠读取，请按 e 手动编辑", "config.toml is malformed; press e to edit").into());
        }
        for tag in bad_tags {
            if self.snap.bad_sections.contains(tag) {
                let sec = tag.split('.').next().unwrap_or(tag);
                return Some(tr!(
                    "config.toml [{sec}] 格式有误，无法可靠读取，请按 e 手动编辑",
                    "config.toml [{sec}] can't be read reliably; press e to edit"
                ));
            }
        }
        None
    }

    fn find_shortcut(&self, c: char) -> Option<(Cat, Item)> {
        if c == 'e' {
            return Some((Cat::Catalogs, Item::EditConfig));
        }
        for cat in self.cats() {
            for item in self.items_of(cat) {
                if self.item_key(item) == Some(c) {
                    return Some((cat, item));
                }
            }
        }
        None
    }

    fn activate(&mut self, item: Item) -> Action {
        if let Some(reason) = self.unreadable_reason(item) {
            return Action::Flash(reason);
        }
        let cfg = &self.snap.cfg;
        match item {
            Item::Theme => Action::OpenThemes,
            Item::Lang => {
                let cur_idx = LANG_CHOICES.iter().position(|&c| c == self.lang.code()).unwrap_or(0);
                let next_code = LANG_CHOICES[(cur_idx + 1) % LANG_CHOICES.len()];
                let next = aca_core::i18n::parse(next_code).unwrap_or(Lang::En);
                Action::SetLang(next)
            }
            Item::Ime => Action::SetIme(!self.ime),
            Item::UiMenuHide => Action::OpenEditor(Some("ui")),
            Item::GroupDir => Action::OpenPromptGroupDir(self.group_dir.clone()),
            Item::ScratchDir => Action::OpenPromptScratchDir(self.scratch_dir.clone()),
            Item::BackendKind => {
                let cur = self.snap.backend_kind.as_deref().unwrap_or("auto").to_ascii_lowercase();
                let idx = BACKEND_CHOICES.iter().position(|&b| b == cur).unwrap_or(0);
                let next = BACKEND_CHOICES[(idx + 1) % BACKEND_CHOICES.len()];
                Action::SetValue {
                    section: "backend",
                    key: "kind",
                    value: toml::Value::String(next.into()),
                    flash: Some(tr!(
                        "后端已设为 {next}，按 ^L 重启界面生效（ACA_BACKEND 优先）",
                        "backend set to {next}; press ^L to restart (ACA_BACKEND overrides it)"
                    )),
                    keys_changed: false,
                }
            }
            Item::TrustFolder => {
                let next = !cfg.trust.folder;
                let flash = if next {
                    t!(
                        "新建或重启的会话中,Claude / Codex 询问是否信任目录时将自动选择信任",
                        "new and restarted sessions: \"trust this folder?\" from Claude / Codex is answered for you"
                    )
                } else {
                    t!(
                        "已关闭:首次进入目录时需要手动确认信任",
                        "not answered for you any more: a session waits for you the first time in a folder"
                    )
                };
                Action::SetValue {
                    section: "trust",
                    key: "folder",
                    value: toml::Value::Boolean(next),
                    flash: Some(flash.into()),
                    keys_changed: false,
                }
            }
            Item::InboxNotify(i) => {
                let ev = INBOX_EVENTS[i];
                let mut list = cfg.inbox.notify.clone();
                if let Some(pos) = list.iter().position(|x| x == ev) {
                    list.remove(pos);
                } else {
                    list.push(ev.to_string());
                }
                Action::SetValue {
                    section: "inbox",
                    key: "notify",
                    value: toml::Value::Array(list.into_iter().map(toml::Value::String).collect()),
                    flash: None,
                    keys_changed: false,
                }
            }
            Item::RouterEffort => {
                let cur = cfg.router.effort();
                let idx = EFFORT_CHOICES.iter().position(|&e| e == cur).unwrap_or(2);
                let next = EFFORT_CHOICES[(idx + 1) % EFFORT_CHOICES.len()];
                Action::SetValue {
                    section: "router",
                    key: "effort",
                    value: toml::Value::String(next.into()),
                    flash: None,
                    keys_changed: false,
                }
            }
            Item::LoginRemote => {
                let cur = match cfg.login.remote {
                    Remote::Auto => "auto",
                    Remote::Yes => "yes",
                    Remote::No => "no",
                };
                let idx = REMOTE_CHOICES.iter().position(|&r| r == cur).unwrap_or(0);
                let next = REMOTE_CHOICES[(idx + 1) % REMOTE_CHOICES.len()];
                Action::SetValue {
                    section: "login",
                    key: "remote",
                    value: toml::Value::String(next.into()),
                    flash: None,
                    keys_changed: false,
                }
            }
            Item::LoginBrowsers => Action::OpenEditor(Some("login")),
            Item::ContextEnabled => Action::SetValue {
                section: "context",
                key: "enabled",
                value: toml::Value::Boolean(!cfg.context.enabled),
                flash: None,
                keys_changed: false,
            },
            Item::ClaudeMod => {
                let tool = cfg.tools.get("claude");
                let on = !tool.is_some_and(|t| t.mods);
                let flash = match claude_mod_not_carried(tool) {
                    Some((_, why)) if on => why,
                    _ => t!("已保存,新会话生效", "saved; new sessions use it").into(),
                };
                Action::SetValue {
                    section: "tools.claude",
                    key: "mod",
                    value: toml::Value::Boolean(on),
                    flash: Some(flash),
                    keys_changed: false,
                }
            }
            Item::CodexHookTrust => {
                let bypass = cfg.tools.get("codex").is_some_and(|t| t.hook_trust == "bypass");
                if bypass {
                    Action::UnsetValues {
                        targets: vec![("tools.codex", "hook_trust")],
                        flash: Some(t!("已恢复 Codex 默认确认", "restored Codex default hook prompt").into()),
                        keys_changed: false,
                        refresh_list: false,
                    }
                } else {
                    Action::SetValue {
                        section: "tools.codex",
                        key: "hook_trust",
                        value: toml::Value::String("bypass".into()),
                        flash: Some(t!("已开启 Codex hook_trust = bypass，新会话生效", "enabled Codex hook_trust = bypass for new sessions").into()),
                        keys_changed: false,
                    }
                }
            }
            Item::ProgramStatus | Item::ToolsMap => Action::OpenEditor(Some("tools")),
            Item::Extra(idx) => Action::RunExtra(idx),
            Item::AccountsMap => Action::OpenAccounts,
            Item::PluginsPage => Action::OpenPlugins,
            Item::SkillsMap | Item::McpsMap => Action::OpenMounts,
            Item::SandboxMap => Action::OpenEditor(Some("sandbox")),
            Item::EditConfig => Action::OpenEditor(None),
            Item::IdleStopAfter
            | Item::IdleHistoryAfter
            | Item::RouterTool
            | Item::RouterModel
            | Item::RouterIdle
            | Item::RouterCompactAt
            | Item::KeysNext
            | Item::KeysRef
            | Item::ContextPresets
            | Item::ContextTools
            | Item::ContextTern
            | Item::ContextTmux
            | Item::ContextRex
            | Item::ContextDefault
            | Item::ContextExtra => {
                if item == Item::ContextExtra && self.snap.raw_context_extra_multiline {
                    return Action::Flash(
                        t!(
                            "config.toml [context] extra 为多行写法暂不支持页内修改,请按 e 手动编辑",
                            "[context] extra is multiline; press e to edit it manually"
                        )
                        .into(),
                    );
                }
                if item == Item::ContextPresets && !can_edit_csv_list(&cfg.context.presets) {
                    return Action::Flash(
                        t!(
                            "config.toml [context] presets 含逗号、首尾空白或空项，暂不支持页内修改，请按 e 手动编辑",
                            "[context] presets has commas, outer spaces, or empty items; press e to edit"
                        )
                        .into(),
                    );
                }
                if item == Item::ContextTools && !can_edit_csv_list(&cfg.context.tools) {
                    return Action::Flash(
                        t!(
                            "config.toml [context] tools 含逗号、首尾空白或空项，暂不支持页内修改，请按 e 手动编辑",
                            "[context] tools has commas, outer spaces, or empty items; press e to edit"
                        )
                        .into(),
                    );
                }
                let text = self.initial_input(item);
                self.editing = Some(InlineEdit { item, text, err: None });
                Action::None
            }
        }
    }

    fn unset_item(&self, item: Item) -> Action {
        match item {
            Item::Theme => Action::UnsetValues {
                targets: vec![("theme", "name")],
                flash: Some(t!("已恢复默认主题", "theme reset to default").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::Lang => Action::UnsetValues {
                targets: vec![("ui", "lang")],
                flash: Some(t!("已恢复默认语言", "language reset to default").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::Ime => Action::UnsetValues {
                targets: vec![("ime", "auto")],
                flash: Some(t!("已恢复默认输入法设置", "IME setting reset to default").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::GroupDir => Action::UnsetValues {
                targets: vec![("new_group", "default_path")],
                flash: Some(t!("已恢复默认新分组目录", "new group directory reset to default").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::ScratchDir => Action::UnsetValues {
                targets: vec![("scratch", "dir")],
                flash: Some(t!("已清除随手问目录", "scratch directory unset").into()),
                keys_changed: false,
                refresh_list: true,
            },
            Item::BackendKind => Action::UnsetValues {
                targets: vec![("backend", "kind")],
                flash: Some(t!("后端已恢复 auto，按 ^L 重启生效", "backend reset to auto; press ^L to restart").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::TrustFolder => Action::UnsetValues {
                targets: vec![("trust", "folder")],
                flash: Some(t!("已恢复默认目录信任设置", "folder trust reset to default").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::IdleStopAfter => Action::UnsetValues {
                targets: vec![("idle", "stop_after")],
                flash: Some(t!("已恢复默认 stop_after (3d)", "stop_after reset to default (3d)").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::IdleHistoryAfter => Action::UnsetValues {
                // Also clears legacy `remove_after` so default `5d` actually takes effect.
                targets: vec![("idle", "history_after"), ("idle", "remove_after")],
                flash: Some(t!("已清除 history_after 与旧键 remove_after（恢复默认 5d）", "cleared history_after and legacy remove_after (default 5d)").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::InboxNotify(_) => Action::UnsetValues {
                targets: vec![("inbox", "notify")],
                flash: Some(t!("已清除 [inbox] notify（恢复不通知）", "cleared [inbox] notify (default none)").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::RouterTool => Action::UnsetValues {
                targets: vec![("router", "tool")],
                flash: Some(t!("已恢复默认 router 工具", "router tool reset to default").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::RouterModel => Action::UnsetValues {
                targets: vec![("router", "model")],
                flash: Some(t!("已恢复默认 router 模型 (sonnet)", "router model reset to default (sonnet)").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::RouterEffort => Action::UnsetValues {
                targets: vec![("router", "effort")],
                flash: Some(t!("已恢复默认 effort (high)", "router effort reset to default (high)").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::RouterIdle => Action::UnsetValues {
                targets: vec![("router", "idle")],
                flash: Some(t!("已恢复默认 router 空闲时限 (1h)", "router idle reset to default (1h)").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::RouterCompactAt => Action::UnsetValues {
                targets: vec![("router", "compact_at")],
                flash: Some(t!("已恢复默认 compact_at (50%)", "compact_at reset to default (50%)").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::KeysNext => Action::UnsetValues {
                targets: vec![("keys", "next")],
                flash: Some(t!("已恢复默认 next 快捷键 (C-M-n)", "next hotkey reset to default (C-M-n)").into()),
                keys_changed: true,
                refresh_list: false,
            },
            Item::KeysRef => Action::UnsetValues {
                targets: vec![("keys", "ref")],
                flash: Some(t!("已恢复默认 ref 快捷键 (prefix b)", "ref hotkey reset to default (prefix b)").into()),
                keys_changed: true,
                refresh_list: false,
            },
            Item::LoginRemote => Action::UnsetValues {
                targets: vec![("login", "remote")],
                flash: Some(t!("已恢复默认远程模式 (auto)", "login remote reset to default (auto)").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::ContextEnabled => Action::UnsetValues {
                targets: vec![("context", "enabled")],
                flash: Some(t!("已恢复默认上下文开关 (开)", "context enabled reset to default (on)").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::ContextPresets => Action::UnsetValues {
                targets: vec![("context", "presets")],
                flash: Some(t!("已清除 [context] presets", "cleared [context] presets").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::ContextTools => Action::UnsetValues {
                targets: vec![("context", "tools")],
                flash: Some(t!("已清除 [context] tools", "cleared [context] tools").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::ContextTern => Action::UnsetValues {
                targets: vec![("context", "tern")],
                flash: Some(t!("已恢复 [context] tern 未设置", "unset [context] tern").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::ContextTmux => Action::UnsetValues {
                targets: vec![("context", "tmux")],
                flash: Some(t!("已恢复 [context] tmux 未设置", "unset [context] tmux").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::ContextRex => Action::UnsetValues {
                targets: vec![("context", "rex")],
                flash: Some(t!("已恢复 [context] rex 未设置", "unset [context] rex").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::ContextDefault => Action::UnsetValues {
                targets: vec![("context", "default")],
                flash: Some(t!("已恢复 [context] default 未设置", "unset [context] default").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::ContextExtra => Action::UnsetValues {
                targets: vec![("context", "extra")],
                flash: Some(t!("已清除 [context] extra", "cleared [context] extra").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::ClaudeMod => Action::UnsetValues {
                targets: vec![("tools.claude", "mod")],
                flash: Some(t!("已恢复 Claude mod 默认关闭", "Claude mod reset to default (off)").into()),
                keys_changed: false,
                refresh_list: false,
            },
            Item::CodexHookTrust => Action::UnsetValues {
                targets: vec![("tools.codex", "hook_trust")],
                flash: Some(t!("已恢复 Codex hook_trust 默认确认", "Codex hook_trust reset to default").into()),
                keys_changed: false,
                refresh_list: false,
            },
            _ => Action::None,
        }
    }

    fn validate_inline(&self, item: Item, raw: &str) -> Result<Action, String> {
        let trimmed = raw.trim();
        match item {
            Item::IdleStopAfter | Item::IdleHistoryAfter => {
                let key = if item == Item::IdleStopAfter { "stop_after" } else { "history_after" };
                let ok = trimmed.is_empty()
                    || trimmed.eq_ignore_ascii_case("never")
                    || trimmed == "0"
                    || config::span(trimmed).is_some();
                if !ok {
                    return Err(tr!(
                        "{key} 应写为 30m、3h、1d、1h30m 或 never",
                        "write {key} like 30m, 3h, 1d, 1h30m or never"
                    ));
                }
                Ok(Action::SetValue {
                    section: "idle",
                    key,
                    value: toml::Value::String(trimmed.to_string()),
                    flash: None,
                    keys_changed: false,
                })
            }
            Item::RouterTool => {
                if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.contains(char::is_whitespace) {
                    return Err(t!("router tool 不能为空、不能含空格或以 - 开头", "router tool can't be empty, start with -, or contain spaces").into());
                }
                if !config::router_tool_supported(&self.snap.cfg, trimmed) {
                    return Err(tr!(
                        "「{trimmed}」不是支持的 router 工具(仅支持 claude / codex / agy)",
                        "\"{trimmed}\" is not a supported router tool (claude / codex / agy only)"
                    ));
                }
                Ok(Action::SetValue {
                    section: "router",
                    key: "tool",
                    value: toml::Value::String(trimmed.to_string()),
                    flash: None,
                    keys_changed: false,
                })
            }
            Item::RouterModel => {
                if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.contains(char::is_whitespace) {
                    return Err(t!("model 不能为空、不能含空格或以 - 开头", "model can't be empty, start with -, or contain spaces").into());
                }
                Ok(Action::SetValue {
                    section: "router",
                    key: "model",
                    value: toml::Value::String(trimmed.to_string()),
                    flash: None,
                    keys_changed: false,
                })
            }
            Item::RouterIdle => {
                let ok = trimmed == "never" || config::span(trimmed).is_some_and(|n| n > 0);
                if !ok {
                    return Err(t!("router idle 应写为 30m、1h、2h 或 never", "write router idle like 30m, 1h, 2h or never").into());
                }
                Ok(Action::SetValue {
                    section: "router",
                    key: "idle",
                    value: toml::Value::String(trimmed.to_string()),
                    flash: None,
                    keys_changed: false,
                })
            }
            Item::RouterCompactAt => {
                let num_str = trimmed.trim_end_matches('%').trim_end();
                let n: i64 = num_str
                    .parse()
                    .ok()
                    .filter(|&n| (0..=100).contains(&n))
                    .ok_or_else(|| t!("compact_at 应为 0 到 100 的整数", "compact_at takes a whole number from 0 to 100").to_string())?;
                Ok(Action::SetValue {
                    section: "router",
                    key: "compact_at",
                    value: toml::Value::Integer(n),
                    flash: None,
                    keys_changed: false,
                })
            }
            Item::KeysNext | Item::KeysRef => {
                let key = if item == Item::KeysNext { "next" } else { "ref" };
                if !trimmed.is_empty() {
                    config::validate_hotkey(trimmed)?;
                }
                Ok(Action::SetValue {
                    section: "keys",
                    key,
                    value: toml::Value::String(trimmed.to_string()),
                    flash: if trimmed.is_empty() {
                        Some(tr!("[keys] {key} 已解绑(\"\")", "[keys] {key} unbound (\"\")"))
                    } else {
                        None
                    },
                    keys_changed: true,
                })
            }
            Item::ContextPresets | Item::ContextTools => {
                let (key, orig, was_set) = if item == Item::ContextPresets {
                    ("presets", &self.snap.cfg.context.presets, self.snap.context_presets_set)
                } else {
                    ("tools", &self.snap.cfg.context.tools, self.snap.context_tools_set)
                };
                let parsed: Vec<String> = trimmed
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect();
                if was_set && parsed == *orig {
                    return Ok(Action::None);
                }
                let arr: Vec<toml::Value> = parsed.into_iter().map(toml::Value::String).collect();
                Ok(Action::SetValue {
                    section: "context",
                    key,
                    value: toml::Value::Array(arr),
                    flash: None,
                    keys_changed: false,
                })
            }
            Item::ContextTern | Item::ContextTmux | Item::ContextRex | Item::ContextDefault => {
                let key = match item {
                    Item::ContextTern => "tern",
                    Item::ContextTmux => "tmux",
                    Item::ContextRex => "rex",
                    _ => "default",
                };
                Ok(Action::SetValue {
                    section: "context",
                    key,
                    value: toml::Value::String(raw.to_string()),
                    flash: if raw.is_empty() {
                        Some(tr!("[context] {key} 已设为 \"\"(抑制默认模板)", "[context] {key} set to \"\" (suppresses presets)"))
                    } else {
                        None
                    },
                    keys_changed: false,
                })
            }
            Item::ContextExtra => Ok(Action::SetValue {
                section: "context",
                key: "extra",
                value: toml::Value::String(raw.to_string()),
                flash: None,
                keys_changed: false,
            }),
            _ => Ok(Action::None),
        }
    }

    pub fn sheet_keys(&self) -> Vec<crate::sheet::Key> {
        use crate::sheet::{key, more};
        if self.cat == Cat::Problems {
            return vec![
                key("e", t!("编辑 config.toml", "edit config.toml")),
                more("⏎ / l", t!("进入滚动", "scroll errors")),
                more("↑↓ / PgDn", t!("滚动错误清单", "scroll diagnostics")),
                more("Esc", t!("关闭 / 返回", "close / back")),
            ];
        }
        let mut v = vec![
            key("⏎", t!("修改 / 进入", "edit / enter")),
            key("-", t!("恢复默认", "reset default")),
            key("e", t!("编辑 config.toml", "edit config.toml")),
            more("h l / Tab", t!("切换左右栏", "switch column")),
            more("↑↓ jk", t!("选择", "select")),
        ];
        for cat in self.cats() {
            for item in self.items_of(cat) {
                if let Some(c) = self.item_key(item)
                    && c != 'e'
                {
                    v.push(more(c.to_string(), self.item_name(item)));
                }
            }
        }
        v.push(more("Esc", t!("关闭 / 返回", "close / back")));
        v
    }

    fn foot_keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.typing() {
            return vec![("⏎", t!("保存", "save")), ("^U", t!("清空", "clear")), ("Esc", t!("取消", "cancel"))];
        }
        if self.cat == Cat::Problems {
            return match self.focus {
                Focus::Cat => vec![
                    ("⏎ / l", t!("滚动查看", "scroll")),
                    ("e", t!("编辑 config.toml", "edit config.toml")),
                    ("Esc", t!("关闭", "close")),
                ],
                Focus::Item => vec![
                    ("↑↓ / PgDn", t!("滚动", "scroll")),
                    ("e", t!("编辑", "edit")),
                    ("h / Esc", t!("返回分类", "categories")),
                ],
            };
        }
        match self.focus {
            Focus::Cat => vec![
                ("⏎ / l", t!("进入", "enter")),
                ("↑↓", t!("分类", "category")),
                ("e", "config.toml"),
                ("Esc", t!("关闭", "close")),
            ],
            Focus::Item => vec![
                ("⏎", t!("修改", "change")),
                ("-", t!("默认", "default")),
                ("e", t!("编辑", "edit")),
                ("h / Esc", t!("返回分类", "categories")),
            ],
        }
    }

    pub fn fill_rows(&self) -> Option<u16> {
        Some(LEAST_ROWS.max(28) as u16)
    }

    fn split_w(&self, w: usize) -> (usize, usize) {
        let lw = self
            .cats()
            .iter()
            .map(|c| {
                let extra = if *c == Cat::Problems { 6 } else { 0 };
                c.name().width() + 4 + extra
            })
            .max()
            .unwrap_or(20)
            .clamp(22, 28);
        (lw, w.saturating_sub(lw + DIVIDER.width()))
    }

    fn left_lines(&self, w: usize) -> (Vec<Line<'static>>, Option<usize>) {
        let cats = self.cats();
        let mut out = Vec::with_capacity(cats.len());
        let mut at = None;
        for (i, &c) in cats.iter().enumerate() {
            let selected = c == self.cat;
            if selected {
                at = Some(i);
            }
            let marker = if selected {
                Span::styled("▸ ", theme::accent().add_modifier(Modifier::BOLD))
            } else {
                Span::raw("  ")
            };
            let label = if c == Cat::Problems {
                Span::styled(tr!("⚠ {} ({})", "⚠ {} ({})", c.name(), self.bad.len()), theme::warn().add_modifier(Modifier::BOLD))
            } else if selected {
                Span::styled(clip(c.name(), w.saturating_sub(2)).trim_end().to_string(), Style::new().add_modifier(Modifier::BOLD))
            } else {
                Span::raw(clip(c.name(), w.saturating_sub(2)).trim_end().to_string())
            };
            let line = Line::from(vec![marker, label]);
            out.push(picked(line, w, selected && self.focus == Focus::Cat));
        }
        (out, at)
    }

    fn right_in(&self, w: usize, h: usize) -> Vec<Line<'static>> {
        if self.cat == Cat::Problems {
            let mut body: Vec<Line<'static>> = Vec::new();
            for (i, b) in self.bad.iter().enumerate() {
                let numbered = format!("{}. {b}", i + 1);
                body.extend(wrap_width(&numbered, w).into_iter().map(|l| Line::styled(l, theme::warn())));
            }
            let head_h = if h >= 2 { 2 } else { h.min(1) };
            let avail = h.saturating_sub(head_h).max(1);
            let max_off = body.len().saturating_sub(avail);
            self.problem_max.set(max_off);
            self.problem_page.set(avail);
            let off = self.problem_scroll.min(max_off);
            let title_left = vec![Span::styled(
                tr!("⚠ 共 {} 处配置错误", "⚠ {} config problem(s)", self.bad.len()),
                theme::warn().add_modifier(Modifier::BOLD),
            )];
            let title_right = if max_off > 0 {
                vec![Span::styled(format!("{}-{}/{}", off + 1, (off + avail).min(body.len()), body.len()), dim())]
            } else {
                vec![]
            };
            let mut out = vec![spread(title_left, title_right, w)];
            if h >= 2 {
                out.push(Line::styled("─".repeat(w), theme::faint()));
            }
            if h > head_h {
                out.extend(body.into_iter().skip(off).take(avail));
            }
            out.resize(h, Line::raw(""));
            out.truncate(h);
            return out;
        }
        let items = self.cur_items();
        let hint_lines: Vec<Line<'static>> = match &self.editing {
            Some(InlineEdit { err: Some(e), .. }) => wrap_width(e, w).into_iter().take(HINT_MAX).map(|l| Line::styled(l, theme::warn())).collect(),
            _ => self
                .cur_item()
                .map(|it| wrap_width(&self.item_hint(it), w).into_iter().take(HINT_MAX).map(|l| Line::styled(l, dim())).collect())
                .unwrap_or_default(),
        };
        let hint_h = if hint_lines.is_empty() { 0 } else { hint_lines.len() + 1 };
        let list_h = h.saturating_sub(hint_h).max(1);

        let name_w = items.iter().map(|&it| self.item_name(it).width()).max().unwrap_or(0).min(w.saturating_sub(14));
        let mut body = Vec::with_capacity(items.len() + 2);
        let title_str = self.cat.name();
        body.push(Line::styled(title_str.to_string(), Style::new().add_modifier(Modifier::BOLD)));
        body.push(Line::styled("─".repeat(w), theme::faint()));

        let mut hl = None;
        for (i, &it) in items.iter().enumerate() {
            let on = self.focus == Focus::Item && i == self.sel_item;
            if on {
                hl = Some(body.len());
            }
            let key_span = match self.item_key(it) {
                Some(c) => Span::styled(c.to_string(), key_style()),
                None => Span::raw(" "),
            };
            let name = clip(&self.item_name(it), name_w);
            let mut left = vec![key_span, Span::raw("  "), Span::raw(name), Span::raw("  ")];
            if on
                && let Some(edit) = &self.editing
                && edit.item == it
            {
                let room = w.saturating_sub(name_w + 9);
                let shown: String = edit
                    .text
                    .chars()
                    .rev()
                    .scan(0, |acc, c| {
                        *acc += c.to_string().width();
                        (*acc <= room).then_some(c)
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                left.extend([
                    Span::styled("> ", theme::accent().add_modifier(Modifier::BOLD)),
                    Span::raw(shown),
                    Span::styled("▏", theme::accent()),
                ]);
                body.push(picked(Line::from(left), w, true));
                continue;
            }
            let (val, mark) = self.item_value(it);
            let mark_w = if mark.is_empty() { 0 } else { mark.width() + 2 };
            let val_room = w.saturating_sub(name_w + 5 + mark_w);
            let mut used = 0;
            for sp in val {
                let sw = sp.width();
                if used + sw <= val_room {
                    left.push(sp);
                    used += sw;
                } else {
                    let rem = val_room.saturating_sub(used);
                    if rem > 1 {
                        left.push(Span::styled(clip(&sp.content, rem).trim_end().to_string(), sp.style));
                    }
                    break;
                }
            }
            let right = if mark.is_empty() { vec![] } else { vec![Span::styled(mark, theme::faint())] };
            body.push(picked(spread(left, right, w), w, on));
        }

        let off = scroll(hl, body.len(), list_h);
        let mut out: Vec<Line<'static>> = body.into_iter().skip(off).take(list_h).collect();
        while out.len() < list_h {
            out.push(Line::raw(""));
        }
        if !hint_lines.is_empty() {
            out.push(Line::raw(""));
            out.extend(hint_lines);
        }
        out.resize(h, Line::raw(""));
        out.truncate(h);
        out
    }

    pub fn lines_in(&self, w: usize, h: usize) -> Vec<Line<'static>> {
        let esc = match (self.typing(), self.focus) {
            (true, _) => t!("取消", "cancel"),
            (false, Focus::Item) => t!("返回分类", "categories"),
            (false, Focus::Cat) => t!("关闭", "close"),
        };
        let mut out = vec![modal_title(t!("设置", "Settings"), theme::accent(), esc_hint(esc), w), Line::raw("")];
        let foot_keys = self.foot_keys();
        let foot = vec![
            Line::styled("─".repeat(w), theme::faint()),
            if self.typing() {
                keys_line(&foot_keys, vec![], w)
            } else {
                keys_line_help(&foot_keys, vec![], w)
            },
        ];
        let bh = h.saturating_sub(out.len() + foot.len());
        if w >= SPLIT_W {
            let (lw, rw) = self.split_w(w);
            let (left, at) = self.left_lines(lw);
            let right = self.right_in(rw, bh);
            let lo = scroll(at, left.len(), bh);
            for i in 0..bh {
                let l = left.get(lo + i).cloned().unwrap_or_default();
                let r = right.get(i).cloned().unwrap_or_default();
                let mut spans = pad(l, lw);
                spans.push(Span::styled(DIVIDER, theme::faint()));
                spans.extend(flat(r));
                out.push(Line::from(spans));
            }
        } else {
            let mut body = Vec::new();
            if self.focus == Focus::Cat {
                let (left, at) = self.left_lines(w);
                let lh = left.len().min((bh * 2 / 5).max(4)).min(bh);
                let lo = scroll(at, left.len(), lh);
                body.extend(left.into_iter().skip(lo).take(lh));
                if body.len() < bh {
                    body.push(Line::styled("┄".repeat(w), theme::faint()));
                }
            }
            let room = bh.saturating_sub(body.len());
            body.extend(self.right_in(w, room));
            body.resize(bh, Line::raw(""));
            out.extend(body);
        }
        out.extend(foot);
        out.truncate(h);
        out
    }
}

fn key_value_spans(raw: Option<&str>, default: &'static str) -> (Vec<Span<'static>>, &'static str) {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    match raw {
        None => (vec![Span::styled(default, bold), Span::styled(t!(" (默认)", " (default)"), dim())], ""),
        Some(s) if s.trim().is_empty() => (vec![Span::styled(t!("已解绑 (\"\")", "unbound (\"\")"), dim())], ""),
        Some(s) => (vec![Span::styled(s.trim().to_string(), bold)], ""),
    }
}

fn opt_str_spans(val: Option<&str>) -> (Vec<Span<'static>>, &'static str) {
    match val {
        None => (vec![Span::styled(t!("未设置", "unset"), dim())], ""),
        Some("") => (vec![Span::styled(t!("\"\" (抑制默认)", "\"\" (suppresses presets)"), dim())], ""),
        Some(s) => (vec![Span::raw(s.to_string())], ""),
    }
}

fn list_value_spans(list: &[String]) -> (Vec<Span<'static>>, &'static str) {
    if list.is_empty() {
        (vec![Span::styled(t!("空", "empty"), dim())], "")
    } else {
        (vec![Span::raw(list.join(", "))], "")
    }
}

fn format_secs(secs: u64) -> String {
    if secs.is_multiple_of(86400) {
        format!("{}d", secs / 86400)
    } else if secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

/// Template written when opening `config.toml` for the first time from the settings page.
pub const CONFIG_TEMPLATE: Tr = Tr::new(
    "# aca 的配置:账号、工具、界面的设置。写法见 https://github.com/cheny-00/aca/blob/main/docs/configuration.zh-CN.md\n",
    "# aca config: accounts, tools, interface settings. See https://github.com/cheny-00/aca/blob/main/docs/configuration.md\n",
);
