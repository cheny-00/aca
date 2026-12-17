//! Accounts page: `a` on the list (on the highlighted session's account) or in any menu listing accounts, `^S` → `a`; `+` in
//! the `n` menu also lands here (straight into adding an account).
//!
//! Like the plugins page it's a big fixed-size popup: the left column lists the registered accounts in two sections, Claude Code
//! and Codex, one row each: "name  logged in or not" (asked of the tool itself, see `login` in accounts.rs); the right column is
//! the highlighted account's whole page — config directory, who's logged in, quota (same as the `n` menu), whose status bar is in
//! use now, launch args; sessions using it, being the default account, or being hidden from the `n` menu are written only when
//! so; a missing directory, or one that actually belongs to the other tool, gets told what to do here.
//! Section headers (Claude Code, Codex) can be highlighted too: the right side shows the launch args every account of that tool
//! gets (`[tools.<tool>] args`); for a tool with no registered accounts, also whether the directory used without one is logged
//! in. A tool that's installed but has no registered accounts still gets a section header.
//! On a narrow screen (phone) the two columns stack. The add-account form and the confirm-before-remove also sit in the right
//! column; the frame doesn't change.
//!
//! ⏎ log in (opens a terminal in the bottom half running the tool's own login) · `+` add · `d` remove (first says what it
//! touches and who uses it; only y removes; it drops just the registry line, the directory stays) ·
//! ⇧↑ ⇧↓ reorder (that's the `n` menu order, kept in `[ui] menu`) · `p` edit launch args (right in the right column): on an
//! account, its own, saved to its line in config.toml; on a section header, those every account of the tool gets ·
//! `s` each account's status bar (the table in setup.rs) · `r` ask again for logins and quotas.
//!
//! [`Form`] is the three steps of adding an account (which tool → name → config directory); the `aca setup` table uses it too.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aca_core::agent::{self, ModelChoice, ModelOption};
use aca_core::{t, tr};
use aca_records::agent::Agent;
use aca_records::usage::Quota;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::accounts::{self, Account, Login};
use crate::kit::agent_style;
use crate::modelpick::{Action as PickAction, ModelPicker, model_text};
use crate::overlay::{Flow, Fx, Overlay, kit};
use crate::plugins::{DIVIDER, SPLIT_W, flat, pad, scroll};
use crate::setup::{fold, tail};
use crate::theme;
use crate::view::TermReq;

/// Which tool, in headers and forms: its color, bold (Claude Code vs Codex at a glance)
pub(crate) fn who_span(a: Agent) -> Span<'static> {
    Span::styled(accounts::who(a), agent_style(a).add_modifier(Modifier::BOLD))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Tool,
    Name,
    Dir,
}

/// The three steps of adding an account. Which tool is its own step, picked from two rows: it used to be a Tab on the name
/// step, differing by just one word in the title, which made it easy to register a Codex directory as a Claude account
#[derive(Clone, Debug)]
pub(crate) struct Form {
    step: Step,
    pub agent: Agent,
    /// Set once the name step is done
    pub name: String,
    /// Text in the input box: the name on the name step, the directory on the directory step
    pub text: String,
    pub hint: String,
}

/// What one key did to the form
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Went {
    Stay,
    /// Esc on the first step: not adding after all
    Left,
    /// Enter after the directory: `agent` / `name` / `text` go to the page that opened the form to check and carry out; if that
    /// fails it writes `hint` and the form stays
    Filled,
}

impl Form {
    pub fn new() -> Form {
        Form { step: Step::Tool, agent: Agent::Claude, name: String::new(), text: String::new(), hint: String::new() }
    }

    /// Typing (not on the tool step: there j / k pick)
    pub fn typing(&self) -> bool {
        self.step != Step::Tool
    }

    /// `taken`: this tool already has an account by that name
    pub fn key(&mut self, k: KeyEvent, taken: impl Fn(Agent, &str) -> bool) -> Went {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if self.step == Step::Tool {
            match k.code {
                KeyCode::Esc => return Went::Left,
                KeyCode::Enter => self.step = Step::Name,
                KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => self.other(),
                KeyCode::Char('j' | 'k' | 'h' | 'l' | ' ') if !ctrl => self.other(),
                _ => {}
            }
            return Went::Stay;
        }
        match k.code {
            // Back one step: directory → name → which tool
            KeyCode::Esc => {
                if self.step == Step::Dir {
                    (self.step, self.text) = (Step::Name, std::mem::take(&mut self.name));
                } else {
                    self.step = Step::Tool;
                }
                self.hint.clear();
            }
            KeyCode::Enter if self.step == Step::Dir => return Went::Filled,
            KeyCode::Enter => {
                let name = self.text.trim().to_string();
                if name.is_empty() {
                    self.hint = t!("账号名不能为空", "the account name is empty").into();
                } else if !accounts::valid_name(&name) {
                    self.hint = t!("账号名只能包含字母、数字、- 和 _", "an account name is letters, digits, - and _").into();
                } else if taken(self.agent, &name) {
                    self.hint = tr!("账号已存在:{name}", "that account already exists: {name}");
                } else {
                    (self.step, self.text, self.hint) = (Step::Dir, accounts::default_dir(self.agent, &name), String::new());
                    self.name = name;
                }
            }
            KeyCode::Backspace => {
                self.text.pop();
                self.hint.clear();
            }
            KeyCode::Char('u') if ctrl => self.text.clear(),
            KeyCode::Char(c) if !ctrl => {
                self.text.push(c);
                self.hint.clear();
            }
            _ => {}
        }
        Went::Stay
    }

    fn other(&mut self) {
        self.agent = if self.agent == Agent::Codex { Agent::Claude } else { Agent::Codex };
    }

    /// `done`: what Enter on the directory step is labeled ("add" / "add to the table")
    pub fn lines(&self, w: usize, done: &str) -> Vec<Line<'static>> {
        let bold = theme::accent().add_modifier(Modifier::BOLD);
        if self.step == Step::Tool {
            let mut out = vec![Line::styled(t!("添加账号 · 选择工具", "Add an account · for which tool"), bold)];
            let name_w = accounts::who(Agent::Claude).width();
            for a in [Agent::Claude, Agent::Codex] {
                let on = a == self.agent;
                let note = tr!("默认目录 {}", "directory defaults to {}", accounts::default_dir(a, t!("<名字>", "<NAME>")));
                let mut name = who_span(a);
                name.content = format!("{:name_w$}", name.content).into();
                let room = w.saturating_sub(2 + name_w + 2);
                let line = Line::from(vec![
                    Span::raw("  "),
                    name,
                    Span::raw("  "),
                    Span::styled(kit::clip(&note, room).trim_end().to_string(), kit::dim()),
                ]);
                out.push(kit::picked(line, w, on));
            }
            out.push(Line::raw(""));
            out.push(kit::keys_line(&[("⏎", t!("下一步", "next")), ("↑↓", t!("切换", "switch")), ("Esc", t!("返回", "back"))], vec![], w));
            return out;
        }
        let (mut title, tip, enter) = match self.step {
            Step::Dir => (
                vec![Span::styled(tr!(" 账号 · {} · 目录", " account · {} · directory", self.name), bold)],
                t!("不存在时自动创建", "Created if missing"),
                done,
            ),
            _ => (
                vec![Span::styled(t!(" 账号 · 名字", " account · name"), bold)],
                t!("字母、数字、- 和 _", "Letters, digits, - and _"),
                t!("下一步", "next"),
            ),
        };
        title.splice(0..0, [Span::styled(t!("添加 ", "Add a "), bold), who_span(self.agent)]);
        let input = vec![Span::styled("> ", bold), Span::raw(tail(&self.text, w.saturating_sub(3))), Span::styled("▏", theme::accent())];
        let mut out = vec![Line::from(title), Line::from(input)];
        if self.hint.is_empty() {
            out.push(Line::styled(kit::clip(tip, w).trim_end().to_string(), kit::dim()));
        } else {
            out.extend(fold(&self.hint, w).into_iter().map(|l| Line::styled(l, theme::warn())));
        }
        out.push(Line::raw(""));
        out.push(kit::keys_line(&[("⏎", enter), ("Esc", t!("返回", "back"))], vec![], w));
        out
    }
}

/// Where it reads and writes (tests swap in temp directories and fake logins)
#[derive(Clone)]
pub struct Env {
    pub config: PathBuf,
    pub home: String,
    /// Ask the tool whether this account is logged in
    pub ask: fn(Agent, &str) -> Login,
    /// Ask in the background and show the answer on the next frame (in the UI); tests ask on the spot
    pub background: bool,
    /// Login links are handed over through files in this directory (see `aca_core::agent::LOGIN_LINK`)
    pub links: PathBuf,
    /// The user isn't at this machine (`aca_core::agent::remote`): Claude doesn't hand over a link either; it's read off the screen
    pub remote: bool,
    /// Whether this program is installed (with no accounts registered, the installed tool's own one is listed)
    pub installed: fn(&str) -> bool,
    /// Each account's subscription quota (Claude's as recorded by the status bar / mod, Codex's read from its latest transcript);
    /// fetched in the background, like logins
    pub quotas: fn() -> Vec<Quota>,
    models: fn(&aca_core::config::Config, &str) -> Vec<ModelOption>,
}

/// A registered session: which tool, the account it uses, its title
pub(crate) type Use = (Agent, String, String, bool);

struct Row {
    a: Account,
    /// The config directory exists (an account that doesn't switch directories counts as existing)
    there: bool,
    /// The directory belongs to the other tool: which one, and why we think so
    foreign: Option<(Agent, String)>,
    /// How many sessions use it, and how many of those are running
    used: (usize, usize),
    /// The special environment it's bound to (`[sandbox.<name>]`), empty on this Mac
    env: String,
    /// Tools that use it when no account is given
    default_of: Vec<String>,
    /// Listed in the `n` menu (hidden ones in `[ui] hide` don't count)
    in_menu: bool,
    /// Claude accounts with a sound directory: whose status bar is in use now, and whether aca gets to record the quota
    bar: Option<(&'static str, bool)>,
    /// The account's own launch args (`[accounts.<tool>] <name> = { args = […] }`)
    args: Vec<String>,
    own_model: Option<ModelChoice>,
}

/// A tool listed with a section header
struct Fam {
    agent: Agent,
    /// First account in menu order, or the family's own tool name when unregistered.
    first: String,
    /// Launch args every account of this tool gets (`[tools.<tool>] args`); at launch they go before the account's own
    args: Vec<String>,
    model: Option<ModelChoice>,
}

/// Something in the left column that can be highlighted: a tool's section header, or an account (index into `rows`)
#[derive(Clone, Copy, Debug, PartialEq)]
enum Item {
    Head(Agent),
    Acct(usize),
}

impl Row {
    fn name(&self) -> &str {
        if self.a.agent == Agent::Agy { "agy" } else { &self.a.name }
    }

    fn spec(&self) -> String {
        crate::tools::spec(accounts::fam(self.a.agent).unwrap_or("claude"), &self.a.name)
    }

    /// Login can be asked: the directory exists and belongs to its own tool (asking about a missing directory would create it; it
    /// shouldn't run in the other tool's directory)
    fn askable(&self) -> bool {
        self.there && self.foreign.is_none()
    }
}

/// What the right column is asking, waiting for y
#[derive(Clone, Copy, Debug, PartialEq)]
enum Asking {
    /// Pressed d: remove this registration
    Remove,
    /// ⏎ on a logged-in account: log in again. Once the tool's login starts, the old login is gone (tested on Codex 0.162:
    /// `codex login` deletes auth.json as soon as it starts, so not finishing in the browser means logged out), hence asking first
    Relogin,
}

/// The tool's own one, used when unregistered; its login is kept under this name (`aca run claude` with no account)
fn own_spec(a: Agent) -> String {
    accounts::fam(a).unwrap_or("claude").to_string()
}

/// A terminal at the bottom running an account's login (`run`; `i` here and wherever accounts are listed). Login doesn't let the
/// tool open the default browser itself: the link goes to the UI (a file in `links`), which pops up a choice of what to open it
/// with (see
/// browser.rs). Codex doesn't hand it over, nor does Claude when remote (it gives the paste-a-code one), so the UI reads it off
/// the screen; a file left from last time is deleted first so the old link doesn't pop up right away
pub fn login_term(links: &std::path::Path, home: &str, remote: bool, name: &str, a: Agent, run: String) -> TermReq {
    let tool = accounts::fam(a).unwrap_or("claude");
    let file = links.join(format!("login-{tool}-{name}.url"));
    let _ = std::fs::create_dir_all(links);
    let _ = std::fs::remove_file(&file);
    // The remembered answer is about to be wrong
    accounts::logging_in(a, name);
    TermReq {
        key: if name.is_empty() { format!("account:{tool}:") } else { format!("account:{name}") },
        family: String::new(),
        title: if name.is_empty() {
            tr!("登录 {}", "log in {}", accounts::who(a))
        } else {
            tr!("登录 {} · {name}", "log in {} · {name}", accounts::who(a))
        },
        w: aca_records::workdir::Where { dir: home.to_string(), ..Default::default() },
        env: vec![(aca_core::agent::LOGIN_LINK.to_string(), file.to_string_lossy().into_owned())],
        run: Some(run),
        link: Some(crate::term::Catch { file, screen: matches!(a, Agent::Codex | Agent::Agy) || remote }),
    }
}

pub(crate) fn agy_login_term(links: &Path, cfg: &aca_core::config::Config) -> Result<TermReq, String> {
    let dir = links.join("agy-login");
    let dir = std::fs::create_dir_all(&dir)
        .and_then(|()| {
            if std::fs::symlink_metadata(&dir)?.is_symlink() {
                return Err(std::io::Error::other(t!("登录目录是符号链接", "the login directory is a symbolic link")));
            }
            dir.canonicalize()
        })
        .map_err(|e| tr!("无法打开登录目录:{e}", "can't open the login directory: {e}"))?;
    let dir = dir.to_str().ok_or(t!("登录目录不是 UTF-8 路径", "the login directory is not a UTF-8 path"))?;
    let mut cmd = aca_core::agent::tool(cfg, "agy").map(|t| t.cmd).unwrap_or_default();
    if let Some(program) = cmd.first_mut() {
        *program = aca_core::paths::expand(program);
    } else {
        cmd.push("agy".into());
    }
    cmd.extend(["--settings".into(), serde_json::json!({"trustedWorkspaces": [dir]}).to_string()]);
    let run = cmd.iter().map(|s| aca_core::agent::sh_quote(s)).collect::<Vec<_>>().join(" ");
    Ok(login_term(links, dir, false, "", Agent::Agy, run))
}

/// How a login answer is shown: mark, a phrase, color. None = still asking
/// Before logging in an account that's logged in (or not asked about yet): what it is now, what logging in again loses, and
/// that only y goes ahead. Every place `i` logs in asks with these, since the tool's login starts by dropping the current one
pub fn relogin_lines(a: Agent, name: &str, login: Option<&Login>, w: usize) -> Vec<Line<'static>> {
    let me = accounts::who(a);
    // Not asked yet: say nothing about it; ask as if it's logged in
    let now = match login {
        Some(Login::In(who)) if !who.is_empty() => tr!("当前已登录:{who}。", "It is logged in now: {who}."),
        Some(Login::In(_)) => t!("当前已登录。", "It is logged in now.").to_string(),
        Some(Login::Unknown(said)) => tr!("无法确认登录状态:{said}", "can't tell whether it's logged in: {said}"),
        _ => String::new(),
    };
    let lost = if a == Agent::Codex {
        t!(
            "Codex 开始登录时会清除当前登录,中途退出将变为未登录。",
            "Codex's login deletes the current one as it starts: if you don't finish, this account is left logged out."
        )
    } else {
        t!("重新登录将替换当前登录。", "Logging in again replaces the current login.")
    };
    let title = tr!("重新登录 {me} 账号 {name}?", "Log the {me} account {name} in again?");
    let mut out = vec![Line::styled(title, theme::warn().add_modifier(Modifier::BOLD)), Line::raw("")];
    if !now.is_empty() {
        out.extend(fold(&now, w).into_iter().map(Line::raw));
    }
    out.extend(fold(lost, w).into_iter().map(|l| Line::styled(l, theme::warn())));
    out.push(Line::raw(""));
    let keys = [("y", t!("重新登录", "log in again")), (t!("其他键", "any other key"), t!("取消", "leave it"))];
    out.push(kit::keys_line(&keys, vec![], w));
    out
}

/// Where the accounts page opens
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opening {
    /// On the first account
    First,
    /// Straight into adding one (`+`)
    Adding,
    /// On this account (`a` on a session, or on an account in a menu)
    At(Agent, String),
}

fn login_said(l: Option<Login>) -> (&'static str, String, Style) {
    match l {
        None => ("…", t!("查询中", "asking").into(), kit::dim()),
        Some(Login::In(who)) if who.is_empty() => ("✓", t!("已登录", "logged in").into(), Style::new().fg(theme::pal().green)),
        Some(Login::In(who)) => ("✓", who, Style::new().fg(theme::pal().green)),
        Some(Login::Out) => ("", t!("未登录", "not logged in").into(), theme::warn()),
        Some(Login::Unknown(said)) => ("?", said, kit::dim()),
        Some(Login::Unsafe(why)) => ("⚠", why, theme::warn()),
    }
}

/// Max rows of the add-account form (when the hint wraps to two lines)
const FORM_ROWS: usize = 7;
/// Max length of the launch args line
const ARGS_MAX: usize = 2000;

/// Labels of the fields in the right column
fn labels() -> [&'static str; 8] {
    [
        t!("目录", "directory"),
        t!("登录", "login"),
        t!("额度", "quota"),
        t!("状态栏", "status bar"),
        t!("启动参数", "launch args"),
        t!("会话", "sessions"),
        t!("n 菜单", "n menu"),
        t!("模型", "model"),
    ]
}

/// Width of the label column
fn label_w() -> usize {
    labels().iter().map(|l| l.width()).max().unwrap_or(0) + 2
}

/// One field in the right column: "label  value"; a long value wraps below, aligned with the value; lead is the mark before
/// the value (● ○ ⚠)
fn field(out: &mut Vec<Line<'static>>, w: usize, lw: usize, label: &str, lead: Option<(&str, Style)>, text: &str, st: Style) {
    let lead_w = lead.map_or(0, |(m, _)| m.width() + 1);
    for (i, part) in fold(text, w.saturating_sub(lw + lead_w)).into_iter().enumerate() {
        let mut spans = vec![Span::styled(kit::clip(if i == 0 { label } else { "" }, lw), kit::dim())];
        match lead {
            Some((m, mst)) if i == 0 => spans.push(Span::styled(format!("{m} "), mst)),
            Some(_) => spans.push(Span::raw(" ".repeat(lead_w))),
            None => {}
        }
        spans.push(Span::styled(part, st));
        out.push(Line::from(spans));
    }
}

/// While edited, launch args are one line of text, split the shell way: separated by spaces, ones with spaces quoted (`'…'`
/// verbatim, `\"` `\\` escaped inside `"…"`). An unmatched quote = Err
fn split(s: &str) -> Result<Vec<String>, String> {
    let unclosed = || t!("引号不成对", "a quote isn't closed").to_string();
    let mut out = vec![];
    // None = not inside a word (adjacent quotes and characters form one word: `--x='a b'`)
    let mut cur: Option<String> = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            out.extend(cur.take());
            continue;
        }
        let w = cur.get_or_insert_with(String::new);
        match c {
            '\'' => loop {
                match chars.next() {
                    Some('\'') => break,
                    Some(x) => w.push(x),
                    None => return Err(unclosed()),
                }
            },
            '"' => loop {
                match chars.next() {
                    Some('"') => break,
                    Some('\\') => match chars.next() {
                        Some(x @ ('"' | '\\')) => w.push(x),
                        Some(x) => w.extend(['\\', x]),
                        None => return Err(unclosed()),
                    },
                    Some(x) => w.push(x),
                    None => return Err(unclosed()),
                }
            },
            '\\' => w.push(chars.next().unwrap_or('\\')),
            c => w.push(c),
        }
    }
    out.extend(cur);
    Ok(out)
}

/// Join args back into one line: empty ones and ones with spaces or quotes go in single quotes, so `split` gives back the same
fn join(args: &[String]) -> String {
    let quote = |a: &String| {
        if !a.is_empty() && a.chars().all(|c| !c.is_whitespace() && !matches!(c, '\'' | '"' | '\\')) {
            a.clone()
        } else {
            format!("'{}'", a.replace('\'', "'\\''"))
        }
    };
    args.iter().map(quote).collect::<Vec<_>>().join(" ")
}

pub struct Page {
    env: Env,
    rows: Vec<Row>,
    /// Tools listed with a section header: those with accounts, installed, or with launch args set
    fams: Vec<Fam>,
    /// What each tool uses when unregistered (`accounts::defaults`): for a tool with no registered accounts, its section header
    /// page says whether this is logged in
    own: Vec<Account>,
    /// Index of the highlighted item in `items()`
    sel: usize,
    uses: Vec<Use>,
    /// Login answers, keyed by "tool:account"; missing = still asking
    logins: Arc<Mutex<HashMap<String, Login>>>,
    form: Option<Form>,
    asking: Option<Asking>,
    /// Fetched quotas; still fetching = None
    quotas: Arc<Mutex<Option<Vec<Quota>>>>,
    /// When the quotas were fetched (for resets and "N hours old") and the local UTC offset
    at: i64,
    off: i64,
    /// Claude mod is on: quotas don't depend on the status bar
    mods: bool,
    /// After p, editing the launch args of the highlighted account (on a section header: those every account of that tool gets):
    /// the input box text
    editing: Option<String>,
    /// Why the args weren't saved
    args_err: String,
    picker: Option<(ModelPicker, usize)>,
    model_err: String,
}

impl Page {
    pub fn real(o: Opening) -> Page {
        let env = Env {
            config: crate::config::path(),
            home: std::env::var("HOME").unwrap_or_default(),
            ask: accounts::login,
            background: true,
            links: aca_core::paths::state_dir(),
            remote: aca_core::agent::remote(&aca_core::config::load()),
            installed: accounts::on_path,
            quotas: || [Agent::Claude, Agent::Codex, Agent::Agy].into_iter().flat_map(crate::rehome::quotas).collect(),
            models: agent::model_options,
        };
        let mut p = Page::load(env, crate::setup::session_accounts(), o == Opening::Adding);
        if let Opening::At(a, name) = &o {
            p.at(*a, name);
        }
        p
    }

    /// `uses`: what each registered session uses (tool, account name, title)
    pub fn load(env: Env, uses: Vec<Use>, adding: bool) -> Page {
        let mut p = Page {
            env,
            rows: vec![],
            fams: vec![],
            own: vec![],
            sel: 0,
            uses,
            logins: Arc::default(),
            form: adding.then(Form::new),
            asking: None,
            quotas: Arc::default(),
            at: 0,
            off: aca_records::usage::local_offset(),
            mods: false,
            editing: None,
            args_err: String::new(),
            picker: None,
            model_err: String::new(),
        };
        p.read();
        // On open, highlight the first account (with no accounts, the first section header)
        p.sel = p.items().iter().position(|i| matches!(i, Item::Acct(_))).unwrap_or(0);
        p.fetch_quotas();
        p
    }

    /// What can be highlighted in the left column, top to bottom: each tool's section header, then its accounts
    fn items(&self) -> Vec<Item> {
        let mut out = vec![];
        for f in &self.fams {
            out.push(Item::Head(f.agent));
            out.extend(self.rows.iter().enumerate().filter(|(_, r)| r.a.agent == f.agent).map(|(i, _)| Item::Acct(i)));
        }
        out
    }

    fn item(&self) -> Option<Item> {
        self.items().get(self.sel).copied()
    }

    /// The highlighted account; a section header highlighted = None
    fn cur(&self) -> Option<&Row> {
        match self.item()? {
            Item::Acct(i) => self.rows.get(i),
            Item::Head(_) => None,
        }
    }

    /// The single Google login shares its detail page and launch arguments with the heading.
    fn settings_item(&self) -> Option<Item> {
        match self.item() {
            Some(Item::Acct(i)) if self.rows[i].a.agent == Agent::Agy => Some(Item::Head(Agent::Agy)),
            item => item,
        }
    }

    /// Launch args every account of this tool gets
    fn common(&self, a: Agent) -> &[String] {
        self.fams.iter().find(|f| f.agent == a).map_or(&[], |f| &f.args)
    }

    fn group_model(&self, a: Agent) -> Option<&ModelChoice> {
        self.fams.iter().find(|f| f.agent == a)?.model.as_ref()
    }

    fn model_agent(&self) -> Option<Agent> {
        match self.settings_item()? {
            Item::Head(Agent::Agy) => None,
            Item::Head(a) => Some(a),
            Item::Acct(i) => Some(self.rows[i].a.agent),
        }
    }

    /// Relist from what config.toml says now; the highlight stays on the same item
    fn read(&mut self) {
        let keep = self.item().map(|i| match i {
            Item::Head(a) => (a, None),
            Item::Acct(i) => (self.rows[i].a.agent, Some(self.rows[i].a.name.clone())),
        });
        let text = std::fs::read_to_string(&self.env.config).unwrap_or_default();
        let cfg = aca_core::config::parse(&text);
        let lay =
            crate::tools::Layout { menu: crate::config::list_in(&text, "ui", "menu"), hide: crate::config::list_in(&text, "ui", "hide") };
        let menu = crate::tools::menu_with(&cfg, &lay, self.env.installed);
        let (home, uses) = (&self.env.home, &self.uses);
        self.own = accounts::defaults(&text, home, self.env.installed);
        self.rows = accounts::listed(&text, home)
            .into_iter()
            .chain(self.own.iter().filter(|a| a.agent == Agent::Agy).cloned().map(|a| (a, String::new())))
            .map(|(a, abs)| {
                let fam = accounts::fam(a.agent).unwrap_or_default();
                let there = abs.is_empty() || Path::new(&abs).is_dir();
                let foreign = if abs.is_empty() { None } else { accounts::foreign(a.agent, &abs, home) };
                let wired = a.agent == Agent::Claude && !abs.is_empty() && there && foreign.is_none();
                let args = cfg.account(fam, &a.name).map(|x| x.args.clone()).unwrap_or_default();
                let own_model = if agent::supports_models(fam) {
                    let flags: Vec<_> = agent::tool(&cfg, fam).into_iter().flat_map(|t| t.args).chain(args.iter().cloned()).collect();
                    let dir = if abs.is_empty() { agent::home(&cfg, fam, &a.name).ok().flatten() } else { Some(PathBuf::from(&abs)) };
                    dir.and_then(|d| agent::account_default_model(fam, &d, &flags))
                } else {
                    None
                };
                Row {
                    used: uses
                        .iter()
                        .filter(|(g, n, ..)| *g == a.agent && *n == a.name)
                        .fold((0, 0), |(n, run), (.., on)| (n + 1, run + usize::from(*on))),
                    env: aca_core::sandbox::of(&cfg, fam, &a.name).map(|(n, _)| n.to_string()).unwrap_or_default(),
                    default_of: accounts::default_of(&cfg, a.agent, &a.name),
                    in_menu: menu.iter().any(|t| t.tool == fam && t.account == a.name),
                    bar: wired.then(|| crate::setup::bar_of(Path::new(&abs))),
                    args,
                    own_model,
                    there,
                    foreign,
                    a,
                }
            })
            .collect();
        self.mods = aca_core::agent::tool(&cfg, "claude").is_some_and(|t| t.mods);
        let (rows, own) = (&self.rows, &self.own);
        self.fams = [Agent::Claude, Agent::Codex, Agent::Agy]
            .into_iter()
            .filter_map(|a| {
                let fam = accounts::fam(a)?;
                let args = agent::tool(&cfg, fam).map(|t| t.args).unwrap_or_default();
                let shown =
                    rows.iter().any(|r| r.a.agent == a) || own.iter().any(|o| o.agent == a) || (a != Agent::Agy && !args.is_empty());
                let first = rows.iter().find(|r| r.a.agent == a).map_or_else(|| own_spec(a), |r| r.name().to_string());
                let (model, args) = agent::split_model_args(fam, &args);
                shown.then_some(Fam { agent: a, first, args, model })
            })
            .collect();
        self.fams.sort_by_key(|f| lay.menu.iter().position(|n| n == &f.first).unwrap_or(usize::MAX));
        let items = self.items();
        let at = keep.and_then(|(g, n)| {
            items.iter().position(|i| match (i, &n) {
                (Item::Head(x), None) => *x == g,
                (Item::Acct(i), Some(n)) => self.rows[*i].a.agent == g && self.rows[*i].a.name == *n,
                _ => false,
            })
        });
        self.sel = at.unwrap_or(self.sel).min(items.len().saturating_sub(1));
        self.ask(false);
    }

    /// An account's name in the left column, with the special environment it's bound to: "team  @work"
    fn name_of(r: &Row) -> String {
        if r.env.is_empty() { r.name().into() } else { format!("{}  @{}", r.name(), r.env) }
    }

    fn name_w(&self) -> usize {
        self.rows.iter().map(|r| Self::name_of(r).width()).max().unwrap_or(0).min(22)
    }

    /// Width of each column (w inside in all): the left fits the longest name, the login and a quota line, at most a little under
    /// half; the right gets the rest
    fn split(&self, w: usize) -> (usize, usize) {
        let lw = (2 + self.name_w() + 2 + crate::rehome::login_w() + 32).clamp(26, (w * 45 / 100).max(26));
        (lw, w.saturating_sub(lw + DIVIDER.width()))
    }

    fn at(&mut self, a: Agent, name: &str) {
        let hit = |i: &Item| match i {
            Item::Acct(i) => self.rows[*i].a.agent == a && self.rows[*i].a.name == name,
            Item::Head(_) => false,
        };
        if let Some(i) = self.items().iter().position(hit) {
            self.sel = i;
        }
    }

    /// Ask whether accounts not asked about yet are logged in; `again` = ask all again
    fn ask(&self, again: bool) {
        let mut known = self.logins.lock().unwrap_or_else(|e| e.into_inner());
        if again {
            known.clear();
        }
        let mut todo: Vec<(String, Agent, String)> = self
            .rows
            .iter()
            .filter(|r| r.askable() && !known.contains_key(&r.spec()))
            .map(|r| (r.spec(), r.a.agent, r.a.name.clone()))
            .collect();
        // No accounts registered for this tool: ask about its own one (the section header page says it)
        let bare = self.own.iter().filter(|o| !self.rows.iter().any(|r| r.a.agent == o.agent));
        todo.extend(bare.map(|a| (own_spec(a.agent), a.agent, String::new())).filter(|(s, ..)| !known.contains_key(s)));
        drop(known);
        for (spec, a, name) in todo {
            let (logins, ask) = (self.logins.clone(), self.env.ask);
            let go = move || {
                let got = ask(a, &name);
                logins.lock().unwrap_or_else(|e| e.into_inner()).insert(spec, got);
                crate::ui::wake();
            };
            if self.env.background {
                std::thread::spawn(go);
            } else {
                go();
            }
        }
    }

    /// Refetch every account's quota
    fn fetch_quotas(&mut self) {
        self.at = aca_records::limits::now();
        let (slot, get) = (self.quotas.clone(), self.env.quotas);
        let go = move || {
            let got = get();
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(got);
            crate::ui::wake();
        };
        if self.env.background {
            std::thread::spawn(go);
        } else {
            go();
        }
    }

    fn quota_of(&self, r: &Row) -> Option<Quota> {
        let got = self.quotas.lock().unwrap_or_else(|e| e.into_inner());
        got.as_deref().and_then(|qs| crate::rehome::quota_of(qs, r.a.agent, r.name()))
    }

    fn login_of(&self, r: &Row) -> Option<Login> {
        self.logins.lock().unwrap_or_else(|e| e.into_inner()).get(&r.spec()).cloned()
    }

    /// This account's state now: mark, a phrase, color. The left list shows only the phrase's first part
    fn state(&self, r: &Row) -> (&'static str, String, Style) {
        if let Some((other, _)) = &r.foreign {
            return ("⚠", tr!("是 {} 的目录", "a {} directory", accounts::who(*other)), theme::warn());
        }
        if !r.there {
            return ("⚠", t!("目录不存在", "directory missing").into(), theme::warn());
        }
        login_said(self.login_of(r))
    }

    /// Left column: two sections (Claude Code, Codex), each header on its own line, one account per line drawn as everywhere
    /// accounts are listed (name, login, quota; the section header says the tool), or what's wrong with its directory. Plus which
    /// line the highlight is on
    fn list(&self, w: usize) -> (Vec<Line<'static>>, Option<usize>) {
        let name_w = self.name_w();
        let (mut out, mut at) = (vec![], None);
        let items = self.items();
        // Both sections are one table: each quota window in its own column
        let qs: Vec<Quota> = self.rows.iter().filter(|r| self.state(r).0 != "⚠").filter_map(|r| self.quota_of(r)).collect();
        let cols = crate::rehome::Cols::of(&qs, self.at);
        for (n, item) in items.iter().enumerate() {
            let on = n == self.sel;
            let i = match *item {
                Item::Head(a) => {
                    if n > 0 {
                        out.push(Line::raw(""));
                    }
                    if on {
                        at = Some(out.len());
                    }
                    let who = who_span(a);
                    let mut spans = vec![who];
                    if a != Agent::Agy {
                        let x = (name_w + 4 + crate::rehome::login_w()).max(accounts::who(a).width() + 2);
                        if w > x + 3 {
                            spans.push(Span::raw(" ".repeat(x - accounts::who(a).width())));
                            spans.push(Span::styled(kit::clip(&model_text(self.group_model(a)), w - x), kit::dim()));
                        }
                    }
                    out.push(kit::picked(Line::from(spans), w, on && self.form.is_none()));
                    if a != Agent::Agy && !matches!(items.get(n + 1), Some(Item::Acct(_))) {
                        out.push(Line::styled(t!("  暂无账号", "  no accounts yet"), kit::dim()));
                    }
                    continue;
                }
                Item::Acct(i) => i,
            };
            let r = &self.rows[i];
            let name = kit::clip(&Self::name_of(r), name_w);
            let tag = name.find("  @").unwrap_or(name.len());
            let mut spans = vec![
                Span::raw("  "),
                Span::styled(name[..tag].to_string(), agent_style(r.a.agent)),
                Span::styled(name[tag..].to_string(), kit::dim()),
                Span::raw(" ".repeat(name_w.saturating_sub(name.width()) + 2)),
            ];
            match self.state(r) {
                ("⚠", said, st) => spans.push(Span::styled(format!("⚠ {said}"), st)),
                _ => {
                    let room = w.saturating_sub(spans.iter().map(|s| s.content.width()).sum());
                    let (login, q) = (self.login_of(r), self.quota_of(r));
                    spans.extend(crate::rehome::account_row(&cols, None, Some(login.as_ref()), q.as_ref(), (self.at, self.off), room))
                }
            }
            let line = Line::from(spans);
            if on {
                at = Some(out.len());
            }
            out.push(kit::picked(line, w, on && self.form.is_none()));
        }
        if items.is_empty() {
            out.push(Line::styled(t!("暂无账号", "no accounts yet"), kit::dim()));
        }
        (out, at)
    }

    /// Right column: the form while adding an account, what's being removed after d, the tool's page when a section header is
    /// highlighted, otherwise the highlighted account's whole page
    fn right_in(&self, w: usize, h: usize) -> Vec<Line<'static>> {
        if let Some((picker, _)) = &self.picker
            && let Some(a) = self.model_agent()
        {
            let who = accounts::who(a);
            let title = tr!("{who} · 默认模型", "{who} · Default model");
            let mut out = vec![kit::modal_title(&title, theme::accent(), vec![], w), Line::raw("")];
            if !self.model_err.is_empty() {
                out.push(Line::styled(kit::clip(&self.model_err, w), theme::warn()));
            }
            out.extend(picker.lines(w, h.saturating_sub(out.len())));
            return out;
        }
        self.right(w)
    }

    fn right(&self, w: usize) -> Vec<Line<'static>> {
        if let Some(f) = &self.form {
            return f.lines(w, t!("添加", "add"));
        }
        match self.settings_item() {
            // No tool installed or registered (the key bar has +)
            None => {
                let none = t!(
                    "默认使用 ~/.claude、~/.codex · + 添加账号",
                    "Without accounts, ~/.claude and ~/.codex are used; for another subscription or key: + adds an account"
                );
                fold(none, w).into_iter().map(|l| Line::styled(l, kit::dim())).collect()
            }
            Some(Item::Head(a)) => self.head(a, w),
            Some(Item::Acct(i)) => {
                let r = &self.rows[i];
                match self.asking {
                    Some(Asking::Remove) => self.confirm(r, w),
                    Some(Asking::Relogin) => self.relogin(r, w),
                    None => self.detail(r, w),
                }
            }
        }
    }

    /// The section header page: launch args every account of this tool gets. For a tool with no registered accounts, it first says
    /// whether the directory used without one is logged in, and how to log in (a new user who hasn't logged in can tell here)
    fn head(&self, a: Agent, w: usize) -> Vec<Line<'static>> {
        let (labels, lw) = (labels(), label_w());
        let mut out = vec![Line::from(who_span(a)), Line::raw("")];
        let bare = !self.rows.iter().any(|r| r.a.agent == a);
        if let Some(own) = self.own.iter().find(|o| o.agent == a).filter(|_| bare || a == Agent::Agy) {
            if a != Agent::Agy {
                let none = tr!(
                    "默认使用 {} · + 添加账号",
                    "Without accounts, {} is used; for another subscription or key: + adds an account",
                    own.dir
                );
                out.extend(fold(&none, w).into_iter().map(|l| Line::styled(l, kit::dim())));
                out.push(Line::raw(""));
            }
            let login = self.logins.lock().unwrap_or_else(|e| e.into_inner()).get(&own_spec(a)).cloned();
            let out_now = login == Some(Login::Out);
            let (mark, mut said, st) = login_said(login);
            if a == Agent::Agy && mark == "✓" {
                said = tr!("已登录:{said}", "logged in: {said}");
            }
            field(&mut out, w, lw, labels[1], (!mark.is_empty()).then_some((mark, st)), &said, if mark == "✓" { Style::new() } else { st });
            if a == Agent::Agy {
                if mark == "✓" {
                    field(&mut out, w, lw, "", None, t!("换号先在 agy 里 /logout", "To switch, /logout in agy first"), kit::dim());
                }
                let got = self.quotas.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(q) = got.iter().flatten().find(|q| q.agent == a) {
                    self.quota_field(&mut out, w, q);
                } else {
                    let status = if got.is_none() { t!("查询中", "loading") } else { t!("暂无记录", "no record yet") };
                    field(&mut out, w, lw, labels[2], None, status, kit::dim());
                }
            } else if out_now {
                let how = if a == Agent::Codex { "login" } else { "auth login" };
                let go = tr!("登录:aca run {} -- {how}", "to log in: aca run {} -- {how}", own_spec(a));
                field(&mut out, w, lw, "", None, &go, kit::dim());
            }
        }
        if a != Agent::Agy {
            let model = self.group_model(a);
            field(&mut out, w, lw, labels[7], None, &model_text(model), if model.is_some() { Style::new() } else { kit::dim() });
        }
        if a == Agent::Agy && self.common(a).is_empty() && self.editing.is_none() {
            field(&mut out, w, lw, labels[4], None, t!("无", "none"), kit::dim());
        } else {
            self.args_field(&mut out, w, &join(self.common(a)));
        }
        if self.editing.is_some() {
            self.args_keys(&mut out, w);
        }
        out
    }

    fn quota_field(&self, out: &mut Vec<Line<'static>>, w: usize, q: &Quota) {
        let lw = label_w();
        let mut spans = crate::rehome::quota_spans(Some(q), self.at, self.off);
        if !q.note.is_empty() {
            spans.push(Span::styled(format!("  {}", q.note), kit::dim()));
        }
        for (i, mut line) in crate::rehome::wrap_quota(spans, w.saturating_sub(lw)).into_iter().enumerate() {
            let label = if i == 0 { labels()[2] } else { "" };
            line.spans.insert(0, Span::styled(kit::clip(label, lw), kit::dim()));
            out.push(line);
        }
    }

    /// The launch args field (`now` is the current value, omitted when empty); an input box while editing
    fn args_field(&self, out: &mut Vec<Line<'static>>, w: usize, now: &str) {
        let (label, lw) = (labels()[4], label_w());
        match &self.editing {
            Some(text) => field(out, w, lw, label, None, &format!("{text}▏"), theme::accent()),
            None if !now.is_empty() => field(out, w, lw, label, None, now, Style::new()),
            None => {}
        }
    }

    /// Below the input box while editing launch args: why it didn't save, and the keys
    fn args_keys(&self, out: &mut Vec<Line<'static>>, w: usize) {
        if !self.args_err.is_empty() {
            field(out, w, label_w(), "", None, &self.args_err, theme::warn());
        }
        out.push(Line::raw(""));
        out.push(kit::keys_line(&[("⏎", t!("保存", "save")), ("^U", t!("清空", "clear"))], vec![], w));
    }

    /// The 「默认」 ("default") tag after the name: tools that use it when no account is given. If it's only its own tool, it
    /// doesn't say which
    fn default_tag(&self, r: &Row) -> Option<String> {
        let fam = accounts::fam(r.a.agent).unwrap_or_default();
        match r.default_of.as_slice() {
            [] => None,
            [only] if only == fam => Some(t!("默认", "default").into()),
            tools => Some(tr!("默认:{}", "default: {}", tools.join(t!("、", ", ")))),
        }
    }

    /// The highlighted account's whole page: which tool, whether default, directory, who's logged in, quota, status bar, launch args;
    /// sessions using it and being hidden from the n menu only when so. While editing launch args, the input box and keys go under
    /// the launch args field, and nothing after it is shown
    fn detail(&self, r: &Row, w: usize) -> Vec<Line<'static>> {
        let (labels, lw) = (labels(), label_w());
        let put = |out: &mut Vec<Line<'static>>, label: &str, lead: Option<(&str, Style)>, text: &str, st: Style| {
            field(out, w, lw, label, lead, text, st)
        };
        let plain = Style::new();
        let mut head = vec![Span::styled(r.a.name.clone(), agent_style(r.a.agent).add_modifier(Modifier::BOLD))];
        if let Some(tag) = self.default_tag(r) {
            head.push(Span::styled(format!("  {tag}"), kit::dim()));
        }
        let mut out = vec![kit::spread(head, vec![who_span(r.a.agent)], w), Line::raw("")];
        if let Some((other, why)) = &r.foreign {
            let theirs = accounts::who(*other);
            let said = [
                tr!("⚠ 这是 {theirs} 的目录({why})", "⚠ This is a {theirs} directory ({why})"),
                tr!("d 删除 · + 添加为 {theirs} 账号", "d removes it; to use it, + adds it for {theirs}"),
            ];
            out.extend(said.iter().flat_map(|s| fold(s, w)).map(|l| Line::styled(l, theme::warn())));
            out.push(Line::raw(""));
        }
        let dir = if r.a.dir.is_empty() { t!("默认目录", "default directory") } else { &r.a.dir };
        put(&mut out, labels[0], None, dir, plain);
        if r.foreign.is_none() {
            let (mark, said, st) = self.state(r);
            let said = match (r.there, mark) {
                (false, _) => t!("目录不存在 · d 删除", "directory missing · d removes it").to_string(),
                (_, "") => t!("未登录 · i 登录", "not logged in · i logs in").to_string(),
                (_, "?") => tr!("无法确认登录状态:{said}", "can't tell whether it's logged in: {said}"),
                _ => said,
            };
            // Logged out: only the words, no mark before them
            let lead = (!mark.is_empty()).then_some((mark, st));
            put(&mut out, labels[1], lead, &said, if mark == "✓" { plain } else { st });
        }
        // Quota only once recorded; a Claude account with no status bar wired up (and no mod) can't record it, which the status bar
        // field says
        if let Some(q) = self.quota_of(r) {
            self.quota_field(&mut out, w, &q);
        }
        if let Some((bar, feeds)) = r.bar {
            let said = if feeds || self.mods { bar.to_string() } else { tr!("{bar} · 无额度信息", "{bar} · no quotas") };
            put(&mut out, labels[3], None, &said, plain);
        }
        // Launch args: the account's own, and those every account of this tool gets (they go first; edited on the section header)
        let kind = accounts::fam(r.a.agent).unwrap_or_default();
        let (custom, other) = agent::split_model_args(kind, &r.args);
        if agent::supports_models(kind) {
            let group = self.group_model(r.a.agent);
            let model = agent::effective_model(kind, r.own_model.as_ref(), group, custom.as_ref());
            let mut value = model_text(model.as_ref());
            if custom.is_some() {
                let tag = t!("  单独指定", "  custom");
                let room = w.saturating_sub(lw + tag.width());
                out.push(Line::from(vec![
                    Span::styled(kit::clip(labels[7], lw), kit::dim()),
                    Span::raw(kit::clip(&value, room).trim_end().to_string()),
                    Span::styled(tag, theme::warn()),
                ]));
            } else {
                if group.is_some() {
                    value.push_str(t!("  共用", "  shared"));
                }
                put(&mut out, labels[7], None, &value, if group.is_some() || model.is_none() { kit::dim() } else { plain });
            }
        }
        let own = join(&other);
        self.args_field(&mut out, w, &own);
        let common = self.common(r.a.agent);
        if !common.is_empty() {
            let every = tr!("所有 {} 账号都附带:{}", "every {} account gets: {}", accounts::who(r.a.agent), join(common));
            let label = if self.editing.is_none() && own.is_empty() { labels[4] } else { "" };
            put(&mut out, label, None, &every, kit::dim());
        }
        if self.editing.is_some() {
            self.args_keys(&mut out, w);
            return out;
        }
        // Fields shown only when non-empty, a blank line above them
        let mut more = vec![];
        let said = match r.used {
            (0, _) => String::new(),
            (n, 0) => tr!("{n} 个", "{n}"),
            (n, run) => tr!("{n} 个 · {run} 个运行中", "{n} · {run} running"),
        };
        if !said.is_empty() {
            put(&mut more, labels[5], None, &said, plain);
        }
        if !r.in_menu {
            put(&mut more, labels[6], None, t!("不显示", "not shown"), kit::dim());
        }
        if !more.is_empty() {
            out.push(Line::raw(""));
            out.extend(more);
        }
        out
    }

    /// After d: what it touches and who uses it
    fn confirm(&self, r: &Row, w: usize) -> Vec<Line<'static>> {
        let me = accounts::who(r.a.agent);
        let kept = if r.a.dir.is_empty() || !r.there {
            t!("仅从 aca 中移除。", "It's only taken out of aca.")
        } else {
            t!("仅从 aca 中移除,目录和登录信息保留。", "It's only taken out of aca; the directory and its login stay.")
        };
        let mut said = vec![kept.to_string()];
        if r.used.0 > 0 {
            said.push(tr!(
                "{} 个会话正在使用它,删除后这些会话将无法重启。",
                "{} sessions use it; once removed they can't restart.",
                r.used.0
            ));
        }
        for tool in &r.default_of {
            said.push(tr!(
                "它是 {tool} 的默认账号,删除后未指定账号的 {tool} 会话将无法启动。",
                "It's {tool}'s default account; once removed, {tool} won't start without an account given."
            ));
        }
        let title = tr!("删除 {me} 账号 {}?", "Remove the {me} account {}?", r.a.name);
        let mut out = vec![Line::styled(title, theme::warn().add_modifier(Modifier::BOLD)), Line::raw("")];
        out.extend(said.iter().flat_map(|s| fold(s, w)).map(|l| Line::styled(l, Style::new())));
        out.push(Line::raw(""));
        out.push(kit::keys_line(&[("y", t!("删除", "remove")), (t!("其他键", "any other key"), t!("取消", "keep"))], vec![], w));
        out
    }

    /// The tool said it isn't logged in (a missing directory counts too: there's no login in it to lose). Logged in, not asked yet
    /// and can't tell don't count
    fn logged_out(&self, r: &Row) -> bool {
        !r.there || self.login_of(r) == Some(Login::Out)
    }

    /// i on a logged-in account: what logging in again loses; only y goes ahead
    fn relogin(&self, r: &Row, w: usize) -> Vec<Line<'static>> {
        relogin_lines(r.a.agent, &r.a.name, self.login_of(r).as_ref(), w)
    }

    /// i on the highlighted row: logged out goes straight to login; logged in asks first (see [`Asking::Relogin`])
    fn login(&mut self, fx: &mut Fx) {
        if self.settings_item() == Some(Item::Head(Agent::Agy)) {
            let cfg = aca_core::config::parse(&std::fs::read_to_string(&self.env.config).unwrap_or_default());
            match agy_login_term(&self.env.links, &cfg) {
                Ok(req) => fx.term = Some(req),
                Err(e) => fx.say(e),
            }
            return;
        }
        let Some(r) = self.cur() else { return };
        if let Some((other, _)) = &r.foreign {
            return fx.say(tr!("是 {} 的目录,不能在此登录", "a {} directory, not logging in here", accounts::who(*other)));
        }
        if self.logged_out(r) { self.open_login(fx) } else { self.asking = Some(Asking::Relogin) }
    }

    /// Open a terminal in the bottom half running the tool's own login for the highlighted account
    fn open_login(&self, fx: &mut Fx) {
        let Some(r) = self.cur() else { return };
        fx.term = Some(self.term(&r.a.name, r.a.agent, accounts::relogin_cmd(r.a.agent, &r.a.name)));
    }

    fn term(&self, name: &str, a: Agent, run: String) -> TermReq {
        login_term(&self.env.links, &self.env.home, self.env.remote, name, a, run)
    }

    /// The form's directory is filled in: record it in config.toml; if the directory was just created, open a terminal to log in
    fn add(&mut self, fx: &mut Fx) {
        let Some(f) = self.form.as_mut() else { return };
        let (a, name) = (f.agent, f.name.clone());
        match accounts::add_in(&self.env.config, &self.env.home, a, &name, f.text.trim()) {
            Err(e) => f.hint = e,
            Ok(added) => {
                self.form = None;
                self.read();
                self.at(a, &name);
                // Claude's quota depends on the status bar: wiring it up is chosen under s, not done for the user (the key bar shows s)
                fx.say(tr!("已添加 {} 账号 {name}", "added the {} account {name}", accounts::who(a)));
                if added.created {
                    fx.term = Some(self.term(&name, a, accounts::login_cmd(a, &name)));
                }
            }
        }
    }

    /// Save the highlighted account's launch args (section header: those every account of the tool gets); if that fails, why goes
    /// under the input box and editing continues
    fn save_args(&mut self, fx: &mut Fx) {
        let (Some(text), Some(item)) = (&self.editing, self.settings_item()) else { return };
        let args = match split(text) {
            Ok(args) => args,
            Err(e) => {
                self.args_err = e;
                return;
            }
        };
        let saved = match item {
            Item::Head(a) => {
                let kind = accounts::fam(a).unwrap_or_default();
                let (typed, other) = agent::split_model_args(kind, &args);
                if typed.is_none() && other == self.common(a) {
                    Ok(false)
                } else {
                    let choice = agent::merge_models(self.group_model(a), typed.as_ref());
                    accounts::set_common_args_in(&self.env.config, a, &agent::with_model_args(kind, &other, choice.as_ref()))
                }
            }
            Item::Acct(i) => accounts::set_args_in(&self.env.config, self.rows[i].a.agent, &self.rows[i].a.name, &args),
        };
        match saved {
            Ok(changed) => {
                (self.editing, self.args_err) = (None, String::new());
                // Unchanged: don't write, don't say
                if changed {
                    // The highlight stays on the same item
                    self.read();
                    // Open sessions are left alone; only new or restarted ones use this
                    fx.say(t!("已保存，下次启动生效", "saved; takes effect on next start"));
                }
            }
            Err(e) => self.args_err = e,
        }
    }

    fn open_model_picker(&mut self) {
        let Some(a) = self.model_agent() else { return };
        let Some(head) = self.items().iter().position(|item| *item == Item::Head(a)) else { return };
        let kind = accounts::fam(a).unwrap_or_default();
        let cfg = aca_core::config::parse(&std::fs::read_to_string(&self.env.config).unwrap_or_default());
        let picker = ModelPicker::new((self.env.models)(&cfg, kind), self.group_model(a).cloned(), None, true);
        self.picker = Some((picker, self.sel));
        self.sel = head;
    }

    fn on_model_key(&mut self, k: KeyCode, fx: &mut Fx) {
        let Some(a) = self.model_agent() else { return };
        let Some((picker, back)) = &mut self.picker else { return };
        let back = *back;
        let changed = match picker.key(k) {
            PickAction::Stay => return,
            PickAction::Cancel => false,
            PickAction::Pick(choice) if picker.unchanged(choice.as_ref()) => false,
            PickAction::Pick(choice) => {
                let args = agent::with_model_args(accounts::fam(a).unwrap_or_default(), self.common(a), choice.as_ref());
                match accounts::set_common_args_in(&self.env.config, a, &args) {
                    Ok(changed) => changed,
                    Err(e) => {
                        self.model_err = e;
                        return;
                    }
                }
            }
        };
        self.picker = None;
        self.model_err.clear();
        self.sel = back;
        if changed {
            self.read();
            fx.say(t!("已保存，下次启动生效", "saved; takes effect on next start"));
        }
    }

    fn remove(&mut self, fx: &mut Fx) {
        let Some(r) = self.cur() else { return };
        let (a, name) = (r.a.agent, r.a.name.clone());
        match accounts::remove_in(&self.env.config, &self.env.home, a, &name) {
            // The directory stays: the confirm before removing said so
            Ok(_) => {
                fx.say(tr!("已删除 {} 账号 {name}", "removed the {} account {name}", accounts::who(a)));
                self.read();
            }
            Err(e) => fx.say(e),
        }
    }

    /// Move one step: the list reorders on the spot, no separate message (kept in `[ui] menu`, the same order as the `n` menu)
    fn shift(&mut self, up: bool, fx: &mut Fx) {
        let Some(r) = self.cur() else { return };
        let (a, name) = (r.a.agent, r.a.name.clone());
        let moved = if a == Agent::Agy {
            let Some(i) = self.fams.iter().position(|f| f.agent == a) else { return };
            let Some(next) = self.fams.get(if up { i.wrapping_sub(1) } else { i + 1 }) else { return };
            accounts::move_next_to(&self.env.config, r.name(), &next.first, up, self.env.installed)
        } else {
            accounts::shift_in(&self.env.config, &self.env.home, a, &name, up)
        };
        match moved {
            Ok(true) => {
                self.read();
                self.at(a, &name);
            }
            Ok(false) => {}
            Err(e) => fx.say(e),
        }
    }
}

impl Page {
    /// The keys for the highlighted row, for the bottom bar (when they don't fit, later ones drop first: the most important go
    /// first) and `?`
    fn keys(&self) -> Vec<crate::sheet::Key> {
        use crate::sheet::{key, more};
        let all = [
            key("i", t!("登录", "log in")),
            key("+", t!("添加账号", "add")),
            key("d", t!("删除", "remove")),
            key("⇧↑↓", t!("移动", "move")),
            key("p", t!("启动参数", "launch args")),
            key("s", t!("状态栏", "status bar")),
            key("^R", t!("刷新", "recheck")),
        ];
        // A section header lacks the keys that act on one account; the status bar table is empty when there are no accounts
        let on_head = |k: &str| ["+", "p", "^R"].contains(&k) || (k == "s" && !self.rows.is_empty());
        let mut keys: Vec<crate::sheet::Key> = match self.item() {
            None => all[1..2].to_vec(),
            Some(Item::Head(Agent::Agy)) => vec![all[0].clone(), all[4].clone(), all[1].clone(), all[6].clone()],
            Some(Item::Acct(i)) if self.rows[i].a.agent == Agent::Agy => {
                vec![all[0].clone(), all[4].clone(), all[3].clone(), all[1].clone(), all[6].clone()]
            }
            Some(Item::Head(_)) => all.into_iter().filter(|k| on_head(&k.key)).collect(),
            Some(Item::Acct(_)) => all.to_vec(),
        };
        if self.model_agent().is_some() {
            let before_args = keys.iter().position(|k| k.key == "p").unwrap_or(keys.len());
            keys.insert(before_args, key("m", t!("默认模型", "default model")));
        }
        keys.extend([more("↑↓", t!("选择", "select")), more("Esc", t!("关闭", "close"))]);
        keys
    }
}

impl Overlay for Page {
    fn width(&self) -> u16 {
        120
    }

    /// Fixed size like the plugins page: moving the highlight, entering the form, asking whether to remove don't change the frame
    fn fill(&self) -> bool {
        true
    }

    /// Height follows the content (unlike the plugins page filling the screen: there are only a few accounts, so the bottom half
    /// would be empty): title, the longer of the two columns, the rule and keys. The right column is sized for the longest account
    /// or section header page (including its remove confirm), so moving the highlight doesn't change it; only adding / removing an
    /// account does
    fn fill_rows(&self) -> Option<u16> {
        let (lw, rw) = self.split(self.width() as usize - 6);
        let ask = |r: &Row| self.confirm(r, rw).len().max(self.relogin(r, rw).len());
        let right = self.rows.iter().map(|r| self.detail(r, rw).len().max(ask(r))).max().unwrap_or(0);
        let right = self.fams.iter().map(|f| self.head(f.agent, rw).len()).fold(right, usize::max);
        Some((2 + self.list(lw).0.len().max(right).max(FORM_ROWS) + 2).max(22) as u16)
    }

    fn lines(&self, w: usize) -> Vec<Line<'static>> {
        self.lines_in(w, 32)
    }

    /// Title, two columns (stacked on narrow screens), rule, keys; exactly h lines
    fn lines_in(&self, w: usize, h: usize) -> Vec<Line<'static>> {
        let busy = self.form.is_some() || self.asking.is_some() || self.editing.is_some() || self.picker.is_some();
        let esc = kit::esc_hint(if busy { t!("返回", "back") } else { t!("关闭", "close") });
        let mut out = vec![kit::modal_title(t!("账号", "Accounts"), theme::accent(), esc, w), Line::raw("")];
        // While filling the form or asking whether to remove, the keys go in the right column
        let mut keys = if busy { vec![] } else { self.keys() };
        if w < SPLIT_W
            && let Some(i) = keys.iter().position(|k| k.key == "m")
        {
            let model = keys.remove(i);
            keys.insert(0, model);
        }
        let keys_line = if let Some((picker, _)) = &self.picker {
            picker.footer(w, t!("保存", "save"))
        } else if busy {
            kit::keys_line(&[], vec![], w)
        } else {
            crate::kit::keys_line_help(&crate::sheet::foot(&keys), vec![], w)
        };
        let foot = [Line::styled("─".repeat(w), theme::faint()), keys_line];
        let bh = h.saturating_sub(out.len() + foot.len());
        if w >= SPLIT_W {
            let (lw, rw) = self.split(w);
            let (left, at) = self.list(lw);
            let right = self.right_in(rw, bh);
            let lo = scroll(at, left.len(), bh);
            for i in 0..bh {
                let mut spans = pad(left.get(lo + i).cloned().unwrap_or_default(), lw);
                spans.push(Span::styled(DIVIDER, theme::faint()));
                spans.extend(flat(right.get(i).cloned().unwrap_or_default()));
                out.push(Line::from(spans));
            }
        } else {
            // Phone: list on top (at most half), the highlighted one's page below
            let (left, at) = self.list(w);
            let lh = left.len().min((bh / 2).max(4)).min(bh);
            let lo = scroll(at, left.len(), lh);
            let mut body: Vec<Line<'static>> = left.into_iter().skip(lo).take(lh).collect();
            body.push(Line::styled("┄".repeat(w), theme::faint()));
            let room = bh.saturating_sub(body.len());
            body.extend(self.right_in(w, room).into_iter().take(room));
            body.resize(bh, Line::raw(""));
            out.extend(body);
        }
        out.extend(foot);
        out.truncate(h);
        out
    }

    /// Filling the form, editing launch args, asking y / n: ? is a character or "any other key" there
    fn sheet(&self) -> Option<Vec<crate::sheet::Key>> {
        let busy = self.form.is_some() || self.asking.is_some() || self.editing.is_some() || self.picker.is_some();
        (!busy).then(|| self.keys())
    }

    fn on_key(&mut self, k: KeyEvent, fx: &mut Fx) -> Flow {
        if self.picker.is_some() {
            self.on_model_key(k.code, fx);
            return Flow::Stay;
        }
        if let Some(f) = self.form.as_mut() {
            let rows = &self.rows;
            match f.key(k, |a, name| rows.iter().any(|r| r.a.agent == a && r.a.name == name)) {
                Went::Left => self.form = None,
                Went::Filled => self.add(fx),
                Went::Stay => {}
            }
            return Flow::Stay;
        }
        if let Some(text) = self.editing.as_mut() {
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            match k.code {
                KeyCode::Esc => (self.editing, self.args_err) = (None, String::new()),
                KeyCode::Enter => self.save_args(fx),
                KeyCode::Backspace => drop(text.pop()),
                KeyCode::Char('u') if ctrl => text.clear(),
                KeyCode::Char('w') if ctrl => {
                    let kept = text.trim_end().rfind(' ').map_or(0, |i| i + 1);
                    text.truncate(kept);
                }
                KeyCode::Char(c) if !ctrl && text.chars().count() < ARGS_MAX => text.push(c),
                _ => {}
            }
            return Flow::Stay;
        }
        if let Some(what) = self.asking.take() {
            match (what, k.code) {
                (Asking::Remove, KeyCode::Char('y')) => self.remove(fx),
                (Asking::Remove, KeyCode::Esc) => {}
                (Asking::Remove, _) => fx.say(t!("未删除", "not removed")),
                (Asking::Relogin, KeyCode::Char('y')) => self.open_login(fx),
                _ => {}
            }
            return Flow::Stay;
        }
        let n = self.items().len();
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        match k.code {
            // a opens it (on the list and in the menus that list accounts): pressing it again closes
            KeyCode::Esc | KeyCode::Char('q' | 'a') => return Flow::Close,
            KeyCode::Up if shift => self.shift(true, fx),
            KeyCode::Down if shift => self.shift(false, fx),
            KeyCode::Down | KeyCode::Char('j') if n > 0 => self.sel = (self.sel + 1) % n,
            KeyCode::Up | KeyCode::Char('k') if n > 0 => self.sel = (self.sel + n - 1) % n,
            KeyCode::Char('i') => self.login(fx),
            KeyCode::Char('+') => self.form = Some(Form::new()),
            KeyCode::Char('m') => self.open_model_picker(),
            KeyCode::Char('d') | KeyCode::Delete if matches!(self.settings_item(), Some(Item::Acct(_))) => {
                self.asking = Some(Asking::Remove)
            }
            // On an account, edit its own; on a section header, those every account of the tool gets
            KeyCode::Char('p') => {
                self.editing = match self.settings_item() {
                    Some(Item::Head(a)) => Some(join(self.common(a))),
                    Some(Item::Acct(i)) => Some(join(&self.rows[i].args)),
                    None => None,
                }
            }
            // Whether each account's status bar is wired up (`aca setup` opens the same table; accounts are added on this page, not in
            // the table)
            KeyCode::Char('s') => fx.open = Some(Box::new(crate::setup::Page::real(false))),
            KeyCode::Char('r') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                accounts::forget_all();
                self.read();
                self.ask(true);
                self.fetch_quotas();
            }
            _ => {}
        }
        Flow::Stay
    }

    /// config.toml edited in the editor, or the status bar table done: relist
    fn reload(&mut self) {
        self.read();
    }

    fn typing(&self) -> bool {
        self.form.as_ref().is_some_and(Form::typing) || self.editing.is_some()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const MENU_CONFIG: &str = r#"[accounts.claude]
sub = {}
ding = {}
[accounts.codex]
codex = {}
acme = {}
zeta = {}
[tools.official]
[tools.toys]
[ui]
menu = ["sub", "ding", "codex", "acme", "zeta", "official", "toys"]  # my order
hide = ["official", "toys"]  # hidden tools
"#;

    pub(crate) fn installed(p: &str) -> bool {
        matches!(p, "agy" | "pi")
    }

    // Fields from the 1.5.16 title capture, with the quota set to the reported 2% / 0%.
    fn title() -> serde_json::Value {
        serde_json::json!({"email":"user@example.com","plan_tier":"Google AI Pro","quota":{
            "gemini-5h":{"remaining_fraction":0.98,"reset_time":"2026-11-25T08:25:21Z"},
            "gemini-weekly":{"remaining_fraction":1,"reset_time":"2026-12-02T03:25:21Z"}
        }})
    }

    pub(crate) fn login(a: Agent, name: &str) -> Login {
        if a == Agent::Agy {
            assert!(name.is_empty());
            let v = title();
            return Login::In(format!("{} · {}", v["plan_tier"].as_str().unwrap(), v["email"].as_str().unwrap()));
        }
        Login::In(String::new())
    }

    pub(crate) fn quotas(a: Agent) -> Vec<Quota> {
        use aca_records::usage::Win;
        let win = |label: &str, used| Win { label: label.into(), used, resets: None };
        let q = |who: &str, wins| Quota { agent: a, who: who.into(), plan: String::new(), wins, updated: 0, note: String::new() };
        if a == Agent::Claude {
            return vec![
                q("sub", vec![win("7d", 63.0), win("Fable", 83.0)]),
                q("ding", vec![win("5h", 0.0), win("7d", 53.0), win("Fable", 88.0)]),
            ];
        }
        if a == Agent::Codex {
            return vec![q("codex", vec![win("7d", 39.0)]), q("zeta", vec![Win { resets: Some(1), ..win("7d", 0.0) }])];
        }
        let report = aca_core::agent::AgyLimits::from_title(&title()).unwrap();
        let wins = report.windows.into_iter().map(|(label, used, _)| win(label, used)).collect();
        vec![Quota { agent: a, who: "agy".into(), plan: report.plan, wins, updated: 0, note: String::new() }]
    }

    fn check_agy_login(req: TermReq, state: &Path, prefix: &[&str]) {
        let dir = state.join("agy-login");
        assert_eq!(Path::new(&req.w.dir), dir);
        assert!(dir.read_dir().unwrap().next().is_none());
        let argv = split(req.run.as_deref().unwrap()).unwrap();
        let (settings, args) = argv.split_last().unwrap();
        assert_eq!(args, prefix);
        assert_eq!(serde_json::from_str::<serde_json::Value>(settings).unwrap(), serde_json::json!({"trustedWorkspaces":[dir]}));
        println!("cwd = {}\nargv = {argv:?}", req.w.dir);
    }

    #[test]
    fn agy_native_login_command_trusts_only_its_aca_directory() {
        let (root, env) = home("agy-command", "");
        let links = env.links.join("user's state");
        let cfg = aca_core::config::parse("[tools.agy]\ncmd = ['/wrapper with spaces', 'agy']");
        check_agy_login(agy_login_term(&links, &cfg).unwrap(), &links, &["/wrapper with spaces", "agy", "--settings"]);
        let dir = links.join("agy-login");
        std::fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&env.home, &dir).unwrap();
        assert!(agy_login_term(&links, &cfg).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn home(name: &str, config: &str) -> (PathBuf, Env) {
        let root = std::env::temp_dir().join(format!("aca-acctpage-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("aca")).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let env = Env {
            config: root.join("aca/config.toml"),
            home: root.to_string_lossy().into_owned(),
            ask: |a, name| match (a, name) {
                (Agent::Claude, "sub") => Login::In("max · me@example.com".into()),
                (Agent::Codex, _) => Login::In("ChatGPT".into()),
                _ => Login::Out,
            },
            background: false,
            links: root.join("state"),
            remote: false,
            // Only Claude is installed in this home
            installed: |prog| prog == "claude",
            quotas: Vec::new,
            models: |_, _| agent::claude_models(),
        };
        std::fs::write(&env.config, config).unwrap();
        (root, env)
    }

    fn dir(root: &Path, name: &str, files: &[&str]) {
        std::fs::create_dir_all(root.join(name)).unwrap();
        for f in files {
            std::fs::write(root.join(name).join(f), "{}").unwrap();
        }
    }

    fn key(p: &mut Page, k: KeyCode) -> (Flow, Fx) {
        let mut fx = Fx::default();
        (p.on_key(KeyEvent::new(k, KeyModifiers::NONE), &mut fx), fx)
    }

    fn press(p: &mut Page, keys: &[KeyCode]) -> Fx {
        keys.iter().fold(Fx::default(), |_, k| key(p, *k).1)
    }

    fn type_in(p: &mut Page, text: &str) {
        text.chars().for_each(|c| drop(key(p, KeyCode::Char(c))));
    }

    fn retype(p: &mut Page, text: &str) {
        p.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), &mut Fx::default());
        type_in(p, text);
    }

    fn shown(p: &Page, w: usize) -> Vec<String> {
        p.lines(w).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    fn shows(text: &[String], wants: &[&str]) {
        for w in wants {
            assert!(text.iter().any(|l| l.contains(w)), "没有「{w}」:{text:#?}");
        }
    }

    fn names(p: &Page) -> Vec<&str> {
        p.rows.iter().map(|r| r.a.name.as_str()).collect()
    }

    #[test]
    fn agy_account_header_on_desktop_and_phone() {
        let config = format!("{MENU_CONFIG}[tools.agy]\nargs = ['--model', 'Gemini']\n[accounts.agy]\napi = {{ args = ['--other'] }}\n");
        let (root, mut env) = home("agy", &config);
        env.installed = installed;
        env.ask = login;
        env.quotas = || [Agent::Claude, Agent::Codex, Agent::Agy].into_iter().flat_map(quotas).collect();
        let mut page = Page::load(env, vec![], false);
        let items = page.items();
        let [.., Item::Head(Agent::Agy), Item::Acct(google)] = items.as_slice() else { panic!("{items:?}") };
        page.at(Agent::Agy, "");
        assert_eq!(page.item(), Some(Item::Acct(*google)));
        for width in [110, 40] {
            let text = shown(&page, width);
            let agy = row(&text, "agy");
            shows(&[agy.into()], &["✓", "5h 2% · 7d", "0%"]);
            let column = |line: &str| line.split_once("7d").unwrap().0.width();
            assert_eq!(column(agy), column(row(&text, "codex")));
            shows(
                &text,
                &[
                    "Antigravity",
                    "已登录",
                    "Google AI Pro",
                    "user@example.com",
                    "额度      5h 2% · 7d 0%",
                    "--model Gemini",
                    "/logout",
                    "i 登录",
                    "p 启动参数",
                    "⇧↑↓ 移动",
                ],
            );
            assert!(!text.iter().any(|line| line.contains("剩余") || line.contains("d 删除")));
            println!(
                "accounts {width}\n{}",
                text.iter().filter(|s| !s.trim_matches([' ', '│']).is_empty()).cloned().collect::<Vec<_>>().join("\n")
            );
        }
        let req = key(&mut page, KeyCode::Char('i')).1.term.unwrap();
        check_agy_login(req, &page.env.links, &["agy", "--settings"]);
        key(&mut page, KeyCode::Char('d'));
        assert!(page.asking.is_none());
        key(&mut page, KeyCode::Char('p'));
        retype(&mut page, "--mode plan");
        key(&mut page, KeyCode::Enter);
        assert_eq!(page.common(Agent::Agy), ["--mode", "plan"]);
        for (k, first) in [(KeyCode::Up, "sub"), (KeyCode::Up, "agy"), (KeyCode::Down, "sub")] {
            let mut fx = Fx::default();
            page.on_key(KeyEvent::new(k, KeyModifiers::SHIFT), &mut fx);
            assert!(fx.flash.is_none());
            assert_eq!(page.cur().unwrap().name(), "agy");
            assert_eq!(page.fams[0].first, first);
            let saved = std::fs::read_to_string(&page.env.config).unwrap();
            assert_eq!(crate::config::list_in(&saved, "ui", "menu")[0], first);
        }
        page.env.ask = |_, _| Login::Out;
        page.ask(true);
        assert!(row(&shown(&page, 110), "agy").contains("未登录"));
        key(&mut page, KeyCode::Char('+'));
        assert!(page.right(40).iter().all(|line| !line.to_string().contains("Antigravity")));
        page.env.installed = |_| false;
        page.read();
        assert!(!page.items().contains(&Item::Head(Agent::Agy)));
        assert!(page.rows.iter().all(|r| r.a.agent != Agent::Agy));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The highlighted item: an account's name, or a section header's tool
    fn on(p: &Page) -> &str {
        match p.item() {
            Some(Item::Acct(i)) => &p.rows[i].a.name,
            Some(Item::Head(a)) => accounts::who(a),
            None => "",
        }
    }

    /// This account's row in the left column
    fn row<'a>(text: &'a [String], name: &str) -> &'a str {
        let found = text.iter().find(|l| l.starts_with(&format!("  {name} ")));
        found.unwrap_or_else(|| panic!("左边没有 {name}:{text:#?}"))
    }

    const CONFIG: &str = "# 我的\n[tools.claude]\naccount = \"sub\"\n\n[accounts.claude]\nsub = \"~/.claude-sub\"\nfirm = \"~/.claude-firm\"\ncodex = \"~/.codex\"\ngone = \"~/.claude-gone\"\n\n[accounts.codex]\ncx = \"~/.codex-cx\"\n\n[ui]\nhide = [\"firm\"]\n";

    fn page(name: &str) -> (PathBuf, Page) {
        page_with(name, CONFIG)
    }

    fn page_with(name: &str, config: &str) -> (PathBuf, Page) {
        let (root, env) = home(name, config);
        dir(&root, ".claude-sub", &[".claude.json", "settings.json"]);
        dir(&root, ".claude-firm", &[".claude.json"]);
        // A Codex directory registered as Claude's and launched once: it gained a .claude.json
        dir(&root, ".codex", &["auth.json", "config.toml", "version.json", ".claude.json"]);
        dir(&root, ".codex-cx", &["auth.json"]);
        let used = |a, account: &str, title: &str| (a, account.to_string(), title.to_string(), title == "查额度");
        let uses = vec![used(Agent::Claude, "sub", "写账号页"), used(Agent::Claude, "sub", "查额度"), used(Agent::Codex, "cx", "跑测试")];
        (root, Page::load(env, uses, false))
    }

    #[test]
    fn the_right_side_shows_quotas_and_launch_args_and_p_changes_them() {
        use aca_records::usage::Win;
        let config = CONFIG.replace("account = \"sub\"\n", "account = \"sub\"\nargs = [\"--x\"]\n");
        let (root, mut p) = page_with("args", &config);
        p.env.quotas = || {
            let win = |label: &str, used| Win { label: label.into(), used, resets: None };
            let quota = |agent, who: &str, wins, note: &str| Quota {
                agent,
                who: who.into(),
                plan: String::new(),
                wins,
                updated: 0,
                note: note.into(),
            };
            vec![
                quota(Agent::Claude, "sub", vec![win("5h", 12.0), win("7d", 61.0)], ""),
                quota(Agent::Codex, "cx", vec![win("5h", 95.0)], "余额 5"),
            ]
        };
        p.fetch_quotas();
        // sub: quota; the only launch args are those every Claude account gets
        press(&mut p, &[KeyCode::Down, KeyCode::Down, KeyCode::Down]);
        assert_eq!(on(&p), "sub");
        shows(&shown(&p, 110), &["额度      5h 12% · 7d 61%", "启动参数  所有 Claude Code 账号都附带:--x"]);
        // p: edit its own, saved to its line in config.toml
        press(&mut p, &[KeyCode::Char('p')]);
        assert!(p.typing());
        type_in(&mut p, "--model 'big one'");
        shows(&shown(&p, 110), &["启动参数  --model 'big one'▏", "⏎ 保存 • ^U 清空"]);
        let fx = press(&mut p, &[KeyCode::Enter]);
        assert_eq!((fx.flash.as_deref(), p.editing.is_none()), (Some("已保存，下次启动生效"), true));
        let saved = std::fs::read_to_string(&p.env.config).unwrap();
        assert!(saved.contains("sub = { home = \"~/.claude-sub\", args = [\"--model\", \"big one\"] }\n"), "{saved}");
        let text = shown(&p, 110);
        shows(&text, &["模型      big one  单独指定", "启动参数  所有 Claude Code 账号都附带:--x"]);
        assert!(!text.iter().any(|l| l.contains("--model")));
        // Unmatched quote: say why, keep editing; Esc leaves it unchanged
        press(&mut p, &[KeyCode::Char('p')]);
        type_in(&mut p, " \"oops");
        press(&mut p, &[KeyCode::Enter]);
        assert!(p.editing.is_some() && !p.args_err.is_empty());
        press(&mut p, &[KeyCode::Esc]);
        assert!(p.editing.is_none() && std::fs::read_to_string(&p.env.config).unwrap() == saved);
        // Clear: written back as the bare directory line
        press(&mut p, &[KeyCode::Char('p')]);
        p.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), &mut Fx::default());
        press(&mut p, &[KeyCode::Enter]);
        assert_eq!(std::fs::read_to_string(&p.env.config).unwrap(), config);
        // Codex's quota needs no status bar wiring; the balance follows it
        press(&mut p, &[KeyCode::Down, KeyCode::Down]);
        assert_eq!(on(&p), "cx");
        shows(&shown(&p, 110), &["额度      5h 95%  余额 5"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_left_column_keeps_each_quota_window_in_one_column_across_both_tools() {
        use aca_records::usage::Win;
        let (root, mut p) = page("cols");
        p.env.quotas = || {
            let win = |label: &str, used| Win { label: label.into(), used, resets: None };
            let quota =
                |agent, who: &str, wins| Quota { agent, who: who.into(), plan: String::new(), wins, updated: 0, note: String::new() };
            vec![quota(Agent::Claude, "sub", vec![win("5h", 12.0), win("7d", 61.0)]), quota(Agent::Codex, "cx", vec![win("7d", 8.0)])]
        };
        p.fetch_quotas();
        let text = shown(&p, 120);
        let at = |name: &str, t: &str| row(&text, name).find(t).map(|i| row(&text, name)[..i].width());
        // cx has no 5h: that column is left blank, its 7d under sub's, the numbers right-aligned
        assert!(at("sub", "7d").is_some() && at("sub", "7d") == at("cx", "7d"), "{text:#?}");
        assert_eq!((at("cx", "5h"), at("sub", "61%").map(|c| c + 1)), (None, at("cx", "8%")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn p_on_a_tools_heading_changes_what_every_account_of_it_gets() {
        let config = CONFIG.replace("account = \"sub\"\n", "account = \"sub\"\nargs = [\"--x\"]\n");
        let (root, mut p) = page_with("common", &config);
        // Section headers can be highlighted too: one up from the first account
        press(&mut p, &[KeyCode::Up]);
        assert_eq!(on(&p), "Claude Code");
        let text = shown(&p, 110);
        assert!(text.iter().any(|l| l.starts_with("Claude Code") && l.contains("│  Claude Code")), "{text:#?}");
        shows(&text, &["启动参数  --x"]);
        // A section header has no keys that act on one account
        let last = text.last().unwrap();
        assert!(last.starts_with("+ 添加账号 • m 默认模型 • p 启动参数 • s 状态栏 • ^R 刷新  ") && last.ends_with("? 快捷键"), "{last}");
        assert!(press(&mut p, &[KeyCode::Enter]).term.is_none() && p.asking.is_none());
        press(&mut p, &[KeyCode::Char('d')]);
        assert!(p.asking.is_none());
        // p: edit those every account of this tool gets, saved to the [tools.claude] section, nothing else touched
        press(&mut p, &[KeyCode::Char('p')]);
        assert!(p.typing());
        type_in(&mut p, " --effort high");
        shows(&shown(&p, 110), &["启动参数  --x --effort high▏", "⏎ 保存 • ^U 清空"]);
        let fx = press(&mut p, &[KeyCode::Enter]);
        assert_eq!((fx.flash.as_deref(), p.editing.is_none(), on(&p)), (Some("已保存，下次启动生效"), true, "Claude Code"));
        let saved = std::fs::read_to_string(&p.env.config).unwrap();
        assert_eq!(saved, config.replace("args = [\"--x\"]", "args = [\"--x\", \"--effort\", \"high\"]"));
        // The account page shows those every account gets
        press(&mut p, &[KeyCode::Up]);
        assert_eq!(on(&p), "cx");
        press(&mut p, &[KeyCode::Down, KeyCode::Down, KeyCode::Down, KeyCode::Down, KeyCode::Down]);
        assert_eq!(on(&p), "sub");
        let text = shown(&p, 110);
        shows(&text, &["模型      不指定 · high  共用", "启动参数  所有 Claude Code 账号都附带:--x"]);
        assert!(!text.iter().any(|l| l.contains("--effort")));
        // The Codex section: there wasn't one, so it's appended at the end
        press(&mut p, &[KeyCode::Down]);
        assert_eq!(on(&p), "Codex");
        assert!(!shown(&p, 110).iter().any(|l| l.contains("启动参数  ")));
        press(&mut p, &[KeyCode::Char('p')]);
        type_in(&mut p, "--search");
        press(&mut p, &[KeyCode::Enter]);
        assert_eq!(std::fs::read_to_string(&p.env.config).unwrap(), format!("{saved}\n[tools.codex]\nargs = [\"--search\"]\n"));
        press(&mut p, &[KeyCode::Down]);
        shows(&shown(&p, 110), &["启动参数  所有 Codex 账号都附带:--search"]);
        // Enter with no change: don't write, don't say; unmatched quote: say why, keep editing
        press(&mut p, &[KeyCode::Up, KeyCode::Char('p')]);
        let before = std::fs::read_to_string(&p.env.config).unwrap();
        assert!(press(&mut p, &[KeyCode::Enter]).flash.is_none() && std::fs::read_to_string(&p.env.config).unwrap() == before);
        press(&mut p, &[KeyCode::Char('p')]);
        type_in(&mut p, " 'oops");
        press(&mut p, &[KeyCode::Enter]);
        assert!(p.editing.is_some() && p.args_err == "引号不成对");
        shows(&shown(&p, 110), &["引号不成对"]);
        press(&mut p, &[KeyCode::Esc]);
        assert!(p.editing.is_none() && std::fs::read_to_string(&p.env.config).unwrap() == before);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_line_splits_like_a_shell_and_joins_back() {
        let v = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(split("  --model opus\t--effort  xhigh ").unwrap(), v(&["--model", "opus", "--effort", "xhigh"]));
        assert_eq!(split(r#"--x='a b' "c \"d\" \\" e\ f '' g"#).unwrap(), v(&["--x=a b", r#"c "d" \"#, "e f", "", "g"]));
        assert_eq!(split("").unwrap(), Vec::<String>::new());
        assert!(split("--append-system-prompt 'oops").is_err());
        assert!(split(r#"--x "oops\""#).is_err());
        for args in [v(&["--model", "opus"]), v(&["it's", "a b", "", r#"q"\"#, "--x=1"]), vec![]] {
            assert_eq!(split(&join(&args)).unwrap(), args, "{}", join(&args));
        }
        assert_eq!(
            join(&v(&["--dangerously-skip-permissions", "--append-system-prompt", "be brief"])),
            "--dangerously-skip-permissions --append-system-prompt 'be brief'"
        );
    }

    #[test]
    fn model_picker_saves_to_the_group_and_restores_the_accounts_highlight() {
        let config = CONFIG
            .replace("account = \"sub\"\n", "account = \"sub\"\nargs = [\"--strict\", \"--model\", \"opus\", \"--effort\", \"xhigh\"]\n");
        let (root, mut p) = page_with("models", &config);
        p.at(Agent::Claude, "sub");
        shows(&shown(&p, 110), &["opus · xhigh", "opus · xhigh  共用", "启动参数  所有 Claude Code 账号都附带:--strict", "m 默认模型"]);
        shows(&shown(&p, 42), &["m 默认模型"]);
        let before = std::fs::metadata(&p.env.config).unwrap().modified().unwrap();
        press(&mut p, &[KeyCode::Char('m')]);
        assert_eq!(p.item(), Some(Item::Head(Agent::Claude)));
        shows(&shown(&p, 110), &["Claude Code · 默认模型", "Esc 返回", "⏎ 保存 • ←→ 推理强度"]);
        let phone = p.lines_in(42, 18).iter().map(Line::to_string).collect::<Vec<_>>();
        shows(&phone, &["Claude Code · 默认模型", "⏎ 保存"]);
        assert!(phone.iter().any(|l| l.starts_with("┄")));
        let fx = press(&mut p, &[KeyCode::Enter]);
        assert_eq!(on(&p), "sub");
        assert_eq!(fx.flash, None);
        assert_eq!(std::fs::metadata(&p.env.config).unwrap().modified().unwrap(), before);
        press(&mut p, &[KeyCode::Char('m'), KeyCode::Down, KeyCode::Esc]);
        assert_eq!((on(&p), std::fs::read_to_string(&p.env.config).unwrap()), ("sub", config.clone()));
        let fx = press(&mut p, &[KeyCode::Char('m'), KeyCode::Down, KeyCode::Enter]);
        assert_eq!((on(&p), fx.flash.as_deref()), ("sub", Some("已保存，下次启动生效")));
        shows(&shown(&p, 110), &["sonnet · xhigh  共用"]);

        press(&mut p, &[KeyCode::Char('p')]);
        type_in(&mut p, "--effort medium");
        press(&mut p, &[KeyCode::Enter]);
        let lines = p.lines_in(110, 24);
        assert!(lines.iter().flat_map(|l| &l.spans).any(|s| s.content.contains("单独指定") && s.style.fg == theme::warn().fg));
        shows(&shown(&p, 110), &["sonnet · medium  单独指定"]);
        assert!(!shown(&p, 110).join("\n").contains("--effort"));

        p.sel = p.items().iter().position(|i| *i == Item::Head(Agent::Claude)).unwrap();
        press(&mut p, &[KeyCode::Char('p')]);
        assert_eq!(p.editing.as_deref(), Some("--strict"));
        type_in(&mut p, " --verbose --model=opus");
        press(&mut p, &[KeyCode::Enter]);
        assert_eq!(p.common(Agent::Claude), ["--strict", "--verbose"]);
        assert_eq!(p.group_model(Agent::Claude).unwrap().model, "opus");
        assert_eq!(p.group_model(Agent::Claude).unwrap().effort.as_deref(), Some("xhigh"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unset_group_uses_account_settings_and_antigravity_has_no_model_picker() {
        let cfg = format!("{CONFIG}\n[tools.agy]\nargs = [\"--example\"]\n");
        let (root, mut p) = page_with("own-model", &cfg);
        p.env.installed = |prog| matches!(prog, "claude" | "agy");
        std::fs::write(root.join(".claude-sub/settings.json"), r#"{"model":"fable","effortLevel":"max"}"#).unwrap();
        p.read();
        p.at(Agent::Claude, "sub");
        shows(&shown(&p, 110), &["fable · max", "不指定"]);
        let line = p.detail(p.cur().unwrap(), 55).into_iter().find(|l| l.to_string().contains("fable · max")).unwrap();
        assert_eq!(line.spans.last().unwrap().style, Style::new());
        p.sel = p.items().iter().position(|i| *i == Item::Head(Agent::Agy)).unwrap();
        assert!(p.keys().iter().all(|k| k.key != "m"));
        press(&mut p, &[KeyCode::Char('m')]);
        assert!(p.picker.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unset_account_model_uses_the_same_dim_style_as_the_heading() {
        let (root, mut p) = page("unset-model");
        p.at(Agent::Claude, "sub");
        let detail = p.detail(p.cur().unwrap(), 55);
        let heading = p.head(Agent::Claude, 55);
        for lines in [detail, heading] {
            let value = lines.iter().flat_map(|l| &l.spans).find(|s| s.content == t!("不指定", "unset")).unwrap();
            assert_eq!(value.style, kit::dim());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_list_is_on_the_left_and_the_highlighted_account_in_full_on_the_right() {
        let (root, mut p) = page("list");
        let text = shown(&p, 110);
        // Left: two sections, each with a header (its own line naming the tool), accounts in their own section, each showing whether
        // it's logged in
        let at = |want: &str| text.iter().position(|l| l.starts_with(want)).unwrap_or_else(|| panic!("没有「{want}」开头的行:{text:#?}"));
        assert!(at("Claude Code") < at("  sub ") && at("  gone ") < at("Codex") && at("Codex") < at("  cx "), "{text:#?}");
        // The plan (max, ChatGPT) moved to the right; the left says only whether it's logged in
        assert!(row(&text, "sub").contains("✓") && !row(&text, "sub").contains("max"), "{text:#?}");
        assert!(
            row(&text, "firm").contains("未登录")
                && !row(&text, "firm").contains('○')
                && row(&text, "cx").contains("✓")
                && !row(&text, "cx").contains("ChatGPT"),
            "{text:#?}"
        );
        // The other tool's directory, a missing directory: marked, and not asked about login (asking would write into them)
        assert!(row(&text, "codex").contains("⚠ 是 Codex 的目录") && row(&text, "gone").contains("⚠ 目录不存在"), "{text:#?}");
        assert!(!p.logins.lock().unwrap().keys().any(|k| k == "claude:codex" || k == "claude:gone"));
        // Right: the highlighted one (added wrongly) — whose directory it is and what to do; no login field
        assert_eq!(on(&p), "codex");
        shows(&text, &["⚠ 这是 Codex 的目录(其中包含 auth.json、config.toml…)", "d 删除 · + 添加为 Codex 账号", "目录      ~/.codex"]);
        assert!(!text.iter().any(|l| l.contains(" 登录    ")), "{text:#?}");
        press(&mut p, &[KeyCode::Down, KeyCode::Down]);
        shows(&shown(&p, 110), &["登录      ⚠ 目录不存在 · d 删除"]);
        // Logged in: who, default, status bar, which sessions use it; listed in the n menu, so not mentioned
        press(&mut p, &[KeyCode::Down]);
        let text = shown(&p, 110);
        shows(
            &text,
            &[
                "sub  默认",
                "目录      ~/.claude-sub",
                "登录      ✓ max · me@example.com",
                "状态栏    不接入 · 无额度信息",
                "会话      2 个 · 1 个运行中",
            ],
        );
        assert!(!text.iter().any(|l| l.contains("n 菜单") || l.contains("aca ")), "{text:#?}");
        // No sessions using it and not default: not mentioned; hidden from the n menu: one line says so
        press(&mut p, &[KeyCode::Up, KeyCode::Up]);
        let text = shown(&p, 110);
        shows(&text, &["登录      未登录 · i 登录", "n 菜单    不显示"]);
        assert!(!text.iter().any(|l| l.contains(" 会话    ") || l.contains("firm  默认")), "{text:#?}");
        // Up wraps past the section header to the last one
        press(&mut p, &[KeyCode::Up, KeyCode::Up, KeyCode::Up]);
        assert_eq!(on(&p), "cx");
        shows(&shown(&p, 110), &["cx", "登录      ✓ ChatGPT"]);
        // Codex's quota doesn't depend on the status bar: no such field
        assert!(!shown(&p, 110).iter().any(|l| l.contains(" 状态栏  ")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_sessions_using_it_are_one_line_however_many() {
        let (root, env) = home("many", "[accounts.claude]\nsub = \"~/.claude-sub\"\n");
        dir(&root, ".claude-sub", &[]);
        let uses = (1..=9).map(|i| (Agent::Claude, "sub".to_string(), format!("会话 {i}"), i <= 2)).collect();
        let text = shown(&Page::load(env, uses, false), 110);
        shows(&text, &["会话      9 个 · 2 个运行中"]);
        assert!(!text.iter().any(|l| l.contains("会话 1")), "{text:#?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn d_says_what_goes_and_only_y_removes_the_registration() {
        let (root, mut p) = page("rm");
        let before = std::fs::read_to_string(&p.env.config).unwrap();
        assert_eq!(names(&p), ["codex", "firm", "gone", "sub", "cx"]);
        press(&mut p, &[KeyCode::Char('d')]);
        shows(&shown(&p, 110), &["删除 Claude Code 账号 codex?", "仅从 aca 中移除,目录和登录信息保留。", "y 删除 • 其他键 取消"]);
        assert!(!shown(&p, 110).iter().any(|l| l.contains("config.toml")));
        // Any other key: no removal, and the key isn't passed on (j doesn't move the highlight)
        press(&mut p, &[KeyCode::Char('j')]);
        assert_eq!((on(&p), std::fs::read_to_string(&p.env.config).unwrap()), ("codex", before.clone()));
        let fx = press(&mut p, &[KeyCode::Char('d'), KeyCode::Char('y')]);
        assert_eq!(fx.flash.as_deref(), Some("已删除 Claude Code 账号 codex"));
        assert_eq!(names(&p), ["firm", "gone", "sub", "cx"]);
        // Only that line is gone; the directory and its contents remain; the pre-removal copy is kept
        assert_eq!(std::fs::read_to_string(&p.env.config).unwrap(), before.replace("codex = \"~/.codex\"\n", ""));
        assert!(root.join(".codex/auth.json").exists() && root.join(".codex/.claude.json").exists());
        assert_eq!(std::fs::read_to_string(root.join("aca/config.toml.bak-aca")).unwrap(), before);
        // In use by sessions, or the default account: spelled out before removing
        press(&mut p, &[KeyCode::Down, KeyCode::Down, KeyCode::Char('d')]);
        shows(&shown(&p, 110), &["删除 Claude Code 账号 sub?", "2 个会话正在使用它,删除后这些会话将无法重启。", "它是 claude 的默认账号"]);
        press(&mut p, &[KeyCode::Esc]);
        assert_eq!(names(&p).len(), 4);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn shift_arrows_reorder_within_a_tool_and_the_n_menu_follows() {
        let (root, mut p) = page("order");
        let shift = |p: &mut Page, k: KeyCode| {
            let mut fx = Fx::default();
            p.on_key(KeyEvent::new(k, KeyModifiers::SHIFT), &mut fx);
            fx
        };
        press(&mut p, &[KeyCode::Down, KeyCode::Down, KeyCode::Down]);
        assert_eq!(on(&p), "sub");
        // Already last for this tool: no move, nothing said
        let before = std::fs::read_to_string(&p.env.config).unwrap();
        assert!(shift(&mut p, KeyCode::Down).flash.is_none());
        assert_eq!(std::fs::read_to_string(&p.env.config).unwrap(), before);
        // Moved: the list reorders on the spot, no extra message in the bottom bar
        let fx = shift(&mut p, KeyCode::Up);
        assert!(fx.flash.is_none() && names(&p)[2] == "sub");
        // J / K don't move accounts (⇧↑ ⇧↓ do, as on the list)
        press(&mut p, &[KeyCode::Char('K')]);
        assert_eq!(names(&p)[2], "sub");
        shift(&mut p, KeyCode::Up);
        shift(&mut p, KeyCode::Up);
        // The highlight follows it; Codex's are unaffected
        assert_eq!((names(&p), on(&p)), (vec!["sub", "codex", "firm", "gone", "cx"], "sub"));
        shift(&mut p, KeyCode::Up);
        assert_eq!(names(&p)[0], "sub");
        // Kept in [ui] menu, other lines (comments, hide) untouched; the n menu reads this same order
        let text = std::fs::read_to_string(&p.env.config).unwrap();
        assert_eq!(text, before.replace("[ui]\n", "[ui]\nmenu = [\"sub\", \"codex\", \"firm\", \"gone\", \"cx\"]\n"));
        let menu = crate::tools::menu(
            &aca_core::config::parse(&text),
            &crate::tools::Layout { menu: crate::config::list_in(&text, "ui", "menu"), hide: vec![] },
        );
        assert_eq!(menu.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["shell", "sub", "codex", "firm", "gone", "cx"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn adding_picks_the_tool_first_and_refuses_the_other_tools_directory() {
        let (root, mut p) = page_with("add", &CONFIG.replace("codex = \"~/.codex\"\n", ""));
        let before = std::fs::read_to_string(&p.env.config).unwrap();
        press(&mut p, &[KeyCode::Char('+')]);
        // Step one: the two tools laid out to pick from, not typing (j / k pick); the form is in the right column, the left list
        // still there
        assert!(!p.typing());
        let text = shown(&p, 110);
        shows(&text, &["添加账号 · 选择工具", "  Claude Code  默认目录 ~/.claude-<名字>", "  Codex        默认目录 ~/.codex-<名字>"]);
        assert!(row(&text, "sub").contains("✓"), "{text:#?}");
        // The tool picked is on the selected background, with no mark before it
        let lit: Vec<String> = p
            .lines(110)
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.style.bg == Some(theme::pal().sel) && !s.content.trim().is_empty())
            .map(|s| s.content.to_string())
            .collect();
        assert!(lit.contains(&"Claude Code".to_string()) && !lit.iter().any(|s| s.contains("Codex")), "{lit:#?}");
        press(&mut p, &[KeyCode::Enter]);
        assert!(p.typing());
        shows(&shown(&p, 110), &["添加 Claude Code 账号 · 名字", "字母、数字、- 和 _"]);
        // Name: empty, malformed, or already taken for this tool is reported on the spot
        press(&mut p, &[KeyCode::Enter]);
        assert_eq!(p.form.as_ref().unwrap().hint, "账号名不能为空");
        type_in(&mut p, "a b");
        press(&mut p, &[KeyCode::Enter]);
        assert_eq!(p.form.as_ref().unwrap().hint, "账号名只能包含字母、数字、- 和 _");
        retype(&mut p, "sub");
        press(&mut p, &[KeyCode::Enter]);
        assert_eq!(p.form.as_ref().unwrap().hint, "账号已存在:sub");
        // Registering Codex's default directory as a Claude account: refused, saying whose it is
        retype(&mut p, "mine");
        press(&mut p, &[KeyCode::Enter]);
        assert_eq!(p.form.as_ref().unwrap().text, "~/.claude-mine");
        std::fs::remove_dir_all(root.join(".codex")).unwrap();
        retype(&mut p, "~/.codex");
        press(&mut p, &[KeyCode::Enter]);
        assert_eq!(p.form.as_ref().unwrap().hint, "~/.codex 是 Codex 的目录(Codex 的默认目录),不能添加为 Claude Code 账号");
        dir(&root, ".elsewhere", &["auth.json", "config.toml", "version.json"]);
        retype(&mut p, "~/.elsewhere");
        press(&mut p, &[KeyCode::Enter]);
        assert!(p.form.as_ref().unwrap().hint.starts_with("~/.elsewhere 是 Codex 的目录(其中包含 auth.json、config.toml…)"));
        assert_eq!(std::fs::read_to_string(&p.env.config).unwrap(), before);
        // Esc back step by step to step one, switch to Codex: the same directory can be added; it already exists, so no login
        press(&mut p, &[KeyCode::Esc, KeyCode::Esc, KeyCode::Down, KeyCode::Enter]);
        shows(&shown(&p, 110), &["加 Codex 账号 · 名字"]);
        press(&mut p, &[KeyCode::Enter]);
        retype(&mut p, "~/.elsewhere");
        let fx = press(&mut p, &[KeyCode::Enter]);
        assert!(p.form.is_none() && fx.term.is_none());
        assert_eq!(fx.flash.as_deref(), Some("已添加 Codex 账号 mine"));
        assert_eq!((names(&p), on(&p)), (vec!["firm", "gone", "sub", "cx", "mine"], "mine"));
        shows(&shown(&p, 110), &["目录      ~/.elsewhere", "登录      ✓ ChatGPT"]);
        // A newly created directory: once added, a terminal opens in the bottom half running the tool's own login for this account
        press(&mut p, &[KeyCode::Char('+'), KeyCode::Enter]);
        type_in(&mut p, "work");
        press(&mut p, &[KeyCode::Enter]);
        shows(&shown(&p, 110), &["加 Claude Code 账号 · work · 目录", "> ~/.claude-work", "不存在时自动创建"]);
        let fx = press(&mut p, &[KeyCode::Enter]);
        assert_eq!(fx.flash.as_deref(), Some("已添加 Claude Code 账号 work"));
        let term = fx.term.unwrap();
        assert!(
            root.join(".claude-work").is_dir() && term.run.as_deref().is_some_and(|c| c.ends_with("' run claude:work")),
            "{:?}",
            term.run
        );
        // Esc on step one: not adding, back to the page
        assert_eq!(key(&mut p, KeyCode::Char('+')).0, Flow::Stay);
        assert_eq!(key(&mut p, KeyCode::Esc).0, Flow::Stay);
        assert!(p.form.is_none());
        // a opened it: a closes it, while typing in the form it's a letter
        key(&mut p, KeyCode::Char('+'));
        assert_eq!(key(&mut p, KeyCode::Char('a')).0, Flow::Stay);
        key(&mut p, KeyCode::Esc);
        key(&mut p, KeyCode::Esc);
        assert_eq!(key(&mut p, KeyCode::Char('a')).0, Flow::Close);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn i_logs_in_with_the_tools_own_command_and_r_asks_again() {
        let (root, mut p) = page("login");
        // ⏎ does nothing here (it used to log in)
        let fx = press(&mut p, &[KeyCode::Down, KeyCode::Enter, KeyCode::Up]);
        assert!(fx.term.is_none() && fx.flash.is_none() && p.asking.is_none());
        // The other tool's directory: no login in it
        let fx = press(&mut p, &[KeyCode::Char('i')]);
        assert_eq!((fx.term.is_none(), fx.flash.as_deref()), (true, Some("是 Codex 的目录,不能在此登录")));
        let fx = press(&mut p, &[KeyCode::Down, KeyCode::Char('i')]);
        let term = fx.term.unwrap();
        assert_eq!(term.title, "登录 Claude Code · firm");
        assert!(term.run.as_deref().is_some_and(|c| c.ends_with("' run claude:firm -- auth login")));
        // Claude isn't allowed to open the browser itself: the link goes to this file and the UI pops up a choice (Codex's is read off
        // the screen)
        let file = root.join("state/login-claude-firm.url");
        assert_eq!(term.env, [("ACA_LOGIN_LINK".to_string(), file.to_string_lossy().into_owned())]);
        assert_eq!(term.link, Some(crate::term::Catch { file, screen: false }));
        // Logged in (up wraps past the section header to the last row, Codex's): i doesn't go straight to login — Codex's login
        // deletes the old one the moment it starts, so ask first
        let fx = press(&mut p, &[KeyCode::Up, KeyCode::Up, KeyCode::Up, KeyCode::Char('i')]);
        assert!(fx.term.is_none() && p.asking == Some(Asking::Relogin));
        let text = shown(&p, 110);
        shows(&text, &["重新登录 Codex 账号 cx?", "当前已登录:ChatGPT。", "Codex 开始登录时会清除当前登录", "y 重新登录 • 其他键 取消"]);
        assert!(text.last().unwrap().is_empty(), "在问的时候底下不写其他键:{text:#?}");
        // Any other key: no login, back to the page, and the key isn't passed on
        let fx = press(&mut p, &[KeyCode::Enter]);
        assert!(fx.term.is_none() && p.asking.is_none() && on(&p) == "cx");
        shows(&shown(&p, 110), &["登录      ✓ ChatGPT"]);
        assert!(shown(&p, 110).last().unwrap().starts_with("i 登录 • + 添加账号"));
        let fx = press(&mut p, &[KeyCode::Char('i'), KeyCode::Char('y')]);
        let term = fx.term.unwrap();
        assert!(term.run.as_deref().is_some_and(|c| c.ends_with("' run codex:cx -- login")));
        assert!(term.link.is_some_and(|c| c.screen && c.file.ends_with("login-codex-cx.url")));
        // A logged-in Claude account asks first too; not asked yet or can't tell is treated as logged in (not asked yet doesn't say
        // whether it's logged in now)
        let fx = press(&mut p, &[KeyCode::Up, KeyCode::Up, KeyCode::Char('i')]);
        assert!(fx.term.is_none() && on(&p) == "sub");
        shows(&shown(&p, 110), &["重新登录 Claude Code 账号 sub?", "当前已登录:max · me@example.com。", "重新登录将替换当前登录。"]);
        let fx = press(&mut p, &[KeyCode::Char('y')]);
        assert!(fx.term.unwrap().run.as_deref().is_some_and(|c| c.ends_with("' run claude:sub -- auth login")));
        p.logins.lock().unwrap().remove("claude:sub");
        assert!(press(&mut p, &[KeyCode::Char('i')]).term.is_none() && p.asking == Some(Asking::Relogin));
        let text = shown(&p, 110);
        shows(&text, &["重新登录 Claude Code 账号 sub?", "重新登录将替换当前登录。"]);
        assert!(!text.iter().any(|l| l.contains("已登录")), "{text:#?}");
        press(&mut p, &[KeyCode::Esc]);
        // The logged-out row says 「登录」 (log in); i goes straight there
        press(&mut p, &[KeyCode::Up, KeyCode::Up]);
        assert_eq!(on(&p), "firm");
        shows(&shown(&p, 110), &["登录      未登录 · i 登录"]);
        assert!(shown(&p, 110).last().unwrap().starts_with("i 登录 • + 添加账号"));
        // ^R: drop every answer and ask again (press it after coming back from logging in); a bare r does nothing
        p.logins.lock().unwrap().insert("claude:firm".into(), Login::Unknown("旧的".into()));
        press(&mut p, &[KeyCode::Char('r')]);
        assert_eq!(p.logins.lock().unwrap().get("claude:firm"), Some(&Login::Unknown("旧的".into())));
        p.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut Fx::default());
        assert_eq!(p.logins.lock().unwrap().get("claude:firm"), Some(&Login::Out));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_box_keeps_its_size_wide_and_narrow_and_says_so_when_empty() {
        let (root, mut p) = page("draw");
        assert!(p.fill());
        for w in [30, 44, 60, 80, 116] {
            for keys in [&[][..], &[KeyCode::Char('d')][..], &[KeyCode::Esc, KeyCode::Char('+')][..], &[KeyCode::Char('i')][..]] {
                press(&mut p, keys);
                for h in [14, 24, 40] {
                    let lines: Vec<String> =
                        p.lines_in(w, h).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
                    let over: Vec<&String> = lines.iter().filter(|l| l.width() > w).collect();
                    // Exactly h lines, none too wide: moving the highlight, asking whether to remove, filling the form
                    // leave the frame alone
                    assert!(lines.len() == h && over.is_empty(), "{w}x{h}:{} 行,超宽的 {over:#?}", lines.len());
                }
            }
            press(&mut p, &[KeyCode::Esc, KeyCode::Esc]);
            assert!(p.form.is_none() && p.asking.is_none());
        }
        // Frame height follows the content; moving the highlight or asking whether to remove doesn't change it
        let tall = p.fill_rows();
        let downs = [KeyCode::Down; 4];
        for keys in [&[KeyCode::Down][..], &downs[..], &[KeyCode::Char('d')][..]] {
            press(&mut p, keys);
            assert_eq!(p.fill_rows(), tall);
        }
        // i on cx (logged in): asking whether to log in again, the frame is just as tall
        press(&mut p, &[KeyCode::Esc, KeyCode::Char('i')]);
        assert_eq!((on(&p), p.asking, p.fill_rows()), ("cx", Some(Asking::Relogin), tall));
        press(&mut p, &[KeyCode::Esc, KeyCode::Down, KeyCode::Down]);
        assert_eq!((on(&p), tall), ("codex", Some(22)));
        // Wide: rule and keys at the bottom; while filling the form the keys go in the right column and the bottom line is empty
        let wide = shown(&p, 116);
        let last = &wide[wide.len() - 1];
        assert!(
            last.starts_with("i 登录 • + 添加账号 • d 删除 • ⇧↑↓ 移动 • m 默认模型 • p 启动参数 • s 状态栏 • ^R 刷新  ")
                && last.ends_with("? 快捷键"),
            "{last}"
        );
        assert!(wide[wide.len() - 2].starts_with("────"), "{wide:#?}");
        press(&mut p, &[KeyCode::Char('+')]);
        let form = shown(&p, 116);
        assert!(form.last().unwrap().is_empty() && form.iter().any(|l| l.ends_with("⏎ 下一步 • ↑↓ 切换 • Esc 返回")), "{form:#?}");
        press(&mut p, &[KeyCode::Esc]);
        // Phone width: stacked, list on top, the highlighted one's page below
        press(&mut p, &[KeyCode::Down, KeyCode::Down, KeyCode::Down]);
        let narrow = shown(&p, 42);
        let list = narrow.iter().position(|l| l.starts_with("  sub ") && l.contains('✓')).unwrap_or_else(|| panic!("{narrow:#?}"));
        let rule = narrow.iter().position(|l| l.starts_with("┄┄")).unwrap();
        let full = narrow.iter().position(|l| l.contains("登录      ✓ max · me@example.com")).unwrap_or_else(|| panic!("{narrow:#?}"));
        assert!(list < rule && rule < full, "{narrow:#?}");
        let (root2, env) = home("empty", "");
        let none = Page::load(env, vec![], false);
        let text = shown(&none, 110);
        // The installed tool (only Claude here) gets a section header, highlighted: whether the one used without an account is logged
        // in and how to log in; launch args can be edited on the header; Codex, not installed, isn't mentioned
        assert_eq!(on(&none), "Claude Code");
        assert!(text.iter().any(|l| l.starts_with("Claude Code") && l.contains("│  Claude Code")), "{text:#?}");
        shows(&text, &["  暂无账号", "默认使用 ~/.claude · + 添加账号", "登录      未登录"]);
        shows(&text, &["          登录:aca run claude -- auth login"]);
        assert!(!text.iter().any(|l| l.contains("Codex") || l.contains("aca run codex")), "{text:#?}");
        let last = text.last().unwrap();
        assert!(last.starts_with("+ 添加账号 • m 默认模型 • p 启动参数 • ^R 刷新  ") && last.ends_with("? 快捷键"), "{last}");
        // No tool installed: only adding is possible
        let (root3, mut env) = home("bare", "");
        env.installed = |_| false;
        let bare = Page::load(env, vec![], false);
        let text = shown(&bare, 110);
        shows(&text, &["暂无账号", "默认使用 ~/.claude、~/.codex"]);
        let last = text.last().unwrap();
        assert!(last.starts_with("+ 添加账号  ") && last.ends_with("? 快捷键"), "{last}");
        assert!(bare.item().is_none());
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&root2).unwrap();
        std::fs::remove_dir_all(&root3).unwrap();
    }
}
