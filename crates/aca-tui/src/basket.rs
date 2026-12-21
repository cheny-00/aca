//! Local workbench history & material staging basket (X2).
//!
//! Opens from the main list on `@`, pins the original receiving target (if any),
//! lists only local ACL-visible registered sources, stages only selectors
//! (`aca_records::context::Selection`), previews via X1 `context::preview`, and
//! commits via X1 `context::write_preview` only after explicit confirmation.

use std::path::Path;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use aca_core::config::Config;
use aca_core::session::{self, Unsent};
use aca_core::store::Store;
use aca_core::{t, tr};
use aca_records::context::{
    self, DEFAULT_BUDGET, LiveAccess, MAX_BUDGET, MAX_SELECTIONS, MAX_TURNS_PER_SELECTION, MIN_BUDGET, Preview, Request, Selection, SourceEntry,
    Target, TurnEntry,
};

use crate::ops::{Job, Outcome};
use crate::overlay::{Flow, Fx, Overlay, kit};
use crate::sheet::{self, Key};
use crate::theme;

/// Budget steps navigable with `-`/`[` and `+`/`=`/`]`.
const BUDGET_STEPS: &[usize] = &[MIN_BUDGET, 512, 1024, 2048, 4096, 8192, 16 * 1024, DEFAULT_BUDGET, 64 * 1024, 128 * 1024, MAX_BUDGET];

const UNDO_CAP: usize = 64;

/// Explicit non-shell tool/account pair for `N` (create new session with context).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolChoice {
    pub tool: String,
    pub account: String,
}

/// Explicit parameters for creating a new session with delivered context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewSpec {
    pub tool: String,
    pub account: String,
    pub group: String,
    pub dir: String,
    pub title: String,
    pub backend: Option<aca_core::backend::Kind>,
}

/// Background delivery action dispatched only after explicit preview confirmation.
#[derive(Clone, Debug, PartialEq)]
pub enum BasketAct {
    Paste { target_id: String, target_title: String, preview: Box<Preview> },
    NewSession { spec: NewSpec, preview: Box<Preview> },
}

impl BasketAct {
    pub fn doing(&self) -> String {
        match self {
            BasketAct::Paste { target_title, .. } => tr!("正在向「{}」粘贴上下文…", "pasting context into “{}”…", short(target_title)),
            BasketAct::NewSession { spec, .. } => {
                tr!("正在用 {} 新建会话并交付上下文…", "creating {} session with context…", crate::tools::spec(&spec.tool, &spec.account))
            }
        }
    }

    pub fn run(&self, store: &Store, cfg: &Config) -> Outcome {
        let fresh_store;
        let fresh_cfg;
        let (active_store, active_cfg) = if store.is_disk() {
            match store.reopen_live() {
                Ok(s) => {
                    fresh_store = s;
                    fresh_cfg = aca_core::config::load();
                    (&fresh_store, &fresh_cfg)
                }
                Err(e) => return Outcome::Failed(e),
            }
        } else {
            (store, cfg)
        };

        match self {
            BasketAct::Paste { target_id, target_title, preview } => {
                // Pre-check target live state & ACL before writing any file.
                if let Err(err) = session::can_paste_verified(active_store, active_cfg, target_id) {
                    return Outcome::Failed(unsent_msg(err, false));
                }
                let delivered = match context::write_preview(active_store, active_cfg, preview) {
                    Ok(d) => d,
                    Err(e) => return Outcome::Failed(e),
                };
                match session::paste_verified(active_store, active_cfg, target_id, &delivered.handoff_note) {
                    Ok(()) => Outcome::Done(tr!(
                        "已粘贴上下文到「{}」({} 项，{} 字节，未发送回车)",
                        "pasted context into “{}” ({} items, {} bytes; Enter not sent)",
                        short(target_title),
                        delivered.items.len(),
                        delivered.bytes
                    )),
                    Err(err) => {
                        let _ = std::fs::remove_file(&delivered.path);
                        Outcome::Failed(unsent_msg(err, true))
                    }
                }
            }
            BasketAct::NewSession { spec, preview } => {
                let expanded_dir = aca_core::paths::expand(&spec.dir);
                if spec.dir.trim().is_empty() || !Path::new(&expanded_dir).is_dir() {
                    return Outcome::Failed(tr!("新建会话目录无效:{}", "invalid directory for new session: {}", spec.dir));
                }
                if !spec.group.is_empty()
                    && let Err(e) = active_store.can_create_in_group(&spec.group)
                {
                    return Outcome::Failed(e);
                }
                let delivered = match context::write_preview(active_store, active_cfg, preview) {
                    Ok(d) => d,
                    Err(e) => return Outcome::Failed(e),
                };
                let n = session::New {
                    tool: crate::tools::spec(&spec.tool, &spec.account),
                    dir: spec.dir.clone(),
                    title: spec.title.clone(),
                    group: spec.group.clone(),
                    parent: "-".into(),
                    by_you: active_store.is_owner(),
                    backend: Some(crate::create::resolved_backend(spec.backend)),
                    ..Default::default()
                };
                match session::create_saying(active_store, active_cfg, n, &delivered.handoff_note) {
                    Ok((s, None)) => Outcome::Made {
                        msg: tr!(
                            "已新建会话「{}」并交付上下文({} 项，{} 字节)",
                            "created session “{}” with context ({} items, {} bytes)",
                            short(&s.title),
                            delivered.items.len(),
                            delivered.bytes
                        ),
                        id: s.id,
                    },
                    Ok((_, Some(why))) => {
                        let _ = std::fs::remove_file(&delivered.path);
                        Outcome::Failed(tr!(
                            "新会话已启动但上下文未送达，已清理未交付文件:{why}",
                            "new session started but context was not delivered (bundle removed): {why}"
                        ))
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&delivered.path);
                        Outcome::Failed(tr!(
                            "新建会话失败，已清理未交付文件:{e}",
                            "failed to create session (undelivered bundle removed): {e}"
                        ))
                    }
                }
            }
        }
    }
}

fn unsent_msg(err: Unsent, cleaned: bool) -> String {
    match (err, cleaned) {
        (Unsent::Asking, false) => t!("目标会话正在等待确认，未粘贴上下文", "target session is waiting for confirmation; context not pasted").into(),
        (Unsent::Asking, true) => {
            t!("目标会话正在等待确认，已取消粘贴并清理临时文件", "target session is waiting for confirmation; paste cancelled and bundle removed")
                .into()
        }
        (Unsent::Stopped, false) => t!("目标会话未运行，未粘贴上下文", "target session is not running; context not pasted").into(),
        (Unsent::Stopped, true) => {
            t!("目标会话未运行，已取消粘贴并清理临时文件", "target session is not running; paste cancelled and bundle removed").into()
        }
        (Unsent::Failed(e), false) => e,
        (Unsent::Failed(e), true) => tr!("粘贴上下文失败，已清理未交付文件:{e}", "failed to paste context (undelivered bundle removed): {e}"),
    }
}

fn sel_id(s: &Selection) -> &str {
    match s {
        Selection::Turns { session, .. } | Selection::Diff { session } => session.as_str(),
    }
}

fn short(s: &str) -> String {
    const MAX: usize = 16;
    if s.chars().count() <= MAX {
        return s.to_string();
    }
    let head: String = s.chars().take(MAX - 1).collect();
    format!("{head}…")
}

/// Live data boundary so unit tests can inject an isolated in-memory store.
pub(crate) trait Provider {
    fn live_access(&self, target: Option<&Target>) -> Result<LiveAccess, String>;
    fn list_sources(&self, target: Option<&Target>) -> Result<Vec<SourceEntry>, String>;
    fn list_turns(&self, target: &Target, source: &str) -> Result<Vec<TurnEntry>, String>;
    fn preview(&self, req: &Request) -> Result<Preview, String>;
}

struct LiveProvider;

impl Provider for LiveProvider {
    fn live_access(&self, target: Option<&Target>) -> Result<LiveAccess, String> {
        let store = Store::open_scoped()?;
        let cfg = aca_core::config::load();
        context::live_access(&store, &cfg, target)
    }

    fn list_sources(&self, target: Option<&Target>) -> Result<Vec<SourceEntry>, String> {
        let store = Store::open_scoped()?;
        let cfg = aca_core::config::load();
        context::list_sources(&store, &cfg, target)
    }

    fn list_turns(&self, target: &Target, source: &str) -> Result<Vec<TurnEntry>, String> {
        let store = Store::open_scoped()?;
        let cfg = aca_core::config::load();
        context::list_turns(&store, &cfg, target, source)
    }

    fn preview(&self, req: &Request) -> Result<Preview, String> {
        let store = Store::open_scoped()?;
        let cfg = aca_core::config::load();
        context::preview(&store, &cfg, req)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pane {
    Sources,
    Turns,
    Staged,
}

enum Mode {
    Pick,
    ConfirmPaste { preview: Box<Preview>, scroll: usize },
    ConfirmNew { preview: Box<Preview>, scroll: usize, backend_picker: Option<aca_core::backend::Kind> },
}

/// Interactive context staging basket overlay.
pub struct Basket {
    provider: Box<dyn Provider>,
    /// Immutable pinned target session id captured at entry (never changes when switching sources).
    pinned_id: Option<String>,
    /// Live title for `pinned_id` refreshed from `sources`; cleared whenever unavailable/revoked.
    pinned_title: Option<String>,
    /// Available non-shell tool/account pairs for `N`.
    tools: Vec<ToolChoice>,
    tool_idx: usize,
    /// Available ACL-visible groups for `N`.
    groups: Vec<String>,
    group_idx: usize,
    /// Working directory for `N`.
    new_dir: String,
    /// Optional target backend override for `N`. None uses the active host default.
    new_backend: Option<aca_core::backend::Kind>,
    /// Live ACL-visible sources (cleared on every reload/error).
    sources: Vec<SourceEntry>,
    source_sel: usize,
    /// Live verified turns for `turns_for` (cleared on every reload/source change/error).
    turns_for: String,
    turns: Vec<TurnEntry>,
    turns_err: Option<String>,
    turn_sel: usize,
    /// Optional turn range anchor `(source_id, start_turn)` started with `v`.
    range_anchor: Option<(String, usize)>,
    /// Staged selectors ONLY — never stores cached titles or snippets.
    items: Vec<Selection>,
    staged_sel: usize,
    /// Undo stack of prior selector lists.
    undo: Vec<Vec<Selection>>,
    /// Active byte budget for preview/delivery.
    budget: usize,
    /// Live preview for current basket (cleared on empty basket, reload, or error).
    live_preview: Option<Preview>,
    preview_err: Option<String>,
    /// Top-level live load error (e.g. pinned target revoked/unavailable).
    load_err: Option<String>,
    pane: Pane,
    mode: Mode,
}

impl Basket {
    pub fn open(pinned_id: Option<String>, tools: Vec<ToolChoice>, groups: Vec<String>, new_dir: String) -> Self {
        Self::with_provider(Box::new(LiveProvider), pinned_id, tools, groups, new_dir)
    }

    pub(crate) fn with_provider(
        provider: Box<dyn Provider>,
        pinned_id: Option<String>,
        tools: Vec<ToolChoice>,
        mut groups: Vec<String>,
        new_dir: String,
    ) -> Self {
        if groups.is_empty() {
            groups.push(String::new());
        }
        let mut b = Self {
            provider,
            pinned_id,
            pinned_title: None,
            tools,
            tool_idx: 0,
            groups,
            group_idx: 0,
            new_dir,
            new_backend: None,
            sources: Vec::new(),
            source_sel: 0,
            turns_for: String::new(),
            turns: Vec::new(),
            turns_err: None,
            turn_sel: 0,
            range_anchor: None,
            items: Vec::new(),
            staged_sel: 0,
            undo: Vec::new(),
            budget: DEFAULT_BUDGET,
            live_preview: None,
            preview_err: None,
            load_err: None,
            pane: Pane::Sources,
            mode: Mode::Pick,
        };
        b.refresh_all();
        b
    }

    fn browse_target(&self) -> Target {
        match &self.pinned_id {
            Some(id) => Target::Session(id.clone()),
            None => self.new_target(),
        }
    }

    fn current_tool(&self) -> (&str, &str) {
        self.tools.get(self.tool_idx).map_or(("", ""), |t| (t.tool.as_str(), t.account.as_str()))
    }

    fn current_group(&self) -> &str {
        self.groups.get(self.group_idx).map_or("", String::as_str)
    }

    fn new_target(&self) -> Target {
        let (tool, account) = self.current_tool();
        Target::NewSession {
            group: self.current_group().to_string(),
            tool: tool.to_string(),
            account: account.to_string(),
            title: String::new(),
        }
    }

    fn effective_backend(&self) -> aca_core::backend::Kind {
        crate::create::resolved_backend(self.new_backend)
    }

    fn current_new_spec(&self) -> NewSpec {
        let (tool, account) = self.current_tool();
        NewSpec {
            tool: tool.to_string(),
            account: account.to_string(),
            group: self.current_group().to_string(),
            dir: self.new_dir.clone(),
            title: String::new(),
            backend: self.new_backend,
        }
    }

    fn current_source_id(&self) -> Option<&str> {
        self.sources.get(self.source_sel).map(|s| s.id.as_str())
    }

    fn purge_all_sensitive(&mut self, msg: &str) {
        self.sources.clear();
        self.source_sel = 0;
        self.pinned_title = None;
        self.turns_for.clear();
        self.turns.clear();
        self.turns_err = None;
        self.turn_sel = 0;
        self.range_anchor = None;
        self.items.clear();
        self.staged_sel = 0;
        self.undo.clear();
        self.live_preview = None;
        self.preview_err = None;
        self.groups = vec![String::new()];
        self.group_idx = 0;
        self.mode = Mode::Pick;
        self.load_err = Some(msg.to_string());
    }

    /// Lightweight live ACL invalidation run on normal session list refreshes:
    /// never reads transcripts or Git diffs, never resets scroll, and never silently
    /// swaps an open confirmation modal's preview/token.
    fn sync_live_access(&mut self) -> Flow {
        let target = self.browse_target();
        let Ok(access) = self.provider.live_access(Some(&target)) else {
            self.purge_all_sensitive(t!("权限或目标状态已变更，暂存篮已清空", "access or target changed; basket cleared"));
            return Flow::Close;
        };
        if !access.target_ok {
            self.purge_all_sensitive(t!("接收目标已失效或无权访问", "target is no longer available"));
            return Flow::Close;
        }

        let mut vis_changed = false;
        let visible_group = |id: &str| access.sources.iter().find(|(sid, _)| sid == id).map(|(_, g)| g.as_str());

        let prev_source_id = self.current_source_id().map(str::to_string);
        let mut moved_sources: Vec<String> = Vec::new();
        let mut retained = Vec::with_capacity(self.sources.len());
        for mut src in std::mem::take(&mut self.sources) {
            match visible_group(&src.id) {
                Some(live_grp) => {
                    if src.group != live_grp {
                        src.group = live_grp.to_string();
                        moved_sources.push(src.id.clone());
                        vis_changed = true;
                    }
                    retained.push(src);
                }
                None => vis_changed = true,
            }
        }
        self.sources = retained;
        if vis_changed {
            if let Some(prev) = prev_source_id
                && let Some(pos) = self.sources.iter().position(|s| s.id == prev)
            {
                self.source_sel = pos;
            } else if self.sources.is_empty() {
                self.source_sel = 0;
            } else {
                self.source_sel = self.source_sel.min(self.sources.len() - 1);
            }
        }

        let cur_group = self.current_group().to_string();
        let prev_groups_len = self.groups.len();
        self.groups.retain(|g| g.is_empty() || access.groups.contains(g));
        if self.groups.len() != prev_groups_len {
            vis_changed = true;
        }
        if self.groups.is_empty() {
            self.groups.push(String::new());
        }
        self.group_idx = self.groups.iter().position(|g| g.as_str() == cur_group).unwrap_or(0);
        let selected_group_revoked = !cur_group.is_empty() && !access.groups.contains(&cur_group);

        let is_visible = |id: &str| visible_group(id).is_some();
        let prev_items_len = self.items.len();
        self.items.retain(|sel| is_visible(sel_id(sel)));
        if self.items.len() != prev_items_len {
            vis_changed = true;
            self.clamp_staged();
            self.undo.clear();
        } else {
            for hist in &mut self.undo {
                let before = hist.len();
                hist.retain(|sel| is_visible(sel_id(sel)));
                if hist.len() != before {
                    vis_changed = true;
                }
            }
        }

        if !self.turns_for.is_empty() && (!is_visible(&self.turns_for) || moved_sources.contains(&self.turns_for)) {
            self.turns_for.clear();
            self.turns.clear();
            self.turns_err = None;
            self.turn_sel = 0;
            vis_changed = true;
        }
        if let Some((ref src_id, _)) = self.range_anchor
            && !is_visible(src_id)
        {
            self.range_anchor = None;
            vis_changed = true;
        }

        let preview_invalid = |pv: &Preview| {
            pv.items
                .iter()
                .any(|it| !is_visible(&it.source_id) || moved_sources.contains(&it.source_id))
        };
        if self.live_preview.as_ref().is_some_and(preview_invalid) {
            self.live_preview = None;
            vis_changed = true;
        }

        let drop_confirm = match &self.mode {
            Mode::Pick => false,
            Mode::ConfirmPaste { preview, .. } => preview_invalid(preview),
            Mode::ConfirmNew { preview, .. } => {
                if selected_group_revoked || preview_invalid(preview) {
                    true
                } else {
                    match self.provider.live_access(Some(&self.new_target())) {
                        Ok(new_acc) if new_acc.target_ok => preview
                            .items
                            .iter()
                            .any(|it| !new_acc.sources.iter().any(|(sid, _)| sid == &it.source_id)),
                        _ => true,
                    }
                }
            }
        };
        if drop_confirm {
            self.mode = Mode::Pick;
            vis_changed = true;
        }

        if vis_changed {
            self.turns_err = None;
            self.preview_err = None;
            self.load_err = Some(
                t!(
                    "权限或分组状态已变更，已清除失效项",
                    "access or group visibility changed; revoked items cleared"
                )
                .into(),
            );
        }

        Flow::Stay
    }

    /// Re-fetches all live ACL-visible state, clearing stale titles, turns, and previews first.
    fn refresh_all(&mut self) {
        let prev_source = self.current_source_id().map(str::to_string);
        self.sources.clear();
        self.pinned_title = None;
        self.turns_for.clear();
        self.turns.clear();
        self.turns_err = None;
        self.live_preview = None;
        self.preview_err = None;
        self.load_err = None;

        let target = self.browse_target();
        let mut any_revoked = false;
        if let Ok(acc) = self.provider.live_access(Some(&target)) {
            let cur_group = self.current_group().to_string();
            let before = self.groups.len();
            self.groups.retain(|g| g.is_empty() || acc.groups.contains(g));
            if self.groups.len() != before {
                any_revoked = true;
            }
            if self.groups.is_empty() {
                self.groups.push(String::new());
            }
            self.group_idx = self.groups.iter().position(|g| g.as_str() == cur_group).unwrap_or(0);
        }

        match self.provider.list_sources(Some(&target)) {
            Ok(list) => {
                self.sources = list;
                if let Some(pid) = &self.pinned_id {
                    self.pinned_title = self.sources.iter().find(|s| &s.id == pid).map(|s| s.title.clone());
                }
                if let Some(prev) = prev_source
                    && let Some(pos) = self.sources.iter().position(|s| s.id == prev)
                {
                    self.source_sel = pos;
                } else if self.sources.is_empty() {
                    self.source_sel = 0;
                } else {
                    self.source_sel = self.source_sel.min(self.sources.len() - 1);
                }
            }
            Err(_) => {
                self.purge_all_sensitive(t!("权限或目标状态已变更，暂存篮已清空", "access or target changed; basket cleared"));
                return;
            }
        }

        let before_items = self.items.len();
        self.items.retain(|sel| self.sources.iter().any(|s| s.id == sel_id(sel)));
        if self.items.len() != before_items {
            any_revoked = true;
            self.clamp_staged();
            self.undo.clear();
        } else {
            for hist in &mut self.undo {
                let before = hist.len();
                hist.retain(|sel| self.sources.iter().any(|s| s.id == sel_id(sel)));
                if hist.len() != before {
                    any_revoked = true;
                }
            }
        }

        if let Some((ref src_id, _)) = self.range_anchor
            && !self.sources.iter().any(|s| &s.id == src_id)
        {
            self.range_anchor = None;
        }

        self.load_current_turns();
        self.refresh_live_preview();

        // Never silently replace an open confirmation preview/token; keep it only if unchanged.
        let confirm = match &self.mode {
            Mode::Pick => None,
            Mode::ConfirmPaste { preview, .. } => Some((false, preview.token.clone())),
            Mode::ConfirmNew { preview, .. } => Some((true, preview.token.clone())),
        };
        if let Some((is_new, old_token)) = confirm {
            let still_matches = if any_revoked || self.items.is_empty() {
                false
            } else if is_new {
                self.provider
                    .preview(&Request { target: self.new_target(), items: self.items.clone(), budget: self.budget })
                    .is_ok_and(|pv| pv.token == old_token)
            } else {
                self.pinned_id.clone().is_some_and(|pid| {
                    self.provider
                        .preview(&Request { target: Target::Session(pid), items: self.items.clone(), budget: self.budget })
                        .is_ok_and(|pv| pv.token == old_token)
                })
            };
            if !still_matches {
                self.mode = Mode::Pick;
            }
        }

        if any_revoked {
            self.turns_err = None;
            self.preview_err = None;
            self.load_err = Some(
                t!(
                    "权限或分组状态已变更，已清除失效项",
                    "access or group visibility changed; revoked items cleared"
                )
                .into(),
            );
        }
    }

    fn load_current_turns(&mut self) {
        self.turns.clear();
        self.turns_err = None;
        self.turns_for.clear();
        let Some(src_id) = self.current_source_id().map(str::to_string) else {
            self.turn_sel = 0;
            return;
        };
        let target = self.browse_target();
        self.turns_for = src_id.clone();
        match self.provider.list_turns(&target, &src_id) {
            Ok(ts) => {
                self.turns = ts;
                if self.turns.is_empty() {
                    self.turn_sel = 0;
                } else {
                    self.turn_sel = self.turn_sel.min(self.turns.len() - 1);
                }
            }
            Err(e) => {
                self.turn_sel = 0;
                self.turns_err = Some(e);
            }
        }
    }

    fn refresh_live_preview(&mut self) {
        self.live_preview = None;
        self.preview_err = None;
        if self.items.is_empty() {
            return;
        }
        let req = Request { target: self.browse_target(), items: self.items.clone(), budget: self.budget };
        match self.provider.preview(&req) {
            Ok(pv) => self.live_preview = Some(pv),
            Err(e) => self.preview_err = Some(e),
        }
    }

    fn push_undo(&mut self) {
        if self.undo.len() >= UNDO_CAP {
            self.undo.remove(0);
        }
        self.undo.push(self.items.clone());
    }

    fn clamp_staged(&mut self) {
        if self.items.is_empty() {
            self.staged_sel = 0;
        } else {
            self.staged_sel = self.staged_sel.min(self.items.len() - 1);
        }
    }

    fn toggle_selection(&mut self, sel: Selection, fx: &mut Fx) {
        if let Some(pos) = self.items.iter().position(|x| x == &sel) {
            self.push_undo();
            self.items.remove(pos);
            self.clamp_staged();
            self.refresh_live_preview();
            return;
        }
        if self.items.len() >= MAX_SELECTIONS {
            fx.say(tr!(
                "已达暂存篮上限({} 项)",
                "basket limit reached (max {} items)",
                MAX_SELECTIONS
            ));
            return;
        }
        self.push_undo();
        self.items.push(sel);
        self.staged_sel = self.items.len() - 1;
        self.refresh_live_preview();
    }

    fn toggle_diff(&mut self, fx: &mut Fx) {
        let Some(src_id) = self.current_source_id().map(str::to_string) else {
            fx.say(t!("没有可选择的来源会话", "no visible source session"));
            return;
        };
        self.toggle_selection(Selection::Diff { session: src_id }, fx);
    }

    fn toggle_turn_space(&mut self, fx: &mut Fx) {
        let Some(src_id) = self.current_source_id().map(str::to_string) else {
            fx.say(t!("没有可选择的来源会话", "no visible source session"));
            return;
        };
        let Some(cur) = self.turns.get(self.turn_sel).map(|t| t.index) else {
            fx.say(t!("该来源没有可选择的轮次", "this source has no selectable turns"));
            return;
        };
        if let Some((anchor_src, anchor_turn)) = self.range_anchor.take()
            && anchor_src == src_id
        {
            let (lo, hi) = (anchor_turn.min(cur), anchor_turn.max(cur));
            if hi - lo + 1 > MAX_TURNS_PER_SELECTION {
                fx.say(tr!(
                    "单次最多选择 {} 轮(当前 {} 轮)",
                    "at most {} turns per selection (got {})",
                    MAX_TURNS_PER_SELECTION,
                    hi - lo + 1
                ));
                return;
            }
            self.toggle_selection(Selection::Turns { session: src_id, start: lo, end: hi }, fx);
            return;
        }
        self.toggle_selection(Selection::Turns { session: src_id, start: cur, end: cur }, fx);
    }

    fn toggle_range_anchor(&mut self, fx: &mut Fx) {
        let Some(src_id) = self.current_source_id().map(str::to_string) else { return };
        let Some(cur) = self.turns.get(self.turn_sel).map(|t| t.index) else {
            fx.say(t!("该来源没有可选择的轮次", "this source has no selectable turns"));
            return;
        };
        if self.range_anchor.as_ref().is_some_and(|(s, a)| s == &src_id && *a == cur) {
            self.range_anchor = None;
        } else {
            self.range_anchor = Some((src_id, cur));
        }
    }

    fn step_budget(&mut self, dir: isize) {
        let cur_idx = BUDGET_STEPS.iter().position(|&b| b >= self.budget).unwrap_or(BUDGET_STEPS.len() - 1);
        let next_idx = if dir < 0 { cur_idx.saturating_sub(1) } else { (cur_idx + 1).min(BUDGET_STEPS.len() - 1) };
        let next = BUDGET_STEPS[next_idx].clamp(MIN_BUDGET, MAX_BUDGET);
        if next != self.budget {
            self.budget = next;
            self.refresh_live_preview();
        }
    }

    fn reorder_staged(&mut self, dir: isize) {
        if self.items.len() < 2 {
            return;
        }
        let i = self.staged_sel;
        let Some(j) = i.checked_add_signed(dir).filter(|&j| j < self.items.len()) else { return };
        self.push_undo();
        self.items.swap(i, j);
        self.staged_sel = j;
        self.refresh_live_preview();
    }

    fn remove_staged(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.push_undo();
        self.items.remove(self.staged_sel);
        self.clamp_staged();
        self.refresh_live_preview();
    }

    fn undo_items(&mut self, fx: &mut Fx) {
        let Some(prev) = self.undo.pop() else {
            fx.say(t!("没有可撤销的操作", "nothing to undo"));
            return;
        };
        self.items = prev;
        self.clamp_staged();
        self.refresh_live_preview();
    }

    fn clear_items(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.push_undo();
        self.items.clear();
        self.staged_sel = 0;
        self.live_preview = None;
        self.preview_err = None;
    }

    fn move_cursor(&mut self, dir: isize) {
        match self.pane {
            Pane::Sources => {
                if self.sources.is_empty() {
                    return;
                }
                let next = self.source_sel.saturating_add_signed(dir).min(self.sources.len() - 1);
                if next != self.source_sel {
                    self.source_sel = next;
                    self.turn_sel = 0;
                    self.range_anchor = None;
                    self.load_current_turns();
                }
            }
            Pane::Turns => {
                if self.turns.is_empty() {
                    return;
                }
                self.turn_sel = self.turn_sel.saturating_add_signed(dir).min(self.turns.len() - 1);
            }
            Pane::Staged => {
                if self.items.is_empty() {
                    return;
                }
                self.staged_sel = self.staged_sel.saturating_add_signed(dir).min(self.items.len() - 1);
            }
        }
    }

    fn enter_confirm_paste(&mut self, fx: &mut Fx) {
        let Some(pid) = self.pinned_id.clone() else {
            fx.say(t!("当前未固定接收会话，请按 N 新建会话交付", "no pinned target session; press N to create a new session"));
            return;
        };
        if self.items.is_empty() {
            fx.say(t!("暂存篮为空，请先选择轮次或 Diff", "basket is empty; select turns or diff first"));
            return;
        }
        let req = Request { target: Target::Session(pid), items: self.items.clone(), budget: self.budget };
        match self.provider.preview(&req) {
            Ok(pv) => {
                self.live_preview = Some(pv.clone());
                self.preview_err = None;
                self.mode = Mode::ConfirmPaste { preview: Box::new(pv), scroll: 0 };
            }
            Err(e) => {
                self.live_preview = None;
                self.preview_err = Some(e.clone());
                fx.say(e);
            }
        }
    }

    fn enter_confirm_new(&mut self, fx: &mut Fx) {
        if self.items.is_empty() {
            fx.say(t!("暂存篮为空，请先选择轮次或 Diff", "basket is empty; select turns or diff first"));
            return;
        }
        if self.tools.is_empty() {
            fx.say(t!("没有可用于新建会话的工具配置", "no configured tool available for a new session"));
            return;
        }
        let req = Request { target: self.new_target(), items: self.items.clone(), budget: self.budget };
        match self.provider.preview(&req) {
            Ok(pv) => {
                self.preview_err = None;
                self.mode = Mode::ConfirmNew { preview: Box::new(pv), scroll: 0, backend_picker: None };
            }
            Err(e) => {
                self.preview_err = Some(e.clone());
                fx.say(e);
            }
        }
    }

    fn cycle_new_tool(&mut self, fx: &mut Fx) {
        if self.tools.len() <= 1 {
            return;
        }
        let prev = self.tool_idx;
        self.tool_idx = (self.tool_idx + 1) % self.tools.len();
        let req = Request { target: self.new_target(), items: self.items.clone(), budget: self.budget };
        match self.provider.preview(&req) {
            Ok(pv) => self.mode = Mode::ConfirmNew { preview: Box::new(pv), scroll: 0, backend_picker: None },
            Err(e) => {
                self.tool_idx = prev;
                fx.say(e);
            }
        }
    }

    fn cycle_new_group(&mut self, fx: &mut Fx) {
        if self.groups.len() <= 1 {
            return;
        }
        let prev = self.group_idx;
        self.group_idx = (self.group_idx + 1) % self.groups.len();
        let req = Request { target: self.new_target(), items: self.items.clone(), budget: self.budget };
        match self.provider.preview(&req) {
            Ok(pv) => self.mode = Mode::ConfirmNew { preview: Box::new(pv), scroll: 0, backend_picker: None },
            Err(e) => {
                self.group_idx = prev;
                fx.say(e);
            }
        }
    }

    fn target_line(&self, w: usize) -> Line<'static> {
        let text = match (&self.pinned_id, &self.pinned_title) {
            (Some(id), Some(title)) => tr!("目标: {id}「{title}」", "Target: {id} “{title}”"),
            (Some(id), None) => tr!("目标: {id} (已失效/无权访问)", "Target: {id} (unavailable)"),
            (None, _) => t!("目标: 仅新建会话 (按 N)", "Target: new session only (press N)").to_string(),
        };
        let style = match (&self.pinned_id, &self.pinned_title) {
            (Some(_), Some(_)) => Style::new().fg(theme::pal().accent).add_modifier(Modifier::BOLD),
            (Some(_), None) => Style::new().fg(theme::pal().red).add_modifier(Modifier::BOLD),
            (None, _) => kit::dim(),
        };
        Line::from(Span::styled(kit::clip(&text, w).trim_end().to_string(), style))
    }

    fn summary_line(&self, w: usize) -> Line<'static> {
        let count = tr!("已选 {} 项", "Selected {}", self.items.len());
        let budget = match &self.live_preview {
            Some(pv) => {
                let trunc = if pv.truncated { t!(" [已截断]", " [truncated]") } else { "" };
                tr!("{}/{} 字节{trunc}", "{}/{} bytes{trunc}", pv.bytes, pv.budget)
            }
            None => tr!("预算 {} 字节", "budget {} bytes", self.budget),
        };
        let mut left = vec![Span::styled(count, Style::new().add_modifier(Modifier::BOLD)), Span::styled(" · ", kit::dim())];
        let b_style = if self.live_preview.as_ref().is_some_and(|p| p.truncated) {
            Style::new().fg(theme::pal().amber).add_modifier(Modifier::BOLD)
        } else {
            kit::dim()
        };
        left.push(Span::styled(budget, b_style));
        let mut right = Vec::new();
        if let Some((_, a)) = &self.range_anchor {
            right.push(Span::styled(
                tr!("范围起点 #{a}", "range from #{a}"),
                Style::new().fg(theme::pal().amber).add_modifier(Modifier::BOLD),
            ));
        }
        kit::spread(left, right, w)
    }

    fn live_source_title(&self, id: &str) -> Option<&str> {
        self.sources.iter().find(|s| s.id == id).map(|s| s.title.as_str())
    }

    fn turn_staged_order(&self, src_id: &str, turn: usize) -> Option<usize> {
        self.items.iter().position(|sel| {
            matches!(sel, Selection::Turns { session, start, end } if session.as_str() == src_id && (*start..=*end).contains(&turn))
        })
    }

    fn diff_staged_order(&self, src_id: &str) -> Option<usize> {
        self.items.iter().position(|sel| matches!(sel, Selection::Diff { session } if session.as_str() == src_id))
    }

    fn render_pick(&self, w: usize, h: usize) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        let accent = Style::new().fg(theme::pal().accent);
        out.push(kit::modal_title(t!("上下文暂存篮", "Context Basket"), accent, kit::esc_hint(t!("取消", "cancel")), w));
        out.push(self.target_line(w));
        out.push(self.summary_line(w));

        if let Some(err) = self.load_err.as_ref().or(self.preview_err.as_ref()) {
            out.push(Line::from(Span::styled(
                kit::clip(&format!("! {err}"), w).trim_end().to_string(),
                Style::new().fg(theme::pal().red),
            )));
        } else {
            out.push(Line::from(Span::styled("─".repeat(w), Style::new().fg(theme::pal().rule))));
        }

        // Reserve 1 line for footer at the bottom.
        let body_h = h.saturating_sub(out.len() + 1).max(6);
        let src_h = (body_h / 3).max(2);
        let staged_h = (body_h / 3).max(2);
        let turns_h = body_h.saturating_sub(src_h + staged_h).max(2);

        // 1. Sources pane
        out.push(pane_header(t!("来源会话", "Sources"), self.pane == Pane::Sources, w));
        let src_rows = src_h.saturating_sub(1);
        if self.sources.is_empty() {
            out.push(Line::from(Span::styled(t!("  (无可见的已登记来源)", "  (no visible registered sources)"), kit::dim())));
        } else {
            let start = scroll_window(self.source_sel, self.sources.len(), src_rows);
            for (idx, src) in self.sources.iter().enumerate().skip(start).take(src_rows) {
                let diff_tag = match self.diff_staged_order(&src.id) {
                    Some(ord) => tr!(" [Diff #{}]", " [Diff #{}]", ord + 1),
                    None => String::new(),
                };
                let grp = if src.group.is_empty() { t!("未分组", "ungrouped") } else { src.group.as_str() };
                let text = format!("  {} · {} ({grp}){diff_tag}", src.id, src.title);
                let line = Line::from(Span::raw(kit::clip(&text, w).trim_end().to_string()));
                out.push(kit::picked(line, w, idx == self.source_sel && self.pane == Pane::Sources));
            }
        }

        // 2. Turns pane
        let turns_label = match self.current_source_id() {
            Some(id) => tr!("对话轮次 · {id} (Space 单轮 · v 范围 · d Diff)", "Turns · {id} (Space turn · v range · d diff)"),
            None => t!("对话轮次", "Turns").to_string(),
        };
        out.push(pane_header(&turns_label, self.pane == Pane::Turns, w));
        let turn_rows = turns_h.saturating_sub(1);
        if let Some(err) = &self.turns_err {
            out.push(Line::from(Span::styled(
                kit::clip(&format!("  ! {err}"), w).trim_end().to_string(),
                Style::new().fg(theme::pal().amber),
            )));
        } else if self.turns.is_empty() {
            out.push(Line::from(Span::styled(t!("  (无可选轮次)", "  (no selectable turns)"), kit::dim())));
        } else {
            let start = scroll_window(self.turn_sel, self.turns.len(), turn_rows);
            let src_id = self.turns_for.as_str();
            for (idx, turn) in self.turns.iter().enumerate().skip(start).take(turn_rows) {
                let mark = match self.turn_staged_order(src_id, turn.index) {
                    Some(ord) => format!("[#{}]", ord + 1),
                    None if self.range_anchor.as_ref().is_some_and(|(s, a)| s.as_str() == src_id && *a == turn.index) => "[v]".to_string(),
                    None => "[ ]".to_string(),
                };
                let text = format!("  {mark} #{} {}", turn.index, turn.snippet);
                let line = Line::from(Span::raw(kit::clip(&text, w).trim_end().to_string()));
                out.push(kit::picked(line, w, idx == self.turn_sel && self.pane == Pane::Turns));
            }
        }

        // 3. Staged basket pane (selectors rendered with live titles only)
        out.push(pane_header(
            &tr!("已暂存顺序 ({}/{})", "Staged Order ({}/{})", self.items.len(), MAX_SELECTIONS),
            self.pane == Pane::Staged,
            w,
        ));
        let staged_rows = h.saturating_sub(out.len() + 1);
        if self.items.is_empty() {
            out.push(Line::from(Span::styled(
                t!("  (空篮 — 用 Space 选轮次，v 选范围，d 选 Diff)", "  (empty — Space turn, v range, d diff)"),
                kit::dim(),
            )));
        } else {
            let start = scroll_window(self.staged_sel, self.items.len(), staged_rows);
            for (idx, sel) in self.items.iter().enumerate().skip(start).take(staged_rows) {
                let (sid, kind_desc) = match sel {
                    Selection::Turns { session, start, end } if start == end => {
                        (session.as_str(), tr!("轮次 #{start}", "turn #{start}"))
                    }
                    Selection::Turns { session, start, end } => (session.as_str(), tr!("轮次 {start}..{end}", "turns {start}..{end}")),
                    Selection::Diff { session } => (session.as_str(), t!("Diff", "Diff").to_string()),
                };
                let (label, unavailable) = match self.live_source_title(sid) {
                    Some(title) => (tr!("{sid}「{title}」", "{sid} “{title}”"), false),
                    None => (tr!("{sid} (不可用)", "{sid} (unavailable)"), true),
                };
                let bytes_tag = self
                    .live_preview
                    .as_ref()
                    .and_then(|pv| pv.items.get(idx))
                    .map(|it| {
                        let cut = if it.truncated { t!(" 截断", " cut") } else { "" };
                        tr!(" · {}B{cut}", " · {}B{cut}", it.bytes)
                    })
                    .unwrap_or_default();
                let text = format!("  {}. [{kind_desc}] {label}{bytes_tag}", idx + 1);
                let style = if unavailable { Style::new().fg(theme::pal().red) } else { Style::new() };
                let line = Line::from(Span::styled(kit::clip(&text, w).trim_end().to_string(), style));
                out.push(kit::picked(line, w, idx == self.staged_sel && self.pane == Pane::Staged));
            }
        }

        while out.len() + 1 < h {
            out.push(Line::default());
        }
        out.truncate(h.saturating_sub(1));
        let keys = self.pick_keys();
        let foot = sheet::foot(&keys);
        out.push(crate::kit::keys_line_help(&foot, Vec::new(), w));
        out
    }

    fn render_confirm(&self, is_new: bool, pv: &Preview, scroll: usize, w: usize, h: usize) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        let accent = Style::new().fg(theme::pal().accent);
        let title = if is_new {
            t!("确认新建会话交付上下文", "Confirm New Session Context")
        } else {
            t!("确认粘贴上下文", "Confirm Context Paste")
        };
        out.push(kit::modal_title(title, accent, kit::esc_hint(t!("返回", "back")), w));

        if is_new {
            let (tool, acct) = self.current_tool();
            let acct_s = if acct.is_empty() { t!("(默认)", "(default)") } else { acct };
            let grp = self.current_group();
            let grp_s = if grp.is_empty() { t!("(未分组)", "(ungrouped)") } else { grp };
            let backend_s = self.effective_backend().as_str();
            let cfg_line = tr!("工具:{tool} · 账号:{acct_s} · 分组:{grp_s}", "Tool: {tool} · Account: {acct_s} · Group: {grp_s}");
            out.push(Line::from(Span::styled(
                kit::clip(&cfg_line, w).trim_end().to_string(),
                Style::new().fg(theme::pal().accent).add_modifier(Modifier::BOLD),
            )));
            out.push(kit::spread(
                vec![Span::styled(tr!("后端:{backend_s}", "Backend: {backend_s}"), accent)],
                vec![Span::styled(crate::backendpick::HINT.get(), kit::dim())],
                w,
            ));
            let dir_line = tr!("目录: {}", "Dir: {}", kit::clip_left(&self.new_dir, w.saturating_sub(6)));
            out.push(Line::from(Span::styled(kit::clip(&dir_line, w).trim_end().to_string(), kit::dim())));
        } else {
            out.push(self.target_line(w));
            out.push(Line::from(Span::styled(
                t!("确认后仅粘贴交接文件路径到输入框，不自动发送回车。", "Enter pastes only the verified handoff note; does NOT auto-send Enter."),
                kit::dim(),
            )));
        }

        let trunc = if pv.truncated { t!(" [已截断]", " [truncated]") } else { "" };
        let stat = tr!(
            "已选 {} 项 · {}/{} 字节{trunc}",
            "Selected {} · {}/{} bytes{trunc}",
            pv.items.len(),
            pv.bytes,
            pv.budget
        );
        out.push(Line::from(Span::styled(stat, Style::new().add_modifier(Modifier::BOLD))));
        out.push(Line::from(Span::styled("─".repeat(w), Style::new().fg(theme::pal().rule))));

        let body_lines: Vec<String> = pv.content.lines().map(str::to_string).collect();
        let avail = h.saturating_sub(out.len() + 1);
        let max_scroll = body_lines.len().saturating_sub(avail);
        let skip = scroll.min(max_scroll);
        for raw in body_lines.iter().skip(skip).take(avail) {
            out.push(Line::from(Span::raw(kit::clip(raw, w).trim_end().to_string())));
        }

        while out.len() + 1 < h {
            out.push(Line::default());
        }
        out.truncate(h.saturating_sub(1));
        let keys = self.confirm_keys(is_new);
        let foot = sheet::foot(&keys);
        out.push(crate::kit::keys_line_help(&foot, Vec::new(), w));
        out
    }

    fn pick_keys(&self) -> Vec<Key> {
        vec![
            sheet::key("⏎", t!("预览并粘贴", "preview paste")),
            sheet::key("N", t!("预览并新建", "preview new")),
            sheet::key(t!("空格", "Space"), t!("选/取消轮次", "toggle turn")),
            sheet::key("d", t!("选/取消 Diff", "toggle diff")),
            sheet::key("Tab", t!("切换栏", "pane")),
            sheet::key("u", t!("撤销", "undo")),
            sheet::more("v", t!("轮次范围起点", "range start")),
            sheet::more("⇧↑ ⇧↓", t!("调整已选顺序(或 K / J)", "reorder staged (or K / J)")),
            sheet::more("x ⌫", t!("移除已选项", "remove staged")),
            sheet::more("c", t!("清空暂存篮", "clear basket")),
            sheet::more("- +", t!("调整字节预算", "adjust byte budget")),
            sheet::more("r", t!("重新校验刷新", "reload live")),
            sheet::more("Esc", t!("取消关闭", "cancel")),
        ]
    }

    fn confirm_keys(&self, is_new: bool) -> Vec<Key> {
        let mut keys = vec![sheet::key(
            "⏎",
            if is_new { t!("确认新建一次", "confirm create once") } else { t!("确认粘贴(不回车)", "confirm paste (no Enter)") },
        )];
        if is_new {
            keys.push(sheet::key("t", t!("切换工具/账号", "tool/account")));
            keys.push(sheet::key("g", t!("切换分组", "group")));
            keys.push(sheet::key("←", crate::backendpick::CHOOSE.get()));
        }
        keys.push(sheet::key("Esc", t!("返回修改", "back")));
        keys.push(sheet::more("↑↓ jk", t!("滚动预览", "scroll preview")));
        keys
    }
}

fn pane_header(label: &str, active: bool, w: usize) -> Line<'static> {
    let prefix = if active { "▸ " } else { "  " };
    let text = format!("{prefix}{label}");
    let style = if active {
        Style::new().fg(theme::pal().accent).add_modifier(Modifier::BOLD)
    } else {
        kit::dim().add_modifier(Modifier::BOLD)
    };
    Line::from(Span::styled(kit::clip(&text, w).trim_end().to_string(), style))
}

fn scroll_window(sel: usize, total: usize, rows: usize) -> usize {
    if rows == 0 || total <= rows {
        return 0;
    }
    if sel < rows { 0 } else { (sel + 1 - rows).min(total - rows) }
}

impl Overlay for Basket {
    fn width(&self) -> u16 {
        92
    }

    fn fill(&self) -> bool {
        true
    }

    fn lines(&self, w: usize) -> Vec<Line<'static>> {
        self.lines_in(w, 26)
    }

    fn lines_in(&self, w: usize, h: usize) -> Vec<Line<'static>> {
        let w = w.max(24);
        let h = h.max(12);
        match &self.mode {
            Mode::Pick => self.render_pick(w, h),
            Mode::ConfirmPaste { preview, scroll } => self.render_confirm(false, preview, *scroll, w, h),
            Mode::ConfirmNew { backend_picker: Some(selected), .. } => crate::backendpick::create_lines(*selected, w),
            Mode::ConfirmNew { preview, scroll, .. } => self.render_confirm(true, preview, *scroll, w, h),
        }
    }

    fn reload(&mut self) {
        self.refresh_all();
    }

    fn on_sessions_refresh(&mut self, _sessions: &[crate::data::Session]) -> Flow {
        self.sync_live_access()
    }

    fn sheet(&self) -> Option<Vec<Key>> {
        Some(match &self.mode {
            Mode::Pick => self.pick_keys(),
            Mode::ConfirmPaste { .. } => self.confirm_keys(false),
            Mode::ConfirmNew { backend_picker: Some(_), .. } => return None,
            Mode::ConfirmNew { .. } => self.confirm_keys(true),
        })
    }

    fn on_key(&mut self, k: KeyEvent, fx: &mut Fx) -> Flow {
        if let Mode::ConfirmNew { backend_picker, .. } = &mut self.mode
            && crate::backendpick::create_key(backend_picker, &mut self.new_backend, k)
        {
            return Flow::Stay;
        }
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        if !matches!(self.mode, Mode::Pick) {
            let is_new = matches!(self.mode, Mode::ConfirmNew { .. });
            match k.code {
                KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Pick,
                KeyCode::Down | KeyCode::Char('j') => match &mut self.mode {
                    Mode::ConfirmPaste { scroll, .. } | Mode::ConfirmNew { scroll, .. } => *scroll = scroll.saturating_add(1),
                    Mode::Pick => {}
                },
                KeyCode::Up | KeyCode::Char('k') => match &mut self.mode {
                    Mode::ConfirmPaste { scroll, .. } | Mode::ConfirmNew { scroll, .. } => *scroll = scroll.saturating_sub(1),
                    Mode::Pick => {}
                },
                KeyCode::PageDown => match &mut self.mode {
                    Mode::ConfirmPaste { scroll, .. } | Mode::ConfirmNew { scroll, .. } => *scroll = scroll.saturating_add(8),
                    Mode::Pick => {}
                },
                KeyCode::PageUp => match &mut self.mode {
                    Mode::ConfirmPaste { scroll, .. } | Mode::ConfirmNew { scroll, .. } => *scroll = scroll.saturating_sub(8),
                    Mode::Pick => {}
                },
                KeyCode::Char('t') if is_new => self.cycle_new_tool(fx),
                KeyCode::Char('g') if is_new => self.cycle_new_group(fx),
                KeyCode::Enter => {
                    if is_new {
                        let spec = self.current_new_spec();
                        if let Mode::ConfirmNew { preview, .. } = &self.mode {
                            fx.job = Some(Job::Basket(BasketAct::NewSession { spec, preview: preview.clone() }));
                            return Flow::Close;
                        }
                    } else {
                        let Some(target_id) = self.pinned_id.clone() else {
                            self.mode = Mode::Pick;
                            return Flow::Stay;
                        };
                        if let Mode::ConfirmPaste { preview, .. } = &self.mode {
                            let target_title = preview.target.title.clone();
                            fx.job = Some(Job::Basket(BasketAct::Paste {
                                target_id,
                                target_title,
                                preview: preview.clone(),
                            }));
                            return Flow::Close;
                        }
                    }
                }
                _ => {}
            }
            return Flow::Stay;
        }

        match k.code {
            KeyCode::Esc => {
                if self.range_anchor.take().is_some() {
                    return Flow::Stay;
                }
                return Flow::Close;
            }
            KeyCode::Char('q' | '@') => return Flow::Close,
            KeyCode::Tab => {
                self.pane = match self.pane {
                    Pane::Sources => Pane::Turns,
                    Pane::Turns => Pane::Staged,
                    Pane::Staged => Pane::Sources,
                };
            }
            KeyCode::BackTab => {
                self.pane = match self.pane {
                    Pane::Sources => Pane::Staged,
                    Pane::Turns => Pane::Sources,
                    Pane::Staged => Pane::Turns,
                };
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.pane = match self.pane {
                    Pane::Sources => Pane::Turns,
                    Pane::Turns | Pane::Staged => Pane::Staged,
                };
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.pane = match self.pane {
                    Pane::Staged => Pane::Turns,
                    Pane::Turns | Pane::Sources => Pane::Sources,
                };
            }
            KeyCode::Up if shift && self.pane == Pane::Staged => self.reorder_staged(-1),
            KeyCode::Down if shift && self.pane == Pane::Staged => self.reorder_staged(1),
            KeyCode::Char('K') if self.pane == Pane::Staged => self.reorder_staged(-1),
            KeyCode::Char('J') if self.pane == Pane::Staged => self.reorder_staged(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_cursor(1),
            KeyCode::Home | KeyCode::Char('g') => self.move_cursor(-10_000),
            KeyCode::End | KeyCode::Char('G') => self.move_cursor(10_000),
            KeyCode::Char(' ') => match self.pane {
                Pane::Sources => self.pane = Pane::Turns,
                Pane::Turns => self.toggle_turn_space(fx),
                Pane::Staged => {}
            },
            KeyCode::Char('v') if self.pane == Pane::Turns => self.toggle_range_anchor(fx),
            KeyCode::Char('d') => self.toggle_diff(fx),
            KeyCode::Char('x') | KeyCode::Backspace if self.pane == Pane::Staged => self.remove_staged(),
            KeyCode::Char('u') => self.undo_items(fx),
            KeyCode::Char('c') => self.clear_items(),
            KeyCode::Char('-' | '[') => self.step_budget(-1),
            KeyCode::Char('+' | '=' | ']') => self.step_budget(1),
            KeyCode::Char('r') => self.refresh_all(),
            KeyCode::Enter => self.enter_confirm_paste(fx),
            KeyCode::Char('N') => self.enter_confirm_new(fx),
            _ => {}
        }
        Flow::Stay
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use aca_core::acl::Visibility;
    use aca_core::config::{Account, Config};
    use aca_core::i18n::{self, Lang};
    use aca_core::store::{Session, Store};
    use serde_json::json;

    use super::*;

    struct MemProvider {
        store: Rc<RefCell<Store>>,
        cfg: Config,
        viewer: Option<(String, String)>,
    }

    impl Provider for MemProvider {
        fn live_access(&self, target: Option<&Target>) -> Result<LiveAccess, String> {
            let mut acc = context::live_access(&self.store.borrow(), &self.cfg, target)?;
            if let Some((id, grp)) = &self.viewer {
                let actor = aca_core::acl::Actor::session(id.clone(), grp.clone());
                let policy = self.store.borrow().visibility_policy()?;
                acc.groups.retain(|g| policy.can_see_group(&actor, g));
            }
            Ok(acc)
        }

        fn list_sources(&self, target: Option<&Target>) -> Result<Vec<SourceEntry>, String> {
            context::list_sources(&self.store.borrow(), &self.cfg, target)
        }

        fn list_turns(&self, target: &Target, source: &str) -> Result<Vec<TurnEntry>, String> {
            context::list_turns(&self.store.borrow(), &self.cfg, target, source)
        }

        fn preview(&self, req: &Request) -> Result<Preview, String> {
            context::preview(&self.store.borrow(), &self.cfg, req)
        }
    }

    fn claude_project_key(dir: &Path) -> String {
        dir.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
    }

    fn write_turns(acct: &Path, dir: &Path, conv: &str, turns: &[(&str, &str)]) {
        let proj = acct.join("projects").join(claude_project_key(dir));
        std::fs::create_dir_all(&proj).unwrap();
        let mut body = String::new();
        for (i, (u, a)) in turns.iter().enumerate() {
            let sec = 10 + i * 2;
            body += &json!({
                "type": "user",
                "sessionId": conv,
                "cwd": dir.to_string_lossy(),
                "isSidechain": false,
                "timestamp": format!("2026-12-15T01:00:{sec:02}Z"),
                "message": { "role": "user", "content": u }
            })
            .to_string();
            body.push('\n');
            body += &json!({
                "type": "assistant",
                "sessionId": conv,
                "cwd": dir.to_string_lossy(),
                "isSidechain": false,
                "timestamp": format!("2026-12-15T01:00:{:02}Z", sec + 1),
                "message": { "role": "assistant", "content": [{ "type": "text", "text": a }] }
            })
            .to_string();
            body.push('\n');
        }
        std::fs::write(proj.join(format!("{conv}.jsonl")), body).unwrap();
    }

    fn render_text(b: &Basket) -> String {
        b.lines_in(92, 28)
            .into_iter()
            .map(|l| l.spans.into_iter().map(|s| s.content.into_owned()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    struct Harness {
        root: PathBuf,
        acct: PathBuf,
        dir_s: PathBuf,
        cfg: Config,
        store: Rc<RefCell<Store>>,
        basket: Basket,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn setup(name: &str, turn_count: usize) -> Harness {
        crate::test_home();
        let root = std::env::temp_dir().join(format!("aca-x2-unit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir_t = root.join("repo-t");
        let dir_s = root.join("repo-s");
        let acct = root.join("acct-work");
        std::fs::create_dir_all(&dir_t).unwrap();
        std::fs::create_dir_all(&dir_s).unwrap();
        std::fs::create_dir_all(&acct).unwrap();
        let dir_t = dir_t.canonicalize().unwrap();
        let dir_s = dir_s.canonicalize().unwrap();
        let acct = acct.canonicalize().unwrap();

        let owned: Vec<(String, String)> = (1..=turn_count)
            .map(|i| (format!("SECRET_SNIPPET_T{i} {}", "x".repeat(80)), format!("REPLY_T{i}")))
            .collect();
        let refs: Vec<(&str, &str)> = owned.iter().map(|(u, a)| (u.as_str(), a.as_str())).collect();
        write_turns(&acct, &dir_s, "conv-sec", &refs);

        let store = Store::memory();
        store.group_create("pub", "").unwrap();
        store.group_create("priv", "").unwrap();
        store
            .insert(&Session {
                id: "x2targ01".into(),
                title: "pinned-target".into(),
                title_locked: true,
                group: "pub".into(),
                order: 1,
                tool: "claude".into(),
                account: "work".into(),
                dir: dir_t.to_string_lossy().into_owned(),
                conv: "conv-t".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .insert(&Session {
                id: "x2src001".into(),
                title: "SECRET_SOURCE_TITLE".into(),
                title_locked: true,
                group: "priv".into(),
                order: 2,
                tool: "claude".into(),
                account: "work".into(),
                dir: dir_s.to_string_lossy().into_owned(),
                conv: "conv-sec".into(),
                ..Default::default()
            })
            .unwrap();
        // Keep store as owner so tests can toggle group visibility; Target::Session("x2targ01") enforces target ACL.
        store.group_set_visibility("priv", Visibility::Share).unwrap();
        let store = Rc::new(RefCell::new(store));

        let mut cfg = Config::default();
        cfg.accounts
            .entry("claude".into())
            .or_default()
            .insert("work".into(), Account { home: acct.to_string_lossy().into_owned(), ..Default::default() });

        let provider = Box::new(MemProvider {
            store: Rc::clone(&store),
            cfg: cfg.clone(),
            viewer: Some(("x2targ01".into(), "pub".into())),
        });
        let basket = Basket::with_provider(
            provider,
            Some("x2targ01".into()),
            vec![ToolChoice { tool: "claude".into(), account: "work".into() }],
            vec!["pub".into(), "priv".into()],
            dir_t.to_string_lossy().into_owned(),
        );
        Harness { root, acct, dir_s, cfg, store, basket }
    }

    #[test]
    fn bilingual_labels_and_help_sheets_are_complete() {
        let h = setup("i18n", 2);
        i18n::with(Lang::Zh, || {
            let txt = render_text(&h.basket);
            assert!(txt.contains("上下文暂存篮") && txt.contains("目标: x2targ01「pinned-target」") && txt.contains("已选 0 项"), "{txt}");
            let keys = h.basket.sheet().unwrap();
            assert!(keys.iter().any(|k| k.what.contains("预览并粘贴")) && keys.iter().any(|k| k.what.contains("预览并新建")));
        });
        i18n::with(Lang::En, || {
            let txt = render_text(&h.basket);
            assert!(txt.contains("Context Basket") && txt.contains("Target: x2targ01 “pinned-target”") && txt.contains("Selected 0"), "{txt}");
            let keys = h.basket.sheet().unwrap();
            assert!(keys.iter().any(|k| k.what.contains("preview paste")) && keys.iter().any(|k| k.what.contains("preview new")));
        });
    }

    #[test]
    fn budget_truncation_undo_reorder_and_limits_work() {
        let mut h = setup("budget", 3);
        i18n::with(Lang::En, || {
            let mut fx = Fx::default();
            // Empty basket refuses confirm.
            assert_eq!(h.basket.on_key(key(KeyCode::Enter), &mut fx), Flow::Stay);
            assert!(fx.job.is_none() && fx.flash.as_deref().is_some_and(|m| m.contains("empty")));

            // Move to x2src001, enter Turns, stage turn #2 then turn #1.
            h.basket.on_key(key(KeyCode::Char('j')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('l')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('j')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char(' ')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('k')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char(' ')), &mut Fx::default());
            assert_eq!(
                h.basket.items,
                vec![
                    Selection::Turns { session: "x2src001".into(), start: 2, end: 2 },
                    Selection::Turns { session: "x2src001".into(), start: 1, end: 1 },
                ]
            );

            // Reorder in Staged pane: move item 2 (#1) up to index 0, then undo back.
            h.basket.on_key(key(KeyCode::Char('l')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('K')), &mut Fx::default());
            assert_eq!(h.basket.items[0], Selection::Turns { session: "x2src001".into(), start: 1, end: 1 });
            h.basket.on_key(key(KeyCode::Char('u')), &mut Fx::default());
            assert_eq!(h.basket.items[0], Selection::Turns { session: "x2src001".into(), start: 2, end: 2 });

            // Step budget down to MIN_BUDGET (128) -> preview must report truncation.
            for _ in 0..10 {
                h.basket.on_key(key(KeyCode::Char('-')), &mut Fx::default());
            }
            assert_eq!(h.basket.budget, MIN_BUDGET);
            assert!(h.basket.live_preview.as_ref().is_some_and(|p| p.truncated && p.bytes <= MIN_BUDGET));
            assert!(render_text(&h.basket).contains("[truncated]"));

            // Cancel from confirm leaves no job.
            let mut fx = Fx::default();
            assert_eq!(h.basket.on_key(key(KeyCode::Enter), &mut fx), Flow::Stay);
            assert!(render_text(&h.basket).contains("Confirm Context Paste"));
            assert_eq!(h.basket.on_key(key(KeyCode::Esc), &mut fx), Flow::Stay);
            assert!(fx.job.is_none());
            assert_eq!(h.basket.on_key(key(KeyCode::Esc), &mut fx), Flow::Close);
            assert!(fx.job.is_none());
        });
    }

    #[test]
    fn revocation_hides_stale_title_and_snippet_and_blocks_delivery() {
        let mut h = setup("revoke", 2);
        i18n::with(Lang::En, || {
            // Select x2src001 turn #1 while visible.
            h.basket.on_key(key(KeyCode::Char('j')), &mut Fx::default());
            let before = render_text(&h.basket);
            assert!(before.contains("SECRET_SOURCE_TITLE") && before.contains("SECRET_SNIPPET_T1"), "{before}");
            h.basket.on_key(key(KeyCode::Char('l')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char(' ')), &mut Fx::default());
            assert_eq!(h.basket.items.len(), 1);

            // Revoke ACL visibility of group "priv" and reload live.
            h.store.borrow().group_set_visibility("priv", Visibility::Private).unwrap();
            h.basket.reload();

            let after = render_text(&h.basket);
            assert!(!after.contains("SECRET_SOURCE_TITLE"), "stale title leaked after revocation:\n{after}");
            assert!(!after.contains("SECRET_SNIPPET_T1"), "stale snippet leaked after revocation:\n{after}");
            assert!(!after.contains("x2src001"), "revoked source id leaked after revocation:\n{after}");
            assert!(!after.contains("priv"), "revoked group leaked after revocation:\n{after}");
            assert!(h.basket.items.is_empty() && !h.basket.groups.iter().any(|g| g == "priv"));

            // Undo must not resurrect revoked selector, and confirm must fail closed without a job.
            let mut fx = Fx::default();
            assert_eq!(h.basket.on_key(key(KeyCode::Char('u')), &mut fx), Flow::Stay);
            assert!(h.basket.items.is_empty());
            assert_eq!(h.basket.on_key(key(KeyCode::Enter), &mut fx), Flow::Stay);
            assert!(fx.job.is_none() && fx.flash.is_some());
        });
    }

    #[test]
    fn normal_refresh_clears_revoked_confirm_modal_groups_and_errors() {
        let mut h = setup("refresh-revoke", 2);
        i18n::with(Lang::En, || {
            h.basket.on_key(key(KeyCode::Char('j')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('l')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char(' ')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Enter), &mut Fx::default());
            let before = render_text(&h.basket);
            assert!(
                before.contains("Confirm Context Paste")
                    && before.contains("SECRET_SOURCE_TITLE")
                    && before.contains("SECRET_SNIPPET_T1")
                    && before.contains("x2src001"),
                "{before}"
            );

            // External revocation followed by normal periodic session refresh (not reload()).
            h.store.borrow().group_set_visibility("priv", Visibility::Private).unwrap();
            assert_eq!(h.basket.on_sessions_refresh(&[]), Flow::Stay);

            let after = render_text(&h.basket);
            assert!(!after.contains("Confirm Context Paste"), "confirm modal must close on revocation:\n{after}");
            assert!(!after.contains("SECRET_SOURCE_TITLE"), "stale title leaked:\n{after}");
            assert!(!after.contains("SECRET_SNIPPET_T1"), "stale snippet leaked:\n{after}");
            assert!(!after.contains("x2src001"), "revoked source id leaked:\n{after}");
            assert!(!after.contains("priv"), "revoked group leaked:\n{after}");
            assert!(!h.basket.groups.iter().any(|g| g == "priv"));
            assert!(h.basket.items.is_empty() && h.basket.undo.is_empty());
        });
    }

    #[test]
    fn normal_refresh_clears_revoked_new_session_group_confirm() {
        let mut h = setup("refresh-newgrp", 2);
        i18n::with(Lang::En, || {
            // Stage x2src001 turn #1, open ConfirmNew (`N`), switch group (`g`) to "priv".
            h.basket.on_key(key(KeyCode::Char('j')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('l')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char(' ')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('N')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('g')), &mut Fx::default());
            assert_eq!(h.basket.current_group(), "priv");
            assert!(render_text(&h.basket).contains("Confirm New Session Context") && render_text(&h.basket).contains("Group: priv"));

            // Revoke "priv" and trigger normal refresh.
            h.store.borrow().group_set_visibility("priv", Visibility::Private).unwrap();
            assert_eq!(h.basket.on_sessions_refresh(&[]), Flow::Stay);

            let after = render_text(&h.basket);
            assert!(!after.contains("Confirm New Session Context"), "ConfirmNew must close on group revocation:\n{after}");
            assert!(!after.contains("priv"), "revoked group leaked:\n{after}");
            assert_eq!(h.basket.current_group(), "pub");
        });
    }

    #[test]
    fn normal_refresh_preserves_confirm_preview_token_and_scroll_when_unrevoked() {
        let mut h = setup("refresh-keep", 3);
        i18n::with(Lang::En, || {
            h.basket.on_key(key(KeyCode::Char('j')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('l')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char(' ')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Enter), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('j')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('j')), &mut Fx::default());

            let (token_before, scroll_before) = match &h.basket.mode {
                Mode::ConfirmPaste { preview, scroll } => (preview.token.clone(), *scroll),
                _ => panic!("expected ConfirmPaste"),
            };
            assert_eq!(scroll_before, 2);

            // Mutate source transcript on disk without revoking permissions.
            write_turns(&h.acct, &h.dir_s, "conv-sec", &[("CHANGED_AFTER_PREVIEW", "CHANGED_REPLY")]);
            assert_eq!(h.basket.on_sessions_refresh(&[]), Flow::Stay);

            // Normal refresh must NOT swap preview/token or reset scroll.
            let pv_after = match &h.basket.mode {
                Mode::ConfirmPaste { preview, scroll } => {
                    assert_eq!(*scroll, 2, "scroll must not reset on normal refresh");
                    assert_eq!(preview.token, token_before, "token must not silently change on normal refresh");
                    assert!(!preview.content.contains("CHANGED_AFTER_PREVIEW"));
                    preview.clone()
                }
                _ => panic!("ConfirmPaste should stay open when nothing was revoked"),
            };

            // Confirming delivery against changed content must fail and require a fresh preview.
            assert!(context::write_preview(&h.store.borrow(), &h.cfg, &pv_after).is_err());
        });
    }

    #[test]
    fn over_limit_selection_is_rejected() {
        let mut h = setup("limit", 1);
        i18n::with(Lang::En, || {
            h.basket.items = (0..MAX_SELECTIONS).map(|i| Selection::Turns { session: format!("s{i}"), start: 1, end: 1 }).collect();
            let mut fx = Fx::default();
            h.basket.on_key(key(KeyCode::Char('d')), &mut fx);
            assert_eq!(h.basket.items.len(), MAX_SELECTIONS);
            assert!(fx.flash.as_deref().is_some_and(|m| m.contains("limit")));
        });
    }

    #[test]
    fn confirm_new_shows_default_backend_and_applies_manual_selection() {
        let def = crate::data::default_new_backend();
        let other = crate::host::next_create_backend(def);
        let mut h = setup("backend-toggle", 1);
        i18n::with(Lang::En, || {
            h.basket.on_key(key(KeyCode::Char('j')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('l')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char(' ')), &mut Fx::default());
            h.basket.on_key(key(KeyCode::Char('N')), &mut Fx::default());
            let before = render_text(&h.basket);
            assert!(before.contains(&format!("Backend: {}", def.as_str())), "{before}");
            let narrow = h.basket.lines_in(28, 12).iter().map(ToString::to_string).collect::<String>();
            assert!(narrow.contains(&format!("Backend: {}", def.as_str())) && narrow.contains("← choose"), "{narrow}");
            h.basket.on_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL), &mut Fx::default());
            assert_eq!(h.basket.new_backend, None);
            h.basket.on_key(key(KeyCode::Left), &mut Fx::default());
            assert!(render_text(&h.basket).contains("Choose backend"));
            h.basket.on_key(key(KeyCode::Down), &mut Fx::default());
            assert_eq!(h.basket.on_key(key(KeyCode::Enter), &mut Fx::default()), Flow::Stay);
            let after = render_text(&h.basket);
            assert!(after.contains(&format!("Backend: {}", other.as_str())), "{after}");
            let mut fx = Fx::default();
            assert_eq!(h.basket.on_key(key(KeyCode::Enter), &mut fx), Flow::Close);
            match fx.job {
                Some(Job::Basket(BasketAct::NewSession { spec, .. })) => assert_eq!(spec.backend, Some(other)),
                other_job => panic!("expected NewSession job, got {other_job:?}"),
            }
        });
    }
}
