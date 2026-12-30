//! The command line. The UI, plugins and agents themselves all go through it: everything the UI can do has a command here, and
//! `--json` is for programs to read.
//! `aca` with no arguments is the UI (aca-tui); `cost` / `limits` / `theme` / `mounts` / `remote` share code with the UI and
//! live there too.
//! How each command is written and what it does is recorded in the table in `help.rs` (`aca help`).

use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::json;

use aca_core::i18n::{self, Lang, Tr};
use aca_core::mount::{self, Catalog};
use aca_core::paths::{self, Res};
use aca_core::plugin::{self, Context};
use aca_core::runtime::{self, Token};
use aca_core::session::{self, New};
use aca_core::status::{self, Row};
use aca_core::store::{Store, Task, TaskState};
use aca_core::backend::{self, Going, Here, Target, Viewer};
use aca_core::{adopt, agent, answer, config, gateway, hook, import, inbox, t, task, tr};
use aca_records::history::{self, Card, Query, Scope};
use aca_tui::print;

use crate::help;

/// An argument was left incomplete (a positional argument missing, no value after an option): on error, append this command's
/// usage after the message
static SHORT: AtomicBool = AtomicBool::new(false);

/// The positional arguments asked for most often ("missing a session id")
const ID: Tr = Tr::new("会话 id", "a session id");
const SUB: Tr = Tr::new("子命令", "a subcommand");
const GROUP_PATH: Tr = Tr::new("分组路径", "a group path");
const PLUGIN_ID: Tr = Tr::new("插件 id", "a plugin id");
const POS: Tr = Tr::new("位置", "a position");
/// How many of the screen's last lines `aca screen` prints when `-n` isn't given
const SCREEN_LINES: usize = 40;

struct Args(Vec<String>);

mod output;

fn router_tool() -> bool {
    std::env::var("ACA_PLUGIN_ID").as_deref() == Ok("aca.router") && std::env::var("ACA_INVOKED_BY").as_deref() == Ok("agent")
}

impl Args {
    fn watch(&mut self) -> Res<Option<bool>> {
        Ok(match (self.flag("--watch"), self.flag("--no-watch")) {
            (true, true) => return Err(t!("只能选 --watch 或 --no-watch 其中一个", "choose one of --watch and --no-watch").into()),
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        })
    }

    /// Whether this switch is there (and take it out if so)
    fn flag(&mut self, name: &str) -> bool {
        match self.0.iter().position(|a| a == name) {
            Some(i) => {
                self.0.remove(i);
                true
            }
            None => false,
        }
    }

    /// An argument with a value (take out both it and its value)
    fn opt(&mut self, name: &str) -> Res<Option<String>> {
        let prefix = format!("{name}=");
        // Only --backend and the router plugin accept packed name=value arguments.
        let packed = name == "--backend" || router_tool();
        let Some(i) = self.0.iter().position(|a| a == name || packed && a.starts_with(&prefix)) else { return Ok(None) };
        if let Some(v) = self.0[i].strip_prefix(&prefix).map(String::from) {
            self.0.remove(i);
            return Ok(Some(v));
        }
        if i + 1 >= self.0.len() {
            SHORT.store(true, Ordering::Relaxed);
            return Err(tr!("{name} 后面需要一个值", "{name} needs a value after it"));
        }
        self.0.remove(i);
        Ok(Some(self.0.remove(i)))
    }

    /// The next positional argument; `what` is what to name when it's missing ("missing …")
    fn next(&mut self, what: Tr) -> Res<String> {
        if self.0.is_empty() {
            SHORT.store(true, Ordering::Relaxed);
            return Err(tr!("缺少{what}", "missing {what}"));
        }
        Ok(self.0.remove(0))
    }

    fn maybe(&mut self) -> Option<String> {
        (!self.0.is_empty()).then(|| self.0.remove(0))
    }

    /// A session id; when not given, the session you're in (see [`here`])
    fn id(&mut self) -> Res<String> {
        match self.0.is_empty().then(here).flatten() {
            Some(id) => Ok(id),
            None => self.next(ID),
        }
    }
}

/// Which session is meant when none is given: in a window you opened inside one of aca's tmux sessions, it's that session (read
/// from the `@aca_id` there).
/// Only fills in an id that wasn't given; it isn't "who am I" — that's `ACA_SESSION_ID` in the agent's own environment (what
/// parent sessions and message senders go by);
/// not filled in when an agent calls it itself (so that leaving out the id doesn't make it send to, or interrupt, itself)
fn here() -> Option<String> {
    let b = backend::get();
    if std::env::var("ACA_SESSION_ID").is_ok_and(|s| !s.is_empty()) || b.here() == Here::Outside {
        return None;
    }
    b.pane(&b.self_pane()?).ok().map(|p| p.id).filter(|s| !s.is_empty())
}

/// How the list looks when not printed to a terminal (read by scripts and agents): not a character may change, nor follow the
/// language. Terminal output is laid out by aca-tui's print
fn print_rows(rows: &[Row]) {
    i18n::with(Lang::Zh, || print_rows_zh(rows))
}

fn print_rows_zh(rows: &[Row]) {
    let now = paths::now();
    let mut group = None;
    for r in rows {
        if group != Some(&r.group) {
            println!("{}", if r.group.is_empty() { "(未分组)" } else { &r.group });
            group = Some(&r.group);
        }
        let who = if r.account.is_empty() { r.tool.clone() } else { format!("{}:{}", r.tool, agent::account_label(&r.account)) };
        let tokens: String = r.tokens.iter().map(|(k, v)| format!(" {}", runtime::mark(k, v))).collect();
        let context = r.context.map(|c| format!("  {}", c.said())).unwrap_or_default();
        println!("  {} {}  {}  {}  {}{context}{}", r.glyph(), r.id, r.title, who, print::age(now.saturating_sub(r.active)), tokens);
        if !r.ask.is_empty() {
            println!("      └ {}", r.ask);
        }
    }
}

fn context(store: &Store, key: Option<String>, source: &str) -> Res<Context> {
    // When not given, it's "the session I'm in now": called by an agent itself, or from a window you opened in its tmux session
    let key = key
        .or_else(|| store.caller_id().map(str::to_string))
        .or_else(|| store.is_owner().then(here).flatten());
    let Some(key) = key else { return Ok(Context { source: source.into(), ..Default::default() }) };
    let s = store.get(&key)?;
    let (tmux, pane) = backend::find(&s.id).map(|p| (p.sid, p.pane)).unwrap_or_default();
    Ok(Context { session: s.id, dir: s.dir, tmux, pane, parent: s.parent, source: source.into() })
}

/// `json_out`: `--json` (already taken out of the arguments before getting here)
fn plugin_cmd(store: &Store, mut a: Args, json_out: bool) -> Res<i32> {
    let plugin_changed = |plugin| {
        session::notify_mount_change(session::MountChange::PluginChanged { plugin });
        restart_hints(|_| true);
    };
    match a.next(SUB)?.as_str() {
        "link" => {
            let (m, warn) = plugin::link(&a.next(Tr::new("插件目录", "a plugin directory"))?)?;
            plugin_changed(Some(m.id.clone()));
            println!(
                "{}",
                tr!(
                    "已链接 {}({} {}):{} 个能力、{} 个事件钩子、{} 个窗格",
                    "linked {} ({} {}): actions {}, event hooks {}, panes {}",
                    m.id,
                    m.name,
                    m.version,
                    m.actions.len(),
                    m.events.len(),
                    m.panes.len()
                )
            );
            warn.iter().for_each(|w| println!("{}", tr!("  提醒:{w}", "  note: {w}")));
        }
        "install" => {
            let rev = a.opt("--ref")?;
            let what = Tr::new("来源(git 地址、owner/repo 或本地目录)", "a source (a git URL, owner/repo or a local directory)");
            let (m, warn) = plugin::install(&a.next(what)?, rev.as_deref())?;
            plugin_changed(Some(m.id.clone()));
            println!("{}", tr!("已安装 {}({} {})", "installed {} ({} {})", m.id, m.name, m.version));
            m.brings().iter().for_each(|l| println!("  {l}"));
            warn.iter().for_each(|w| println!("{}", tr!("  提醒:{w}", "  note: {w}")));
        }
        "update" => {
            let ids: Vec<String> = match a.maybe() {
                Some(id) => vec![id],
                None => plugin::registry().into_iter().filter(|e| !e.source.is_empty()).map(|e| e.id).collect(),
            };
            let mut updated = false;
            for id in ids {
                match plugin::update(&id) {
                    Ok(said) => {
                        updated = true;
                        println!("{said}");
                    }
                    Err(e) => println!("{id}:{e}"),
                }
            }
            if updated {
                plugin_changed(None);
            }
        }
        "remove" | "uninstall" => {
            let id = a.next(PLUGIN_ID)?;
            println!("{}", plugin::remove(&id)?);
            plugin_changed(Some(id));
        }
        "unlink" => {
            let id = a.next(PLUGIN_ID)?;
            plugin::unlink(&id)?;
            plugin_changed(Some(id));
        }
        "enable" => {
            let id = a.next(PLUGIN_ID)?;
            plugin::enable(&id, true)?;
            plugin_changed(Some(id));
        }
        "disable" => {
            let id = a.next(PLUGIN_ID)?;
            plugin::enable(&id, false)?;
            plugin_changed(Some(id));
        }
        "ls" => {
            let mut lacks = vec![];
            for e in plugin::registry() {
                let note = match plugin::read_manifest(std::path::Path::new(&e.path)) {
                    Ok((m, _)) => {
                        let missing = m.missing();
                        if !missing.is_empty() {
                            lacks.push(format!("{}:{}", e.id, plugin::missing_note(&missing)));
                        }
                        format!("{} {}", m.name, m.version)
                    }
                    Err(err) => tr!("清单有误:{err}", "manifest problem: {err}"),
                };
                let from = match e.source.as_str() {
                    "" => tr!("链接自 {}", "linked {}", e.path),
                    plugin::first_party::SOURCE => t!("aca 自带", "ships with aca").to_string(),
                    plugin::user::SOURCE => tr!("你自己的 {}", "your own, {}", e.path),
                    src => tr!("安装自 {}", "installed from {}", src),
                };
                let agents = e.agents.keys().map(String::as_str).collect::<Vec<_>>();
                let gives =
                    if agents.is_empty() { String::new() } else { tr!("  提供给 {}", "  brings to {}", agents.join(t!("、", ", "))) };
                println!("{} {}  {}  {from}{gives}", if e.enabled { "●" } else { "○" }, e.id, note);
            }
            for n in plugin::key_notes().into_iter().map(|(_, n)| n).chain(lacks) {
                println!("⚠ {n}");
            }
            // Hooks or timers that failed to run last time, gateway services that stopped
            if store.is_owner() {
                let now = paths::now();
                for p in aca_core::gateway::all_health_problems() {
                    println!("⚠ {}:{}(aca plugin log {})", p.plugin, p.text(now), p.plugin);
                }
            }
            let stale = aca_core::mount::stale_in(store);
            if !stale.is_empty() {
                let names: Vec<String> = stale.iter().map(|(id, t)| format!("「{t}」({})", &id[..id.len().min(8)])).collect();
                println!(
                    "{}",
                    tr!(
                        "{} 启动时加载的插件与现在不同:重启后才会生效(aca restart <id>)",
                        "{} still run with what plugins gave them at start: restart them to pick up the change (aca restart <id>)",
                        names.join(t!("、", ", "))
                    )
                );
            }
        }
        "actions" => {
            for e in plugin::registry().iter().filter(|e| e.enabled) {
                let Ok((m, _)) = plugin::read_manifest(std::path::Path::new(&e.path)) else { continue };
                if json_out {
                    m.actions.iter().for_each(|x| {
                        let line = json!({
                            "id": format!("{}.{}", m.id, x.id), "title": x.title, "contexts": x.contexts, "args": x.args, "expose": x.expose
                        });
                        println!("{line}")
                    });
                } else {
                    m.actions.iter().for_each(|x| {
                        let args: String = x.args.iter().map(|(k, t)| format!(" {k}={t}")).collect();
                        println!("{}.{}{args}  {}  [{}]", m.id, x.id, x.title, x.expose.join(" "))
                    });
                    m.panes.iter().for_each(|p| println!("{}", tr!("{} 窗格 {}  {}", "{} pane {}  {}", m.id, p.id, p.title)));
                    m.views.iter().for_each(|v| println!("{}", tr!("{}.{}  视图  {}", "{}.{}  view  {}", m.id, v.id, v.title)));
                }
            }
        }
        "new" => {
            let id = a.opt("--id")?;
            let dir = a.next(Tr::new("目录", "a directory"))?;
            let id = plugin::dev::scaffold(&dir, id.as_deref())?;
            println!(
                "{}",
                tr!(
                    "已创建 {dir}({id}):aca-plugin.toml 是清单,hello.sh 是它运行的脚本。接下来:",
                    "created {dir} ({id}): aca-plugin.toml is the manifest, hello.sh the script it runs. Next:"
                )
            );
            let next = [
                (
                    format!("aca plugin link {dir}"),
                    t!(
                        "链接(修改脚本后立即生效;修改清单后需重新 link)",
                        "link it (script changes apply at once; link again after changing the manifest)"
                    ),
                ),
                (
                    format!("aca plugin run {id}.hello"),
                    t!("运行(界面中:在会话列表按 ? 再按 h)", "run it (in the interface: ? on the session list, then h)"),
                ),
                (format!("aca plugin check {dir}"), t!("检查清单", "check the manifest")),
            ];
            let w = next.iter().map(|(c, _)| c.chars().count()).max().unwrap_or(0);
            for (c, what) in next {
                println!("  {c:<w$}  {what}");
            }
            println!(
                "{}",
                t!(
                    "文档:aca help plugin,以及 https://github.com/cheny-00/aca/blob/main/docs/plugins.zh-CN.md",
                    "How to write one: aca help plugin, and https://github.com/cheny-00/aca/blob/main/docs/plugins.md"
                )
            );
        }
        "check" => {
            let target = a.maybe().unwrap_or_else(|| ".".into());
            let r = plugin::dev::check(&target)?;
            match &r.manifest {
                Some(m) => println!("{} ({} {})  {}", m.id, m.name, m.version, r.dir.display()),
                None => println!("{}", r.dir.display()),
            }
            r.errors.iter().for_each(|e| println!("✕ {e}"));
            r.warns.iter().for_each(|w| println!("⚠ {w}"));
            if r.errors.is_empty() && r.warns.is_empty() {
                println!("{}", t!("✓ 未发现问题", "✓ no problems found"));
            }
            return Ok(i32::from(!r.errors.is_empty()));
        }
        "emit" => {
            let session = a.opt("--session")?;
            let only = a.opt("--plugin")?;
            let event = a.next(Tr::new("事件", "an event"))?;
            let mut fields = serde_json::Map::new();
            while let Some(kv) = a.maybe() {
                let (k, v) = kv.split_once('=').ok_or_else(|| tr!("字段应写为 名称=值:{kv}", "fields are NAME=VALUE: {kv}"))?;
                fields.insert(k.to_string(), plugin::dev::field_value(v));
            }
            let ran = plugin::dev::emit(&event, &context(store, session, "event")?, fields, only.as_deref())?;
            if ran.is_empty() {
                println!(
                    "{}",
                    tr!(
                        "没有已开启的插件订阅 {event},或它们的 if 条件不匹配(aca plugin ls 查看已开启的插件)",
                        "no plugin that's on subscribes to {event}, or their if doesn't match (aca plugin ls shows which are on)"
                    )
                );
                return Ok(0);
            }
            for r in &ran {
                let code = r.code.map_or_else(|| t!("被中断", "killed").to_string(), |c| c.to_string());
                println!("{}", tr!("--- {} · {} · 退出码 {code}", "--- {} · {} · exit {code}", r.plugin, r.command));
                print!("{}", r.out);
                if !r.out.is_empty() && !r.out.ends_with('\n') {
                    println!();
                }
            }
            return Ok(i32::from(ran.iter().any(|r| r.code != Some(0))));
        }
        "run" => {
            let session = a.opt("--session")?;
            let what = a.next(Tr::new("插件.能力", "PLUGIN.ACTION"))?;
            let is_peer = what == "aca.peer" || what.starts_with("aca.peer.");
            if is_peer && !store.is_owner() {
                return Err(t!("只有所有者可以调用 aca.peer", "only the owner can run aca.peer").into());
            }
            // What's left are the arguments: name=value
            let mut given = vec![];
            while let Some(kv) = a.maybe() {
                let (k, v) = kv.split_once('=').ok_or_else(|| tr!("参数应写为 名称=值:{kv}", "arguments are NAME=VALUE: {kv}"))?;
                given.push((k.to_string(), v.to_string()));
            }
            let ctx = if is_peer { Context { source: "cli".into(), ..Default::default() } } else { context(store, session, "cli")? };
            return plugin::invoke(&what, &ctx, &given);
        }
        "timer" | "timers" => {
            let what = Tr::new("插件.能力", "PLUGIN.COMMAND");
            match a.maybe().as_deref() {
                None | Some("ls") => {
                    let rows = plugin::timer::list();
                    if json_out {
                        rows.iter().for_each(|r| println!("{}", serde_json::to_string(r).unwrap_or_default()));
                        return Ok(0);
                    }
                    if rows.is_empty() {
                        println!("{}", t!("没有插件设置定时任务([[timers]])", "no plugin has timers ([[timers]])"));
                    }
                    let now = paths::now();
                    rows.iter().for_each(|r| println!("{}", r.text(now)));
                    rows.iter().filter_map(plugin::timer::Row::mismatch).for_each(|m| println!("⚠ {m}"));
                }
                Some("on") => println!("{}", plugin::timer::on(&a.next(what)?)?),
                Some("off") => println!("{}", plugin::timer::off(&a.next(what)?)?),
                Some("run") => return plugin::timer::run_now(&a.next(what)?),
                // Run by launchd when the time comes
                Some("tick") => return Ok(plugin::timer::tick(&a.next(what)?)),
                Some(other) => {
                    SHORT.store(true, Ordering::Relaxed);
                    return Err(tr!("aca plugin timer 没有子命令 {other}", "aca plugin timer has no {other}"));
                }
            }
        }
        "service" | "services" => {
            let what = Tr::new("插件.能力", "PLUGIN.COMMAND");
            match a.maybe().as_deref() {
                None | Some("ls") => {
                    let rows = plugin::service::list();
                    if json_out {
                        rows.iter().for_each(|r| println!("{}", serde_json::to_string(r).unwrap_or_default()));
                        return Ok(0);
                    }
                    if rows.is_empty() {
                        println!("{}", t!("没有插件设置常驻服务([[services]])", "no plugin has services ([[services]])"));
                    }
                    let now = paths::now();
                    rows.iter().for_each(|r| println!("{}", r.text(now)));
                    rows.iter().filter_map(plugin::service::Row::mismatch).for_each(|m| println!("⚠ {m}"));
                }
                Some("restart") => println!("{}", plugin::service::restart(&a.next(what)?)?),
                Some(other) => {
                    SHORT.store(true, Ordering::Relaxed);
                    return Err(tr!("aca plugin service 没有子命令 {other}", "aca plugin service has no {other}"));
                }
            }
        }
        sub @ ("allow" | "deny") => {
            let id = a.next(PLUGIN_ID)?;
            let reset = a.flag("--reset");
            let mut names = vec![];
            while let Some(n) = a.maybe() {
                names.push(n);
            }
            if reset {
                plugin::yours::reset_tools(&id)?;
                gateway::notify_tools_changed();
            }
            for n in &names {
                if let Err(e) = plugin::yours::allow(&id, n, sub == "allow") {
                    restart_hints(|_| true);
                    return Err(e);
                }
                gateway::notify_tools_changed();
            }
            if reset || !names.is_empty() {
                restart_hints(|_| true);
            }
            let all = plugin::yours::tool_choices(&id)?;
            if all.is_empty() {
                println!("{}", tr!("{id} 没有可提供给 agent 的能力", "{id} has nothing it can give agents"));
                return Ok(0);
            }
            for (t, on, ask) in &all {
                let note = if *ask && !on { t!("  需明确允许", "  only if you allow it") } else { "" };
                println!("{} {t}{note}", if *on { "✓" } else { "○" });
            }
            if reset || !names.is_empty() {
                println!(
                    "{}",
                    t!(
                        "运行中的会话需重启才会生效(Codex 只在启动时读取工具);gateway 开启时 Claude 会立即更新",
                        "running sessions change after a restart (Codex reads tools only at start); with the gateway on, Claude switches at once"
                    )
                );
            }
        }
        "key" | "keys" => {
            let Some(id) = a.maybe() else {
                for it in plugin::menu() {
                    let Some(k) = it.key else { continue };
                    println!("{k}  {}.{}  {}", it.plugin, it.id, it.title);
                }
                for (_, n) in plugin::key_notes() {
                    println!("⚠ {n}");
                }
                return Ok(0);
            };
            let target = a.next(Tr::new("能力 / 窗格 / 视图", "a command / pane / view"))?;
            let key = if a.flag("--reset") {
                None
            } else if a.flag("--none") {
                Some(String::new())
            } else {
                Some(
                    a.next(Tr::new("按键(--none 不设键,--reset 恢复为清单中的)", "a key (--none for no key, --reset for the manifest's)"))?,
                )
            };
            plugin::yours::set_key(&id, &target, key.as_deref())?;
            let now = plugin::menu().into_iter().find(|i| i.plugin == id && i.id == target).and_then(|i| i.key);
            match now {
                Some(k) => println!("{}", tr!("{id}.{target}:在会话列表的 ? 中按 {k}", "{id}.{target}: press {k} in the list's ?")),
                None => println!("{}", tr!("{id}.{target}:未设键(在会话列表的 ? 中选择)", "{id}.{target}: no key (pick it in the list's ?)")),
            }
            for (_, n) in plugin::key_notes().into_iter().filter(|(p, _)| *p == id) {
                println!("⚠ {n}");
            }
        }
        "hotkey" | "hotkeys" => {
            let Some(id) = a.maybe() else {
                // Along the way, bring tmux in line with what's wanted now; keys held by bindings of your own are named here
                let held = plugin::bind_hotkeys();
                let (items, notes) = plugin::hotkeys();
                for h in &items {
                    println!("{}  {}.{}  {}", h.key, h.plugin, h.pane, h.title);
                }
                for (_, n) in notes.into_iter().chain(held) {
                    println!("⚠ {n}");
                }
                return Ok(0);
            };
            let pane = a.next(Tr::new("窗格 id", "a pane id"))?;
            let key = if a.flag("--reset") {
                None
            } else if a.flag("--none") {
                Some(String::new())
            } else {
                Some(a.next(Tr::new(
                    "按键(tmux 键名:C-]、M-y;--none 不设键,--reset 恢复为清单中的)",
                    "a key (a tmux key name: C-], M-y; --none for none, --reset for the manifest's)",
                ))?)
            };
            plugin::yours::set_hotkey(&id, &pane, key.as_deref())?;
            let held = plugin::bind_hotkeys();
            let (items, notes) = plugin::hotkeys();
            match items.iter().find(|h| h.plugin == id && h.pane == pane) {
                Some(h) => println!("{}", tr!("{id}.{pane}:在会话中按 {}", "{id}.{pane}: press {} inside a session", h.key)),
                None => println!("{}", tr!("{id}.{pane}:未设热键", "{id}.{pane}: no hotkey")),
            }
            for (_, n) in notes.into_iter().chain(held).filter(|(p, _)| *p == id) {
                println!("⚠ {n}");
            }
        }
        "setting" | "settings" => {
            let id = a.next(PLUGIN_ID)?;
            // Take out --reset first: otherwise it would be taken as a value to write
            let reset = a.flag("--reset");
            match (a.maybe(), a.maybe()) {
                (None, _) => {
                    // secret ones are masked; to get the value as is, name it explicitly (for scripts)
                    for s in plugin::settings_of(&id)? {
                        let changed = if s.changed { t!("(已修改)", " (changed)") } else { "" };
                        println!("{} = {}{changed}  {}", s.name, s.shown(), s.desc);
                    }
                }
                (Some(k), None) if reset => {
                    plugin::set_setting(&id, &k, None)?;
                    plugin_changed(Some(id));
                }
                (Some(k), None) => {
                    let all = plugin::settings_of(&id)?;
                    let s = all.iter().find(|s| s.name == k).ok_or_else(|| tr!("{id} 没有设置项 {k}", "{id} has no setting {k}"))?;
                    println!("{}", plugin::plain(&s.value));
                }
                (Some(k), Some(v)) => {
                    plugin::set_setting(&id, &k, Some(&v))?;
                    plugin_changed(Some(id));
                }
            }
        }
        "view" => {
            let session = a.opt("--session")?;
            let raw = json_out;
            let what = a.next(Tr::new("插件.视图", "PLUGIN.VIEW"))?;
            let is_peer = what == "aca.peer" || what.starts_with("aca.peer.");
            if is_peer && !store.is_owner() {
                return Err(t!("只有所有者可以查看 aca.peer 视图", "only the owner can view aca.peer").into());
            }
            let ctx = if is_peer { Context { source: "cli".into(), ..Default::default() } } else { context(store, session, "cli")? };
            let (ok, out) = plugin::capture(&what, &ctx, &[])?;
            // A list view prints one row per line (for the raw JSON add --json)
            let rows = plugin::menu().into_iter().any(|i| i.qualified() == what && i.rows);
            match plugin::ViewRows::parse(&out) {
                Ok(l) if ok && rows && !raw => println!("{}", l.text()),
                _ => print!("{out}"),
            }
            return Ok(if ok { 0 } else { 1 });
        }
        "peer" => {
            if !store.is_owner() {
                return Err(t!("只有所有者可以管理对等配对", "only the owner can manage peer bindings").into());
            }
            let sub = a.maybe().unwrap_or_else(|| "list".into());
            match sub.as_str() {
                "bind" => {
                    let max_opt = a.opt("--max-rounds")?;
                    let a_key = a.next(ID)?;
                    let b_key = a.next(ID)?;
                    let reg = plugin::read_registry_ro()?;
                    let entry = reg
                        .iter()
                        .find(|e| e.id == "aca.peer" && e.enabled)
                        .ok_or_else(|| t!("aca.peer 未安装或未启用(aca plugin install aca.peer)", "aca.peer is not installed or enabled (aca plugin install aca.peer)"))?;
                    let exe_dir = paths::self_path()
                        .and_then(|p| p.parent().map(Path::to_path_buf))
                        .ok_or_else(|| t!("无法定位 aca 所在目录", "cannot locate aca executable directory"))?;
                    let peer_bin = exe_dir.join("aca-peer");
                    aca_core::peer::check_peer_bin_version(&peer_bin)?;
                    let max_rounds = match max_opt {
                        Some(raw) => raw
                            .parse::<u32>()
                            .ok()
                            .filter(|n| *n >= 1)
                            .ok_or_else(|| t!("--max-rounds 必须是正整数", "--max-rounds must be a positive integer"))?,
                        None => plugin::read_manifest(Path::new(&entry.path))
                            .ok()
                            .and_then(|(m, _)| {
                                plugin::decl::settings("aca.peer", &m)
                                    .get("max_rounds")
                                    .and_then(|v| v.as_integer())
                                    .filter(|n| *n >= 1)
                                    .map(|n| n as u32)
                            })
                            .unwrap_or(3),
                    };
                    let sa = store.get(&a_key)?;
                    let sb = store.get(&b_key)?;
                    let binding = store.bind_pair(&sa.id, &sb.id, max_rounds)?;
                    if json_out {
                        println!("{}", serde_json::to_string(&binding).unwrap_or_default());
                    } else {
                        println!(
                            "{}",
                            tr!(
                                "已绑定 {} ↔ {}(max_rounds={})",
                                "bound {} ↔ {} (max_rounds={})",
                                binding.session_a,
                                binding.session_b,
                                binding.max_rounds
                            )
                        );
                        for s in [&sa, &sb] {
                            let mounted = runtime::load_mount_record(&s.id)
                                .ok()
                                .flatten()
                                .and_then(|m| m.committed)
                                .is_some_and(|c| c.receipt.plugins.iter().any(|p| p == "aca.peer"));
                            let running = backend::find(&s.id).is_some_and(|p| !p.dead);
                            if running && !mounted {
                                println!(
                                    "{}",
                                    tr!(
                                        "提示:会话 {} 运行中但未挂载 aca.peer,请重启一次以挂载",
                                        "note: session {} is running without aca.peer mounted; restart it once to mount",
                                        s.id
                                    )
                                );
                            }
                        }
                    }
                    return Ok(0);
                }
                "reset" => {
                    let key = a.next(ID)?;
                    let sid = store.get(&key).map(|s| s.id).unwrap_or(key);
                    match store.unbind_pair(&sid)? {
                        Some(b) => {
                            aca_core::peer::reset_pair_state(&b.session_a, &b.session_b)?;
                            if json_out {
                                println!("{}", serde_json::to_string(&b).unwrap_or_default());
                            } else {
                                println!(
                                    "{}",
                                    tr!("已解除配对 {} ↔ {}", "unbound {} ↔ {}", b.session_a, b.session_b)
                                );
                            }
                        }
                        None => {
                            if json_out {
                                println!("null");
                            } else {
                                println!("{}", tr!("{sid} 当前没有配对", "{sid} has no pair binding"));
                            }
                        }
                    }
                    return Ok(0);
                }
                "list" => {
                    let rows_mode = a.flag("--rows");
                    let pairs = store.list_pairs()?;
                    if rows_mode {
                        let rows: Vec<plugin::ViewRow> = pairs
                            .iter()
                            .map(|b| {
                                let mut fields = std::collections::BTreeMap::new();
                                fields.insert("session".into(), b.session_a.clone());
                                fields.insert("other".into(), b.session_b.clone());
                                plugin::ViewRow {
                                    id: format!("{}-{}", b.session_a, b.session_b),
                                    mark: "↔".into(),
                                    tone: "ok".into(),
                                    text: format!("{} ↔ {}", b.session_a, b.session_b),
                                    right: format!("max {}", b.max_rounds),
                                    detail: vec![tr!(
                                        "配对 {} ↔ {} · 最大轮次 {}",
                                        "pair {} ↔ {} · max rounds {}",
                                        b.session_a,
                                        b.session_b,
                                        b.max_rounds
                                    )],
                                    fields,
                                }
                            })
                            .collect();
                        let view = plugin::ViewRows {
                            head: if pairs.is_empty() {
                                String::new()
                            } else {
                                tr!("{} 对绑定会话", "{} paired sessions", pairs.len())
                            },
                            warn: String::new(),
                            empty: t!("暂无配对会话(使用 aca plugin peer bind <A> <B> 绑定)", "no paired sessions (use aca plugin peer bind <A> <B>)").into(),
                            fields: std::collections::BTreeMap::new(),
                            rows,
                        };
                        println!("{}", serde_json::to_string(&view).unwrap_or_default());
                    } else if json_out {
                        println!("{}", serde_json::to_string(&pairs).unwrap_or_default());
                    } else if pairs.is_empty() {
                        println!("{}", t!("暂无配对会话", "no paired sessions"));
                    } else {
                        for b in &pairs {
                            println!("{} ↔ {}  max_rounds={}", b.session_a, b.session_b, b.max_rounds);
                        }
                    }
                    return Ok(0);
                }
                other => {
                    SHORT.store(true, Ordering::Relaxed);
                    return Err(tr!("aca plugin peer 没有子命令 {other}", "aca plugin peer has no {other}"));
                }
            }
        }
        "gateway" => match a.maybe().as_deref().unwrap_or("status") {
            "status" => {
                if !store.is_owner() {
                    return Err(t!("只有所有者可以查看 gateway 状态", "only the owner can view gateway status").into());
                }
                println!("{}", gateway::status_text());
            }
            "stop" => {
                gateway::ctl(json!({ "cmd": "stop" }))?;
                println!(
                    "{}",
                    t!(
                        "已停止 gateway(下一个 agent 连接时会重新启动)",
                        "stopped the gateway (it starts again when the next agent connects)"
                    )
                );
            }
            "restart" => {
                let name = a.maybe().unwrap_or_default();
                let r = gateway::ctl(json!({ "cmd": "restart", "server": name }))?;
                restart_hints(|_| true);
                println!(
                    "{}",
                    tr!("已重启 {} 个服务(下次需要时启动)", "restarted {} servers (they start again when needed)", r["restarted"])
                );
            }
            "log" => {
                if !store.is_owner() {
                    return Err(t!("只有所有者可以查看 gateway 日志", "only the owner can view gateway logs").into());
                }
                let name = a.next(Tr::new("服务名", "a server name"))?;
                print!("{}", std::fs::read_to_string(gateway::log_of(&name)).unwrap_or_default());
            }
            "import" => {
                let apply = a.flag("--apply");
                let mut only = vec![];
                while let Some(n) = a.maybe() {
                    only.push(n);
                }
                let found = gateway::import::scan();
                if found.is_empty() {
                    println!("{}", t!("各账号中都没有 MCP", "no MCPs in any account"));
                    return Ok(0);
                }
                for f in &found {
                    // env lists only the names, the values aren't printed (they're mostly keys)
                    let mut cmd =
                        std::iter::once(f.command.as_str()).chain(f.args.iter().take(3).map(String::as_str)).collect::<Vec<_>>().join(" ");
                    if f.args.len() > 3 {
                        cmd.push_str(" …");
                    }
                    let env = if f.env.is_empty() {
                        String::new()
                    } else {
                        format!("  env {}", f.env.keys().cloned().collect::<Vec<_>>().join(" "))
                    };
                    let note = match (&f.problem, f.known) {
                        (Some(p), _) => tr!("  ✕ {p}", "  ✕ {p}"),
                        (None, true) => t!("  ([mcps] 中已有)", "  (already in [mcps])").to_string(),
                        (None, false) => String::new(),
                    };
                    println!("{}  [{}]  {cmd}{env}{note}", f.name, f.from.join(" "));
                }
                if !apply {
                    println!(
                        "{}",
                        t!(
                            "加 --apply 导入 gateway(只写入 aca 的 config.toml 和 plugins.toml,不修改账号中的配置);后面可只写部分名称",
                            "add --apply to serve them through the gateway (writes only aca's config.toml and plugins.toml, not the accounts); you can name just some"
                        )
                    );
                    return Ok(0);
                }
                let done = gateway::import::apply(&found, &only)?;
                restart_hints(|_| true);
                println!("{}", tr!("已导入 gateway:{}", "now served through the gateway: {}", done.join(" ")));
                println!(
                    "{}",
                    t!(
                        "账号中的配置仍保留:gateway 开启时 agent 会同时看到两份。确认通过 gateway 使用正常后,可再到各账号中删除(由你决定)",
                        "the accounts still have their copies: with the gateway on, agents see both. Once it works through the gateway, remove them from the accounts (your call)"
                    )
                );
            }
            sub @ ("add" | "drop") => {
                let name = a.next(Tr::new("[mcps] 中的名称", "a name under [mcps]"))?;
                gateway::set_served(&name, sub == "add")?;
                restart_hints(|_| true);
                println!(
                    "{}",
                    if sub == "add" {
                        tr!("{name} 已通过 gateway 提供给 agent(只启动一份)", "{name} now reaches agents through the gateway (one copy)")
                    } else {
                        tr!("{name} 不再通过 gateway 提供", "{name} no longer goes through the gateway")
                    }
                );
            }
            sub @ ("off" | "on") => {
                let session = a.opt("--session")?;
                let name = a.next(Tr::new("服务", "a server"))?;
                let id = context(store, session, "cli")?.session;
                gateway::set_session_off(&id, &name, sub == "off")?;
                restart_hints(|session| session == id);
                println!(
                    "{}",
                    if sub == "off" {
                        tr!("此会话不再从 gateway 获取 {name}", "this session no longer sees {name} through the gateway")
                    } else {
                        tr!("此会话已恢复从 gateway 使用 {name}", "this session can use {name} through the gateway again")
                    }
                );
            }
            other => {
                SHORT.store(true, Ordering::Relaxed);
                return Err(tr!("aca plugin gateway 没有子命令 {other}", "aca plugin gateway has no {other}"));
            }
        },
        "sync" => {
            let said = plugin::sync()?;
            plugin_changed(None);
            if said.is_empty() {
                println!("{}", t!("与 plugins.toml 一致,无需更改", "matches plugins.toml; nothing to do"));
            }
            said.iter().for_each(|l| println!("{l}"));
        }
        "pane" => {
            let (session, placement, client) = (a.opt("--session")?, a.opt("--placement")?, a.opt("--client")?);
            // Opened by a hotkey (the command bound in tmux carries it). If the plugin has since been stopped or deleted, the key is left
            // over from before: unbind it, no error
            let hotkey = a.opt("--hotkey")?;
            let (p, pane) = (a.next(PLUGIN_ID)?, a.next(Tr::new("窗格 id", "a pane id"))?);
            if hotkey.is_some() && !plugin::hotkeys().0.iter().any(|h| h.plugin == p && h.pane == pane) {
                plugin::bind_hotkeys();
                return Ok(0);
            }
            return plugin::open_pane(&p, &pane, placement.as_deref(), client.as_deref(), &context(store, session, "cli")?);
        }
        "log" => {
            if !store.is_owner() {
                return Err(t!("只有所有者可以查看插件日志", "only the owner can view plugin logs").into());
            }
            print!("{}", std::fs::read_to_string(plugin::log_file(&a.next(PLUGIN_ID)?)).unwrap_or_default());
        }
        other => {
            SHORT.store(true, Ordering::Relaxed);
            return Err(tr!("aca plugin 没有子命令 {other}", "aca plugin has no {other}"));
        }
    }
    Ok(0)
}

fn event_visible(
    store: &Store,
    policy: &aca_core::acl::GroupPolicy,
    visible_ids: &std::collections::HashSet<String>,
    line: &str,
) -> bool {
    if store.is_owner() {
        return true;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return false };
    let actor = store.actor();
    let check_id = |id: &str| id.is_empty() || id == "you" || visible_ids.contains(id);
    if let Some(sid) = v.get("session").and_then(|x| x.as_str())
        && !sid.is_empty()
        && !visible_ids.contains(sid)
    {
        return false;
    }
    if let Some(group) = v.get("group").and_then(|x| x.as_str())
        && !group.is_empty()
        && !policy.can_see_group(actor, group)
    {
        return false;
    }
    let ev = v.get("event").and_then(|x| x.as_str()).unwrap_or("");
    if let Some(from) = v.get("from").and_then(|x| x.as_str())
        && !from.is_empty()
    {
        if ev == "session.moved" {
            if !policy.can_see_group(actor, from) {
                return false;
            }
        } else if !check_id(from) {
            return false;
        }
    }
    for key in ["parent", "fork_of", "by", "assignee", "reviewer"] {
        if let Some(id) = v.get(key).and_then(|x| x.as_str())
            && !check_id(id)
        {
            return false;
        }
    }
    if let Some(routers) = v.get("routers").and_then(|x| x.as_array())
        && routers.iter().any(|r| r.as_str().is_some_and(|id| !check_id(id)))
    {
        return false;
    }
    true
}

fn events_filter_state(store: &Store) -> Res<(aca_core::acl::GroupPolicy, std::collections::HashSet<String>)> {
    let policy = store.visibility_policy()?;
    let ids = if store.is_owner() {
        std::collections::HashSet::new()
    } else {
        store.sessions(true)?.into_iter().map(|s| s.id).collect()
    };
    Ok((policy, ids))
}

fn events(mut a: Args) -> Res<i32> {
    let mut store = Store::open_scoped()?;
    let follow = a.flag("-f");
    let n: usize = a.opt("-n")?.and_then(|n| n.parse().ok()).unwrap_or(if follow { 0 } else { 20 });
    let path = paths::events_log();
    if follow {
        return follow_events(&mut store, &path, n);
    }
    let (policy, visible_ids) = events_filter_state(&store)?;
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| event_visible(&store, &policy, &visible_ids, l)).collect();
    lines[lines.len().saturating_sub(n)..].iter().for_each(|l| println!("{l}"));
    Ok(0)
}

/// `aca events -f`: the last `n` lines, then every line appended, each once and in order, across rotations (see
/// `aca_core::event`). Which file is being read is told by its identity (device + inode), not by its size: a new file that
/// has already grown past where the old one was read to looks no smaller. The old file stays open here, so once
/// `events.jsonl` is another file, what's left of the one being read (now `events.jsonl.1`) is read to its end first,
/// then the new one from its start. Nothing more can land in the old one by then: appends and the rename take turns on
/// `events.lock`. Only whole lines are printed; one still being written waits for the next look
fn follow_events(store: &mut Store, path: &Path, n: usize) -> Res<i32> {
    use std::os::unix::fs::MetadataExt;
    let same = |a: &std::fs::Metadata, b: &std::fs::Metadata| (a.dev(), a.ino()) == (b.dev(), b.ino());
    let mut cur = std::fs::File::open(path).ok();
    let mut at = 0;
    if let Some(f) = &mut cur {
        let mut buf = vec![];
        f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        at = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        if !store.is_owner() {
            store.refresh_viewer()?;
        }
        let (policy, visible_ids) = events_filter_state(store)?;
        let text = String::from_utf8_lossy(&buf[..at]);
        let lines: Vec<&str> = text.lines().filter(|l| event_visible(store, &policy, &visible_ids, l)).collect();
        lines[lines.len().saturating_sub(n)..].iter().for_each(|l| println!("{l}"));
    }
    let mut at = at as u64;
    loop {
        if !store.is_owner() {
            store.refresh_viewer()?;
        }
        let live = std::fs::metadata(path).ok();
        let open = cur.as_ref().map(|f| f.metadata());
        match (&open, &live) {
            // Between a rename and the first append there's no live file: nothing new anywhere yet. The one open can't be
            // looked at: leave it for the next look rather than take it for another file and print it all again
            (_, None) | (Some(Err(_)), _) => {}
            (Some(Ok(o)), Some(l)) if same(o, l) => {
                // The same file, shorter: cut in place, read again from the start
                if o.len() < at {
                    at = 0;
                }
            }
            _ => {
                if let Some(old) = &mut cur
                    && !whole_lines(store, old, &mut at)?
                {
                    return Ok(0);
                }
                cur = std::fs::File::open(path).ok();
                at = 0;
            }
        }
        if let Some(f) = &mut cur
            && !whole_lines(store, f, &mut at)?
        {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Prints the whole lines of `f` from `at` on and moves `at` past them.
/// Returns `Ok(false)` when stdout is gone (whoever read it quit), or `Err` when a restricted
/// caller's live identity or visibility policy can no longer be verified.
fn whole_lines(store: &mut Store, f: &mut std::fs::File, at: &mut u64) -> Res<bool> {
    use std::io::Write;
    let mut buf = vec![];
    if f.seek(SeekFrom::Start(*at)).is_err() || f.read_to_end(&mut buf).is_err() {
        return Ok(true);
    }
    let Some(end) = buf.iter().rposition(|&b| b == b'\n') else { return Ok(true) };
    let mut out = std::io::stdout().lock();
    if store.is_owner() {
        if out.write_all(&buf[..=end]).and_then(|()| out.flush()).is_err() {
            return Ok(false);
        }
    } else {
        store.refresh_viewer()?;
        let (policy, visible_ids) = events_filter_state(store)?;
        let text = String::from_utf8_lossy(&buf[..=end]);
        for line in text.lines().filter(|l| event_visible(store, &policy, &visible_ids, l)) {
            if writeln!(out, "{line}").is_err() {
                return Ok(false);
            }
        }
        if out.flush().is_err() {
            return Ok(false);
        }
    }
    *at += end as u64 + 1;
    Ok(true)
}

/// A directory given on the command line: expand ~, resolve to a real path, and it must be an existing directory
fn real_dir(d: &str) -> Res<String> {
    let p = std::path::Path::new(&paths::expand(d)).canonicalize().map_err(|e| format!("{d}:{e}"))?;
    if !p.is_dir() {
        return Err(tr!("{} 不是目录", "{} is not a directory", p.display()));
    }
    Ok(p.to_string_lossy().into_owned())
}

// Keep the on-disk fingerprint and transcript identity out of the public result.
fn history_json(c: &Card, tasks: &[String], note: &str) -> serde_json::Value {
    json!({
        "id": c.id, "title": c.title, "group": c.group, "dir": c.dir, "branch": c.branch,
        "tool": c.tool, "account": c.account, "resumable": c.resumable,
        "active_at": c.active_at, "history_at": c.history_at, "turn_count": c.turn_count,
        "first_prompt": c.first_prompt, "last_reply": c.last_reply, "files": c.files, "tasks": tasks, "note": note,
    })
}

fn history_line(c: &Card, now: u64) -> String {
    let time = aca_core::schedule::clock(c.history_at.max(c.active_at), now);
    let group = if c.group.is_empty() { t!("未分组", "no group") } else { &c.group };
    let resume = if c.resumable { t!("可续聊", "resumable") } else { t!("不可续聊", "cannot resume") };
    let branch = if c.branch.is_empty() { String::new() } else { format!(" ({})", c.branch) };
    format!("{}  {time}  {}  {group}  {}  {}{branch}  [{resume}]", c.id, c.tool, one_line(&c.title, 60), c.dir)
}

fn history_field(field: &str) -> &str {
    match field {
        "title" => t!("标题", "title"),
        "files" => t!("文件", "files"),
        "branch" => t!("分支", "branch"),
        "dir" => t!("目录", "directory"),
        "group" => t!("分组", "group"),
        "tasks" => t!("任务", "tasks"),
        "note" => t!("便签", "note"),
        "first_prompt" => t!("首句", "first prompt"),
        "last_reply" => t!("最后回复", "last reply"),
        "transcript" => t!("对话正文", "transcript"),
        _ => field,
    }
}

fn history_query(store: &Store, cfg: &config::Config, mut a: Args, search: bool, json_out: bool) -> Res<String> {
    let (mut group, mut limit) = (None, None);
    let (mut scope, mut full) = (Scope::History, false);
    let mut brief = false;
    let mut words = vec![];
    while let Some(arg) = a.maybe() {
        match arg.as_str() {
            "-g" | "--group" if group.is_none() => {
                let name = a.next(GROUP_PATH)?;
                if name.starts_with('-') {
                    return Err(tr!("{arg} 后面需要分组名", "{arg} needs a group name"));
                }
                group = Some(name);
            }
            "-n" | "--limit" if limit.is_none() => {
                let n = a.next(Tr::new("条数", "a limit"))?;
                limit = Some(
                    n.parse::<usize>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| tr!("{arg} 要一个正整数", "{arg} needs a positive whole number"))?,
                );
            }
            "--all" if search => scope = Scope::MainAndHistory,
            "--stopped" => scope = Scope::StoppedAndHistory,
            "--full" if search => full = true,
            "--brief" if search => brief = true,
            _ if search && !arg.starts_with('-') => words.push(arg),
            _ => return Err(tr!("无法识别的参数 {arg}", "unrecognized argument {arg}")),
        }
    }
    let text = words.join(" ");
    if search && text.trim().is_empty() {
        return Err(t!("请提供搜索关键词", "provide a search keyword").into());
    }
    let notes = if !brief && store.is_owner() {
        aca_records::paths::state_file("notes")
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };
    let group = group.as_deref();
    let now = paths::now();
    let mut rows = vec![];
    let mut lines = vec![];
    if search {
        let q = Query { text: &text, scope, group, full, limit: limit.or(Some(20)) };
        for hit in history::search(store, cfg, &q, &notes)? {
            if brief {
                let c = &hit.card;
                if json_out {
                    rows.push(json!({"id": c.id, "title": c.title, "group": c.group, "tool": c.tool, "active_at": c.active_at}));
                } else {
                    lines.push(history_line(c, now));
                }
            } else if json_out {
                let mut row = history_json(&hit.card, &hit.tasks, &hit.note);
                row["score"] = json!(hit.score);
                row["matched_fields"] = json!(hit.matched_fields);
                row["snippet"] = json!(hit.snippet);
                row["full_turn"] = json!(hit.full_turn);
                rows.push(row);
            } else {
                lines.push(history_line(&hit.card, now));
                let fields = hit.matched_fields.into_iter().map(history_field).collect::<Vec<_>>().join(t!("、", ", "));
                let turn = hit.full_turn.map(|n| tr!(" · 第 {n} 轮", " · turn {n}")).unwrap_or_default();
                lines.push(tr!("  匹配 {fields}{turn}  {}", "  matched {fields}{turn}  {}", hit.snippet));
            }
        }
    } else {
        for entry in history::list(store, cfg, scope, group, limit.or(Some(30)), &notes)? {
            let c = &entry.card;
            if json_out {
                rows.push(history_json(c, &entry.tasks, &entry.note));
            } else {
                lines.push(history_line(c, now));
                let summary =
                    [&c.first_prompt, &c.last_reply].into_iter().filter(|s| !s.is_empty()).map(|s| one_line(s, 64)).collect::<Vec<_>>();
                if !summary.is_empty() {
                    lines.push(format!("  {}", summary.join(" → ")));
                }
            }
        }
    }
    Ok(if json_out { serde_json::Value::Array(rows).to_string() } else { lines.join("\n") })
}

fn history_add(store: &Store, cfg: &config::Config, key: &str) -> Res<String> {
    let session::ToHistoryOutcome::Moved { id, .. } = session::to_history(store, cfg, key, session::HistoryMode::Manual)? else {
        return Err(t!("未移入历史", "not moved to history").into());
    };
    match history::refresh_card(store, cfg, &id) {
        Ok(Some(_)) => {}
        Ok(None) => eprintln!("{}", tr!("警告 {id} 登记已变更,未建卡", "warning: registration changed, no card for {id}")),
        Err(e) => eprintln!("{}", tr!("警告 {id} 的历史卡片更新失败 {e}", "warning: couldn't refresh history card for {id}: {e}")),
    }
    Ok(tr!("{id} 已移入历史", "moved {id} to history"))
}

fn history_cmd(store: &Store, cfg: &config::Config, mut a: Args, json_out: bool) -> Res<i32> {
    let sub = if a.0.first().is_some_and(|w| !w.starts_with('-')) { a.next(SUB)? } else { "ls".into() };
    match sub.as_str() {
        "ls" | "search" => {
            let output = history_query(store, cfg, a, sub == "search", json_out)?;
            if !output.is_empty() {
                println!("{output}");
            }
            Ok(0)
        }
        "add" | "restore" => {
            if json_out || a.0.iter().any(|k| k.starts_with('-')) {
                return Err(tr!("history {sub} 只接受会话 id", "history {sub} takes only session ids"));
            }
            let first = a.next(ID)?;
            let mut code = 0;
            for key in std::iter::once(first).chain(a.0) {
                let result = if sub == "add" {
                    history_add(store, cfg, &key)
                } else {
                    session::from_history(store, &key, None).map(|()| {
                        tr!(
                            "{key} 已恢复到主列表,用 aca start {key} 继续对话",
                            "restored {key} to the main list, use aca start {key} to continue"
                        )
                    })
                };
                match result {
                    Ok(line) => println!("{line}"),
                    Err(e) => {
                        eprintln!("{key}: {e}");
                        code = 1;
                    }
                }
            }
            Ok(code)
        }
        _ => Err(tr!("没有 history 子命令 {sub}", "unknown history subcommand {sub}")),
    }
}

/// `json`: `--json` (already taken out of the arguments before getting here)
fn group_cmd(store: &Store, mut a: Args, json: bool) -> Res<i32> {
    match a.next(SUB)?.as_str() {
        // Internal output for plugins/router/router.sh.
        "ls" if a.flag("--routers") => {
            let routers = store.routers()?;
            let rows = status::peek(store)?;
            for g in store.groups()? {
                let (dir, _) = aca_core::router::defaults(&g, &rows, &aca_tui::new_group_dir());
                let router = routers.iter().find(|(name, _)| *name == g.path).map(|(_, id)| format!("  @{id}")).unwrap_or_default();
                println!("{}  {dir}{router}", g.path);
            }
        }
        // The scratch group (the one `aca msg desk` takes its router from) says so; no other group carries the field
        "ls" if json => {
            let scratch = aca_tui::scratch_group(store);
            let groups: Vec<serde_json::Value> = store
                .groups()?
                .into_iter()
                .map(|g| {
                    let mine = scratch.as_deref() == Some(g.path.as_str());
                    let mut v = serde_json::to_value(g).unwrap();
                    if mine {
                        v["scratch"] = json!(true);
                    }
                    v
                })
                .collect();
            println!("{}", serde_json::to_string(&groups).unwrap());
        }
        "ls" => {
            let groups = store.groups()?;
            if !print::groups(&groups) {
                // A group that names a router ends with it; the others read as they always did
                let router = |g: &aca_core::store::Group| if g.router.is_empty() { String::new() } else { format!("  @{}", g.router) };
                groups.iter().for_each(|g| println!("{:>3}  {}  {}{}", g.order, g.path, g.default_path, router(g)));
            }
        }
        // The session that routes the group's work: print it (nothing and exit 1 when it has none), name one of the group's own
        // sessions, or '' for nobody (as `group dir` forgets a directory)
        "router" => {
            let path = a.next(GROUP_PATH)?;
            let path = path.trim_matches('/');
            match a.maybe() {
                None if !store.groups()?.iter().any(|g| g.path == path) => return Err(tr!("没有分组 {path}", "no group {path}")),
                None => match store.routers()?.into_iter().find(|(g, _)| g == path) {
                    Some((_, id)) => println!("{id}"),
                    None => return Ok(1),
                },
                Some(id) => {
                    store.group_set_router(path, &id)?;
                    session::notify_mount_change(session::MountChange::GroupChanged { group: path.into() });
                }
            }
        }
        "create" => {
            let path = a.next(GROUP_PATH)?;
            let path = path.trim_matches('/');
            let dir = a.maybe().filter(|d| !d.is_empty()).map(|d| paths::expand(&d));
            if let Some(d) = &dir {
                store.check_dir_free(path, d)?;
            }
            store.group_create(path, "")?;
            // A directory is the default directory of only one group
            if let Some(d) = dir {
                store.group_set_dir(path, &d)?;
            }
        }
        "rm" => {
            let path = a.next(GROUP_PATH)?;
            // The scratch group stays (removing a group above it would take it along): sessions with no project go there
            if let Some(g) = aca_tui::scratch_group(store).filter(|g| aca_tui::group_within(g, path.trim_matches('/'))) {
                return Err(tr!(
                    "无法删除随手问所在的分组 {g}(config.toml 的 [scratch] dir)",
                    "the scratch group {g} can't be deleted ([scratch] dir in config.toml)"
                ));
            }
            let n = store.group_remove(&path)?;
            session::notify_mount_change(session::MountChange::GroupChanged { group: path.trim_matches('/').into() });
            let s = if n == 1 { "" } else { "s" };
            println!("{}", tr!("已删除,{n} 个会话已移到上一级", "deleted; {n} session{s} moved up a level"));
        }
        // Register a directory as a group: the name follows from the directory (see Store::dir_group); print the group name
        "add" => println!("{}", store.group_claim(&real_dir(&a.maybe().unwrap_or_else(|| ".".into()))?)?.0),
        "rename" => {
            let from = a.next(GROUP_PATH)?;
            let to = a.next(Tr::new("新分组路径", "the new group path"))?;
            let n = aca_tui::rename_group(store, &from, &to)?;
            let s = if n == 1 { "" } else { "s" };
            println!(
                "{} → {}{}",
                from.trim_matches('/'),
                to.trim_matches('/'),
                if n > 0 { tr!(",{n} 个会话一并移动", ", {n} session{s} moved along") } else { String::new() }
            );
        }
        "dir" => {
            let path = a.next(GROUP_PATH)?;
            match a.maybe() {
                None => match store.groups()?.into_iter().find(|g| g.path == path) {
                    Some(g) => println!("{}", g.default_path),
                    None => return Err(tr!("没有分组 {path}", "no group {path}")),
                },
                Some(d) if d.is_empty() => store.group_set_dir(&path, "")?,
                Some(d) => store.operator_group_dir(&path, &real_dir(&d)?)?,
            }
        }
        "order" => {
            let path = a.next(GROUP_PATH)?;
            store.group_order(&path, a.next(POS)?.parse().map_err(|_| tr!("位置应为数字", "the position must be a number"))?)?;
        }
        "visibility" => {
            let path = aca_core::acl::normalize_group(&a.next(GROUP_PATH)?);
            match a.maybe() {
                None => {
                    let vis = store.group_visibility(&path)?;
                    if json {
                        println!("{}", json!({ "path": path, "visibility": vis.as_str() }));
                    } else {
                        println!("{vis}");
                    }
                }
                Some(raw) => {
                    let vis = aca_core::acl::Visibility::parse(&raw).map_err(|_| {
                        tr!("可见性只能是 share 或 private,无法识别 {raw}", "visibility must be share or private, not {raw}")
                    })?;
                    store.group_set_visibility(&path, vis)?;
                    if json {
                        println!("{}", json!({ "path": path, "visibility": vis.as_str() }));
                    }
                }
            }
        }
        // Internal, for Rex's 「新建分组」 (new group) action: the group's Rex session, made with a shell tab in DIR (else the
        // group's default directory) when Rex doesn't have one. Prints its id
        "rex" => {
            let path = a.next(GROUP_PATH)?;
            let mut dir = a.maybe().filter(|d| !d.is_empty()).map(|d| paths::expand(&d)).unwrap_or_default();
            if dir.is_empty() {
                dir = store.groups()?.into_iter().find(|g| g.path == path.trim_matches('/')).map(|g| g.default_path).unwrap_or_default();
            }
            if dir.is_empty() {
                dir = paths::home().display().to_string();
            }
            println!("{}", session::hold_group(store, &path, &dir)?);
        }
        other => {
            SHORT.store(true, Ordering::Relaxed);
            return Err(tr!("aca group 没有子命令 {other}", "aca group has no {other}"));
        }
    }
    Ok(0)
}

/// Which group's notebook `aca note ls` / `add` mean: `-g GROUP` (`.` = the one this directory decides); not given, the group
/// of the session it's run in
fn note_group(store: &Store, a: &mut Args) -> Res<String> {
    let me = || store.caller_session().or_else(|| store.is_owner().then(here).flatten().and_then(|id| store.get(&id).ok()));
    let group = match a.opt("-g")? {
        Some(g) if g.trim_matches('/') == session::BY_DIR => {
            let dir = std::env::current_dir().map_err(|e| e.to_string())?;
            store.dir_group(&dir.to_string_lossy())?.0
        }
        Some(g) => g.trim_matches('/').to_string(),
        None => match me() {
            Some(s) if !s.group.is_empty() => s.group,
            _ => {
                SHORT.store(true, Ordering::Relaxed);
                return Err(t!("需要指定分组(-g 分组)", "needs a group (-g GROUP)").into());
            }
        },
    };
    match store.groups()?.iter().any(|g| g.path == group) {
        true => Ok(group),
        false => Err(tr!("没有分组 {group}", "no group {group}")),
    }
}

/// One note on a line of `aca note ls`: its id, ★ if pinned, its name, who wrote it, how long since it changed
fn note_line(store: &Store, n: &aca_core::store::Note, now: u64) -> String {
    let by = match n.by.as_str() {
        "" => t!("你", "you").to_string(),
        id => store.get(id).map(|s| status::title(&s, &runtime::load(&s.id))).unwrap_or_else(|_| id.to_string()),
    };
    format!("{}  {} {}  ·  {by}  {}", n.id, if n.pinned { "★" } else { " " }, n.name(), print::age(now.saturating_sub(n.updated)))
}

/// `json`: `--json` (already taken out of the arguments before getting here)
fn note_cmd(store: &Store, mut a: Args, json: bool) -> Res<i32> {
    let sub = a.next(SUB)?;
    let note_id = Tr::new("笔记 id", "a note id");
    // The one note a group used to have was kept in a file of the interface's: any still there are notes before anything is read
    if store.is_owner() {
        aca_tui::adopt_group_notes(store);
    }
    match sub.as_str() {
        "ls" => {
            let notes = store.notes_in(&note_group(store, &mut a)?)?;
            match json {
                true => println!("{}", serde_json::to_string(&notes).unwrap()),
                false => notes.iter().for_each(|n| println!("{}", note_line(store, n, paths::now()))),
            }
        }
        "add" => {
            let group = note_group(store, &mut a)?;
            let text = if a.0.is_empty() {
                let mut t = String::new();
                std::io::stdin().read_to_string(&mut t).map_err(|e| e.to_string())?;
                t
            } else {
                std::mem::take(&mut a.0).join(" ")
            };
            if text.trim().is_empty() {
                return Err(t!("没有要写的内容", "nothing to write").into());
            }
            // Written from inside a session: it's that session's
            let by = store.caller_id().unwrap_or("").to_string();
            println!("{}", store.note_add(&group, text.trim_end(), &by)?.id);
        }
        "show" => {
            let n = store.note(&a.next(note_id)?)?;
            match json {
                true => println!("{}", serde_json::to_string(&n).unwrap()),
                false => println!("{}", n.text),
            }
        }
        "rm" => {
            let n = store.note(&a.next(note_id)?)?;
            store.note_bin(&n.id)?;
            println!("{}", tr!("已删除笔记「{}」", "deleted note “{}”", n.name()));
        }
        "pin" | "unpin" => {
            let n = store.note(&a.next(note_id)?)?;
            store.note_pin(&n.id, sub == "pin")?;
        }
        other => {
            SHORT.store(true, Ordering::Relaxed);
            return Err(tr!("aca note 没有子命令 {other}", "aca note has no {other}"));
        }
    }
    Ok(0)
}

/// A session by its title, for a line about it (its id when it's no longer registered; nobody = you)
fn who_label(store: &Store, id: &str) -> String {
    match id {
        "" => t!("你", "you").to_string(),
        id => store.get(id).map(|s| status::title(&s, &runtime::load(&s.id))).unwrap_or_else(|_| id.to_string()),
    }
}

fn task_state(t: &Task) -> (&'static str, &'static str) {
    match t.state() {
        TaskState::Todo => ("·", t!("待办", "todo")),
        TaskState::Doing => ("●", t!("在做", "doing")),
        TaskState::Done => ("✓", t!("完成", "done")),
    }
}

/// One ticket on a line of `aca task ls`: its number, its state's mark, its title, its group, who has it, how long since
/// it last changed hands, was made or was done
fn task_line(store: &Store, t: &Task, now: u64) -> String {
    let with = if t.session.is_empty() { String::new() } else { format!("  ·  {}", who_label(store, &t.session)) };
    let at = [t.done, t.given, t.created].into_iter().find(|x| *x > 0).unwrap_or(0);
    format!("#{}  {} {}  {}{with}  {}{}", t.n, task_state(t).0, t.title, t.group, print::age(now.saturating_sub(at)), t.watch_label())
}

/// `aca task show`: the ticket in full, a line for each thing it has
fn task_text(store: &Store, t: &Task, now: u64) -> String {
    let mut v =
        vec![format!("#{}  {}  ·  {}{}", t.n, t.title, task_state(t).1, t.watch_label()), format!("{}  {}", t!("分组", "group"), t.group)];
    if !t.criteria.is_empty() {
        v.push(format!("{}  {}", t!("完成标准", "done when"), t.criteria));
    }
    if !t.note.is_empty() {
        v.push(t.note.clone());
    }
    v.push(format!("{}  {}  {}", t!("新建", "made by"), who_label(store, &t.by), print::age(now.saturating_sub(t.created))));
    if !t.session.is_empty() {
        let by = format!("{} → {}", who_label(store, &t.given_by), who_label(store, &t.session));
        v.push(format!("{}  {by}  {}", t!("交给", "handed"), print::age(now.saturating_sub(t.given))));
        if !t.say.is_empty() {
            v.push(format!("  {}", t.say));
        }
    }
    if t.done > 0 {
        v.push(format!("{}  {}  {}", t!("完成", "done"), t.result, print::age(now.saturating_sub(t.done))).replace("    ", "  "));
    }
    v.join("\n")
}

/// `json`: `--json` (already taken out of the arguments before getting here)
fn task_cmd(store: &Store, cfg: &config::Config, mut a: Args, json: bool, literal: Option<Vec<String>>) -> Res<i32> {
    let sub = a.next(SUB)?;
    if sub == "ref" {
        use aca_core::task::ReferenceAction as Action;
        let mut body = String::new();
        if matches!(a.0.first().map(String::as_str), Some("publish" | "submit")) {
            std::io::stdin().read_to_string(&mut body).map_err(|e| e.to_string())?;
        }
        let args: Vec<_> = a.0.iter().map(String::as_str).collect();
        let action = match args.as_slice() {
            ["mine"] => Action::Mine,
            ["publish", _, _, worker, reviewer] => Action::Publish { worker, reviewer, content: &body },
            ["get", _, _] => Action::Get,
            ["accept", _, _, sha] => Action::Accept(sha),
            ["revoke", _, _, sha] => Action::Revoke(sha),
            ["submit", _, _, sha] => Action::Submit(sha, &body),
            ["review", _, _, sha, result, verdict] => Action::Review(sha, result, verdict),
            _ => return Err("aca task ref publish|get|mine|accept|submit|review|revoke (aca help task)".into()),
        };
        let (n, rev) = if args.len() == 1 { (0, 0) } else { (task::number(args[1])?, task::number(args[2])?) };
        println!("{}", task::reference(store, cfg, n, rev, action)?);
        return Ok(0);
    }
    let num = Tr::new("任务单号", "a task number");
    // Whose command this is: the session it runs in; outside any, yours
    let me = task::me(store);
    let me = me.as_ref();
    let show = |t: &Task| match json {
        true => println!("{}", task::json(t)),
        false => println!("{}", task_line(store, t, paths::now())),
    };
    match sub.as_str() {
        "add" => {
            let n = task::New {
                group: note_group(store, &mut a)?,
                title: a.opt("-t")?.unwrap_or_default(),
                criteria: a.opt("--criteria")?.unwrap_or_default(),
                note: a.opt("--note")?.unwrap_or_default(),
                to: a.opt("--to")?.unwrap_or_default(),
                watch: a.watch()?.unwrap_or(false),
                say: literal.unwrap_or(a.0).join(" "),
            };
            // Its number is the only line on stdout (scripts read it)
            let t = task::add(store, cfg, me, n)?;
            match json {
                true => println!("{}", task::json(&t)),
                false => println!("#{}", t.n),
            }
        }
        "ls" => {
            let all = a.flag("--all");
            // Internal output for plugins/router/router.sh.
            let recent = a.flag("--recent");
            let cutoff = paths::now().saturating_sub(86400);
            // One group's, or every group's
            let group = match a.0.iter().any(|x| x == "-g" || router_tool() && x.starts_with("-g=")) {
                true => Some(note_group(store, &mut a)?),
                false => None,
            };
            let tasks: Vec<Task> = store
                .tasks()?
                .into_iter()
                .filter(|t| group.as_ref().is_none_or(|g| *g == t.group) && (all || t.done == 0 || recent && t.done >= cutoff))
                .collect();
            match json {
                true => println!("{}", serde_json::Value::Array(tasks.iter().map(task::json).collect())),
                false => tasks.iter().for_each(|t| {
                    let result = if recent && t.done > 0 { format!("  {}", t.result) } else { String::new() };
                    println!("{}{result}", task_line(store, t, paths::now()));
                }),
            }
        }
        "show" => {
            let t = store.task(task::number(&a.next(num)?)?)?;
            match json {
                true => println!("{}", task::json(&t)),
                false => println!("{}", task_text(store, &t, paths::now())),
            }
        }
        "give" => {
            let watch = a.watch()?;
            let n = task::number(&a.next(num)?)?;
            let to = a.next(Tr::new("会话 id(- = 取回)", "a session id (- takes it back)"))?;
            show(&task::give(store, cfg, me, n, &to, &literal.unwrap_or(a.0).join(" "), watch)?);
        }
        "done" => {
            // A number first, if that's what the first word is; a session doing just one may leave it out
            let n = a.0.first().and_then(|x| task::number(x).ok());
            if n.is_some() {
                a.0.remove(0);
            }
            show(&task::done(store, cfg, me, n, &std::mem::take(&mut a.0).join(" "))?);
        }
        "set" => {
            let (title, criteria, note) = (a.opt("-t")?, a.opt("--criteria")?, a.opt("--note")?);
            let watch = a.watch()?;
            let n = task::number(&a.next(num)?)?;
            if title.is_none() && criteria.is_none() && note.is_none() && watch.is_none() {
                SHORT.store(true, Ordering::Relaxed);
                return Err(t!(
                    "需要 -t、--criteria、--note、--watch 或 --no-watch",
                    "needs -t, --criteria, --note, --watch or --no-watch"
                )
                .into());
            }
            show(&task::set(
                store,
                cfg,
                me,
                n,
                task::Changes { title: title.as_deref(), criteria: criteria.as_deref(), note: note.as_deref(), watch },
            )?);
        }
        "rm" => {
            let t = task::remove(store, cfg, me, task::number(&a.next(num)?)?)?;
            println!("{}", tr!("已删除任务 #{}「{}」", "deleted task #{} “{}”", t.n, t.title));
        }
        other => {
            SHORT.store(true, Ordering::Relaxed);
            return Err(tr!("aca task 没有子命令 {other}", "aca task has no {other}"));
        }
    }
    Ok(0)
}

fn meta_cmd(store: &Store, mut a: Args) -> Res<i32> {
    let sub = a.next(SUB)?;
    let ttl: u64 = a.opt("--ttl")?.map(|t| t.parse().map_err(|_| tr!("--ttl 应为秒数", "--ttl takes seconds"))).transpose()?.unwrap_or(0);
    let s = store.get(&a.next(ID)?)?;
    let name = a.next(Tr::new("名称", "a name"))?;
    if name.is_empty() || name.len() > 32 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(tr!("名称只能由 1–32 个字母、数字、_ - 组成", "a name is 1–32 letters, digits, _ -"));
    }
    match sub.as_str() {
        "set" => {
            // A short piece that fits on one line: strip control characters, cut to 80 characters
            let value: String = a.next(Tr::new("值", "a value"))?.chars().filter(|c| !c.is_control()).take(80).collect();
            runtime::update(&s.id, |r| {
                r.tokens.insert(name, Token { value, until: if ttl == 0 { 0 } else { paths::now() + ttl } });
            });
        }
        "rm" => {
            runtime::update(&s.id, |r| {
                r.tokens.remove(&name);
            });
        }
        other => {
            SHORT.store(true, Ordering::Relaxed);
            return Err(tr!("aca meta 没有子命令 {other}", "aca meta has no {other}"));
        }
    }
    Ok(0)
}

/// "conv 3f2a9c1e": print only the start of the id, enough to recognize it
fn short_conv(conv: &str) -> String {
    if conv.is_empty() {
        tr!("未识别对话", "conversation not recognized")
    } else {
        tr!("对话 {}", "conv {}", conv.chars().take(8).collect::<String>())
    }
}

/// What an adoptable session was recognized as, in one line
fn adopt_line(store: &Store, p: &adopt::Plan) -> String {
    let group = match p.s.group.as_str() {
        "" => String::new(),
        // -g .: decided only on the real adopt; this shows what it would be decided as now
        session::BY_DIR => {
            tr!("  分组 {}(按目录)", "  group {} (by directory)", store.dir_group(&p.s.dir).map(|g| g.0).unwrap_or_else(|e| e))
        }
        g => tr!("  分组 {g}", "  group {g}"),
    };
    let args = if p.s.args.is_empty() { String::new() } else { tr!("  参数 {}", "  with {}", p.s.args.join(" ")) };
    // A Tern tab nobody named goes by its block
    let was = if p.tmux.is_empty() { &p.pane } else { &p.tmux };
    tr!("{}  →  「{}」 {}{group}  {}{args}", "{}  →  “{}” {}{group}  {}{args}", was, p.title(), p.who(), short_conv(&p.s.conv))
}

fn adopt_json(p: &adopt::Plan, tmux: &str) -> serde_json::Value {
    json!({
        "id": p.s.id, "title": p.title(), "tool": p.s.tool, "account": p.s.account, "group": p.s.group, "dir": p.s.dir,
        "conv": p.s.conv, "args": p.s.args, "tmux": tmux, "was": p.tmux, "pane": p.pane, "notes": p.notes,
    })
}

/// `aca adopt`: with no arguments, list what can be adopted; given sessions, adopt them (`-n` only looks)
fn adopt_cmd(store: &Store, cfg: &config::Config, mut a: Args, args: Option<Vec<String>>, json_out: bool) -> Res<i32> {
    let (all, dry) = (a.flag("--all"), a.flag("-n"));
    let opts = adopt::Opts {
        title: a.opt("-t")?.unwrap_or_default(),
        group: a.opt("-g")?,
        spec: a.opt("--as")?.unwrap_or_default(),
        conv: a.opt("--conv")?.unwrap_or_default(),
        args,
    };
    let targets = std::mem::take(&mut a.0);
    if let Some(odd) = targets.iter().find(|t| t.starts_with('-')) {
        SHORT.store(true, Ordering::Relaxed);
        return Err(tr!("aca adopt 无法识别 {odd}", "aca adopt doesn't take {odd}"));
    }
    let (what, part) = adopt::host();
    let one_only = !opts.title.is_empty() || !opts.conv.is_empty() || !opts.spec.is_empty() || opts.args.is_some();
    if one_only && (all || targets.len() != 1) {
        return Err(tr!(
            "-t / --as / --conv / -- 参数 只针对单个会话:仅在一次接管一个会话时可用",
            "-t / --as / --conv / -- ARGS are for one session: only when adopting exactly one"
        ));
    }
    let plans: Vec<adopt::Plan> = if !targets.is_empty() {
        targets.iter().map(|t| adopt::plan(store, cfg, t, &opts)).collect::<Res<_>>()?
    } else {
        let (mut plans, others) = adopt::candidates(store, cfg)?;
        if let Some(g) = &opts.group {
            plans.iter_mut().for_each(|p| p.s.group = g.trim_matches('/').to_string());
        }
        if !all {
            // Only list them, to look at
            if json_out {
                println!("{}", serde_json::Value::Array(plans.iter().map(|p| adopt_json(p, &p.tmux)).collect()));
                return Ok(0);
            }
            if plans.is_empty() {
                println!(
                    "{}",
                    tr!(
                        "没有可直接接管的 {what}(需未登记过,且第一个{part}中运行着可识别的 claude / codex / pi / omp / opencode / agy)",
                        "no {what} to adopt as is (it must be unregistered, a recognizable claude / codex / pi / omp / opencode / agy in the first {part})"
                    )
                );
            } else {
                println!(
                    "{}",
                    tr!(
                        "可接管的(接管一个:aca adopt <{what}名或其中一段 | {part}>;全部接管:aca adopt --all):",
                        "can be adopted (one: aca adopt <{what} name or part of it | {part}>; all: aca adopt --all):"
                    )
                );
                plans.iter().for_each(|p| println!("  {}", adopt_line(store, p)));
            }
            if !others.is_empty() {
                let (n, list) = (others.len(), others.join(&tr!("、", ", ")));
                println!(
                    "{}",
                    tr!(
                        "另有 {n} 个 {what}未识别到 agent,或 agent 不在第一个{part}:{list}",
                        "{n} more {what}(s) with no recognized agent, or the agent not in the first {part}: {list}"
                    )
                );
                println!(
                    "{}",
                    tr!(
                        "  需指定后接管:aca adopt <{what} | {part}> [--as 工具[:账号]]",
                        "  name it to adopt it: aca adopt <{what} | {part}> [--as TOOL[:ACCOUNT]]"
                    )
                );
            }
            return Ok(0);
        }
        plans
    };
    let mut out = vec![];
    for p in &plans {
        if dry && json_out {
            out.push(adopt_json(p, &p.tmux));
            continue;
        }
        if dry {
            println!("{}", tr!("将接管  {}", "would adopt  {}", adopt_line(store, p)));
            p.notes.iter().for_each(|n| println!("  · {n}"));
            continue;
        }
        let (s, name) = adopt::apply(store, p)?;
        if json_out {
            // The group is decided only at registration (-g .): write it as registered
            out.push(adopt_json(&adopt::Plan { s: s.clone(), ..p.clone() }, &name));
            continue;
        }
        println!("{}", tr!("已接管「{}」 {}  {}", "adopted “{}” {}  {}", p.title(), s.id, p.who()));
        if name != p.tmux {
            println!("{}", tr!("  {what}名:{} → {name}", "  {what} name: {} → {name}", p.tmux));
        }
        let group = if s.group.is_empty() { tr!("未分组", "no group") } else { tr!("分组 {}", "group {}", s.group) };
        let args =
            if s.args.is_empty() { String::new() } else { tr!(" · 每次启动附带 {}", " · every start adds {}", s.args.join(" ")) };
        println!("  {group} · {}{args}", short_conv(&s.conv));
        p.notes.iter().for_each(|n| println!("  · {n}"));
    }
    if json_out {
        println!("{}", serde_json::Value::Array(out));
    }
    if all && plans.is_empty() {
        println!("{}", tr!("没有可直接接管的 {what}", "no {what} to adopt as is"));
    }
    Ok(0)
}

/// A piece that fits on one line: newlines and runs of whitespace become one space, cut to n characters
fn one_line(s: &str, n: usize) -> String {
    runtime::clip(&s.split_whitespace().collect::<Vec<_>>().join(" "), n)
}

/// `aca wait` got one: print a line
fn wait_line(s: &aca_core::store::Session, o: inbox::Outcome) -> String {
    let r = runtime::load(&s.id);
    match o {
        inbox::Outcome::Done if !r.last.trim().is_empty() => tr!("{} 完成一轮:「{}」", "{} finished a turn: “{}”", s.id, one_line(&r.last, 120)),
        inbox::Outcome::Done if r.status == "done" => tr!("{} 完成一轮", "{} finished a turn", s.id),
        inbox::Outcome::Done => tr!("{} 已空闲", "{} is idle", s.id),
        inbox::Outcome::Asking => tr!(
            "{} 正在等待确认:「{}」  查看选项:aca answer {}",
            "{} is waiting for a confirmation: “{}”  options: aca answer {}",
            s.id,
            one_line(&r.ask, 120),
            s.id
        ),
        inbox::Outcome::Failed if r.error_kind.is_empty() => tr!("{} 出错:{}", "{} failed: {}", s.id, one_line(&r.error, 200)),
        inbox::Outcome::Failed => tr!("{} 出错({}):{}", "{} failed ({}): {}", s.id, r.error_kind_said(), one_line(&r.error, 200)),
        inbox::Outcome::Exited => tr!("{} 已退出", "{} exited", s.id),
        inbox::Outcome::Timeout => tr!("{} 尚未完成(已超时)", "{} not finished yet (timed out)", s.id),
    }
}

/// `aca msg desk`: the id of the desk — the router of the group sessions that belong to no project start in
fn desk(store: &Store) -> Option<String> {
    let scratch = aca_tui::scratch_group(store)?;
    store.routers().ok()?.into_iter().find(|(group, _)| *group == scratch).map(|(_, id)| id)
}

/// What `aca msg desk` exits with when there is no desk yet
const NO_DESK: i32 = 3;

/// What `aca compact` exits with when it's running a turn or waiting for an answer, and nothing said to wait
const BUSY: i32 = 2;

/// `aca compact <id | desk> [TEXT…] [--wait SECS] [--after-turn] [--start] [--done] [--json]` (see help.rs)
/// `aca restore`: bring back what was running before the last restart (see `aca_core::boot`). Bare: start the ones that
/// have to carry on unattended and list the rest; `--all` starts every one, ids start just those; `ls` only lists
fn restore(store: &Store, cfg: &config::Config, mut a: Args, json: bool) -> Res<()> {
    use aca_core::boot;
    let list = a.0.first().is_some_and(|w| w == "ls");
    if list {
        a.0.remove(0);
    }
    let all = a.flag("--all");
    let ids = std::mem::take(&mut a.0);
    if list && (all || !ids.is_empty()) || all && !ids.is_empty() {
        SHORT.store(true, Ordering::Relaxed);
        return Err(t!("restore ls、--all、<id> 只能用其中一个", "use one of restore ls, --all and <id>").into());
    }
    if json && !list {
        SHORT.store(true, Ordering::Relaxed);
        return Err(t!("--json 只用于 restore ls", "--json is for restore ls only").into());
    }
    let line = |e: &boot::Entry| {
        if e.busy.is_empty() { format!("{}  {}", e.id, e.title) } else { format!("{}  {}  ({})", e.id, e.title, e.busy) }
    };
    let go = |entries: &[boot::Entry]| {
        let ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
        boot::start(store, cfg, &ids, &mut |id, r| {
            let what = entries.iter().find(|e| e.id == id).map_or_else(|| id.to_string(), line);
            match r {
                Ok(said) => println!("  ▶ {what}  {said}"),
                Err(e) => println!("  ✕ {what}  {e}"),
            }
        });
    };
    if !ids.is_empty() {
        let entries: Vec<boot::Entry> = ids.into_iter().map(|id| boot::Entry { id, ..Default::default() }).collect();
        go(&entries);
        return Ok(());
    }
    let rows = status::collect(store, cfg, false)?;
    let p = if store.is_owner() { boot::plan(&rows) } else { boot::plan_readonly(&rows) };
    if json {
        println!("{}", serde_json::to_string_pretty(&p).map_err(|e| e.to_string())?);
        return Ok(());
    }
    if p.start.is_empty() && p.later.is_empty() {
        println!(
            "{}",
            t!(
                "没有要恢复的:重启前开着的会话都已在运行或被停掉了(只记得 aca 界面或 aca ls 看到过的)",
                "nothing to bring back: what was running before the restart is running again or was stopped (aca only knows what its interface or aca ls saw)"
            )
        );
        return Ok(());
    }
    let ago = print::age(paths::now().saturating_sub(p.at));
    println!(
        "{}",
        tr!(
            "重启前开着、现在没在运行的 {} 个会话({ago}前记下的):",
            "{} sessions were running before the restart and aren't now (noted {ago} ago):",
            p.start.len() + p.later.len()
        )
    );
    let (now, wait): (Vec<boot::Entry>, Vec<boot::Entry>) =
        if all { (p.start.into_iter().chain(p.later).collect(), vec![]) } else { (p.start, p.later) };
    if !now.is_empty() {
        if list {
            println!(
                "{}",
                tr!(
                    "aca restore 会启动这 {} 个,它们要自己接着跑:",
                    "aca restore starts these {}, they have to carry on by themselves:",
                    now.len()
                )
            );
            now.iter().for_each(|e| println!("  {}", line(e)));
        } else if all {
            println!("{}", tr!("全部启动:", "starting them all:"));
            go(&now);
        } else {
            println!("{}", tr!("启动这 {} 个,它们要自己接着跑:", "starting these {}, they have to carry on by themselves:", now.len()));
            go(&now);
        }
    }
    if !wait.is_empty() {
        println!(
            "{}",
            tr!(
                "这 {} 个在等你,用到时 aca restore <id>…,或 aca restore --all 全部启动:",
                "these {} were waiting for you: aca restore <id>… when needed, or aca restore --all for all of them:",
                wait.len()
            )
        );
        wait.iter().for_each(|e| println!("  {}", line(e)));
    }
    Ok(())
}

fn compact_cmd(store: &Store, cfg: &config::Config, mut a: Args, json_out: bool) -> Res<i32> {
    use std::io::Write;
    let wait = a
        .opt("--wait")?
        .map(|w| w.parse::<u64>().map(Duration::from_secs).map_err(|_| tr!("--wait 应为秒数", "--wait takes seconds")))
        .transpose()?;
    let after_turn = a.flag("--after-turn");
    let start = a.flag("--start");
    let done = a.flag("--done");
    if wait.is_some() && after_turn {
        return Err(t!("--wait 和 --after-turn 只能选一个", "choose one of --wait and --after-turn").into());
    }
    let key = match a.id()?.as_str() {
        "desk" => match desk(store) {
            Some(id) => id,
            None => {
                eprintln!("{}", t!("还没有总台", "there is no desk yet"));
                return Ok(NO_DESK);
            }
        },
        key => key.to_string(),
    };
    let mut hint = std::mem::take(&mut a.0).join(" ");
    // A router writes the hint whichever tool the session is (its rules ask for one): to one whose command takes none
    // (Codex's /compact) the command goes bare instead of being refused
    if router_tool()
        && let Some(how) = store.get(&key).ok().and_then(|s| agent::of(cfg, &s).ok()).and_then(|(a, _)| a.compact())
        && !how.hint
    {
        hint.clear();
    }
    let say = |step: &str, words: &str| {
        match json_out {
            true => println!("{}", json!({ "compact": step })),
            false => println!("{words}"),
        }
        // Whoever reads it (Discord's bot) sees the start before the wait for the finish
        let _ = std::io::stdout().flush();
    };
    match session::compact(store, cfg, &key, &hint, wait, after_turn, start)? {
        session::Compaction::Busy(why) => {
            eprintln!("{why}");
            return Ok(BUSY);
        }
        session::Compaction::AfterTurn => say("after_turn", t!("这一轮结束后压缩", "compacting once this turn ends")),
        session::Compaction::Started(started) => {
            say("started", t!("已开始压缩", "started compacting"));
            if done {
                session::compact_done(store, cfg, &key, started)?;
                say("done", t!("已压缩", "compacted"));
            }
        }
    }
    Ok(0)
}

/// How long until a scheduled message is delivered (`aca msg --in`): `90s`, `10m`, `1h30m`, 7 days at most
fn in_secs(v: &str) -> Res<u64> {
    config::span(v).filter(|n| (1..=7 * 86400).contains(n)).ok_or_else(|| {
        tr!(
            "--in 应写为 90s、10m、1h30m 这样的时长(最长 7 天),无法识别 \"{v}\"",
            "write --in like 90s, 10m or 1h30m (7 days at most), not \"{v}\""
        )
    })
}

fn format_inbox_summary_row(id: &str, title: &str, waiting: usize, ttl_expired: bool) -> String {
    let base = tr!("{}  {}  {waiting} 条未送达", "{}  {}  {waiting} not delivered", id, title);
    if ttl_expired {
        format!("{base}{}", t!("  [保底重试曾逾30m停止]", "  [fallback retry expired after 30m]"))
    } else {
        base
    }
}

/// `aca inbox [SESSION]`: what a session has received (the last few, with whether each was delivered); with no session given
/// and not inside one: which sessions have undelivered messages
fn inbox_cmd(store: &Store, mut a: Args, json_out: bool) -> Res<i32> {
    let diag = a.flag("--diag");
    let msg_id = a.opt("--id")?;
    let n_opt = a.opt("-n")?.map(|n| n.parse::<usize>().map_err(|_| t!("-n 应为条数", "-n takes a count"))).transpose()?;
    let n: usize = n_opt.unwrap_or(20);
    let key = a.maybe().or_else(|| store.caller_id().map(str::to_string)).or_else(|| store.is_owner().then(here).flatten());
    let Some(key) = key else {
        if diag || msg_id.is_some() {
            SHORT.store(true, Ordering::Relaxed);
            return Err(tr!("缺少{ID}", "missing {ID}"));
        }
        let mut any = false;
        for s in store.sessions(false)? {
            let items = inbox::list_for(store, &s)?;
            let waiting = items.iter().filter(|(_, st)| matches!(st, inbox::Stage::Pending | inbox::Stage::Unconfirmed)).count();
            if waiting > 0 {
                any = true;
                let ttl_expired = inbox::retry_ttl_expired_warning(store, &s, &items).is_some();
                println!("{}", format_inbox_summary_row(&s.id, &status::title(&s, &runtime::load(&s.id)), waiting, ttl_expired));
            }
        }
        if !any {
            println!("{}", t!("没有未送达的消息", "no undelivered messages"));
        }
        return Ok(0);
    };
    let s = store.get(&key)?;
    if diag {
        let all_diag = inbox::diagnostics_for(store, &s, msg_id.as_deref())?;
        let rows = if msg_id.is_some() { &all_diag[..] } else { &all_diag[all_diag.len().saturating_sub(n)..] };
        if json_out {
            println!("{}", serde_json::to_string(rows).unwrap());
            return Ok(0);
        }
        if rows.is_empty() {
            println!("{}", tr!("{} 没有匹配的投递诊断记录", "no matching delivery diagnostics for {}", s.id));
            return Ok(0);
        }
        for row in rows {
            match &row.latest {
                Some(ev) => {
                    let mode = ev.mode.as_deref().map(|m| format!(" mode={m}")).unwrap_or_default();
                    let err = ev.error_class.as_deref().map(|c| format!(" err={c}")).unwrap_or_default();
                    let rc = ev.exit_code.map(|c| format!(" rc={c}")).unwrap_or_default();
                    let count = tr!("({} 条事件)", "({} events)", row.events.len());
                    println!(
                        "{}  [{}]  {} {}/{}/{} {count}{mode}{err}{rc}",
                        row.message_id,
                        row.stage,
                        ev.channel,
                        ev.phase,
                        ev.outcome,
                        ev.effect,
                    );
                }
                None => println!("{}  [{}]  {}", row.message_id, row.stage, t!("(尚无投递记录)", "(no attempts)")),
            }
        }
        return Ok(0);
    }
    let all = inbox::list_for(store, &s)?;
    let ttl_warn = if json_out {
        None
    } else if let Some(want) = &msg_id {
        let scoped: Vec<_> = all.iter().filter(|(m, _)| m.id == *want).cloned().collect();
        inbox::retry_ttl_expired_warning(store, &s, &scoped)
    } else {
        inbox::retry_ttl_expired_warning(store, &s, &all)
    };
    let filtered: Vec<_> = match &msg_id {
        Some(want) => all.into_iter().filter(|(m, _)| m.id == *want).collect(),
        None => {
            let start = all.len().saturating_sub(n);
            all.into_iter().skip(start).collect()
        }
    };
    let tail = &filtered[..];
    if json_out {
        let latest = inbox::latest_diag_map(&s.id);
        let rows: Vec<serde_json::Value> = tail
            .iter()
            .map(|(m, st)| {
                let mut v = serde_json::to_value(m).unwrap();
                v["stage"] = json!(st);
                if let Some(ev) = latest.get(&m.id) {
                    v["last_attempt"] = serde_json::to_value(ev).unwrap();
                }
                v
            })
            .collect();
        println!("{}", serde_json::Value::Array(rows));
        return Ok(0);
    }
    if tail.is_empty() {
        println!("{}", tr!("{} 的收件箱为空", "{}'s inbox is empty", s.id));
    }
    let now = paths::now();
    for (m, st) in tail {
        let who = if m.from == "you" { t!("你", "you").to_string() } else { m.who.clone() };
        let what = match (m.kind.as_str(), m.via.as_str()) {
            ("notice", _) => m.what.clone(),
            (_, "claude") => t!("说(SendMessage)", "said (SendMessage)").into(),
            // Yours, relayed from a channel outside aca
            (_, via) if !via.is_empty() => tr!("说({via})", "said ({via})"),
            _ => t!("说", "said").into(),
        };
        let ago = print::age(now.saturating_sub(m.ts));
        let st = match st {
            inbox::Stage::Scheduled => format!("{} {}", st.said(), aca_core::schedule::clock(m.at, now)),
            _ => st.said().to_string(),
        };
        println!(
            "{}",
            tr!("[{}] {}  {}前  {who} · {what}:{}", "[{}] {}  {} ago  {who} · {what}: {}", st, m.id, ago, one_line(&m.text, 120))
        );
    }
    if let Some(warn) = ttl_warn {
        println!("{warn}");
    }
    Ok(0)
}

/// Only publish selection metadata. Commands, environments and plugin settings can contain credentials.
fn mount_list(store: &Store, skill: bool, group: Option<String>, json_out: bool) -> Res<i32> {
    let catalog = Catalog::load()?;
    let mut groups = vec![];
    for g in store.groups()? {
        let bindings = store.group_mounts(&g.path)?;
        groups.push((g.path, if skill { bindings.skills } else { bindings.mcps }));
    }
    if let Some(g) = &group
        && !groups.iter().any(|(path, _)| path == g)
    {
        return Err(tr!("没有分组 {g}", "no group {g}"));
    }
    let mut users = vec![];
    let mut add = |name: &str, global: bool, legacy: bool, mut row: serde_json::Value| {
        let bound: Vec<_> = groups.iter().filter(|(_, names)| names.contains(name)).map(|(path, _)| path).collect();
        if let Some(g) = &group
            && !global
            && !legacy
            && !bound.contains(&g)
        {
            return;
        }
        row["name"] = json!(name);
        row["groups"] = json!(bound);
        users.push(row);
    };
    if skill {
        for (name, s) in &catalog.skills {
            add(name, s.global, false, json!({"path": s.path, "global": s.global, "agents": s.agents}));
        }
    } else {
        for (name, m) in &catalog.mcps {
            let legacy = m.global.is_none() && catalog.legacy_servers.contains(name);
            add(
                name,
                m.global == Some(true),
                legacy,
                json!({
                    "via": m.via, "scope": m.scope.unwrap_or_default(), "lazy": m.lazy, "global": m.global,
                    "agents": m.agents, "legacy": legacy, "idle_minutes": m.idle_minutes,
                }),
            );
        }
    }
    let mut plugins = vec![];
    for e in &catalog.entries {
        let mut row = if skill {
            let Some(s) = &e.skill_exports else { continue };
            json!({"targets": s.targets, "items": s.items})
        } else {
            let Some(m) = &e.mcp else { continue };
            json!({
                "via": if m.via.is_empty() { "auto" } else { &m.via },
                "scope": if m.scope.is_empty() { "shared" } else { &m.scope },
                "lazy": e.mcp_ext.as_ref().is_some_and(|ext| ext.lazy), "targets": m.targets,
            })
        };
        row["name"] = json!(e.id);
        row["enabled"] = json!(e.enabled);
        row["agents"] = json!(catalog.wants.get(&e.id).map(|w| w.agents.as_slice()).unwrap_or_default());
        plugins.push(row);
    }
    if json_out {
        let key = if skill { "skills" } else { "mcps" };
        println!("{}", json!({(key): users, "plugins": plugins, "diagnostics": catalog.diagnostics}));
    } else {
        for (source, rows) in [(t!("用户", "user"), users), (t!("插件", "plugin"), plugins)] {
            for row in rows {
                print!("{source}  {}", row["name"].as_str().unwrap());
                for (key, value) in row.as_object().unwrap() {
                    if key == "global" && value.is_null() {
                        print!("  global={}", t!("未设置", "unset"));
                    } else if key != "name" && !value.is_null() {
                        print!("  {key}={value}");
                    }
                }
                println!();
            }
        }
    }
    Ok(0)
}

fn restart_hints(matches: impl Fn(&str) -> bool) {
    let live = gateway::status().ok();
    for (id, hint) in gateway::session_refresh_hints(live.as_ref()) {
        if !id.is_empty() && hint != gateway::Refresh::FRESH && matches(&id) {
            if hint.restart_reason.is_some() {
                eprintln!("{} · aca restart {id}", hint.label());
            } else {
                eprintln!("{} · {id}", hint.label());
            }
        }
    }
}

fn mcp_status(store: &Store, selector: gateway::Selector, json_out: bool) -> Res<i32> {
    let live = gateway::status().ok();
    let running = live.is_some();
    let hints = gateway::session_refresh_hints(live.as_ref());
    let mut status = live.unwrap_or_default();
    let mut catalog = Catalog::load()?;
    for group in store.groups()? {
        catalog.group_mounts.mcps.extend(store.group_mounts(&group.path)?.mcps);
    }
    // Include the configured inventory even when the gateway is switched off.
    let enabled = catalog.gateway_enabled;
    catalog.gateway_enabled = true;
    for spec in gateway::catalog_specs(&catalog) {
        if !status.servers.iter().any(|v| v.name == spec.name) {
            status.servers.push(gateway::InstanceView { name: spec.name, scope: spec.scope, lazy: spec.lazy, ..Default::default() });
        }
    }
    status.servers.retain(|v| selector.matches(v));
    status.servers.sort_by(|a, b| (&a.name, &a.instance_id).cmp(&(&b.name, &b.instance_id)));
    status.clients.retain(|v| selector.matches_session(&v.session));
    let affected: Vec<_> =
        hints.into_iter().filter(|(id, hint)| !id.is_empty() && hint != &gateway::Refresh::FRESH && selector.matches_session(id)).collect();
    if json_out {
        let sessions: Vec<_> = affected
            .iter()
            .map(|(id, hint)| {
                json!({
                    "session":id, "refresh_state":hint.refresh_state, "restart_reason":hint.restart_reason,
                    "restart_needed":hint.restart_reason.is_some()
                })
            })
            .collect();
        println!(
            "{}",
            json!({
                "running":running, "enabled":enabled, "pid":status.pid, "up":status.up,
                "servers":status.servers, "clients":status.clients, "affected_sessions":sessions
            })
        );
    } else {
        let state =
            if running { tr!("运行中 · pid {}", "running · pid {}", status.pid) } else { t!("未运行", "not running").to_string() };
        let switch = if enabled { t!("已开启", "enabled") } else { t!("已关闭", "disabled") };
        println!("gateway  {switch} · {state}");
        for v in &status.servers {
            println!("{}  {}  {}  {}", v.name, v.scope_label(false), v.instance_id, v.label());
            println!(
                "  {}={}  {}={}  {}  {}  {}  {}",
                t!("进程", "process"),
                json!(v.process_state).as_str().unwrap(),
                t!("工具定义", "schema"),
                json!(v.schema_state).as_str().unwrap(),
                tr!("{} 连接", "{} conns", v.attached_conns),
                tr!("{} 个进行中请求", "{} in flight", v.in_flight_leases),
                tr!("{} 个工具", "{} tools", v.tools),
                v.error
            );
        }
        for c in &status.clients {
            println!(
                "{}  {}  {}  {}  {} {} → {} {}",
                t!("客户端", "client"),
                c.session,
                c.agent_kind,
                c.refresh().label(),
                t!("已交付", "delivered"),
                c.delivered_digest,
                t!("当前", "current"),
                c.current_digest
            );
        }
        for (id, hint) in affected {
            if hint.restart_reason.is_some() {
                if hint.restart_reason == Some("relay_disconnected") {
                    print!("{} · ", t!("中继断开", "relay disconnected"));
                }
                println!("{} · aca restart {id}", hint.label());
            }
        }
    }
    Ok(0)
}

fn mcp_control(store: &Store, sub: &str, mut a: Args) -> Res<i32> {
    if !store.is_owner() {
        return Err(t!("只有所有者可以管理 gateway 实例和查看日志", "only the owner can manage gateway instances and view logs").into());
    }
    let json_out = sub == "status" && a.flag("--json");
    let all = matches!(sub, "restart" | "stop") && a.flag("--all");
    let session = a.opt("--session")?.map(|id| store.get(&id).map(|s| s.id)).transpose()?.unwrap_or_default();
    let project = a.opt("--project")?.map(|p| aca_core::worktree::worktree_root(Path::new(&p))).transpose()?;
    let target = a.maybe();
    if !a.0.is_empty()
        || target.as_ref().is_some_and(|s| s.starts_with('-') || s.trim().is_empty() || s.contains(char::is_control))
        || project.is_some() && !session.is_empty()
        || all && (target.is_some() || project.is_some() || !session.is_empty())
        || sub == "status" && target.is_some()
        || sub == "log" && target.is_none()
    {
        return Err(tr!("实例选择器无效，见 aca help mcp", "invalid instance selector, see aca help mcp"));
    }
    let mut selector = gateway::Selector { session, project, all, ..Default::default() };
    if sub == "status" {
        return mcp_status(store, selector, json_out);
    }
    if target.is_none() && selector.session.is_empty() && selector.project.is_none() && !all {
        return Err(tr!("请指定服务、实例或 --all", "select a server, instance or --all"));
    }
    let live = gateway::status();
    let servers = live.as_ref().map(|s| s.servers.as_slice()).unwrap_or_default();
    if let Some(target) = target {
        if target == "all" {
            return Err(tr!("请选择具体实例或使用 --all", "select an instance or use --all"));
        }
        let name = plugin::safe(&target);
        if servers.iter().any(|v| v.name == name) || !servers.iter().any(|v| v.instance_id.starts_with(&target)) {
            selector.server = name;
        } else {
            selector.instance_id = target;
        }
    }
    let mut matches = servers.iter().filter(|v| selector.matches(v));
    let first = matches.next();
    if (sub == "log" || !selector.instance_id.is_empty()) && matches.next().is_some() {
        return Err(tr!("匹配多个实例，请指定唯一的实例 ID", "multiple instances match, specify a unique instance ID"));
    }
    if !selector.instance_id.is_empty() && first.is_none() {
        return Err(tr!("没有匹配的实例", "no matching instance"));
    }
    if sub == "log" {
        let path = first.map_or_else(
            || gateway::instance_log(&selector.server, &selector.session, selector.project.as_deref()),
            gateway::InstanceView::log_path,
        );
        let log = std::fs::read_to_string(&path).map_err(|e| tr!("无法读取日志 {}：{e}", "cannot read log {}: {e}", path.display()))?;
        print!("{log}");
        return Ok(0);
    }
    if let Some(v) = first
        && !selector.instance_id.is_empty()
    {
        selector.instance_id.clone_from(&v.instance_id);
        selector.session.clone_from(&v.session);
        selector.project.clone_from(&v.project_root);
    }
    let reply = selector.control(sub, &live?)?;
    if sub == "restart" {
        println!("{}", tr!("已重启 {} 个实例（下次需要时启动）", "restarted {} instances (start on next use)", reply["restarted"]));
    } else {
        println!("{}", tr!("已停止 {} 个实例", "stopped {} instances", reply["stopped"]));
    }
    restart_hints(|id| selector.matches_session(id));
    Ok(0)
}

fn mount_cmd(cmd: &str, mut a: Args) -> Res<i32> {
    let skill = cmd == "skill";
    let store = Store::open_scoped()?;
    let sub = a.next(SUB)?;
    let extra = |args: &Args| {
        if args.0.is_empty() { Ok(()) } else { Err(tr!("aca {cmd} {sub} 参数过多", "too many arguments for aca {cmd} {sub}")) }
    };
    match sub.as_str() {
        "ls" => {
            let json = a.flag("--json");
            let group = a.opt("--group")?;
            extra(&a)?;
            return mount_list(&store, skill, group, json);
        }
        "sync" if skill => {
            let json_out = a.flag("--json");
            extra(&a)?;
            let catalog = Catalog::load();
            let result = catalog.as_ref().map_err(Clone::clone).and_then(mount::sync_skills);
            if json_out {
                println!(
                    "{}",
                    json!({"ok":result.is_ok(), "projections":result.as_ref().ok(), "diagnostics":catalog.map(|c| c.diagnostics).unwrap_or_default(),
                    "error":result.as_ref().err()})
                );
                return Ok(i32::from(result.is_err()));
            }
            println!("{}", tr!("已同步 {} 项技能缓存", "synced {} skill projections", result?));
            restart_hints(|_| true);
        }
        "status" | "restart" | "stop" | "log" if !skill => return mcp_control(&store, &sub, a),
        "bind" | "unbind" => {
            let name = a.next(Tr::new("名称", "a name"))?;
            let group = a.next(GROUP_PATH)?;
            extra(&a)?;
            let catalog = Catalog::load()?;
            let bind = sub == "bind";
            if skill && !catalog.skills.contains_key(&name) && (bind || !store.group_mounts(&group)?.skills.contains(&name)) {
                return Err(tr!("没有用户技能 {name}", "no user skill {name}"));
            }
            if !skill && !catalog.mcps.contains_key(&name) && (bind || !store.group_mounts(&group)?.mcps.contains(&name)) {
                return Err(tr!("没有用户 MCP {name}", "no user MCP {name}"));
            }
            match (skill, bind) {
                (true, true) => store.group_bind_skill(&group, &name)?,
                (true, false) => store.group_unbind_skill(&group, &name)?,
                (false, true) => store.group_bind_mcp(&group, &name)?,
                (false, false) => store.group_unbind_mcp(&group, &name)?,
            }
            let message = if bind {
                tr!("已绑定 {name} 到 {group}", "bound {name} to {group}")
            } else {
                tr!("已从 {group} 解绑 {name}", "unbound {name} from {group}")
            };
            session::notify_mount_change(session::MountChange::GroupChanged { group: group.clone() });
            println!("{message}");
            restart_hints(|id| store.get(id).is_ok_and(|s| s.group == group));
        }
        "on" | "off" if !skill => {
            let s = store.get(&a.next(ID)?)?;
            let server = a.next(Tr::new("服务", "a server"))?;
            extra(&a)?;
            if server.trim().is_empty() || server.contains(char::is_control) {
                return Err(tr!("服务名无效", "invalid server name"));
            }
            gateway::set_session_off(&s.id, &server, sub == "off")?;
            restart_hints(|id| id == s.id);
            let name = plugin::safe(&server);
            println!("{}", tr!("会话 {} · gateway {name} {sub}", "session {} · gateway {name} {sub}", s.id));
        }
        _ => return Err(tr!("aca {cmd} 没有子命令 {sub}", "aca {cmd} has no {sub}")),
    }
    Ok(0)
}

fn show_mounts(mut a: Args) -> Res<i32> {
    let json_out = a.flag("--json");
    let store = Store::open_scoped()?;
    let s = store.get(&a.id()?)?;
    if !a.0.is_empty() {
        return Err(tr!("用法：aca show <会话> --mounts [--json]", "usage: aca show <session> --mounts [--json]"));
    }
    let group_mounts = if s.group.is_empty() { Default::default() } else { store.group_mounts(&s.group)? };
    // stale() reconciles pending launches. Read the receipt afterwards, never expose the launch token or pre-start snapshot.
    let live = gateway::status().ok();
    let hints = gateway::session_refresh_hints(live.as_ref());
    let record = runtime::load_mount_record(&s.id)?;
    let pending = record.as_ref().is_some_and(|r| r.pending.is_some());
    let receipt = record.as_ref().and_then(|r| r.committed.as_ref()).map(|c| &c.receipt);
    let state = if pending { runtime::MountState::Unknown } else { receipt.map_or_else(|| runtime::mount_state(&s.id), |r| r.state) };
    let hint = hints.get(&s.id).copied().unwrap_or(gateway::Refresh::FRESH);
    let restart_needed = hint.restart_reason.is_some();
    let refresh_state =
        if state == runtime::MountState::Unstarted && !hints.contains_key(&s.id) { "unstarted" } else { hint.refresh_state };
    if json_out {
        println!(
            "{}",
            json!({
                "id": s.id, "group": s.group, "group_mounts": group_mounts, "state": state,
                "pending": pending, "receipt": receipt, "restart_needed": restart_needed,
                "refresh_state": refresh_state, "restart_reason": hint.restart_reason,
            })
        );
    } else {
        println!("{}  {}  {}", s.id, t!("挂载状态", "mount state"), state.label());
        if pending {
            println!("{}", t!("启动待确认，下列为上次确认的挂载", "launch pending, showing the last confirmed mounts"));
        }
        if restart_needed {
            println!("{} · aca restart {}", hint.label(), s.id);
        } else if refresh_state != "unstarted" {
            println!("{}", hint.label());
        }
        println!("{}  {}  {}", t!("分组绑定", "group bindings"), s.group, json!(group_mounts));
        if let Some(r) = receipt {
            println!("{}  {}", t!("插件", "plugins"), r.plugins.join(", "));
            println!("{}  {}", t!("直连 MCP", "direct MCPs"), r.direct_mcps.join(", "));
            println!("{}  {}", t!("网关中继", "gateway relay"), r.has_relay);
            for artifact in &r.artifacts {
                println!("{}  {}", t!("挂载文件", "artifact"), json!(artifact));
            }
            for note in &r.notes {
                println!("{}  {note}", t!("备注", "note"));
            }
        }
    }
    Ok(0)
}

/// Errors from the UI side (the terminal won't open …) follow the rules here too: say one line, exit code 1
fn ui(args: Vec<String>) -> Res<i32> {
    aca_tui::main(args).map(|()| 0).map_err(|e| e.to_string())
}

/// One page of help: colored in a terminal, as is when piped elsewhere
fn page(text: &str) {
    if !print::help(text) {
        println!("{text}");
    }
}

fn unknown(name: &str) -> String {
    // Old commands that moved into plugins: point the way
    if name == "mounts" {
        return t!(
            "aca mounts 已移到插件 aca.tailnet:aca plugin run aca.tailnet.list(add port=3000、drop target=<地址>、publish to=on|off);未安装时先运行 aca plugin install aca.tailnet",
            "aca mounts moved into the aca.tailnet plugin: aca plugin run aca.tailnet.list (add port=3000, drop target=<address>, publish to=on|off); install it first with aca plugin install aca.tailnet"
        )
        .into();
    }
    if name == "remote" {
        return t!(
            "aca remote 已移到插件 aca.remote:aca plugin run aca.remote.run host=<机器> command='<命令>' [note=… within=6h](list、rm id=…、collect、check);\
             server 的地址和口令在它的设置中(aca plugin setting aca.remote url …);未安装时先运行 aca plugin install aca.remote",
            "aca remote moved into the aca.remote plugin: aca plugin run aca.remote.run host=<host> command='<command>' [note=… within=6h] (list, rm id=…, collect, check); \
             the server's address and token are its settings (aca plugin setting aca.remote url …); install it first with aca plugin install aca.remote"
        )
        .into();
    }
    match help::guess(name) {
        Some(near) => {
            tr!(
                "没有命令 {name},是不是 {near}?(aca help 查看全部)",
                "no command {name}; did you mean {near}? (aca help lists them all)"
            )
        }
        None => tr!("没有命令 {name}(aca help 查看全部)", "no command {name} (aca help lists them all)"),
    }
}

/// Raw Rex terminals have no ACA agent registration. Keep the command after
/// "--" intact, including any flags that happen to have the same name as ours.
fn rex_cmd(mut a: Args) -> Res<i32> {
    use backend::{Open, Place, Program, Want};

    if a.0.is_empty() || help::asked(&a.0) {
        page(&help::of("rex").unwrap_or_default());
        return Ok(0);
    }
    if a.0[0] == "tui" {
        return aca_tui::host::rex::command(&a.0);
    }
    let object = a.next(SUB)?;
    if !matches!(object.as_str(), "block" | "session") || a.maybe().as_deref() != Some("new") {
        return Err(help::usage("rex").unwrap_or_default());
    }
    let argv = a.0.iter().position(|arg| arg == "--").map(|i| a.0.split_off(i).split_off(1));
    let json = a.flag("--json");
    let dir = a.opt("--cwd")?.unwrap_or_else(|| ".".into());
    let dir = std::fs::canonicalize(paths::expand(&dir)).map_err(|e| format!("{dir}: {e}"))?;
    if !dir.is_dir() {
        return Err(tr!("需要目录 {}", "expected a directory {}", dir.display()));
    }
    let new_session = object == "session";
    let name = if new_session { Some(a.next(Tr::new("名称", "name"))?) } else { None };
    let session = a.opt("--session")?;
    let beside = a.opt("--beside")?;
    let below = a.flag("--below");
    let place = match (name.as_deref(), session.as_deref(), beside.as_deref()) {
        (Some(name), None, None) if !below => Place::Session { name },
        (None, Some(session), None) if !below => Place::Window { session, name: None },
        (None, None, Some(beside)) => Place::Split { beside, side: !below, share: None, zoom: false },
        _ => return Err(help::usage("rex").unwrap_or_default()),
    };
    if let Some(arg) = a.maybe() {
        return Err(tr!("无法识别的参数 {arg}", "unrecognized argument {arg}"));
    }
    if !Store::open_scoped()?.is_owner() {
        return Err(t!("只有所有者可以直接创建 Rex 终端", "only the owner can create raw Rex terminals").into());
    }
    let run = argv.as_deref().map_or(Program::Shell, Program::Argv);
    let spot = backend::rex::open_terminal(&Open { place, dir: &dir.to_string_lossy(), env: &[], run, want: Want::Pane, own: None })?;
    if json {
        println!("{}", json!({"session_id":spot.session, "window_id":spot.window, "block_id":spot.block}));
    } else {
        println!("{}", if new_session { spot.session } else { spot.block });
    }
    Ok(0)
}

fn run(mut a: Args) -> Res<i32> {
    // Nothing given: the UI
    let Some(cmd) = a.maybe() else { return ui(vec![]) };
    // At login a tool uses aca as its browser (see aca_core::agent::quiet_login): the link goes to the UI or isn't opened; the
    // registry isn't opened
    if cmd.starts_with("https://") || cmd.starts_with("http://") {
        return Ok(agent::login_link(&cmd));
    }
    // hook runs most often: first in line, the registry isn't opened
    match cmd.as_str() {
        "hook" if !help::asked(&a.0) => return Ok(hook::run(&a.next(Tr::new("工具", "which tool"))?)),
        // The one run alongside when Claude starts and on every message sent: hands it the session's name (see aca_core::hook::name_cmd)
        "hook-name" => return Ok(hook::name_cmd()),
        // SessionStart backend-aware context injection for Codex and Claude Code (see aca_core::hook::context_cmd)
        "hook-context" => return Ok(hook::context_cmd()),
        "hook-title" => return Ok(hook::title_cmd(&a.next(Tr::new("工具", "which tool"))?, aca_records::limits::record_agy)),
        "agy-question" => {
            let (id, pane, token) = (a.next(ID)?, a.next(Tr::new("窗格", "pane"))?, a.next(Tr::new("确认序号", "confirmation number"))?);
            return Ok(hook::agy_question_later(&id, &pane, token.parse().unwrap_or(0)));
        }
        // A fallback the hook leaves itself: look at the title again in a few seconds
        "retitle" => {
            let (id, tool) = (a.next(ID)?, a.next(Tr::new("工具", "which tool"))?);
            return Ok(hook::retitle_later(&id, &tool, a.next(Tr::new("秒数", "seconds"))?.parse().unwrap_or(3)));
        }
        // The relay in front of every agent aca starts (see aca_core::relay): carries its own state reports to aca. Doesn't open the
        // registry and says nothing of its own
        "pty" => {
            let argv = if a.0.first().is_some_and(|w| w == "--") { &a.0[1..] } else { &a.0[..] };
            return Ok(aca_core::relay::run(argv));
        }
        // What runs in a session's Rex tab (see aca_core::rex_run): the agent behind the relay, passing its state on to Rex, and
        // brought back by Rex after a restart
        "rex-run" => return Ok(aca_core::rex_run::run(&a.next(ID)?)),
        // The program of a session's Tern tab (see aca_core::tern_run): the same, in Tern
        "tern-run" => {
            let id = a.next(ID)?;
            return Ok(aca_core::tern_run::run(&id, &a.0));
        }
        "rex" => return rex_cmd(a),
        // What aca's Tern plugin asks for (see aca_tui::ternui): the jump page, going there, the new-session menu, pins.
        // It means the Tern backend: typed in a shell, where nothing says which backend, that is the one it gets
        "tern" => {
            if std::env::var_os("ACA_BACKEND").is_none_or(|v| v.is_empty()) {
                // SAFETY: the main thread, before it starts any other; nothing reads the environment meanwhile
                unsafe { std::env::set_var("ACA_BACKEND", "tern") };
            }
            return Ok(aca_tui::ternui::run(&a.0));
        }
        // Resolve a default directory or tool for plugins/router/router.sh.
        "router-default" => {
            let store = Store::open_scoped()?;
            let group = a.next(GROUP_PATH)?;
            let g = store.groups()?.into_iter().find(|g| g.path == group).ok_or_else(|| tr!("没有分组 {group}", "no group {group}"))?;
            let (dir, tool) = aca_core::router::defaults(&g, &status::peek(&store)?, &aca_tui::new_group_dir());
            println!("{}", if a.maybe().as_deref() == Some("tool") { tool } else { dir });
            return Ok(0);
        }
        // Append the opening message from the file to the command and exec it (see aca_core::launch::launch).
        "exec-saying" => {
            let file = a.next(Tr::new("文件", "a file"))?;
            return Err(tr!("无法启动:{}", "couldn't start it: {}", agent::exec_saying(&file, &a.0)));
        }
        // The step that starts an agent inside a sandbox (see aca_core::sandbox): run its `up` if ssh can't connect, then exec ssh
        // with the command
        "exec-sandbox" => {
            let forward = match a.opt("--forward")? {
                Some(p) => Some(p.parse::<u16>().map_err(|_| tr!("--forward 后面需要端口号", "--forward needs a port after it"))?),
                None => None,
            };
            let (name, command) = (a.next(Tr::new("沙箱", "a sandbox"))?, a.next(Tr::new("命令", "a command"))?);
            return Err(tr!("无法启动:{}", "couldn't start it: {}", aca_core::sandbox::exec(&name, &command, forward)));
        }
        // For plugins that send work over ssh (aca.remote): which sandbox this ssh destination gets into, if any. Prints its name and
        // exits 0; exits 1 when it's none (see aca_core::sandbox::reached_by)
        "sandbox-of" => {
            let dest = a.next(Tr::new("ssh 目标", "an ssh destination"))?;
            return Ok(match aca_core::sandbox::reached_by(&config::load(), &dest) {
                Some(name) => {
                    println!("{name}");
                    0
                }
                None => 1,
            });
        }
        // A fallback left when starting a session (see aca_core::trust): when "do you trust this directory" comes up, choose trust for you
        "trust-watch" => {
            let _ = aca_core::trust::watch(&Store::open()?, &config::load(), &a.next(ID)?);
            return Ok(0);
        }
        // zsh completion asks once on every Tab press (see complete.rs): not in the help table
        "__complete" => {
            let words = if a.0.first().is_some_and(|w| w == "--") { &a.0[1..] } else { &a.0[..] };
            crate::complete::print(words);
            return Ok(0);
        }
        // The two doorbell hooks (Claude's SessionStart, FileChanged) and the delivery fallback: like hook, they don't open the
        // registry and say nothing
        "inbox" if matches!(a.0.first().map(String::as_str), Some("take" | "watch" | "deliver" | "peer-wake")) => {
            return Ok(match a.next(SUB)?.as_str() {
                "take" => inbox::take_cmd(),
                "watch" => inbox::watch_cmd(),
                "peer-wake" => {
                    let req_id = a.0.first().map(String::as_str).unwrap_or("");
                    if a.0.len() != 1 || req_id.starts_with('-') {
                        eprintln!("aca: peer-wake expects a single <request_id>");
                        10
                    } else {
                        inbox::peer_wake_cmd(req_id)
                    }
                }
                _ => {
                    let id = a.next(ID)?;
                    let after = a.opt("--after")?.and_then(|n| n.parse().ok()).unwrap_or(0);
                    let at = a.opt("--at")?.and_then(|n| n.parse().ok()).unwrap_or(0);
                    let check: Vec<String> = a.opt("--check")?.map(|c| c.split(',').map(String::from).collect()).unwrap_or_default();
                    let attempt = a.opt("--attempt")?.and_then(|n| n.parse().ok()).unwrap_or(0);
                    let expect_gen = a.opt("--expect-gen")?.and_then(|n| n.parse().ok());
                    inbox::deliver_cmd(&id, after, at, a.flag("--retry"), &check, attempt, expect_gen)
                }
            });
        }
        // Direct user servers own stdout, including during startup.
        "mcp" if a.0.first().is_some_and(|s| s == "exec") => {
            return match &a.0[..] {
                [_, name, flag, digest] if flag == "--digest" && !name.trim().is_empty() && !digest.trim().is_empty() => {
                    aca_core::mount::exec_mcp(name, digest)
                }
                _ => Err(tr!("用法：aca mcp exec <名称> --digest <摘要>", "usage: aca mcp exec <name> --digest <digest>")),
            };
        }
        // A plugin MCP server started by an agent (see aca_core::mount): stdout is the protocol; the registry isn't opened and
        // nothing else is said
        "plugin" if matches!(a.0.first().map(String::as_str), Some("mcp" | "tools")) => {
            return match a.next(SUB)?.as_str() {
                "mcp" => plugin::exec_mcp(&a.next(PLUGIN_ID)?),
                _ => plugin::tools::serve(),
            };
        }
        // A service's wrapper, run by launchd and kept running (see aca_core::plugin::service): the registry isn't opened
        "plugin" if a.0.first().is_some_and(|s| s == "service") && a.0.get(1).is_some_and(|s| s == "run") => {
            let q = a.0.get(2).cloned().ok_or_else(|| tr!("缺少{}", "missing {}", Tr::new("插件.能力", "PLUGIN.COMMAND")))?;
            return Ok(plugin::service::run(&q));
        }
        // Backend-dependent plugin operations run with the calling connection's environment.
        "plugin" if matches!(&a.0[..], [gateway, action, _] if gateway == "gateway" && matches!(action.as_str(), "input" | "refresh")) => {
            if a.0[1] == "input" {
                let session = std::env::var("ACA_SESSION_ID").unwrap_or_default();
                print!("{}", plugin::input_text(&a.0[2], &plugin::Context { session, ..Default::default() }));
            } else {
                plugin::first_party::refresh_one(&a.0[2]);
            }
            return Ok(0);
        }
        "plugin" if a.0.first().is_some_and(|s| s == "gateway") && matches!(a.0.get(1).map(String::as_str), Some("serve" | "connect")) => {
            return match a.0[1].as_str() {
                "serve" => gateway::serve(),
                _ => gateway::connect::connect(),
            };
        }
        "help" | "-h" | "--help" => {
            return match a.maybe() {
                None => {
                    page(&help::overview());
                    Ok(0)
                }
                Some(what) => match help::of(&what) {
                    Some(text) => {
                        page(&text);
                        Ok(0)
                    }
                    None => Err(unknown(&what)),
                },
            };
        }
        "version" | "--version" | "-V" => {
            // Append which commit it was built from (build.rs; not there when built without git)
            match option_env!("ACA_COMMIT") {
                Some(c) => println!("aca {} ({c})", env!("CARGO_PKG_VERSION")),
                None => println!("aca {}", env!("CARGO_PKG_VERSION")),
            }
            return Ok(0);
        }
        _ => {}
    }
    // Names not in the table aren't accepted: a new command has to be written into help.rs, or it never reaches the branches below
    if help::find(&cmd).is_none() {
        return Err(unknown(&cmd));
    }
    // `aca <COMMAND> --help`: only explain, don't do it
    if help::asked(&a.0) {
        page(&help::of(&cmd).unwrap_or_default());
        return Ok(0);
    }
    if !matches!(cmd.as_str(), "ui" | "tmux-status" | "limits" | "statusline") {
        session::maybe_gc();
    }
    // Avoid general config diagnostics with source excerpts on mount commands.
    if matches!(cmd.as_str(), "skill" | "mcp") {
        return mount_cmd(&cmd, a);
    }
    if cmd == "show" && a.flag("--mounts") {
        return show_mounts(a);
    }
    if cmd == "ui" {
        return ui(a.0);
    }
    match cmd.as_str() {
        // statusLine runs it on every refresh: touches nothing else; after recording the quota it hands the input to the next command
        "limits" => return Ok(aca_records::limits::run(&a.0)),
        // Also runs on every refresh: after recording the quota it draws the status bar itself, handing nothing to another command
        "statusline" => return Ok(aca_records::statusline::run()),
        _ => {}
    }
    if let Some(code) = aca_tui::command(&cmd, &a.0) {
        return Ok(code);
    }
    if cmd == "events" {
        return events(a);
    }
    // A broken config is treated as if not written (hooks mustn't fail because of it); for commands people type, a reminder here
    if let Some(e) = config::problem() {
        eprintln!("{}", tr!("config.toml 格式有误,已忽略:{e}", "config.toml has a problem and is ignored: {e}"));
    }
    if let Some(e) = config::login_problem() {
        eprintln!("{}", tr!("config.toml 的 [login] 格式有误,已忽略此节:{e}", "config.toml's [login] has a problem and is ignored: {e}"));
    }
    if let Some(e) = config::idle_problem() {
        eprintln!(
            "{}",
            tr!("config.toml 的 [idle] 格式有误,不会自动停止:{e}", "config.toml's [idle] has a problem; nothing is auto-stopped: {e}")
        );
    }
    if let Some(e) = config::context_problem() {
        eprintln!("{}", tr!("config.toml 有误:{e}", "config.toml has a problem: {e}"));
    }
    let cfg = config::load();
    // No session is created; run the tool's own command as is, with the account: exec it, so the terminal is directly its own
    if cmd == "run" {
        let spec = a.next(Tr::new("工具[:账号]", "TOOL[:ACCOUNT]"))?;
        let args = if a.0.first().is_some_and(|x| x == "--") { &a.0[1..] } else { &a.0[..] };
        let l = aca_core::launch::direct(&cfg, &spec, args)?;
        return Err(tr!(
            "无法启动:{}",
            "couldn't start it: {}",
            std::process::Command::new(&l.argv[0]).args(&l.argv[1..]).envs(l.env).exec()
        ));
    }
    let store = Store::open_scoped()?;
    if cmd == "output" {
        return output::run(&store, &cfg, a);
    }
    // What follows `--` goes to the agent as is, not taken as aca's own arguments
    let passed = a.0.iter().position(|x| x == "--").map(|i| a.0.split_off(i).split_off(1));
    let pass = passed.clone().unwrap_or_default();
    let json_out = a.flag("--json");
    match cmd.as_str() {
        "new" => {
            let target = a
                .opt("--backend")?
                .map(|raw| backend::Kind::parse(&raw).ok_or_else(|| tr!("无法识别的后端 {raw}", "unknown backend {raw}")))
                .transpose()?;
            if target.is_some() && a.opt("--backend")?.is_some() {
                return Err(t!("只能指定一个后端", "specify only one backend").into());
            }
            let say = a.opt("--say")?;
            let notify = a.opt("--notify")?.unwrap_or_default();
            if let Some(odd) =
                notify.split(',').map(str::trim).find(|x| !matches!(*x, "" | "done" | "failed" | "exited" | "waiting" | "all" | "none"))
            {
                return Err(tr!(
                    "--notify 只能为 done、failed、exited、waiting(逗号分隔)、all 或 none,无法识别 {odd}",
                    "--notify takes done, failed, exited, waiting (comma-separated), all or none, not {odd}"
                ));
            }
            // A ticket it starts on: whether this caller may hand it out is settled before anything is started. The ticket
            // leads its opening message (what `--say` gave follows as what's said handing it over), and with no group
            // named the session goes into the ticket's
            let me = task::me(&store);
            let ticket = a.opt("--task")?.map(|n| task::may_start(&store, me.as_ref(), task::number(&n)?)).transpose()?;
            let said = say.clone().unwrap_or_default();
            let say = match &ticket {
                Some(t) => Some(task::brief(&Task { say: task::said(&store, me.as_ref(), &said).into(), ..t.clone() })),
                None => say,
            };
            let n = New {
                title: a.opt("-t")?.unwrap_or_default(),
                group: a.opt("-g")?.or_else(|| ticket.as_ref().map(|t| t.group.clone())).unwrap_or_default(),
                parent: a.opt("--parent")?.unwrap_or_default(),
                hold: a.flag("--hold"),
                notify,
                worktree: a.opt("--worktree")?.or(a.opt("-w")?).unwrap_or_default(),
                ticket: match (ticket, a.watch()?) {
                    (Some(t), watch) => Some((t.n, said, watch)),
                    (None, Some(on)) => {
                        let flag = if on { "--watch" } else { "--no-watch" };
                        return Err(tr!("{flag} 要和 --task 一起用", "{flag} goes with --task"));
                    }
                    (None, None) => None,
                },
                tool: a.next(Tr::new("工具(aca names 查看可用工具)", "a tool (aca names lists them)"))?,
                dir: a.maybe().unwrap_or_else(|| ".".into()),
                args: pass,
                by_you: false,
                router: false,
                backend: target,
            };
            let wt = !n.worktree.is_empty();
            let (s, unsaid) = match say.filter(|t| !t.trim().is_empty()) {
                Some(text) => session::create_saying(&store, &cfg, n, text.trim_end_matches('\n'))?,
                None => (session::create(&store, &cfg, n)?, None),
            };
            if wt {
                // The id is still the only line on stdout (scripts read it); which worktree it's in goes to stderr
                eprintln!("{}", aca_core::worktree::note(Path::new(&s.dir)).unwrap_or_else(|| s.dir.clone()));
            }
            // The session is already created: the message not getting in doesn't fail the creation; say so, and print the id anyway
            if let Some(e) = unsaid {
                eprintln!("{}", tr!("已创建,但开场消息未发送:{e}", "created, but the first message wasn't sent: {e}"));
            }
            if json_out {
                println!("{}", serde_json::to_string(&status::one_local(&cfg, &s, false)?).unwrap());
            } else {
                println!("{}", s.id);
            }
        }
        "ls" => {
            let (mut rows, places) = status::collect_local(&store, &cfg, !a.flag("--no-screen"))?;
            let reads = aca_tui::jump::reads();
            if a.flag("--attention") {
                aca_tui::jump::by_attention(&mut rows, &reads);
            }
            // Every session is in hand here: note which are running, for `aca restore` after a restart
            if store.is_owner() && rows.iter().all(|r| r.state != status::State::Unknown) {
                let local = rows
                    .iter()
                    .filter(|r| places.get(&r.id).is_some_and(|(k, _)| k == backend::current_kind()))
                    .cloned()
                    .collect::<Vec<_>>();
                aca_core::boot::note(&local);
            }
            let group = a.opt("-g")?;
            if let Some(group) = &group {
                rows.retain(|r| r.group == *group);
            }
            status::with_context(&cfg, &mut rows);
            if let Some(group) = group {
                let g = store.groups()?.into_iter().find(|g| g.path == group).ok_or_else(|| tr!("没有分组 {group}", "no group {group}"))?;
                if !json_out {
                    let (dir, _) = aca_core::router::defaults(&g, &rows, &aca_tui::new_group_dir());
                    let tasks = store.tasks()?;
                    let now = paths::now();
                    for r in rows {
                        let role = if r.id == g.router { "  router" } else { "" };
                        println!("{}{role}", aca_core::router::session_line(&r, &dir, &tasks, now));
                    }
                    return Ok(0);
                }
            }
            if json_out {
                let mut listed = aca_tui::jump::list(&rows, &places, &reads);
                aca_tui::jump::with_keys(&mut listed, &places.panes_on(backend::current_kind()));
                println!("{}", serde_json::to_string(&listed).unwrap());
            } else if !print::rows(&cfg, &store, &rows) {
                print_rows(&rows);
            }
        }
        "show" => {
            // Internal output for plugins/router/router.sh.
            let summary = a.flag("--summary");
            let s = store.get(&a.id()?)?;
            let (mut row, r) = (status::one_local(&cfg, &s, true)?, runtime::load(&s.id));
            status::with_context(&cfg, std::slice::from_mut(&mut row));
            if summary {
                let context = row.context.map(|c| format!("  {}", c.said())).unwrap_or_default();
                println!("{} {}  {}{context}  {}", row.glyph(), status::state_name(row.state), row.title, row.ask);
                return Ok(0);
            }
            if json_out {
                let mut v = serde_json::to_value(&row).unwrap();
                v["run"] = serde_json::to_value(&r).unwrap();
                v["args"] = json!(s.args);
                v["work"] = json!(aca_records::workdir::work_dir(&cfg, &s));
                // Where its conversation record is, its config directory, and (Claude, while running) its inbox for messages
                // from other Claude sessions: what another agent would otherwise go digging for
                v["transcript"] = json!(r.transcript);
                let home = agent::home(&cfg, &s.tool, &s.account).ok().flatten();
                v["home"] = json!(home.map(|h| h.display().to_string()).unwrap_or_default());
                v["peer"] = json!(if !r.peer.is_empty() && std::path::Path::new(&r.peer).exists() { r.peer.as_str() } else { "" });
                println!("{v}");
            } else if !print::show(&cfg, &store, &row, &r) {
                print_rows(std::slice::from_ref(&row));
                println!("  目录 {}\n  对话 {}\n  tmux {} {}", row.dir, row.conv, row.tmux, row.pane);
                if !r.last.is_empty() {
                    println!("  最后一条回复:\n{}", r.last);
                }
            }
        }
        "attach" => {
            let client = a.opt("--client")?;
            // By its letter for jumping in Rex (rex-aca's jump mode): for a program, which shows the place itself
            if let Some(key) = a.opt("--key")? {
                if !json_out {
                    return Err(t!("--key 只能和 --json 一起用", "--key goes with --json").into());
                }
                println!("{}", aca_tui::jump::key_json(&store, &cfg, &key));
                return Ok(0);
            }
            let s = store.get(&a.next(ID)?)?;
            let p = backend::find(&s.id).ok_or_else(|| tr!("会话未运行(aca start)", "the session isn't running (aca start)"))?;
            if json_out {
                // For a program that shows the place itself (Rex's actions switch the app that pressed the key)
                println!("{}", aca_tui::jump::attach_json(&store, &cfg, &s, &p));
                return Ok(0);
            }
            backend::get().ensure_keys(&plugin::hotkey_binds);
            // Run from a tmux binding (a clicked notification, a pressed key): there's no terminal, so switch that client, landing on
            // the agent's pane (same as aca next)
            if let Some(c) = client {
                let to = Target { session: &p.sid, pane: Some(&p.pane) };
                backend::get().go(&to, &Viewer { client: Some(&c), ..Viewer::default() })?;
                return Ok(0);
            }
            let to = Target { session: &p.sid, pane: None };
            return match backend::get().go(&to, &Viewer { exec: true, ..Viewer::default() })? {
                Going::Foreground(v) => Err(tr!("无法启动 tmux:{}", "couldn't run tmux: {}", v.exec())),
                Going::Shown => Ok(0),
            };
        }
        // Brought to the backend in use from the one it runs under (let go of there only when nothing is lost by it), or
        // started when it runs nowhere: what `aca tern hop` runs under tmux to send a session there from Tern
        "start" if a.flag("--take") => println!("{}", session::take(&store, &cfg, &a.next(ID)?)?),
        "start" => println!("{}", session::start(&store, &cfg, &a.next(ID)?)?),
        "restore" => restore(&store, &cfg, a, json_out)?,
        // What `aca take` runs under the backend a session is in: stopped only if nothing is lost by it, its pane gone too
        "stop" if a.flag("--hand-over") => {
            let id = store.get(&a.next(ID)?)?.id;
            session::hand_over(&store, &cfg, &id)?;
            // The restart table: it isn't this backend's to bring back, and isn't running here any more. Forgotten first: the
            // last one to leave a tmux server ends that server, which would otherwise read as a restart with it running
            aca_core::boot::forget(&id);
            if store.is_owner()
                && let Ok(rows) = status::collect(&store, &cfg, false)
            {
                aca_core::boot::note(&rows);
            }
        }
        "stop" => match a.opt("--idle")? {
            Some(span) => {
                let after = config::span(&span).filter(|n| *n > 0).ok_or_else(|| {
                    tr!("--idle 应写为 30m、3h、1d、1h30m 等格式,无法识别 {span}", "write --idle like 30m, 3h, 1d or 1h30m, not {span}")
                })?;
                let stopped = session::stop_idle(&store, &cfg, Some(after), &|_| false)?;
                if stopped.is_empty() {
                    println!("{}", tr!("没有空闲超过 {span} 且可停止的会话", "no session idle for {span} or more to stop"));
                }
                for s in stopped {
                    println!("{} {}  {}", status::IDLE_STOPPED, s.id, tr!("{}(已空闲 {})", "{} (idle {})", s.title, print::age(s.idle)));
                }
            }
            None => session::stop(&store, &a.next(ID)?)?,
        },
        "restart" => {
            let fresh = a.flag("--fresh");
            let to = a.opt("--as")?;
            // A limit for the whole command: waiting for the agent to stop and for it to start again end there
            if let Some(w) = a.opt("--wait")? {
                let w = w.parse::<u64>().map_err(|_| tr!("--wait 应为秒数", "--wait takes seconds"))?;
                backend::done_by(std::time::Instant::now() + Duration::from_secs(w));
            }
            let key = a.next(ID)?;
            match to {
                Some(_) if fresh => {
                    return Err(t!("--as 和 --fresh 只能选一个", "choose one of --as and --fresh").into());
                }
                Some(to) => {
                    let r = session::rehome(&store, &cfg, &key, &to)?;
                    match r.copied {
                        0 => println!("{}", tr!("已切换到 {},已原地重启", "moved to {}, restarted in place", r.to)),
                        n => println!(
                            "{}",
                            tr!(
                                "已切换到 {},继续原对话(对话记录已复制,共 {n} 个文件)",
                                "moved to {}, resuming the conversation ({n} files of it copied over)",
                                r.to
                            )
                        ),
                    }
                    if !r.note.is_empty() {
                        println!("{}", r.note);
                    }
                }
                None => session::restart(&store, &cfg, &key, fresh)?,
            }
        }
        "fork" => {
            let title = a.opt("-t")?.unwrap_or_default();
            println!("{}", session::fork(&store, &cfg, &a.next(ID)?, &title)?.id);
        }
        "rename" => {
            let auto = a.flag("--auto");
            let key = a.next(ID)?;
            match auto {
                true => session::unlock(&store, &key)?,
                false => println!("{}", session::rename(&store, &key, &a.next(Tr::new("新标题", "the new name"))?)?),
            }
        }
        "move" => {
            let tree = a.flag("--tree");
            let mut keys = vec![a.next(ID)?];
            let mut to = a.next(Tr::new("分组", "a group"))?;
            // Several sessions: the last word is the group
            for more in std::mem::take(&mut a.0) {
                keys.push(std::mem::replace(&mut to, more));
            }
            // Run inside a session: the event says it was that session's doing
            let me = store.caller_id().unwrap_or("").to_string();
            let got = session::move_all(&store, &keys, &to, tree, &me)?;
            // Decided by directory: say which one each went into
            if to.trim_matches('/') == session::BY_DIR {
                let mut said: Vec<&str> = vec![];
                for (_, g) in &got {
                    if !said.contains(&g.as_str()) {
                        said.push(g);
                        println!("{g}");
                    }
                }
            }
        }
        "order" => {
            let s = store.get(&a.next(ID)?)?;
            store.set_order(&s.id, a.next(POS)?.parse().map_err(|_| tr!("位置应为数字", "the position must be a number"))?)?;
        }
        "adopt" => return adopt_cmd(&store, &cfg, a, passed, json_out),
        "release" => {
            let (title, name) = session::release(&store, &a.next(ID)?)?;
            match name.is_empty() {
                true => {
                    println!(
                        "{}",
                        tr!("已将「{title}」移出 aca:已删除登记(会话未运行)", "let go of “{title}”: unregistered (it wasn't running)")
                    )
                }
                false => {
                    let what = adopt::host().0;
                    println!(
                        "{}",
                        tr!(
                            "已将「{title}」移出 aca:已删除登记,{what} {name} 及其中的进程保留",
                            "let go of “{title}”: unregistered; {what} {name} and its processes keep running"
                        )
                    )
                }
            }
        }
        "history" => return history_cmd(&store, &cfg, a, json_out),
        "archive" => session::archive(&store, &a.next(ID)?, true)?,
        "unarchive" => session::archive(&store, &a.next(ID)?, false)?,
        "rm" => {
            // Several at once: their agents are stopped side by side (see session::remove_all); one that can't be deleted
            // doesn't hold up the rest, and the command fails naming it
            let keys: Vec<String> = std::iter::once(a.next(ID)?).chain(std::iter::from_fn(|| a.maybe())).collect();
            let mut failed = vec![];
            for (key, r) in keys.iter().zip(session::remove_all(&store, &keys)) {
                match r {
                    Ok((title, worktree)) => {
                        println!("{}", tr!("已删除「{title}」", "deleted “{title}”"));
                        if let Some(w) = worktree {
                            println!("{w}");
                        }
                    }
                    Err(e) if keys.len() == 1 => return Err(e),
                    Err(e) => failed.push(tr!("{key}:{e}", "{key}: {e}")),
                }
            }
            if !failed.is_empty() {
                return Err(failed.join("\n"));
            }
        }
        "send" => {
            let wait = a
                .opt("--wait")?
                .map(|w| w.parse::<u64>().map(Duration::from_secs).map_err(|_| tr!("--wait 应为秒数", "--wait takes seconds")))
                .transpose()?;
            let text = match a.opt("-m")? {
                Some(m) => m,
                None => {
                    let mut t = String::new();
                    std::io::stdin().read_to_string(&mut t).map_err(|e| e.to_string())?;
                    t
                }
            };
            if text.trim().is_empty() {
                return Err(tr!("没有要发送的内容", "nothing to send"));
            }
            session::send(&store, &cfg, &a.id()?, text.trim_end_matches('\n'), wait)?;
        }
        "msg" => {
            let at = a.opt("--in")?.map(|v| in_secs(&v).map(|n| paths::now() + n)).transpose()?.unwrap_or(0);
            let via = a.opt("--via")?.unwrap_or_default();
            let to = a.next(Tr::new("接收方(会话 id、名称、parent 或 desk)", "who to (a session id, a name, parent, or desk)"))?;
            // The desk is the scratch group's router; which group that is, the interface's settings say. None yet: an exit
            // code of its own, so a script relaying to it can tell "nobody to hand this to" from a failure
            let to = match to.as_str() {
                "desk" => match desk(&store) {
                    Some(id) => id,
                    None => {
                        eprintln!("{}", t!("还没有总台", "there is no desk yet"));
                        return Ok(NO_DESK);
                    }
                },
                _ => to,
            };
            let text = if a.0.is_empty() {
                let mut t = String::new();
                std::io::stdin().read_to_string(&mut t).map_err(|e| e.to_string())?;
                t
            } else {
                std::mem::take(&mut a.0).join(" ")
            };
            if text.trim().is_empty() {
                return Err(t!("没有要发送的内容", "nothing to send").into());
            }
            let (m, sent) = inbox::send(&store, &cfg, &to, &text, at, &via)?;
            println!("{}", tr!("已放入 {} 的收件箱({}):{}", "put into {}'s inbox ({}): {}", m.to, m.id, sent.said()));
        }
        "inbox" => return inbox_cmd(&store, a, json_out),
        "wait" => {
            let any = a.flag("--any");
            let timeout = a
                .opt("--timeout")?
                .map(|w| w.parse::<u64>().map(Duration::from_secs).map_err(|_| t!("--timeout 应为秒数", "--timeout takes seconds")))
                .transpose()?;
            let keys = std::mem::take(&mut a.0);
            if keys.is_empty() {
                SHORT.store(true, Ordering::Relaxed);
                return Err(t!("需要会话 id", "needs a session id").into());
            }
            let out = inbox::wait(&store, &cfg, &keys, any, timeout)?;
            if out.is_empty() {
                println!("{}", tr!("已等待 {} 秒,未等到任何会话", "waited {} seconds, none came back", timeout.map_or(0, |t| t.as_secs())));
                return Ok(inbox::Outcome::Timeout.code());
            }
            out.iter().for_each(|(s, o)| println!("{}", wait_line(s, *o)));
            return Ok(out.iter().map(|(_, o)| o.code()).find(|c| *c != 0).unwrap_or(0));
        }
        "answer" => {
            let key = a.next(ID)?;
            match a.maybe() {
                Some(reply) => println!("{}", answer::answer(&store, &cfg, &key, &reply)?),
                None => {
                    let s = store.get(&key)?;
                    match status::one_local(&cfg, &s, true)?.state {
                        status::State::Ask => {
                            let screen = session::locate_live(&s.id)?.map(|(k, p)| backend::capture_in(k, &p.pane)).unwrap_or_default();
                            println!("{}", answer::show(&s, &runtime::load(&s.id), &screen))
                        }
                        _ => println!("{}", tr!("{} 当前未在等待确认", "{} isn't waiting for a confirmation", s.id)),
                    }
                }
            }
        }
        "interrupt" => println!("{}", answer::interrupt(&store, &cfg, &a.id()?)?),
        "compact" => return compact_cmd(&store, &cfg, a, json_out),
        "screen" => {
            let n = match a.opt("-n")? {
                Some(v) => {
                    v.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| tr!("-n 要一个正整数", "-n needs a positive whole number"))?
                }
                None => SCREEN_LINES,
            };
            let s = store.get(&a.next(ID)?)?;
            // Stopped or exited, the pane is kept (dead) with tmux's own note on it: that's not the session's screen
            let Some((kind, p)) = session::locate_live(&s.id)? else {
                eprintln!("{}", tr!("{} 未在运行:没有可显示的屏幕", "{} isn't running: there's no screen to show", s.id));
                return Ok(1);
            };
            let lines = backend::capture_in(kind, &p.pane);
            lines[lines.len().saturating_sub(n)..].iter().for_each(|l| println!("{l}"));
        }
        "seen" => session::seen(&store, &a.next(ID)?)?,
        // The same one-line reference as the UI, optionally without the CLI fallback.
        "ref" => {
            let short = a.flag("--short");
            let s = store.get(&a.next(ID)?)?;
            match aca_tui::reference_for_target(&s.id, short) {
                Some(text) => println!("{text}"),
                None => {
                    return Err(tr!("{} 不是登记的 agent 会话,没有引用", "{} isn't a registered agent session: no reference", s.id));
                }
            }
        }
        // What `H` does in the interface: a new session carries on from this one
        "handoff" => {
            let to = a.opt("--to")?;
            let also = a.opt("--also")?.unwrap_or_default();
            let within = a
                .opt("--wait")?
                .map(|w| w.parse::<u64>().map(Duration::from_secs).map_err(|_| tr!("--wait 应为秒数", "--wait takes seconds")))
                .transpose()?;
            let key = a.next(ID)?;
            let Some(to) = to.filter(|t| !t.trim().is_empty()) else {
                SHORT.store(true, Ordering::Relaxed);
                return Err(t!("需要 --to 工具[:账号]", "needs --to TOOL[:ACCOUNT]").into());
            };
            let h = aca_tui::handoff(&store.get(&key)?.id, &to, &also, within)?;
            match json_out {
                true => println!("{}", json!({ "id": h.id, "sent": h.sent, "msg": h.msg })),
                false => println!("{}  {}", h.id, h.msg),
            }
        }
        "context" => {
            if passed.is_some() {
                SHORT.store(true, Ordering::Relaxed);
                return Err(t!("context 不接受 -- 之后的额外参数", "context does not accept extra arguments after --").into());
            }
            return context_cmd(&store, &cfg, a, json_out);
        }
        "group" => return group_cmd(&store, a, json_out),
        "note" => return note_cmd(&store, a, json_out),
        "task" => return task_cmd(&store, &cfg, a, json_out, passed.filter(|_| router_tool())),
        "meta" => return meta_cmd(&store, a),
        "plugin" => return plugin_cmd(&store, a, json_out),
        "import" => match a.next(Tr::new("导入来源(agent-deck)", "where from (agent-deck)"))?.as_str() {
            "agent-deck" => import::agent_deck(&store, &cfg, a.flag("--apply"), a.flag("--all"))?,
            other => return Err(tr!("不支持从 {other} 导入", "can't import from {other}")),
        },
        // For a program: the `n` menu's rows, in its order, saying what each says (Rex's new-agent list)
        "names" if json_out => println!("{}", aca_tui::names_json()),
        "names" => {
            let names = agent::names(&cfg);
            if !print::names(&cfg, &names) {
                names.iter().for_each(|n| println!("{n}"));
            }
        }
        "completion" => match a.next(Tr::new("shell 类型(zsh)", "which shell (zsh)"))?.as_str() {
            "zsh" => print!("{}", crate::complete::zsh()),
            other => return Err(tr!("暂不支持 {other} 补全(仅支持 zsh)", "no completion for {other} yet (only zsh)")),
        },
        // In the help.rs table, but no branch written here yet
        other => return Err(tr!("{other} 尚未实现", "{other} isn't wired up yet")),
    }
    Ok(0)
}

/// `aca context --to <id> [--turns <src>:<start>..<end>]... [--diff <src>]... [--budget <bytes>] [--write] [--token <token>] [--json]`
fn context_cmd(store: &Store, cfg: &config::Config, a: Args, json_out: bool) -> Res<i32> {
    use aca_records::context as ctx;

    let mut to: Option<String> = None;
    let mut items: Vec<ctx::Selection> = Vec::new();
    let mut budget: Option<usize> = None;
    let mut write = false;
    let mut token: Option<String> = None;

    let mut it = a.0.into_iter();
    let next_val = |flag: &str, it: &mut std::vec::IntoIter<String>| -> Res<String> {
        it.next().ok_or_else(|| {
            SHORT.store(true, Ordering::Relaxed);
            tr!("{flag} 后面需要一个值", "{flag} needs a value after it")
        })
    };

    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--to" => {
                let v = next_val("--to", &mut it)?;
                if to.replace(v).is_some() {
                    return Err(t!("--to 只能指定一次", "--to may only be given once").into());
                }
            }
            "--turns" => {
                let v = next_val("--turns", &mut it)?;
                items.push(ctx::parse_turns_spec(&v)?);
            }
            "--diff" => {
                let v = next_val("--diff", &mut it)?;
                items.push(ctx::parse_diff_spec(&v)?);
            }
            "--budget" => {
                let v = next_val("--budget", &mut it)?;
                let n = v.parse::<usize>().map_err(|_| tr!("--budget 须为正整数:{v}", "--budget must be a positive integer: {v}"))?;
                if budget.replace(n).is_some() {
                    return Err(t!("--budget 只能指定一次", "--budget may only be given once").into());
                }
            }
            "--write" => write = true,
            "--token" => {
                let v = next_val("--token", &mut it)?;
                if token.replace(v).is_some() {
                    return Err(t!("--token 只能指定一次", "--token may only be given once").into());
                }
            }
            other => {
                SHORT.store(true, Ordering::Relaxed);
                return Err(tr!(
                    "无法识别的参数(仅接受 --to/--turns/--diff/--budget/--write/--token/--json):{other}",
                    "unrecognized argument (only --to/--turns/--diff/--budget/--write/--token/--json are accepted): {other}"
                ));
            }
        }
    }

    if token.is_some() && !write {
        return Err(t!("--token 需配合 --write 使用", "--token requires --write").into());
    }
    let Some(to) = to else {
        SHORT.store(true, Ordering::Relaxed);
        return Err(t!("需要 --to <已登记目标ID>", "needs --to <REGISTERED_TARGET_ID>").into());
    };
    if items.is_empty() {
        SHORT.store(true, Ordering::Relaxed);
        return Err(t!("至少需要一个 --turns 或 --diff 选择项", "needs at least one --turns or --diff selection").into());
    }

    let req = ctx::Request {
        target: ctx::Target::Session(to),
        items,
        budget: budget.unwrap_or(ctx::DEFAULT_BUDGET),
    };

    if write {
        let out = ctx::deliver(store, cfg, &req, token.as_deref())?;
        if json_out {
            println!(
                "{}",
                json!({
                    "mode": "write",
                    "written": true,
                    "path": out.path.to_string_lossy(),
                    "token": out.token,
                    "target": out.target,
                    "budget": out.budget,
                    "bytes": out.bytes,
                    "truncated": out.truncated,
                    "items": out.items,
                    "content": out.content,
                    "handoff_note": out.handoff_note,
                })
            );
        } else {
            println!("{}", out.handoff_note);
        }
    } else {
        let pv = ctx::preview(store, cfg, &req)?;
        if json_out {
            println!(
                "{}",
                json!({
                    "mode": "preview",
                    "written": false,
                    "path": serde_json::Value::Null,
                    "token": pv.token,
                    "target": pv.target,
                    "budget": pv.budget,
                    "bytes": pv.bytes,
                    "truncated": pv.truncated,
                    "items": pv.items,
                    "content": pv.content,
                })
            );
        } else {
            print!("{}", pv.content);
        }
    }
    Ok(0)
}

pub fn main(args: Vec<String>) -> i32 {
    let cmd = args.first().cloned().unwrap_or_default();
    match run(Args(args)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e}");
            // Arguments incomplete: append how this command is written
            if SHORT.load(Ordering::Relaxed)
                && let Some(u) = help::usage(&cmd)
            {
                eprintln!("{}{u}\n{}", help::USAGE, tr!("详情:aca help {cmd}", "details: aca help {cmd}"));
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &str) -> Args {
        Args(words.split_whitespace().map(str::to_owned).collect())
    }

    fn history_rows(st: &Store, words: &str) -> Vec<serde_json::Value> {
        let mut a = args(words);
        let search = a.flag("search");
        let json = a.flag("--json");
        let output = history_query(st, &config::load(), a, search, json).unwrap();
        assert_eq!(output.lines().count(), 1);
        serde_json::from_str(&output).unwrap()
    }

    #[test]
    fn history_list_search_and_full_turns_have_flat_json() {
        crate::isolated(|st| {
            let home = paths::home();
            let dir = home.display().to_string();
            let record = home.join(".claude/projects/test/conv-abcd.jsonl");
            std::fs::create_dir_all(record.parent().unwrap()).unwrap();
            let turns = [
                json!({"type":"user","sessionId":"conv-abcd","cwd":dir,"message":{"content":"first"}}),
                json!({"type":"assistant","message":{"content":"middle"}}),
                json!({"type":"user","message":{"content":"查找\n锁竞争"}}),
                json!({"type":"assistant","message":{"content":"last"}}),
            ];
            std::fs::write(&record, turns.map(|line| line.to_string()).join("\n")).unwrap();
            st.insert(&aca_core::store::Session {
                id: "abcd".into(),
                title: "CLI".into(),
                group: "team".into(),
                dir: dir.clone(),
                tool: "claude".into(),
                conv: "conv-abcd".into(),
                created: 1,
                history: 5,
                ..Default::default()
            })
            .unwrap();
            runtime::try_update("abcd", |r| {
                r.ts = 4;
                r.transcript = record.display().to_string();
            })
            .unwrap();
            let card = json!({
                "id":"abcd", "title":"CLI", "group":"team", "dir":dir, "branch":"", "tool":"claude", "account":"",
                "resumable":true, "active_at":4, "history_at":5, "turn_count":2, "first_prompt":"first", "last_reply":"last",
                "files":[], "tasks":[], "note":""
            });
            assert_eq!(history_rows(&st, "--group team --json"), std::slice::from_ref(&card));
            assert!(history_rows(&st, "search 查找 锁竞争 --json").is_empty());
            assert!(history_rows(&st, "search 查找 锁竞争 --full -g other --json").is_empty());
            let mut hit = card;
            hit["score"] = json!(2);
            hit["matched_fields"] = json!(["transcript"]);
            hit["snippet"] = json!("查找 锁竞争");
            hit["full_turn"] = json!(2);
            assert_eq!(history_rows(&st, "search 查找 --full 锁竞争 -g team -n 1 --json"), [hit]);
            let cfg = config::load();
            let list = history_query(&st, &cfg, args(""), false, false).unwrap();
            assert!(list.contains("first → last") && list.contains("可续聊"), "{list}");
            let text = history_query(&st, &cfg, args("--full 锁竞争"), true, false).unwrap();
            assert!(text.contains("匹配 对话正文 · 第 2 轮"), "{text}");
            let text = i18n::with(Lang::En, || history_query(&st, &cfg, args("--full 锁竞争"), true, false).unwrap());
            for word in ["abcd", "team", "CLI", "resumable", "transcript", "turn 2", "查找 锁竞争"] {
                assert!(text.contains(word), "{text}");
            }
        });
    }

    #[test]
    fn history_scope_and_notes_follow_the_caller() {
        crate::isolated(|st| {
            for (id, group, history, archived) in
                [("caller", "team", 0, 0), ("past", "team", 3, 0), ("hidden", "private", 2, 0), ("old", "team", 0, 1)]
            {
                st.insert(&aca_core::store::Session {
                    id: id.into(),
                    title: format!("topic {id}"),
                    group: group.into(),
                    tool: "shell".into(),
                    history,
                    archived,
                    ..Default::default()
                })
                .unwrap();
            }
            st.group_set_visibility("private", aca_core::acl::Visibility::Private).unwrap();
            let notes = aca_records::paths::state_file("notes").unwrap();
            std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
            std::fs::write(notes, r#"{"past":"owner draft"}"#).unwrap();
            let ids = |st: &Store, words| history_rows(st, words).into_iter().map(|r| r["id"].clone()).collect::<Vec<_>>();
            assert_eq!(ids(&st, "--json"), ["past", "hidden"]);
            assert_eq!(ids(&st, "search topic --all --json"), ["past", "hidden", "caller"]);
            assert_eq!(ids(&st, "search topic --group private --json"), ["hidden"]);
            assert!(history_rows(&st, "search draft --brief --json").is_empty());
            let hits = history_rows(&st, "search draft --json");
            assert_eq!(hits[0]["note"], "owner draft");
            assert_eq!(hits[0]["matched_fields"], json!(["note"]));
            assert_eq!(hits[0]["full_turn"], json!(null));
            let restricted = st.scoped_to_session("caller").unwrap();
            let rows = history_rows(&restricted, "--json");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["id"], "past");
            assert_eq!(rows[0]["note"], "");
            assert!(!rows[0]["resumable"].as_bool().unwrap());
            assert_eq!(ids(&restricted, "search topic --all --full --json"), ["past", "caller"]);
            assert_eq!(ids(&restricted, "search topic --all --brief --json"), ["past", "caller"]);
            for words in ["--group private --json", "search hidden --full --json", "search draft --all --json"] {
                assert!(history_rows(&restricted, words).is_empty(), "{words}");
            }
        });
    }

    #[test]
    fn history_defaults_limits_and_invalid_arguments() {
        crate::isolated(|st| {
            for i in 1..=31 {
                st.insert(&aca_core::store::Session {
                    id: format!("id{i}"),
                    title: "match".into(),
                    tool: "shell".into(),
                    history: i,
                    ..Default::default()
                })
                .unwrap();
            }
            for (words, n) in [("--json", 30), ("search match --json", 20), ("-n 2 --json", 2), ("search match --limit 21 --json", 21)] {
                let rows = history_rows(&st, words);
                assert_eq!(rows.len(), n);
                assert_eq!(rows[0]["id"], "id31");
            }
            for words in ["history --json", "history ls -n 2 --json", "history search match --all --limit 1 --json"] {
                assert_eq!(run(args(words)), Ok(0), "{words}");
            }
            for words in [
                "ls -n 0",
                "--limit -1",
                "ls --limit x",
                "search x -n -2",
                "search x --limit 0",
                "search x -n",
                "ls --all",
                "ls --full",
                "ls -g",
                "search --full",
                "search x --bad",
                "unknown",
                "add",
                "restore",
            ] {
                assert!(run(args(&format!("history {words}"))).is_err(), "{words}");
            }
        });
    }

    #[test]
    fn history_moves_refresh_canonical_cards_and_continue_past_failures() {
        crate::isolated(|st| {
            for id in ["first", "second"] {
                st.insert(&aca_core::store::Session {
                    id: id.into(),
                    tool: "shell".into(),
                    dir: paths::home().display().to_string(),
                    ..Default::default()
                })
                .unwrap();
            }
            assert_eq!(run(args("history add missing fir second")), Ok(1));
            assert_eq!(st.history_sessions().unwrap().len(), 2);
            assert!(st.sessions(false).unwrap().is_empty());
            let cache = paths::state_dir().join("history/first.json");
            assert!(cache.is_file());
            assert_eq!(run(args("history restore first missing second")), Ok(1));
            assert_eq!(st.sessions(false).unwrap().len(), 2);
            assert!(st.history_sessions().unwrap().is_empty());
            std::fs::remove_file(&cache).unwrap();
            std::fs::create_dir(&cache).unwrap();
            assert_eq!(run(args("history add first")), Ok(0));
            assert!(st.get("first").unwrap().history > 0);
            assert_eq!(run(args("history restore first")), Ok(0));
            assert_eq!(st.get("first").unwrap().history, 0);
        });
    }

    #[test]
    fn a_wait_line_follows_the_interface_language() {
        // No run record for this session: treat it as just gone idle, with no last message
        let s = aca_core::store::Session { id: "aca-test-wait-lang".into(), ..Default::default() };
        assert_eq!(wait_line(&s, inbox::Outcome::Timeout), "aca-test-wait-lang 尚未完成(已超时)");
        i18n::with(Lang::En, || {
            assert_eq!(wait_line(&s, inbox::Outcome::Timeout), "aca-test-wait-lang not finished yet (timed out)");
            assert_eq!(wait_line(&s, inbox::Outcome::Exited), "aca-test-wait-lang exited");
            assert_eq!(wait_line(&s, inbox::Outcome::Done), "aca-test-wait-lang is idle");
        });
    }

    #[test]
    fn v03_a1_event_visible_hides_private_events_and_refs() {
        use aca_core::acl::{Actor, Visibility};
        use aca_core::store::Session;

        let store = Store::memory();
        store.group_create("A", "").unwrap();
        store.group_create("B", "").unwrap();
        store.group_set_visibility("B", Visibility::Private).unwrap();
        store.insert(&Session { id: "a1".into(), group: "A".into(), tool: "shell".into(), ..Session::default() }).unwrap();
        store.insert(&Session { id: "b1".into(), group: "B".into(), tool: "shell".into(), ..Session::default() }).unwrap();

        let pub_line = json!({ "event": "turn.done", "session": "a1", "group": "A" }).to_string();
        let priv_session = json!({ "event": "turn.done", "session": "b1" }).to_string();
        let priv_moved = json!({ "event": "session.moved", "session": "a1", "from": "B", "group": "A" }).to_string();
        let priv_msg = json!({ "event": "message.sent", "session": "a1", "from": "b1" }).to_string();
        let priv_router = json!({ "event": "turn.done", "session": "a1", "routers": ["b1"] }).to_string();
        let deleted_session = json!({ "event": "session.removed", "session": "gone9999" }).to_string();

        // Owner sees every event.
        let (owner_pol, owner_ids) = events_filter_state(&store).unwrap();
        for l in [&pub_line, &priv_session, &priv_moved, &priv_msg, &priv_router, &deleted_session] {
            assert!(event_visible(&store, &owner_pol, &owner_ids, l));
        }

        // Outsider in A only sees the clean public event.
        let st_a = store.with_actor(Actor::session("a1", "A"));
        let (pol, ids) = events_filter_state(&st_a).unwrap();
        assert!(event_visible(&st_a, &pol, &ids, &pub_line));
        assert!(!event_visible(&st_a, &pol, &ids, &priv_session));
        assert!(!event_visible(&st_a, &pol, &ids, &priv_moved));
        assert!(!event_visible(&st_a, &pol, &ids, &priv_msg));
        assert!(!event_visible(&st_a, &pol, &ids, &priv_router));
        assert!(!event_visible(&st_a, &pol, &ids, &deleted_session));
    }

    #[test]
    fn v03_a1_event_visible_matches_with_or_without_private_groups() {
        use aca_core::acl::{Actor, Visibility};
        use aca_core::store::Session;

        let make = |with_private: bool| -> Store {
            let store = Store::memory();
            store.group_create("A", "").unwrap();
            store.insert(&Session { id: "a1".into(), group: "A".into(), tool: "shell".into(), ..Session::default() }).unwrap();
            if with_private {
                store.group_create("B", "").unwrap();
                store.group_set_visibility("B", Visibility::Private).unwrap();
                store.insert(&Session { id: "b1".into(), group: "B".into(), tool: "shell".into(), ..Session::default() }).unwrap();
            }
            store.with_actor(Actor::session("a1", "A"))
        };

        let a_plain = make(false);
        let a_priv = make(true);
        let (pol_plain, ids_plain) = events_filter_state(&a_plain).unwrap();
        let (pol_priv, ids_priv) = events_filter_state(&a_priv).unwrap();

        let pub_line = json!({ "event": "turn.done", "session": "a1", "group": "A" }).to_string();
        let deleted_session = json!({ "event": "session.removed", "session": "gone9999" }).to_string();
        let deleted_from = json!({ "event": "message.sent", "session": "a1", "from": "gone9999" }).to_string();

        for line in [&pub_line, &deleted_session, &deleted_from] {
            assert_eq!(
                event_visible(&a_plain, &pol_plain, &ids_plain, line),
                event_visible(&a_priv, &pol_priv, &ids_priv, line),
                "visibility must not depend on unrelated private groups: {line}"
            );
        }
        assert!(event_visible(&a_plain, &pol_plain, &ids_plain, &pub_line));
        assert!(!event_visible(&a_plain, &pol_plain, &ids_plain, &deleted_session));
        assert!(!event_visible(&a_plain, &pol_plain, &ids_plain, &deleted_from));
    }

    #[test]
    fn inbox_ttl_warning_cli_formats_summary_row_bilingually() {
        i18n::with(Lang::Zh, || {
            assert_eq!(format_inbox_summary_row("s1", "worker", 2, false), "s1  worker  2 条未送达");
            assert_eq!(
                format_inbox_summary_row("s1", "worker", 2, true),
                "s1  worker  2 条未送达  [保底重试曾逾30m停止]"
            );
        });
        i18n::with(Lang::En, || {
            assert_eq!(format_inbox_summary_row("s1", "worker", 2, false), "s1  worker  2 not delivered");
            assert_eq!(
                format_inbox_summary_row("s1", "worker", 2, true),
                "s1  worker  2 not delivered  [fallback retry expired after 30m]"
            );
        });
    }

    #[test]
    fn inbox_ttl_warning_cli_json_stays_plain_array_when_ttl_expired() {
        use std::io::Write;
        let test_name = "cli::tests::inbox_ttl_warning_cli_json_stays_plain_array_when_ttl_expired";
        if std::env::var_os("ACA_TEST_INBOX_TTL_CLI").is_some() {
            let st = Store::open_scoped().unwrap();
            let s = aca_core::store::Session {
                id: "ttlcli1".into(),
                title: "worker".into(),
                group: "team".into(),
                tool: "claude".into(),
                ..Default::default()
            };
            st.insert(&s).unwrap();
            let expired_secs: u64 = 4_000;
            runtime::update(&s.id, |r| {
                r.run_gen = 1;
                r.status = "running".into();
                r.started = expired_secs - 10;
                r.idle_stopped = 0;
            });
            std::fs::create_dir_all(paths::inbox_dir()).unwrap();
            let old_msg = inbox::Msg {
                id: "m_old1".into(),
                ts: expired_secs - 5,
                from: "you".into(),
                who: "you".into(),
                to: s.id.clone(),
                kind: "msg".into(),
                what: String::new(),
                wake: true,
                text: "stale".into(),
                at: 0,
                via: String::new(),
                quoted: false,
                target_thread: String::new(),
                target_launch: String::new(),
                type_target: None,
                peer: None,
            };
            let new_msg = inbox::Msg {
                id: "m_new1".into(),
                ts: expired_secs + 5,
                ..old_msg.clone()
            };
            std::fs::write(
                paths::inbox_dir().join(format!("{}.jsonl", s.id)),
                format!("{}\n{}\n", serde_json::to_string(&old_msg).unwrap(), serde_json::to_string(&new_msg).unwrap()),
            )
            .unwrap();
            let diag = inbox::DeliveryDiag {
                ts: expired_secs * 1000 + 500,
                msg_id: inbox::SESSION_DIAG_ID.into(),
                attempt_id: "rcli1".into(),
                channel: "retry".into(),
                mode: None,
                phase: "retry_ttl_expired".into(),
                outcome: "held".into(),
                effect: "none".into(),
                error_class: Some("retry_ttl_expired".into()),
                exit_code: None,
                signal: None,
                thread: None,
                batch_size: None,
            };
            std::fs::write(
                paths::inbox_dir().join(format!("{}.diag.jsonl", s.id)),
                format!("{}\n", serde_json::to_string(&diag).unwrap()),
            )
            .unwrap();

            println!("__JSON_BEGIN__");
            assert_eq!(inbox_cmd(&st, args(&s.id), true), Ok(0));
            println!("__JSON_END__");

            println!("__HUMAN_ZH_BEGIN__");
            i18n::with(Lang::Zh, || assert_eq!(inbox_cmd(&st, args(&s.id), false), Ok(0)));
            println!("__HUMAN_ZH_END__");

            println!("__HUMAN_EN_BEGIN__");
            i18n::with(Lang::En, || assert_eq!(inbox_cmd(&st, args(&s.id), false), Ok(0)));
            println!("__HUMAN_EN_END__");

            println!("__NEW_ID_BEGIN__");
            i18n::with(Lang::En, || assert_eq!(inbox_cmd(&st, args(&format!("{} --id m_new1", s.id)), false), Ok(0)));
            println!("__NEW_ID_END__");

            println!("__SUMMARY_EN_BEGIN__");
            i18n::with(Lang::En, || assert_eq!(inbox_cmd(&st, args(""), false), Ok(0)));
            println!("__SUMMARY_EN_END__");

            let _ = std::io::stdout().flush();
            return;
        }

        let root = std::env::temp_dir().join(format!("aca-cli-ttl-{}", paths::short_id()));
        std::fs::create_dir(&root).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--test-threads=1", "--nocapture"])
            .env_clear()
            .env("ACA_TEST_INBOX_TTL_CLI", "1")
            .env("ACA_HOME", &root)
            .env("HOME", &root)
            .env("PATH", &root)
            .env("ACA_BACKEND", "tmux")
            .env("ACA_LANG", "zh")
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

        let section = |tag: &str| -> String {
            let begin = format!("__{tag}_BEGIN__\n");
            let end = format!("__{tag}_END__");
            let rest = stdout.split_once(&begin).unwrap_or_else(|| panic!("missing {begin} in {stdout}")).1;
            rest.split_once(&end).unwrap_or_else(|| panic!("missing {end} in {stdout}")).0.trim().to_string()
        };

        let json_body = section("JSON");
        let parsed: serde_json::Value = serde_json::from_str(&json_body).expect("json output must remain a valid JSON array");
        assert_eq!(parsed.as_array().map(Vec::len), Some(2), "expected 2 items in JSON array: {json_body}");
        assert!(!json_body.contains("30m") && !json_body.contains("30 分钟"), "json must not carry warning text: {json_body}");

        let human_zh = section("HUMAN_ZH");
        assert!(
            human_zh.contains("⚠ 曾有后台保底重试达 30 分钟上限停止,仍有未送达消息待处理(用 aca inbox ttlcli1 --diag 查看诊断)"),
            "{human_zh}"
        );
        let human_en = section("HUMAN_EN");
        assert!(
            human_en.contains("! a background fallback retry stopped at the 30m limit with undelivered mail still pending (run: aca inbox ttlcli1 --diag)"),
            "{human_en}"
        );
        let new_id = section("NEW_ID");
        assert!(!new_id.contains("30m limit"), "newer message --id view must not show stale TTL warning: {new_id}");
        let summary_en = section("SUMMARY_EN");
        assert!(summary_en.contains("ttlcli1  worker  2 not delivered  [fallback retry expired after 30m]"), "{summary_en}");
    }

    #[test]
    fn peer_cli_and_plugin_commands_reject_non_owner_sessions() {
        crate::isolated(|st| {
            for id in ["caller", "peer_a", "peer_b"] {
                st.insert(&aca_core::store::Session {
                    id: id.into(),
                    title: id.into(),
                    group: "team".into(),
                    tool: "shell".into(),
                    ..Default::default()
                })
                .unwrap();
            }
            let _ = std::fs::remove_file(paths::config_dir().join("plugins.json"));
            plugin::install("aca.peer", None).unwrap();

            assert_eq!(plugin_cmd(&st, args("peer list"), false), Ok(0));
            let restricted = st.scoped_to_session("caller").unwrap();
            for cmd in [
                "run aca.peer.list",
                "view aca.peer.pairs",
                "peer list",
                "peer bind peer_a peer_b",
                "peer reset peer_a",
            ] {
                let err = plugin_cmd(&restricted, args(cmd), false).unwrap_err();
                assert!(err.contains("only the owner") || err.contains("只有所有者"), "{cmd}: {err}");
            }
        });
    }

    #[test]
    fn peer_sh_only_clears_session_env_for_menu_invocations() {
        let dir = std::env::temp_dir().join(format!("aca-peersh-{}", paths::short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_aca = dir.join("fake-aca");
        std::fs::write(
            &fake_aca,
            "#!/bin/sh\nprintf 'SID=%s|GEN=%s|SHIFT=%s|ARGS=%s\\n' \"${ACA_SESSION_ID:-}\" \"${ACA_RUN_GEN:-}\" \"${ACA_ROUTER_SHIFT:-}\" \"$*\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_aca, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/peer/peer.sh");

        let agent_out = std::process::Command::new("/bin/sh")
            .arg(&script)
            .arg("list")
            .env("ACA_BIN", &fake_aca)
            .env("ACA_INVOKED_BY", "agent")
            .env("ACA_SESSION_ID", "s1")
            .env("ACA_RUN_GEN", "2")
            .env("ACA_ROUTER_SHIFT", "sh1")
            .output()
            .unwrap();
        assert!(agent_out.status.success());
        assert_eq!(String::from_utf8_lossy(&agent_out.stdout), "SID=s1|GEN=2|SHIFT=sh1|ARGS=plugin peer list\n");

        let menu_out = std::process::Command::new("/bin/sh")
            .arg(&script)
            .arg("list")
            .env("ACA_BIN", &fake_aca)
            .env("ACA_INVOKED_BY", "menu")
            .env("ACA_SESSION_ID", "s1")
            .env("ACA_RUN_GEN", "2")
            .env("ACA_ROUTER_SHIFT", "sh1")
            .output()
            .unwrap();
        assert!(menu_out.status.success());
        assert_eq!(String::from_utf8_lossy(&menu_out.stdout), "SID=|GEN=|SHIFT=|ARGS=plugin peer list\n");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
